//! Human-readable rendering of API responses (design Q12: `choco` is both
//! human-scriptable and agent-callable — this is the human half, `--json`
//! is the machine half). No colour/ANSI: output is routinely piped, and
//! this repo ships no terminal-styling dependency.

use std::borrow::Cow;

use chocofactory_core::models::{
    Event, EventType, PauseOutcome, Project, QueuedTurn, ResumeOutcome, RetryOutcome, ReviewRef,
    SendAction, SendOutcome, Task, TaskSummary,
};
use chocofactory_core::plan_launchers::EffectiveCommands;
use chocofactory_core::plans::{
    PlanAck, PlanAction, PlanContact, PlanDetail, PlanRoles, PlanStep, PlanSummary,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::EventsPage;

/// `2026-08-01 11:55:07 UTC` — RFC3339 with the sub-second precision and
/// `T`/`Z` punctuation dropped, which is unreadable at a glance and never
/// what a human is scanning for.
fn timestamp(at: &DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// Parses one of `created_at`'s RFC3339 strings back out of raw JSON (used
/// for `task status`, which passes the daemon's `TaskDetail` through
/// untyped). Falls back to the raw string when it isn't a timestamp.
fn timestamp_str(raw: &str) -> String {
    DateTime::parse_from_rfc3339(raw)
        .map(|at| timestamp(&at.with_timezone(&Utc)))
        .unwrap_or_else(|_| raw.to_string())
}

/// Left-aligned columns padded to the widest cell, skipping trailing
/// padding on the last column so lines don't carry invisible whitespace.
fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }

    let render_row = |cells: &[String]| -> String {
        let mut line = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i + 1 == cells.len() {
                line.push_str(cell);
            } else {
                // `.get` rather than `widths[i]`: a row longer than the
                // header list would otherwise panic mid-render.
                let width = widths.get(i).copied().unwrap_or(0);
                line.push_str(&format!("{:<width$}  ", cell, width = width));
            }
        }
        // An empty final cell (e.g. an event with no renderable payload)
        // would otherwise leave the separator dangling at end of line.
        line.trim_end().to_string()
    };

    let header: Vec<String> = headers.iter().map(|h| h.to_string()).collect();
    let mut out = vec![render_row(&header)];
    out.extend(rows.iter().map(|r| render_row(r)));
    out.join("\n")
}

/// `key   value` pairs aligned on the value column.
fn fields(pairs: &[(&str, String)]) -> String {
    let width = pairs
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    pairs
        .iter()
        .map(|(k, v)| {
            format!("{:<width$}  {}", k, v, width = width)
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn project(p: &Project) -> String {
    fields(&[
        ("Name", single_line(&p.name)),
        ("ID", p.id.clone()),
        ("Folder", p.repo_path.as_deref().unwrap_or("-").to_string()),
        ("Max agents", max_agents_cell(p)),
        ("Created", timestamp(&p.created_at)),
    ])
}

/// A project's own agent cap, or `-` when it shares the server's.
fn max_agents_cell(p: &Project) -> String {
    p.max_agents
        .map_or_else(|| "-".to_string(), |n| n.to_string())
}

pub fn projects(list: &[Project]) -> String {
    if list.is_empty() {
        return "No projects yet. Create one with `choco project create <name>`.".to_string();
    }
    let rows: Vec<Vec<String>> = list
        .iter()
        .map(|p| {
            vec![
                one_line(&p.name),
                p.id.clone(),
                p.repo_path.as_deref().unwrap_or("-").to_string(),
                max_agents_cell(p),
                timestamp(&p.created_at),
            ]
        })
        .collect();
    table(&["NAME", "ID", "FOLDER", "MAX AGENTS", "CREATED"], &rows)
}

/// `choco project init-workflows`'s result (issue #88).
pub fn init_workflows(result: &crate::client::InitWorkflowsResult) -> String {
    let mut out = format!("Seeded {}\n", result.dir);
    for path in &result.created {
        out.push_str(&format!("  created   {path}\n"));
    }
    for path in &result.existing {
        out.push_str(&format!("  existing  {path}\n"));
    }
    out.push_str(
        "\nIf the project folder is a Git repository, commit this directory \
         so the team shares it. From the project folder, run: \
         git add .chocofactory/ && git commit",
    );
    out
}

/// Text stored with a plan, made safe to print: a control character other
/// than a newline becomes a space, and every further line is indented by
/// `indent` spaces, so that none of it can pass for a field or a row.
fn stored_text(text: &str, indent: usize) -> String {
    let printable = |c: char| if c != '\n' && c.is_control() { ' ' } else { c };
    let text: String = text.chars().map(printable).collect();
    text.replace('\n', &format!("\n{:indent$}", ""))
}

/// The name a state has on the wire, such as `running`.
fn wire_name(state: &impl Serialize) -> String {
    let value = serde_json::to_value(state).expect("a state is serializable");
    value_text(&value)
}

fn yes_no(flag: bool) -> String {
    if flag { "yes" } else { "no" }.to_string()
}

/// `label  value` lines behind `margin` spaces, leaving out absent values.
/// Further lines of a value start in the value column.
fn plan_fields(margin: usize, pairs: Vec<(&str, Option<String>)>) -> Vec<String> {
    // The width of `launch error`, the longest label.
    const LABEL: usize = 12;
    let lines = pairs.into_iter().filter_map(|(label, value)| {
        let value = stored_text(&value?, margin + LABEL + 2);
        Some(format!("{:margin$}{label:<LABEL$}  {value}", ""))
    });
    lines.collect()
}

pub fn plan_started(plan: &PlanDetail) -> String {
    let id = &plan.summary.id;
    format!(
        "plan {id} stored; this command does not launch its planner. Read it with: choco plan \
         status {id}"
    )
}

pub fn plans(list: &[PlanSummary]) -> String {
    if list.is_empty() {
        return "No plans.".to_string();
    }
    let rows: Vec<Vec<String>> = list
        .iter()
        .map(|plan| {
            vec![
                plan.id.clone(),
                wire_name(&plan.state),
                yes_no(plan.paused),
                plan.blocked_workers.to_string(),
                stored_text(&plan.title, 4),
            ]
        })
        .collect();
    table(&["ID", "STATE", "PAUSED", "BLOCKED", "TITLE"], &rows)
}

/// One line for each role: its name, default CLI and every CLI it has.
pub fn plan_roles(roles: &PlanRoles) -> String {
    let line = |role: &chocofactory_core::plans::PlanRole| {
        format!(
            "{}: default {}; available {}",
            unbroken(&role.name),
            unbroken(&role.cli),
            unbroken(&role.clis.join(", "))
        )
    };
    let lines: Vec<String> = roles.roles.iter().map(line).collect();
    lines.join("\n")
}

pub fn launchers(commands: &EffectiveCommands) -> String {
    format!(
        "claude: {}\nomp: {}",
        unbroken(&commands.claude),
        unbroken(&commands.omp)
    )
}

/// `text` on one line: a line break or other control character is written as
/// its escape, and everything else is left as it is.
fn unbroken(text: &str) -> String {
    let escaped = |c: char| {
        if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
            c.escape_default().to_string()
        } else {
            c.to_string()
        }
    };
    text.chars().map(escaped).collect()
}

pub fn plan(plan: &PlanDetail) -> String {
    let summary = &plan.summary;
    let mut lines = plan_fields(
        0,
        vec![
            ("plan", Some(summary.id.clone())),
            ("title", Some(summary.title.clone())),
            ("state", Some(wire_name(&summary.state))),
            ("paused", Some(yes_no(summary.paused))),
            ("revision", Some(summary.revision.to_string())),
            ("project", Some(summary.project_id.clone())),
            ("space", Some(plan.space_id.clone())),
            ("folder", Some(plan.cwd.clone())),
            ("created", Some(timestamp(&summary.created_at))),
            ("ticket", plan.ticket.clone()),
            ("request", Some(plan.prompt.clone())),
        ],
    );
    let contact = |name: &str, contact: &PlanContact| {
        let mut lines = vec![String::new(), name.to_string()];
        lines.extend(plan_fields(
            2,
            vec![
                ("role", Some(contact.role.clone())),
                ("cli", Some(contact.cli.clone())),
                ("state", Some(wire_name(&contact.state))),
                ("session", contact.session.clone()),
                ("saved tab", contact.terminal.clone()),
                ("reason", contact.reason.clone()),
                ("launch error", contact.launch_error.clone()),
            ],
        ));
        lines
    };
    lines.extend(contact("planner", &plan.planner));
    if let Some(follower) = &plan.follower {
        lines.extend(contact("follower", follower));
    }
    for step in &plan.steps {
        lines.extend(plan_step(step));
    }
    lines.push(String::new());
    lines.push("A saved tab address does not show that an agent is running there.".to_string());
    lines.join("\n")
}

fn plan_step(step: &PlanStep) -> Vec<String> {
    let spec = &step.spec;
    let needs = (!spec.needs.is_empty()).then(|| spec.needs.join(", "));
    let mut lines = vec![String::new(), format!("step {}", stored_text(&spec.id, 4))];
    lines.extend(plan_fields(
        2,
        vec![
            ("state", Some(wire_name(&step.state))),
            (
                "readiness",
                step.readiness.as_ref().map(|held| held.to_string()),
            ),
            ("role", Some(spec.role.clone())),
            ("cli", spec.cli.clone()),
            ("needs", needs),
            ("delay", spec.delay.clone()),
            ("brief", Some(spec.brief.clone())),
            ("ticket", spec.ticket_url.clone()),
            ("pull request", step.pr_url.clone()),
            ("ready", step.pr_url.is_some().then(|| yes_no(step.ready))),
            ("session", step.session.clone()),
            ("saved tab", step.terminal.clone()),
            ("result", step.result.clone()),
            ("reason", step.reason.clone()),
            ("launch error", step.launch_error.clone()),
            ("finished", step.finished_at.as_ref().map(timestamp)),
        ],
    ));
    lines
}

/// What a report, a flag change or a recovery committed; not the plan's state
/// since.
pub fn plan_ack(ack: &PlanAck) -> String {
    // Stored values, so none of them can start a line of its own.
    let line = |text: &str| single_line(&stored_text(text, 0));
    let tab = || line(ack.terminal.as_deref().unwrap_or_default());
    let recorded: Cow<str> = match ack.recorded {
        PlanAction::Done => "recorded as done".into(),
        PlanAction::Blocked => "recorded as blocked".into(),
        PlanAction::Progress => "progress recorded".into(),
        PlanAction::Paused => "paused".into(),
        PlanAction::Resumed => "resumed".into(),
        PlanAction::Cancelled => "cancelled".into(),
        PlanAction::Reopened => format!(
            "conversation reopened in {}; tell it to continue\nThis is the saved session. If \
             /clear or a handoff was used in it, check which task the agent has before it \
             continues.",
            tab()
        )
        .into(),
        PlanAction::Retried => format!(
            "fresh agent started in {}\nCheck what the earlier agent already changed before the \
             work is repeated.",
            tab()
        )
        .into(),
    };
    let step = ack.step_id.as_deref();
    let step = step
        .map(|step| format!(", step {}", line(step)))
        .unwrap_or_default();
    format!("plan {}{step}: {recorded}", ack.plan_id)
}

pub fn task(t: &Task) -> String {
    let mut pairs = vec![
        ("Title", single_line(&t.title)),
        ("ID", t.id.clone()),
        ("Project", t.project_id.clone()),
        ("Workflow", t.workflow_def.clone()),
        ("Status", t.status.clone()),
    ];
    // Right after Status, so the reason for a stuck task (X-4, #61) reads
    // next to the status value that explains it needs one.
    if t.status == "stuck"
        && let Some(reason) = &t.stuck_reason
    {
        pairs.push(("Stuck", single_line(reason)));
    }
    let paused_at = t.paused_at.map(|at| at.to_rfc3339());
    if let Some(value) = paused_value(&t.status, paused_at.as_deref(), &t.id, None) {
        pairs.push((LABEL_PAUSED, value));
    }
    if let Some(cwd) = t.config.get("cwd").and_then(Value::as_str) {
        pairs.push(("Repo", cwd.to_string()));
    }
    // Without this, `task create --role-model coder=opus` and
    // `task reconfigure` would both print nothing about the override that
    // was just applied, leaving `--json` as the only way to confirm it.
    for (role, settings) in role_summaries(&t.config) {
        pairs.push(("Role", format!("{role}: {settings}")));
    }
    pairs.push(("Created", timestamp(&t.created_at)));
    fields(&pairs)
}

/// One `field=value` summary per configured role in `config.roles`, sorted by
/// role name so repeated runs render identically.
///
/// Skips anything that isn't shaped like a role object instead of erroring:
/// `config` is free-form JSON the daemon stores verbatim (and deliberately
/// does not validate), so a display path is the wrong place to be strict.
fn role_summaries(config: &Value) -> Vec<(String, String)> {
    let Some(roles) = config.get("roles").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut names: Vec<&String> = roles.keys().collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|name| {
            let settings = roles.get(name)?.as_object()?;
            let mut keys: Vec<&String> = settings.keys().collect();
            keys.sort();
            let rendered: Vec<String> = keys
                .into_iter()
                .filter_map(|key| {
                    let value = settings.get(key)?;
                    Some(match value.as_str() {
                        // A system prompt is arbitrary multi-line prose;
                        // summarize rather than dumping it into a field list.
                        Some(_) if key == "system_prompt" => format!("{key}=<text>"),
                        Some(text) => format!("{key}={}", one_line(text)),
                        // Not a string: the daemon doesn't constrain these, so
                        // show the raw JSON rather than hiding the field.
                        None => format!("{key}={value}"),
                    })
                })
                .collect();
            (!rendered.is_empty()).then(|| (name.clone(), rendered.join(", ")))
        })
        .collect()
}

pub fn tasks(list: &[TaskSummary]) -> String {
    if list.is_empty() {
        return "No tasks matched.".to_string();
    }
    let rows: Vec<Vec<String>> = list
        .iter()
        .map(|summary| {
            let t = &summary.task;
            vec![
                one_line(&t.title),
                t.id.clone(),
                format!("{}{}", t.status, queued_suffix(&summary.queued)),
                t.workflow_def.clone(),
                timestamp(&t.created_at),
            ]
        })
        .collect();
    table(&["TITLE", "ID", "STATUS", "WORKFLOW", "CREATED"], &rows)
}

/// The line `server stop|restart` and `update` add about turns waiting for a
/// slot: they are not in flight, so they do not block, and they start in
/// order after the restart. `None` when nothing is queued.
pub fn queued_restart_note(queued: usize) -> Option<String> {
    match queued {
        0 => None,
        1 => Some("1 queued turn will wait and start in order after the restart.".to_string()),
        n => Some(format!(
            "{n} queued turns will wait and start in order after the restart."
        )),
    }
}

/// `1st`, `2nd`, `3rd`, `4th`, `11th`, `21st`.
pub fn ordinal(n: u32) -> String {
    let suffix = match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// ` · queued 2` (or ` · queued 1,3` for several waiting turns) for a task
/// that has turns waiting for a slot; empty otherwise.
fn queued_suffix(queued: &[QueuedTurn]) -> String {
    if queued.is_empty() {
        return String::new();
    }
    let places: Vec<String> = queued.iter().map(|q| q.position.to_string()).collect();
    format!(" · queued {}", places.join(","))
}

/// What a waiting turn waits for, from the pool it was read with:
/// `the server's 2 agent slots (both busy)`.
fn pool_phrase(
    name: &str,
    is_server: bool,
    limit: Option<u32>,
    running: u32,
    why_unlimited: Option<&str>,
) -> String {
    let owner = if is_server {
        "the server's".to_string()
    } else {
        format!("project {name}'s")
    };
    match limit {
        None => match why_unlimited {
            Some("stopping") => format!("{owner} agent slots (the daemon is stopping)"),
            Some(why) => {
                let why = why.strip_prefix("config: ").unwrap_or(why);
                format!("{owner} agent slots (the limit cannot be read: {why})")
            }
            None => format!("{owner} agent slots (no limit now)"),
        },
        Some(limit) => {
            let state = if running >= limit {
                if limit == 2 {
                    "both busy".to_string()
                } else if limit == 1 {
                    "busy".to_string()
                } else {
                    "all busy".to_string()
                }
            } else {
                format!("{running} of {limit} busy")
            };
            format!(
                "{owner} {limit} agent slot{} ({state})",
                if limit == 1 { "" } else { "s" }
            )
        }
    }
}

/// `internal_review, 2nd in line for the server's 2 agent slots (both busy),
/// since 14:02 UTC` — one line for a waiting turn of the raw `TaskDetail`.
fn queued_line(turn: &Value) -> String {
    let text = |key: &str| turn.get(key).and_then(Value::as_str);
    let stage = text("stage").unwrap_or("?");
    let head = match text("group") {
        Some(group) => format!("{group} › {stage}"),
        None => stage.to_string(),
    };
    let position = turn
        .get("position")
        .and_then(Value::as_u64)
        .map(|n| ordinal(n as u32))
        .unwrap_or_else(|| "?".to_string());
    let pool = text("pool").unwrap_or("server");
    let waits_for = pool_phrase(
        text("pool_name").filter(|n| !n.is_empty()).unwrap_or(pool),
        pool == "server",
        turn.get("limit").and_then(Value::as_u64).map(|n| n as u32),
        turn.get("running").and_then(Value::as_u64).unwrap_or(0) as u32,
        text("unlimited_because"),
    );
    let since = text("queued_at")
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|at| format!(", since {}", at.with_timezone(&Utc).format("%H:%M UTC")))
        .unwrap_or_default();
    format!("{head}, {position} in line for {waits_for}{since}")
}

/// The human line for `task send`: what the daemon says it did, and nothing
/// it can't know. No line claims a model received or read the message.
pub fn sent(task_id: &str, outcome: &SendOutcome) -> String {
    match outcome.action {
        SendAction::Recorded => {
            "Message recorded for subsequent turns; task state unchanged.".to_string()
        }
        SendAction::GateAnswer => {
            let mut text =
                "Gate answer recorded and retained as context for subsequent turns.".to_string();
            if outcome.held {
                text.push_str(&format!(
                    " The task is paused, so the next stage is held: it starts when you run \
                     `choco task resume {task_id}`."
                ));
            } else {
                text.push_str(&format!(
                    " See `choco task status {task_id}` for where it went."
                ));
            }
            text
        }
        SendAction::ChatHandoff => format!(
            "Message recorded and handed to the chat session. That is no receipt from the model; \
             see `choco task events {task_id}` for any reply."
        ),
    }
}

/// Says which of the two things `task retry` did (#92). Named in the first
/// sentence rather than left to the timeline: resuming a session and
/// starting a new one lead to very different next few minutes, and an
/// operator who asked for one and got the other should not have to go
/// looking for that.
pub fn paused(task_id: &str, outcome: &PauseOutcome) -> String {
    let mut text = match (outcome.status.as_str(), outcome.mode.as_str()) {
        ("paused", _) => format!(
            "Task {task_id} paused at '{}'. Nothing of its is running; `choco task resume \
             {task_id}` continues it.",
            outcome.stage
        ),
        (_, "now") => format!(
            "Task {task_id} is pausing: stopping {} running at '{}'. It is paused once they \
             end; `choco task resume {task_id}` continues it.",
            outcome.running, outcome.stage
        ),
        _ => format!(
            "Task {task_id} is pausing: waiting for '{}' to finish ({} running). It is paused \
             once that ends; `choco task pause {task_id} --now` stops it sooner.",
            outcome.stage, outcome.running
        ),
    };
    for failure in &outcome.stop_failures {
        text.push_str(&format!("\nCould not stop {failure}; it ends on its own."));
    }
    text
}

/// The human line for `task resume`: what was started again.
pub fn resumed(task_id: &str, outcome: &ResumeOutcome) -> String {
    if outcome.started.is_empty() {
        return format!(
            "Task {task_id} resumed at '{}'. Nothing needed starting: its work is running or \
             queued already. See `choco task status {task_id}`.",
            outcome.stage
        );
    }
    let listed: Vec<String> = outcome
        .started
        .iter()
        .map(|name| {
            if outcome.resumed.contains(name) {
                format!("{name} (resuming its session)")
            } else {
                name.clone()
            }
        })
        .collect();
    format!(
        "Task {task_id} resumed at '{}': started {}. See `choco task status {task_id}`.",
        outcome.stage,
        listed.join(", ")
    )
}

pub fn retried(task_id: &str, outcome: &RetryOutcome) -> String {
    if outcome.rewatched {
        return format!(
            "Watching again: back to stage '{}' (its schedule starts over). See `choco task status {task_id}`.",
            outcome.stage
        );
    }
    if !outcome.branches.is_empty() {
        let mut lines = vec![format!(
            "Retrying parallel stage '{}': re-running {} failed branch(es); finished branches \
             are kept.",
            outcome.stage,
            outcome.branches.len()
        )];
        for b in &outcome.branches {
            lines.push(match (b.resumed, &b.adapter_session_id, &b.fresh_reason) {
                (true, Some(id), _) => {
                    format!("  {}: resuming its interrupted session ({id}).", b.branch)
                }
                (true, None, _) => format!("  {}: resuming its interrupted session.", b.branch),
                (false, _, Some(why)) => {
                    format!("  {}: from scratch, in a fresh session: {why}.", b.branch)
                }
                (false, _, None) => format!("  {}: from scratch, in a fresh session.", b.branch),
            });
            if let Some(position) = b.queued
                && let Some(last) = lines.last_mut()
            {
                last.push_str(&format!(" Queued, {} in line.", ordinal(position)));
            }
        }
        lines.push(format!("See `choco task status {task_id}`."));
        return lines.join("\n");
    }
    let what = match &outcome.adapter_session_id {
        Some(adapter_session_id) if outcome.resumed => format!(
            "Retrying stage '{}' by resuming its interrupted session ({adapter_session_id}) — it \
             picks up where it left off, with its working tree untouched.",
            outcome.stage
        ),
        // `resumed` without a session id is not something the daemon
        // produces; reported plainly rather than claiming a session that
        // isn't named.
        _ if outcome.resumed => format!(
            "Retrying stage '{}' by resuming its interrupted session.",
            outcome.stage
        ),
        // Why it started over, when the daemon said: an operator who
        // expected a resume is owed the reason, not left to guess.
        _ => match &outcome.fresh_reason {
            Some(why) => format!(
                "Retrying stage '{}' from scratch, in a fresh session: {why}.",
                outcome.stage
            ),
            None => format!(
                "Retrying stage '{}' from scratch, in a fresh session.",
                outcome.stage
            ),
        },
    };
    let queued = match outcome.queued {
        Some(position) => format!(" It is queued, {} in line.", ordinal(position)),
        None => String::new(),
    };
    // The same "where to look next" pointer `cancel` and `send` end with.
    format!("{what}{queued} See `choco task status {task_id}`.")
}

/// Labels of the rows [`task_fields`] produces. The dashboard matches on
/// these (to drop rows on a short screen), so a rename here can't silently
/// break it.
pub const LABEL_TITLE: &str = "Title";
pub const LABEL_ID: &str = "ID";
pub const LABEL_PROJECT: &str = "Project";
pub const LABEL_WORKFLOW: &str = "Workflow";
pub const LABEL_WORKFLOW_FILE: &str = "Workflow file";
pub const LABEL_BASE: &str = "Base";
/// Shown by `task status` only; the dashboard leaves it out.
pub const LABEL_CLOSES: &str = "Closes";
pub const LABEL_STATUS: &str = "Status";
pub const LABEL_STUCK: &str = "Stuck";
pub const LABEL_PAUSED: &str = "Paused";

/// The value of the `Paused` line (#295): for a paused task when it paused
/// and how to continue; for a pausing one what it is waiting for. `None` for
/// every other status.
pub fn paused_value(
    status: &str,
    paused_at: Option<&str>,
    id: &str,
    stage: Option<&str>,
) -> Option<String> {
    match status {
        "paused" => {
            let since = paused_at
                .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                .map(|at| format!("since {} — ", at.with_timezone(&Utc).format("%H:%M")))
                .unwrap_or_default();
            Some(format!("{since}choco task resume {id}"))
        }
        "pausing" => Some(match stage {
            Some(stage) => format!("waiting for {}'s turn to finish", single_line(stage)),
            None => "waiting for running work to finish".to_string(),
        }),
        _ => None,
    }
}
pub const LABEL_KEPT_WORKTREE: &str = "Kept worktree";
pub const LABEL_KEPT_BRANCH: &str = "Kept branch";
pub const LABEL_REPO: &str = "Repo";
pub const LABEL_ROLE: &str = "Role";
pub const LABEL_CREATED: &str = "Created";
pub const LABEL_STAGE: &str = "Stage";
/// The task's published review; absent when it has none.
pub const LABEL_REVIEW: &str = "Review";
/// One row per turn waiting for a slot; absent when nothing waits.
pub const LABEL_QUEUED: &str = "Queued";

/// The value of a `Review` row: the label and URL exactly as the publisher
/// supplied them.
pub fn review_value(review: &ReviewRef) -> String {
    format!("{} {}", review.label, review.url)
}

/// The review `GET /tasks/{id}` reports. `None` when `reviews` is empty,
/// missing or not shaped as a review: nothing else in the answer is read in
/// its place.
pub fn detail_review(detail: &Value) -> Option<ReviewRef> {
    ReviewRef::deserialize(detail.get("reviews")?.get(0)?).ok()
}

/// The field rows `choco task status` prints for the daemon's `TaskDetail`
/// JSON, as `(label, value)` pairs: the order and wording are the CLI's, and
/// the dashboard's status view starts from the same rows.
pub fn task_fields(detail: &Value) -> Vec<(&'static str, String)> {
    let get = |key: &str| detail.get(key).and_then(Value::as_str).unwrap_or("-");

    let mut pairs = vec![
        (LABEL_TITLE, single_line(get("title"))),
        (LABEL_ID, get("id").to_string()),
        (LABEL_PROJECT, get("project_id").to_string()),
        (LABEL_WORKFLOW, get("workflow_def").to_string()),
    ];
    // Only present for a task created after issue #88 — a legacy task
    // (`workflow_path: null`) shows no such line, exactly as if this field
    // didn't exist. Where the file changed or has gone missing since the
    // task started, that's appended right onto this line rather than as a
    // separate one — it's a qualifier on *this* fact, not a fact of its
    // own.
    if let Some(path) = detail.get("workflow_path").and_then(Value::as_str) {
        let mut line = path.to_string();
        let builtin = path.starts_with("builtin:");
        match detail.get("workflow_file_status").and_then(Value::as_str) {
            Some("changed") if builtin => line.push_str(" (built-in updated since task start)"),
            Some("changed") => line.push_str(" (changed since task start)"),
            Some("missing") => line.push_str(" (missing)"),
            _ => {}
        }
        if let Some(sha) = detail.get("workflow_sha256").and_then(Value::as_str) {
            line.push_str(&format!("  [{}]", &sha[..sha.len().min(12)]));
        }
        pairs.push((
            if builtin {
                LABEL_WORKFLOW
            } else {
                LABEL_WORKFLOW_FILE
            },
            line,
        ));
    }
    // The commit the worktree was forked from; absent for a task with no
    // recorded base (older, or a workflow without a worktree).
    if let Some(commit) = detail.get("base_commit").and_then(Value::as_str) {
        let base_ref = get("base_ref");
        pairs.push((
            LABEL_BASE,
            format!("{base_ref} @ {}", &commit[..commit.len().min(7)]),
        ));
    }
    // The issues the task's PR closes; no line for a task that closes none.
    if let Some(closes) = detail.get("closes").and_then(Value::as_array)
        && !closes.is_empty()
    {
        let list = closes
            .iter()
            .map(|n| match n.as_u64() {
                Some(n) => format!("#{n}"),
                None => n.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        pairs.push((LABEL_CLOSES, list));
    }
    pairs.push((LABEL_STATUS, get("status").to_string()));
    // Right after Status, so the reason for a stuck task (X-4, #61) reads
    // next to the status value that explains it needs one.
    if get("status") == "stuck"
        && let Some(reason) = detail.get("stuck_reason").and_then(Value::as_str)
    {
        pairs.push((LABEL_STUCK, single_line(reason)));
    }
    if let Some(value) = paused_value(
        get("status"),
        detail.get("paused_at").and_then(Value::as_str),
        get("id"),
        detail_stage(detail),
    ) {
        pairs.push((LABEL_PAUSED, value));
    }
    // A task cancelled with `--keep` (#102) handed its worktree and branch to
    // a person; say where, or the work is as good as lost.
    if let Some(kept) = detail.get("kept").filter(|k| !k.is_null()) {
        if let Some(path) = kept.get("worktree_path").and_then(Value::as_str) {
            pairs.push((LABEL_KEPT_WORKTREE, path.to_string()));
        }
        if let Some(branch) = kept.get("branch").and_then(Value::as_str) {
            pairs.push((LABEL_KEPT_BRANCH, branch.to_string()));
        }
    }
    // Same per-role lines `task` renders: `task status` is where an existing
    // task gets inspected, so leaving them out would mean `--json` was the
    // only way to see what `task reconfigure` actually did. `TaskDetail`
    // flattens the `Task`, so `config` is a top-level key here.
    if let Some(config) = detail.get("config") {
        if let Some(cwd) = config.get("cwd").and_then(Value::as_str) {
            pairs.push((LABEL_REPO, cwd.to_string()));
        }
        for (role, settings) in role_summaries(config) {
            pairs.push((LABEL_ROLE, format!("{role}: {settings}")));
        }
    }
    pairs.push((LABEL_CREATED, timestamp_str(get("created_at"))));

    if let Some(current) = detail_stage(detail) {
        pairs.push((LABEL_STAGE, current.to_string()));
    }
    if let Some(review) = detail_review(detail) {
        pairs.push((LABEL_REVIEW, review_value(&review)));
    }
    if let Some(queued) = detail.get("queued").and_then(Value::as_array) {
        for turn in queued {
            pairs.push((LABEL_QUEUED, queued_line(turn)));
        }
    }
    pairs
}

/// The stage named by the detail's `workflow_state`, when it has one.
pub fn detail_stage(detail: &Value) -> Option<&str> {
    detail
        .get("workflow_state")
        .and_then(|s| s.get("current_stage"))
        .and_then(Value::as_str)
}

/// The detail's progress table (see [`stage_progress_table`]); `None` when
/// the task has no workflow state yet.
pub fn detail_progress(
    detail: &Value,
    now: DateTime<Utc>,
    width: Option<usize>,
) -> Option<ProgressTable> {
    detail.get("workflow_state").filter(|s| !s.is_null())?;
    // The trail is a sibling of `workflow_state`, not a field inside
    // it: X-3 moved it out of `stage_history` and into the events
    // timeline, which the daemon re-exposes here as `stage_trail`.
    let trail = detail
        .get("stage_trail")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    Some(stage_progress_table(
        trail,
        detail_stage(detail),
        now,
        width,
    ))
}

/// The branch table of a parallel group (see [`detail_branches`]).
pub struct BranchTable {
    /// Column titles, laid out at the same widths as the rows.
    pub header: String,
    /// One line per branch.
    pub rows: Vec<String>,
}

/// Longest "result or reason" text the CLI shows before cutting it.
const BRANCH_TEXT_MAX: usize = 60;

/// The cost cell of one branch: the `usage.by_lap` line for this branch's
/// name at the group's entry, or `no data`. A null lap never matches.
fn branch_cost(detail: &Value, name: &str, entry: i64) -> String {
    detail
        .get("usage")
        .and_then(|u| u.get("by_lap"))
        .and_then(Value::as_array)
        .and_then(|laps| {
            laps.iter().find(|lap| {
                lap.get("stage").and_then(Value::as_str) == Some(name)
                    && lap.get("lap").and_then(Value::as_i64) == Some(entry)
            })
        })
        .filter(|lap| lap.get("tokens").is_some_and(Value::is_object))
        .map_or_else(
            || "no data".to_string(),
            |lap| {
                lap.get("cost_usd")
                    .and_then(Value::as_f64)
                    .map_or_else(|| "cost unknown".to_string(), money)
            },
        )
}

/// The detail's branch table for a task in a parallel group, from
/// `workflow_state.branches`; `None` when there is none (no key, null, not
/// an array, or empty — an older daemon, or no group is current).
///
/// `width` is the screen width when the table is drawn in a view of fixed
/// width: the result column is then cut so the line fits, if the other
/// columns allow. Without it the text is cut to [`BRANCH_TEXT_MAX`].
pub fn detail_branches(
    detail: &Value,
    now: DateTime<Utc>,
    width: Option<usize>,
) -> Option<BranchTable> {
    let branches = detail
        .get("workflow_state")?
        .get("branches")?
        .as_array()
        .filter(|b| !b.is_empty())?;
    // A branch's running time ticks while the task is `open` or `pausing`
    // (its turn is still running), not while `paused`.
    let open = matches!(
        detail.get("status").and_then(Value::as_str),
        Some("open" | "pausing")
    );
    let stamp = |b: &Value, key: &str| {
        b.get(key)
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc))
    };
    let text = |b: &Value, key: &str| b.get(key).and_then(Value::as_str).map(single_line);
    // [branch, kind, state, result or reason, time, cost]
    let mut cells: Vec<[String; 6]> = branches
        .iter()
        .map(|b| {
            let name = text(b, "name").unwrap_or_else(|| "?".to_string());
            // The usage line is keyed by the stored name, not the display one.
            let raw_name = b.get("name").and_then(Value::as_str).unwrap_or("?");
            let state = text(b, "state").unwrap_or_else(|| "?".to_string());
            let state_cell = match (
                state.as_str(),
                b.get("queued_position").and_then(Value::as_u64),
            ) {
                ("queued", Some(position)) => format!("queued ({})", ordinal(position as u32)),
                _ => state.clone(),
            };
            let outcome = match state.as_str() {
                "done" => text(b, "result"),
                "failed" => text(b, "reason"),
                _ => None,
            }
            .unwrap_or_default();
            let (started, ended) = (stamp(b, "started_at"), stamp(b, "ended_at"));
            let elapsed = match (state.as_str(), started, ended) {
                ("done" | "failed", Some(s), Some(e)) => Some(e - s),
                ("running", Some(s), _) if open => Some(now - s),
                _ => None,
            };
            let entry = b.get("entry").and_then(Value::as_i64).unwrap_or(0);
            [
                name.clone(),
                text(b, "kind").unwrap_or_else(|| "?".to_string()),
                state_cell,
                outcome,
                elapsed.map_or_else(|| "-".to_string(), crate::dashboard::app::fmt_duration),
                branch_cost(detail, raw_name, entry),
            ]
        })
        .collect();
    const TITLES: [&str; 6] = [
        "branch",
        "kind",
        "state",
        "result or reason",
        "time",
        "cost",
    ];
    let col_width = |cells: &[[String; 6]], i: usize| {
        cells
            .iter()
            .map(|row| row[i].chars().count())
            .chain([TITLES[i].chars().count()])
            .max()
            .unwrap_or(0)
    };
    let others: usize = (0..6)
        .filter(|&i| i != 3)
        .map(|i| col_width(&cells, i))
        .sum();
    let limit = match width {
        None => BRANCH_TEXT_MAX,
        Some(w) => w.saturating_sub(2 + others + 5 * 2),
    };
    for row in &mut cells {
        row[3] = cut_cell(&row[3], limit);
    }
    let widths: Vec<usize> = (0..6).map(|i| col_width(&cells, i)).collect();
    let line = |row: [&str; 6]| {
        let mut out = String::from(" ");
        for (cell, w) in row.iter().zip(&widths) {
            out.push_str(&format!(" {cell:<w$} "));
        }
        out.trim_end().to_string()
    };
    Some(BranchTable {
        header: line(TITLES),
        rows: cells
            .iter()
            .map(|row| line(std::array::from_fn(|i| row[i].as_str())))
            .collect(),
    })
}

/// The loop count of one `loop_counters` value: a bare number, or the
/// engine's `{count: N, ...}` object.
pub fn loop_count(v: &Value) -> u64 {
    match v {
        Value::Number(n) => n.as_u64().unwrap_or(0),
        Value::Object(o) => o.get("count").and_then(Value::as_u64).unwrap_or(0),
        _ => 0,
    }
}

/// `Loop counters  internal_review=2 revising=1`, or `None` when there are
/// no counters.
pub fn loop_counters_line(detail: &Value) -> Option<String> {
    let counters = detail
        .get("workflow_state")
        .and_then(|s| s.get("loop_counters"))
        .and_then(Value::as_object)
        .filter(|c| !c.is_empty())?;
    let rendered: Vec<String> = counters
        .iter()
        .map(|(stage, count)| format!("{stage}={}", loop_count(count)))
        .collect();
    Some(format!("Loop counters  {}", rendered.join(" ")))
}

/// The paragraph telling a person that a watcher stopped watching and what
/// to do about it, from the daemon's `watch_timed_out` field (#179).
fn watch_timed_out_hint(detail: &Value) -> Option<String> {
    let info = detail.get("watch_timed_out").filter(|v| v.is_object())?;
    let stage = info.get("stage").and_then(Value::as_str)?;
    let id = detail.get("id").and_then(Value::as_str).unwrap_or("<id>");
    let after = info
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .map(|secs| {
            format!(
                " after {}",
                chocofactory_core::duration::format_duration(std::time::Duration::from_secs(secs))
            )
        })
        .unwrap_or_default();
    let on_to = info
        .get("resumes_to")
        .and_then(Value::as_str)
        .map(|next| format!(" on to stage '{next}'"))
        .unwrap_or_default();
    Some(format!(
        "{stage} stopped watching{after} with no outcome. 'choco task retry {id}' watches again \
         from the start; 'choco task send {id} --text \"<note>\"' sends a note{on_to}."
    ))
}

/// Renders the daemon's `TaskDetail` (a `Task` flattened alongside
/// `workflow_state`) from raw JSON — it has no exported Rust type.
pub fn task_detail(detail: &Value, now: DateTime<Utc>) -> String {
    let mut out = fields(&task_fields(detail));
    if let Some(table) = detail_branches(detail, now, None) {
        out.push_str("\n\nBranches\n");
        out.push_str(&table.header);
        for row in &table.rows {
            out.push('\n');
            out.push_str(row);
        }
    }
    if let Some(hint) = watch_timed_out_hint(detail) {
        out.push_str("\n\n");
        out.push_str(&hint);
    }
    match detail_progress(detail, now, None) {
        Some(table) => {
            out.push_str("\n\nProgress\n");
            for line in table.header.iter().chain(&table.rows) {
                out.push_str(line);
                out.push('\n');
            }
            out.pop();
            if let Some(line) = loop_counters_line(detail) {
                out.push_str(&format!("\n\n{line}"));
            }
        }
        None => out.push_str("\n\n(no workflow state — the task has not started)"),
    }
    out.push_str("\n\n");
    out.push_str(&cost_and_time(detail));
    out
}

/// The `Agent slots:` line (the server pool first, then each capped project),
/// the queued turns below it, and the queue error when there is one. The
/// server pool's limit is always printed (`no limit` when unset), so a
/// mistyped `max_agents` key shows up here.
fn agent_slot_lines(s: &chocofactory_core::models::ServerStatus) -> Vec<String> {
    let mut out = Vec::new();
    let pools: Vec<String> = s
        .agent_pools
        .iter()
        .map(|p| {
            let who = if p.pool == "server" {
                "server".to_string()
            } else {
                format!("project {}", single_line(&p.name))
            };
            match p.limit {
                Some(limit) => format!("{who} {}/{limit} running, {} queued", p.running, p.queued),
                // The config could not be read, so the limit is not known:
                // never shown as a healthy "no limit".
                None if s.queue_error.is_some() && p.pool == "server" => {
                    format!(
                        "{who} {} running, limit unknown, {} queued",
                        p.running, p.queued
                    )
                }
                None => format!("{who} {} running, no limit, {} queued", p.running, p.queued),
            }
        })
        .collect();
    if pools.is_empty() {
        out.push("agent slots   server: no limit".to_string());
    } else {
        out.push(format!("agent slots   {}", pools.join("; ")));
    }
    for q in &s.queued {
        out.push(format!(
            "queued        {}  {} ({} in line, {})  {}",
            q.task_id,
            match &q.turn.group {
                Some(group) => format!("{group} › {}", q.turn.stage),
                None => q.turn.stage.clone(),
            },
            ordinal(q.turn.position),
            if q.turn.pool == "server" {
                "server".to_string()
            } else {
                format!("project {}", single_line(&q.turn.pool_name))
            },
            single_line(&q.title)
        ));
    }
    if let Some(error) = &s.queue_error {
        // The error is also kept when nothing is waiting: say what it will
        // do, not that queued turns are stuck.
        if s.queued.is_empty() {
            out.push(format!(
                "warning: config.yaml cannot be read: {}; new agent turns will fail until it is fixed",
                single_line(error)
            ));
        } else {
            out.push(format!(
                "warning: queued turns cannot start: {}; fix config.yaml and they start within seconds",
                single_line(error)
            ));
        }
    }
    out
}

/// Money to two decimals, always marked approximate: `≈ $1.23`.
pub fn money(cost: f64) -> String {
    format!("≈ ${cost:.2}")
}

/// What a billing label means for the reader.
pub fn billing_text(label: &str) -> &'static str {
    if label == "api_equivalent" {
        "API-equivalent"
    } else {
        "estimated"
    }
}

/// `≈ $1.23 (API-equivalent)`, or `cost unknown` when no turn's cost is known.
pub fn cost_with_label(cost: Option<f64>, label: &str) -> String {
    match cost {
        Some(cost) => format!("{} ({})", money(cost), billing_text(label)),
        None => "cost unknown".to_string(),
    }
}

/// What makes a task's total partial, as trailing notes: sessions that
/// ended without recording a turn, and turns whose cost is unknown (their
/// cost is left out of the total).
pub fn partial_notes(usage: &Value) -> String {
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let mut out = String::new();
    match count("sessions_without_data") {
        0 => {}
        1 => out.push_str("  (1 session without data)"),
        n => out.push_str(&format!("  ({n} sessions without data)")),
    }
    match count("turns_without_cost") {
        0 => {}
        1 => out.push_str("  (1 turn without a cost)"),
        n => out.push_str(&format!("  ({n} turns without a cost)")),
    }
    out
}

fn token_count(v: Option<&Value>) -> String {
    v.and_then(Value::as_u64)
        .map_or_else(|| "?".to_string(), |n| n.to_string())
}

/// `input 30 · output 15 · cache read 300 · cache write 60`, unknowns as
/// `?`; `short` abbreviates the first two words (`in`, `out`).
fn token_line(tokens: &Value, short: bool) -> String {
    let (input, output) = if short {
        ("in", "out")
    } else {
        ("input", "output")
    };
    format!(
        "{input} {} · {output} {} · cache read {} · cache write {}",
        token_count(tokens.get("input")),
        token_count(tokens.get("output")),
        token_count(tokens.get("cache_read")),
        token_count(tokens.get("cache_write")),
    )
}

/// One breakdown row's value: cost and tokens, or `no data` for a group
/// none of whose sessions recorded a turn.
fn usage_group_value(entry: &Value) -> String {
    let Some(tokens) = entry.get("tokens").filter(|t| t.is_object()) else {
        return "no data".to_string();
    };
    let cost = entry
        .get("cost_usd")
        .and_then(Value::as_f64)
        .map_or_else(|| "cost unknown".to_string(), money);
    format!("{cost}  ({})", token_line(tokens, true))
}

fn usage_breakdown(
    out: &mut String,
    heading: &str,
    entries: &[Value],
    name: impl Fn(&Value) -> String,
) {
    if entries.is_empty() {
        return;
    }
    out.push_str(&format!("\n  {heading}"));
    let names: Vec<String> = entries.iter().map(&name).collect();
    let width = names
        .iter()
        .map(|n| n.chars().count())
        .max()
        .unwrap_or(0)
        .max(14)
        + 1;
    for (entry, name) in entries.iter().zip(names) {
        out.push_str(&format!("\n    {name:<width$}{}", usage_group_value(entry)));
    }
}

/// The "Cost & time" block of `choco task status`, from the detail's
/// `usage` object (null when the task has no recorded turns).
pub fn cost_and_time(detail: &Value) -> String {
    let Some(usage) = detail.get("usage").filter(|u| u.is_object()) else {
        return "Cost & time  no data".to_string();
    };
    let label = usage
        .get("billing_label")
        .and_then(Value::as_str)
        .unwrap_or("estimated");
    let mut total = cost_with_label(usage.get("cost_usd").and_then(Value::as_f64), label);
    total.push_str(&partial_notes(usage));
    let duration = |key: &str| {
        usage
            .get(key)
            .and_then(Value::as_i64)
            .map(|ms| crate::dashboard::app::fmt_duration(chrono::Duration::milliseconds(ms)))
            .unwrap_or_else(|| "no data".to_string())
    };
    let mut out = String::from("Cost & time");
    out.push_str(&format!("\n  Total        {total}"));
    out.push_str(&format!(
        "\n  Tokens       {}",
        token_line(usage.get("tokens").unwrap_or(&Value::Null), false)
    ));
    out.push_str(&format!("\n  Wall time    {}", duration("wall_time_ms")));
    out.push_str(&format!("\n  Active time  {}", duration("active_time_ms")));
    let list = |key: &str| {
        usage
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let text = |entry: &Value, key: &str| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string()
    };
    usage_breakdown(&mut out, "By stage", &list("by_stage"), |e| {
        text(e, "stage")
    });
    usage_breakdown(&mut out, "By role", &list("by_role"), |e| text(e, "role"));
    usage_breakdown(&mut out, "By lap", &list("by_lap"), |e| {
        let lap = e
            .get("lap")
            .and_then(Value::as_i64)
            .map_or_else(|| "?".to_string(), |n| n.to_string());
        format!("{} #{lap}", text(e, "stage"))
    });
    usage_breakdown(&mut out, "By model", &list("by_model"), |e| {
        text(e, "model")
    });
    out
}

/// The stage trail as a timeline, ending at the current stage.
///
/// Entries are `stage_entered` events (X-3), so each names a stage the task
/// *entered* and the outcome that selected it — the previous
/// `stage_history` shape named the stage it *departed* and where it was
/// headed. The hop arrow is reconstructed by pairing each entry with its
/// predecessor, which reads the same as before while gaining the entry
/// stage: `stage_history` only ever appended on the way out, so the stage a
/// task started in was never in the trail at all.
///
/// A task that ran before X-3 has no `stage_entered` events and no
/// backfill, so its trail is legitimately empty and renders as "no
/// transitions yet" rather than being reconstructed from data that isn't
/// there.
///
/// Rendered as an aligned table (#211): `#`, `from`, `outcome`, `to`, `at
/// (UTC)`, then a `◀ current` marker. The header comes back separately so
/// the dashboard can style it and keep it out of its "earlier steps" cut.
/// Column widths are computed over the whole trail and the header titles, so
/// they don't depend on which rows a caller shows.
///
/// `width`: `None` never truncates. With `Some(w)` the `from`/`outcome`/`to`
/// columns shrink (widest first, leftmost on a tie, to a floor of five
/// characters) until the widest line fits; failing that `◀ current` becomes
/// `◀`. Lines still wider than `w` are the caller's to cut.
pub struct ProgressTable {
    /// Column titles; `None` when there is no table (no trail).
    pub header: Option<String>,
    /// One line per step (or the single no-table line).
    pub rows: Vec<String>,
}

/// One row's cells, before layout.
struct StepCells {
    num: String,
    from: String,
    outcome: String,
    to: String,
    at: String,
    current: bool,
}

const MARKER: &str = "◀ current";
const MARKER_SHORT: &str = "◀";

/// Cuts `s` to `w` characters, ending in `…` when something was dropped.
fn cut_cell(s: &str, w: usize) -> String {
    if s.chars().count() <= w {
        return s.to_string();
    }
    if w == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(w - 1).collect();
    out.push('…');
    out
}

/// Lays the cells out at the given column widths `[num, from, outcome, to,
/// at]`. The `at` column is padded only on a row carrying the marker, so
/// the marker lines up and nothing else has trailing spaces.
fn layout_row(cells: [&str; 5], widths: &[usize; 5], marker: Option<&str>) -> String {
    let mut line = format!("  {:>w$}", cells[0], w = widths[0]);
    for i in 1..4 {
        line.push_str(&format!(
            "  {:<w$}",
            cut_cell(cells[i], widths[i]),
            w = widths[i]
        ));
    }
    line.push_str("  ");
    line.push_str(cells[4]);
    if let Some(marker) = marker {
        let pad = widths[4].saturating_sub(cells[4].chars().count());
        line.push_str(&" ".repeat(pad));
        line.push_str("  ");
        line.push_str(marker);
    }
    line.trim_end().to_string()
}

pub fn stage_progress_table(
    trail: &[Value],
    current: Option<&str>,
    now: DateTime<Utc>,
    width: Option<usize>,
) -> ProgressTable {
    let stage_of = |entry: &Value| {
        single_line(
            entry
                .get("payload")
                .and_then(|p| p.get("stage"))
                .and_then(Value::as_str)
                .unwrap_or("?"),
        )
    };

    let mut steps: Vec<StepCells> = Vec::new();
    for (i, entry) in trail.iter().enumerate() {
        let stage = stage_of(entry);
        // A missing or unparseable time is an empty cell, by design: the
        // step is still real, only its time is unknown.
        let at = entry
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|t| t.with_timezone(&Utc))
            .map(|t| {
                if t.date_naive() == now.date_naive() {
                    t.format("%H:%M:%S").to_string()
                } else {
                    t.format("%Y-%m-%d %H:%M:%S").to_string()
                }
            })
            .unwrap_or_default();

        // A null `outcome` — not a missing predecessor — is what marks a
        // starting point: the engine writes `entered_via: None` only for a
        // stage nothing transitioned into. Keying on the predecessor
        // instead would label the *first surviving* entry "start" on a
        // trail whose head has been truncated, inventing a beginning that
        // never happened and discarding the recorded outcome with it.
        // Retention prunes `stage_entered` rows like any other event, and
        // the entry-stage append is best-effort, so a trail that opens
        // mid-flight is reachable, not hypothetical.
        let (from, outcome) = match (
            entry
                .get("payload")
                .and_then(|p| p.get("outcome"))
                .and_then(Value::as_str),
            i.checked_sub(1).and_then(|p| trail.get(p)),
        ) {
            (Some(outcome), Some(previous)) => (stage_of(previous), single_line(outcome)),
            // Something carried the task here, but whatever it departed is
            // no longer on record — say so rather than guessing or dropping
            // the outcome.
            (Some(outcome), None) => ("…".to_string(), single_line(outcome)),
            (None, _) => (String::new(), "start".to_string()),
        };
        steps.push(StepCells {
            num: (i + 1).to_string(),
            from,
            outcome,
            to: stage,
            at,
            current: false,
        });
    }

    if steps.is_empty() {
        let line = match current {
            Some(current) => format!("  → {current} (current, no transitions yet)"),
            None => "  (none)".to_string(),
        };
        return ProgressTable {
            header: None,
            rows: vec![line],
        };
    }

    if let Some(current) = current {
        // The last entry *is* the current stage — `enter_stage` records on
        // entry — so this marks it in place rather than repeating it on a
        // trailing arrow row. It's still worth stating: a mismatch means
        // the trail was truncated by retention, and silently rendering a
        // stale last hop as "where the task is" would be a lie.
        if trail.last().map(stage_of).as_deref() == Some(single_line(current).as_str()) {
            if let Some(last) = steps.last_mut() {
                last.current = true;
            }
        } else {
            steps.push(StepCells {
                num: "→".to_string(),
                from: String::new(),
                outcome: String::new(),
                to: single_line(current),
                at: String::new(),
                current: true,
            });
        }
    }

    let titles = ["#", "from", "outcome", "to", "at (UTC)"];
    let cells_of = |s: &StepCells| -> [String; 5] {
        [
            s.num.clone(),
            s.from.clone(),
            s.outcome.clone(),
            s.to.clone(),
            s.at.clone(),
        ]
    };
    let all: Vec<[String; 5]> = steps.iter().map(cells_of).collect();
    let mut natural = [0usize; 5];
    for (i, t) in titles.iter().enumerate() {
        natural[i] = t.chars().count();
    }
    for row in &all {
        for (i, c) in row.iter().enumerate() {
            natural[i] = natural[i].max(c.chars().count());
        }
    }

    let render = |widths: &[usize; 5], marker: &str| -> (String, Vec<String>) {
        let header = layout_row(titles, widths, None);
        let rows = steps
            .iter()
            .zip(&all)
            .map(|(s, c)| {
                let cells = [
                    c[0].as_str(),
                    c[1].as_str(),
                    c[2].as_str(),
                    c[3].as_str(),
                    c[4].as_str(),
                ];
                layout_row(cells, widths, s.current.then_some(marker))
            })
            .collect();
        (header, rows)
    };
    let widest = |(header, rows): &(String, Vec<String>)| {
        rows.iter()
            .chain(std::iter::once(header))
            .map(|l| l.chars().count())
            .max()
            .unwrap_or(0)
    };

    let mut widths = natural;
    let mut marker = MARKER;
    let mut laid = render(&widths, marker);
    if let Some(limit) = width {
        let floor = |i: usize| natural[i].min(5);
        while widest(&laid) > limit {
            // Widest of from/outcome/to; the leftmost of a tie.
            let pick = (1..=3)
                .filter(|&i| widths[i] > floor(i))
                .fold(None::<usize>, |best, i| match best {
                    Some(b) if widths[b] >= widths[i] => Some(b),
                    _ => Some(i),
                });
            let Some(i) = pick else { break };
            widths[i] -= 1;
            laid = render(&widths, marker);
        }
        if widest(&laid) > limit {
            marker = MARKER_SHORT;
            laid = render(&widths, marker);
        }
    }
    ProgressTable {
        header: Some(laid.0),
        rows: laid.1,
    }
}

/// One line per event: time, kind, and the payload's salient field.
pub fn events(page: &EventsPage) -> String {
    if page.events.is_empty() {
        return "No events recorded for this task yet.".to_string();
    }

    let rows: Vec<Vec<String>> = page
        .events
        .iter()
        .map(|e| {
            vec![
                timestamp(&e.created_at),
                e.event_type.to_string(),
                event_summary(e),
            ]
        })
        .collect();
    let mut out = table(&["TIME", "KIND", "DETAIL"], &rows);

    if let Some(token) = &page.next_token {
        out.push_str(&format!(
            "\n\nMore events available — continue with `--after {token}`"
        ));
    }
    out
}

/// Pulls the field worth showing for each event kind, falling back to the
/// whole payload so an unrecognized shape still renders something real
/// rather than being silently blanked.
///
/// Payload shapes come from `AgentEvent::payload` (`adapter/mod.rs`) and
/// the engine's own `HumanMessage` events:
/// `text` for human/assistant/thinking, `adapter_session_id` for session_meta,
/// `message` for error, and `{tool_use_id, tool, input|output}` for the two
/// tool kinds — which carry no single "the interesting bit" field, so they
/// get composed rather than probed. Tool events dominate a real coding
/// transcript, so dumping their raw JSON here would defeat the point of
/// this view. The engine's own task-scoped events (`stage_entered`,
/// `shell_output`) are composed for the same reason.
pub(crate) fn event_summary(event: &Event) -> String {
    let summary = event_summary_body(event);
    // #90: output from a sub-agent, or arriving after the turn had already
    // completed, is recorded on the same session as the main agent's. Marked
    // so a reader of the timeline can't take either for the turn's own answer.
    let mut markers = String::new();
    if event
        .payload
        .get("parent_tool_use_id")
        .is_some_and(|v| !v.is_null())
    {
        markers.push_str("[sub-agent] ");
    }
    if event
        .payload
        .get("after_completion")
        .and_then(Value::as_bool)
        == Some(true)
    {
        markers.push_str("[late] ");
    }
    format!("{markers}{summary}")
}

fn event_summary_body(event: &Event) -> String {
    let payload = &event.payload;

    match event.event_type {
        // `{stage, outcome}` has no "text"-ish field for the fallback below
        // to find, so without this arm the timeline would show a raw JSON
        // object for every stage transition.
        EventType::StageEntered => {
            let stage = payload.get("stage").and_then(Value::as_str).unwrap_or("?");
            match payload.get("outcome").and_then(Value::as_str) {
                Some(outcome) => format!("{stage}  (via {outcome})"),
                None => stage.to_string(),
            }
        }
        // `{source_stage, outcome, destination_stage, capture, ..}`: only the
        // transition. The capture can be a whole private correction or a
        // large report, and the timeline is not the place to print it.
        EventType::StageResult => {
            let field = |key: &str| {
                payload
                    .get(key)
                    .and_then(Value::as_str)
                    .map(single_line)
                    .unwrap_or_else(|| "?".to_string())
            };
            format!(
                "{} → {}  (applied {})",
                field("source_stage"),
                field("destination_stage"),
                field("outcome")
            )
        }
        // `{group, branch, kind, entry, via}` and `{group, branch, entry,
        // state, result | reason}` (#257): one line each, never raw JSON.
        EventType::BranchStarted | EventType::BranchFinished => {
            let field = |key: &str| {
                payload
                    .get(key)
                    .and_then(Value::as_str)
                    .map(single_line)
                    .unwrap_or_else(|| "?".to_string())
            };
            let entry = payload
                .get("entry")
                .and_then(Value::as_i64)
                .map_or_else(|| "?".to_string(), |n| n.to_string());
            let head = format!("{} › {}", field("group"), field("branch"));
            let line = if event.event_type == EventType::BranchStarted {
                match payload.get("via").and_then(Value::as_str) {
                    Some(via) => format!(
                        "{head}  started ({}, entry {entry}, via {})",
                        field("kind"),
                        single_line(via)
                    ),
                    None => format!("{head}  started ({}, entry {entry})", field("kind")),
                }
            } else {
                match payload.get("state").and_then(Value::as_str) {
                    Some("done") => format!("{head}  done: {} (entry {entry})", field("result")),
                    Some("failed") => {
                        format!("{head}  failed: {} (entry {entry})", field("reason"))
                    }
                    _ => format!("{head}  {} (entry {entry})", field("state")),
                }
            };
            // `one_line` would also collapse the two spaces that set the
            // branch apart from what happened, so the fields are
            // single-lined above and only the length is capped here.
            let cap: String = line.chars().take(100).collect();
            if cap.len() < line.len() {
                format!("{cap}…")
            } else {
                line
            }
        }
        // `{mode, stage, running, stop_failures}`, `{stage}` and
        // `{stage, started}`: one line each, never raw JSON.
        EventType::TaskPausing => {
            let stage = payload.get("stage").and_then(Value::as_str).unwrap_or("?");
            let mode = payload
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("graceful");
            let running = payload.get("running").and_then(Value::as_u64).unwrap_or(0);
            let mut line = if mode == "now" {
                format!(
                    "pause requested at {}: stopping {running} running",
                    single_line(stage)
                )
            } else {
                format!(
                    "pause requested at {}: {running} running, left to finish",
                    single_line(stage)
                )
            };
            if let Some(failures) = payload.get("stop_failures").and_then(Value::as_array)
                && !failures.is_empty()
            {
                let names: Vec<String> = failures
                    .iter()
                    .filter_map(Value::as_str)
                    .map(single_line)
                    .collect();
                line.push_str(&format!("; could not stop: {}", names.join(", ")));
            }
            line
        }
        EventType::TaskPaused => {
            let stage = payload.get("stage").and_then(Value::as_str).unwrap_or("?");
            format!("paused at {}", single_line(stage))
        }
        EventType::TaskResumed => {
            let stage = payload.get("stage").and_then(Value::as_str).unwrap_or("?");
            let started: Vec<String> = payload
                .get("started")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(single_line)
                        .collect()
                })
                .unwrap_or_default();
            if started.is_empty() {
                format!("resumed at {}: nothing to start", single_line(stage))
            } else {
                format!(
                    "resumed at {}: started {}",
                    single_line(stage),
                    started.join(", ")
                )
            }
        }
        EventType::StageHeld => {
            let stage = payload.get("stage").and_then(Value::as_str).unwrap_or("?");
            format!("{}  held: the task is paused", single_line(stage))
        }
        // `{stage, group, entry, pool, limit, running, position}`, `{stage,
        // group, entry, waited_ms, session_id}` and `{stage, group, reason}`:
        // one line each, never raw JSON.
        EventType::TurnQueued | EventType::TurnDequeued | EventType::TurnWithdrawn => {
            let stage = payload.get("stage").and_then(Value::as_str).unwrap_or("?");
            let head = match payload.get("group").and_then(Value::as_str) {
                Some(group) => format!("{} › {}", single_line(group), single_line(stage)),
                None => single_line(stage),
            };
            match event.event_type {
                EventType::TurnQueued => {
                    let position = payload
                        .get("position")
                        .and_then(Value::as_u64)
                        .map(|n| ordinal(n as u32))
                        .unwrap_or_else(|| "?".to_string());
                    let pool = payload.get("pool").and_then(Value::as_str).unwrap_or("?");
                    let limit = payload
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map_or_else(|| "no limit".to_string(), |n| format!("limit {n}"));
                    format!("{head}  queued, {position} in line ({pool}, {limit})")
                }
                EventType::TurnDequeued => {
                    let waited = payload
                        .get("waited_ms")
                        .and_then(Value::as_u64)
                        .map(|ms| {
                            chocofactory_core::duration::format_duration(
                                std::time::Duration::from_secs(ms / 1000),
                            )
                        })
                        .unwrap_or_else(|| "?".to_string());
                    format!("{head}  started after waiting {waited} in the queue")
                }
                _ => {
                    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("?");
                    format!(
                        "{head}  left the queue without starting: {}",
                        single_line(reason)
                    )
                }
            }
        }
        // Likewise `{stage, command, exit_code, …}` (P2-1): the fallback
        // would find no "text"-ish key and dump the raw object, when what
        // a reader wants is the command and whether it worked.
        EventType::ShellOutput => {
            let command = payload
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let status = if payload
                .get("timed_out")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "timed out".to_string()
            } else {
                match payload.get("exit_code").and_then(Value::as_i64) {
                    Some(code) => format!("exit {code}"),
                    // No exit code and no timeout: killed by a signal, or
                    // never started at all (`note` carries the reason).
                    None => "did not exit cleanly".to_string(),
                }
            };
            let mut summary = format!("$ {command}  →  {status}");
            // Whatever explains a surprising result — the spawn failure, an
            // uncaptured oversized output, JSON that wouldn't parse —
            // outranks the command's own chatter.
            for key in ["note", "stderr_tail", "stdout_tail"] {
                match payload.get(key).and_then(Value::as_str) {
                    Some(detail) if !detail.is_empty() => {
                        summary.push_str("  ");
                        summary.push_str(detail);
                        break;
                    }
                    _ => {}
                }
            }
            one_line(&summary)
        }
        // `{stage, capture, outcome, applied, note}` (#45) — same reasoning as
        // the two arms above. The `note` is the point of the entry when it's
        // present: it's what says a reply wasn't the JSON the stage asked for
        // and the outcome fell back to `done`. `applied: false` marks an
        // outcome that was computed but deliberately not taken, which is the
        // park a reviewer stage relies on — without it the line would read as
        // a transition that happened.
        EventType::TurnOutcome => {
            let stage = payload.get("stage").and_then(Value::as_str).unwrap_or("?");
            let outcome = payload
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or("no outcome");
            let applied = payload
                .get("applied")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let arrow = if applied { "→" } else { "⨯" };
            let mut summary = format!("{stage} turn  {arrow}  {outcome}");
            if let Some(note) = payload.get("note").and_then(Value::as_str)
                && !note.is_empty()
            {
                summary.push_str("  ");
                summary.push_str(note);
            }
            one_line(&summary)
        }
        EventType::ToolCall => {
            let tool = payload.get("tool").and_then(Value::as_str).unwrap_or("?");
            match payload.get("input") {
                Some(input) if !input.is_null() => {
                    one_line(&format!("{tool}  {}", value_text(input)))
                }
                _ => tool.to_string(),
            }
        }
        EventType::ToolResult => {
            let tool = payload.get("tool").and_then(Value::as_str).unwrap_or("?");
            let failed = payload
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let tool = if failed {
                format!("{tool} [error]")
            } else {
                tool.to_string()
            };
            match payload.get("output") {
                Some(output) if !output.is_null() => {
                    one_line(&format!("{tool}  {}", value_text(output)))
                }
                _ => tool,
            }
        }
        // `{is_error}` — the CLI's own end-of-turn marker (#70). Without
        // this arm the catch-all's empty-object fallback renders a blank
        // cell, which reads as missing data rather than as its own event.
        EventType::TurnCompleted => {
            let is_error = payload
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_error {
                "turn complete (error)".to_string()
            } else {
                "turn complete".to_string()
            }
        }
        // `{kind, message}` (#90): the daemon nudged, gave up on, or killed
        // an agent turn. The kind leads, so a scan of the timeline can tell a
        // routine nudge apart from the kill that parked the task.
        EventType::SessionNote => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("?");
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            one_line(&format!("[{kind}] {message}"))
        }
        _ => {
            for key in ["text", "message", "adapter_session_id"] {
                if let Some(value) = payload.get(key).and_then(Value::as_str) {
                    return one_line(value);
                }
            }
            match payload {
                Value::Null => String::new(),
                Value::Object(map) if map.is_empty() => String::new(),
                other => one_line(&value_text(other)),
            }
        }
    }
}

/// A JSON value as display text: strings unquoted (the common case for
/// tool output), everything else compact JSON.
fn value_text(value: &Value) -> String {
    match value.as_str() {
        Some(text) => text.to_string(),
        None => value.to_string(),
    }
}

/// Collapses any internal newline/whitespace run to a single space. Titles
/// and project names are free-form and reach the API unvalidated (`POST
/// /tasks` takes any string, and a shell can pass `--title $'a\nb'`), so a
/// raw one would otherwise split a row across lines and break the layout.
pub fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Events carry whole agent messages; unbounded multi-line text would wreck
/// a table, so collapse newlines and cap the width.
fn one_line(text: &str) -> String {
    const MAX: usize = 100;
    let flat = single_line(text);
    if flat.chars().count() > MAX {
        let kept: String = flat.chars().take(MAX).collect();
        format!("{kept}…")
    } else {
        flat
    }
}

/// `3h12m`, `5m`, `42s`: how long the daemon has been up.
fn uptime(secs: i64) -> String {
    let secs = secs.max(0);
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d > 0 {
        format!("{d}d{h}h")
    } else if h > 0 {
        format!("{h}h{m}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{secs}s")
    }
}

/// `choco server status`'s human output (#84): one line per item, then any
/// warnings.
pub fn server_status(
    s: &chocofactory_core::models::ServerStatus,
    log: &std::path::Path,
    now: DateTime<Utc>,
) -> String {
    use chocofactory_core::version::{VERSION, long_version};
    let commit = |c: Option<&str>| c.unwrap_or("dev build").to_string();
    let mut out = vec![
        format!(
            "chocofactoryd {} ({})  running  pid {}  port {}  up {}",
            s.version,
            commit(s.commit.as_deref()),
            s.pid,
            s.port,
            uptime((now - s.started_at).num_seconds())
        ),
        format!("choco         {}", long_version()),
        format!("binary        {}", s.exe),
        format!("agents' choco {}", s.choco_binary),
    ];
    let tasks: Vec<String> = s
        .tasks
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(status, n)| format!("{n} {status}"))
        .collect();
    out.push(format!(
        "tasks         {}",
        if tasks.is_empty() {
            "none".to_string()
        } else {
            tasks.join(", ")
        }
    ));
    if s.in_flight.is_empty() {
        out.push("in flight     none".to_string());
    } else {
        for f in &s.in_flight {
            out.push(format!(
                "in flight     {}  {} ({})  {}",
                f.task_id,
                f.stage,
                f.kind,
                single_line(&f.title)
            ));
        }
    }
    out.extend(agent_slot_lines(s));
    out.push(format!("log           {}", log.display()));
    if s.version != VERSION {
        out.push(format!(
            "warning: choco {VERSION} is talking to chocofactoryd {}; run `choco server restart` (or `choco update`)",
            s.version
        ));
    }
    if s.exe_replaced == Some(true) {
        out.push("warning: the chocofactoryd binary changed on disk since this daemon started; `choco server restart` picks it up".to_string());
    }
    if !s.choco_binary_found {
        out.push(format!(
            "warning: agents' report_outcome tool will not work: {} not found",
            s.choco_binary
        ));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_status_shows_the_plan() {
        let detail: PlanDetail = serde_json::from_value(serde_json::json!({
            "id": "plan-1", "project_id": "proj-1", "title": "Ship it", "state": "active",
            "paused": false, "blocked_workers": 0, "revision": 7,
            "created_at": "2026-01-02T03:04:05Z", "prompt": "Build", "ticket": null,
            "space_id": "space-1", "cwd": "/Users/me/repo",
            "planner": {"id": "@planner", "role": "lead", "cli": "claude", "state": "running",
                "session": "sess-p", "terminal": "t1", "reason": null, "launch_error": null},
            "follower": {"id": "@follower", "role": "watch", "cli": "omp", "state": "starting",
                "session": "sess-f", "terminal": "t2", "reason": null, "launch_error": null},
            "steps": [
                {"spec": {"id": "a", "role": "writer", "cli": null, "brief": "Write",
                        "needs": [], "delay": null, "ticket_url": "https://t.example/1"},
                    "state": "done", "session": null, "terminal": null,
                    "result": "first\u{1b}[31m\nstate         pending", "reason": null,
                    "launch_error": null, "finished_at": "2026-01-03T03:04:05Z",
                    "pr_url": "https://p.example/1", "ready": true, "readiness": null},
                {"spec": {"id": "c", "role": "writer", "cli": null, "brief": "Check",
                        "needs": [], "delay": null},
                    "state": "running", "session": "sess-c", "terminal": "t3",
                    "result": null, "reason": null, "launch_error": null, "finished_at": null,
                    "pr_url": "https://p.example/2", "ready": false, "readiness": null},
                {"spec": {"id": "b", "role": "writer", "cli": null, "brief": "Review",
                        "needs": ["c"], "delay": null, "ticket_url": "https://t.example/3"},
                    "state": "pending", "session": null, "terminal": null, "result": null,
                    "reason": null, "launch_error": null, "finished_at": null,
                    "pr_url": null, "ready": false,
                    "readiness": {"kind": "needs", "ids": ["c"]}}
            ]
        }))
        .unwrap();
        let shown = plan(&detail);
        assert!(!shown.contains('\u{1b}'), "{shown}");
        for part in [
            "  result        first [31m\n                state         pending\n",
            "\nrevision      7\n",
            "\nfollower\n  role          watch\n  cli           omp\n  state         starting\n  \
             session       sess-f\n  saved tab     t2\n",
            "  readiness     waiting for steps: c\n",
        ] {
            assert!(shown.contains(part), "{part:?}: {shown}");
        }
        // The ticket, pull request and ready lines of one step's section.
        let links = |id: &str| -> Vec<&str> {
            let section = shown.split(&format!("\nstep {id}\n")).nth(1).unwrap();
            let lines = section.split("\n\n").next().unwrap().lines();
            let labels = ["  ticket ", "  pull request ", "  ready "];
            let link = |line: &&str| labels.iter().any(|label| line.starts_with(label));
            lines.filter(link).collect()
        };
        assert_eq!(
            links("a"),
            [
                "  ticket        https://t.example/1",
                "  pull request  https://p.example/1",
                "  ready         yes",
            ]
        );
        assert_eq!(
            links("c"),
            ["  pull request  https://p.example/2", "  ready         no"]
        );
        assert_eq!(links("b"), ["  ticket        https://t.example/3"]);
        let warning = "A saved tab address does not show that an agent is running there.";
        assert_eq!(shown.matches(warning).count(), 1, "{shown}");
    }

    #[test]
    fn reopened_plan_ack_warns_to_check_the_saved_session() {
        let ack = PlanAck {
            plan_id: "3f0c9a52-7d1e-4a8b-9c64-2b5e1f8d0a37".to_string(),
            step_id: Some("build".to_string()),
            recorded: PlanAction::Reopened,
            terminal: Some("t5".to_string()),
        };
        assert_eq!(
            plan_ack(&ack),
            "plan 3f0c9a52-7d1e-4a8b-9c64-2b5e1f8d0a37, step build: conversation reopened in t5; \
             tell it to continue\nThis is the saved session. If /clear or a handoff was used in \
             it, check which task the agent has before it continues."
        );
    }

    pub(super) fn sample_status_pub() -> chocofactory_core::models::ServerStatus {
        sample_status()
    }

    fn sample_status() -> chocofactory_core::models::ServerStatus {
        use chocofactory_core::models::{InFlight, ServerStatus};
        let now = Utc::now();
        ServerStatus {
            agent_pools: vec![],
            queued: vec![],
            queue_error: None,
            version: "0.0.0".into(),
            commit: Some("abc1234".into()),
            pid: 42,
            port: 4141,
            started_at: now - chrono::Duration::seconds(3 * 3600 + 12 * 60),
            config_root: "/root".into(),
            exe: "/bin/chocofactoryd".into(),
            exe_replaced: Some(true),
            choco_binary: "/bin/choco".into(),
            choco_binary_found: false,
            tasks: [
                ("open".to_string(), 2),
                ("stuck".to_string(), 1),
                ("done".to_string(), 0),
            ]
            .into_iter()
            .collect(),
            in_flight: vec![
                InFlight {
                    task_id: "t1".into(),
                    title: "two\nlines".into(),
                    stage: "work".into(),
                    kind: "agent_turn".into(),
                },
                InFlight {
                    task_id: "t2".into(),
                    title: "x".into(),
                    stage: "build".into(),
                    kind: "shell".into(),
                },
            ],
        }
    }

    #[test]
    fn server_status_renders_items_and_warnings() {
        let s = sample_status();
        let out = server_status(
            &s,
            std::path::Path::new("/log"),
            s.started_at + chrono::Duration::seconds(3 * 3600 + 12 * 60),
        );
        assert!(
            out.contains("chocofactoryd 0.0.0 (abc1234)  running  pid 42  port 4141  up 3h12m"),
            "{out}"
        );
        assert!(out.contains("tasks         2 open, 1 stuck"), "{out}");
        assert!(
            out.contains("in flight     t1  work (agent_turn)  two lines"),
            "{out}"
        );
        assert!(out.contains("in flight     t2  build (shell)  x"), "{out}");
        assert!(out.contains("log           /log"), "{out}");
        assert!(out.contains("warning: choco "), "{out}");
        assert!(out.contains("binary changed on disk"), "{out}");
        assert!(
            out.contains("report_outcome tool will not work: /bin/choco not found"),
            "{out}"
        );
    }

    #[test]
    fn server_status_quiet_case_has_no_warnings() {
        let mut s = sample_status();
        s.version = chocofactory_core::version::VERSION.to_string();
        s.exe_replaced = Some(false);
        s.choco_binary_found = true;
        s.tasks.clear();
        s.in_flight.clear();
        let out = server_status(&s, std::path::Path::new("/log"), s.started_at);
        assert!(!out.contains("warning:"), "{out}");
        assert!(out.contains("tasks         none"), "{out}");
        assert!(out.contains("in flight     none"), "{out}");
    }

    #[test]
    fn uptime_units() {
        assert_eq!(uptime(5), "5s");
        assert_eq!(uptime(125), "2m");
        assert_eq!(uptime(3700), "1h1m");
        assert_eq!(uptime(90000), "1d1h");
        assert_eq!(uptime(-3), "0s");
    }

    #[test]
    fn retried_says_watching_again_when_rewatched() {
        let out = super::retried(
            "task-1",
            &RetryOutcome {
                stage: "awaiting_human_review".to_string(),
                resumed: false,
                adapter_session_id: None,
                fresh_reason: None,
                rewatched: true,
                branches: Vec::new(),
                queued: None,
            },
        );
        assert_eq!(
            out,
            "Watching again: back to stage 'awaiting_human_review' (its schedule starts over). See `choco task status task-1`."
        );
    }

    #[test]
    fn task_detail_hints_at_a_timed_out_watcher() {
        let mut detail = usage_detail("api_equivalent", 0);
        detail["id"] = json!("t-9");
        detail["watch_timed_out"] = json!({
            "stage": "awaiting_human_review",
            "timeout_secs": 102 * 3600,
            "resumes_to": "revising",
        });
        let out = task_detail(&detail, test_now());
        assert!(
            out.contains(
                "awaiting_human_review stopped watching after 102h with no outcome. 'choco task retry t-9' watches again from the start; 'choco task send t-9 --text \"<note>\"' sends a note on to stage 'revising'."
            ),
            "{out}"
        );

        detail["watch_timed_out"] = json!({
            "stage": "checks_polling", "timeout_secs": null, "resumes_to": null,
        });
        let out = task_detail(&detail, test_now());
        assert!(
            out.contains("checks_polling stopped watching with no outcome.")
                && out.contains("sends a note."),
            "{out}"
        );

        detail["watch_timed_out"] = Value::Null;
        assert!(!task_detail(&detail, test_now()).contains("stopped watching"));
        detail.as_object_mut().unwrap().remove("watch_timed_out");
        assert!(!task_detail(&detail, test_now()).contains("stopped watching"));
    }

    #[test]
    fn retried_says_whether_the_session_was_resumed() {
        let resumed = super::retried(
            "task-1",
            &RetryOutcome {
                stage: "coding".to_string(),
                resumed: true,
                adapter_session_id: Some("sess-123".to_string()),
                fresh_reason: None,
                rewatched: false,
                branches: Vec::new(),
                queued: None,
            },
        );
        assert!(
            resumed.contains("coding") && resumed.contains("sess-123"),
            "{resumed}"
        );
        assert!(resumed.contains("resuming"), "{resumed}");
        assert!(resumed.contains("choco task status task-1"), "{resumed}");

        // A fresh start says why, so an operator who expected a resume
        // isn't left guessing.
        let fresh = super::retried(
            "task-1",
            &RetryOutcome {
                stage: "coding".to_string(),
                resumed: false,
                adapter_session_id: None,
                fresh_reason: Some("its turn ended 'no_report'".to_string()),
                rewatched: false,
                branches: Vec::new(),
                queued: None,
            },
        );
        assert!(
            fresh.contains("fresh session") && fresh.contains("no_report"),
            "{fresh}"
        );
    }

    #[test]
    fn retried_lists_each_branch_of_a_group() {
        use chocofactory_core::models::RetriedBranch;
        let branch = |branch: &str, resumed, id: Option<&str>, why: Option<&str>| RetriedBranch {
            branch: branch.to_string(),
            resumed,
            adapter_session_id: id.map(str::to_string),
            fresh_reason: why.map(str::to_string),
            queued: None,
        };
        let outcome = |branches| RetryOutcome {
            stage: "panel".to_string(),
            resumed: false,
            adapter_session_id: None,
            fresh_reason: None,
            rewatched: false,
            branches,
            queued: None,
        };
        let out = super::retried(
            "task-1",
            &outcome(vec![
                branch("one", true, Some("sess-1"), None),
                branch("two", false, None, Some("a fresh start was asked for")),
                branch("three", true, None, None),
                branch("four", false, None, None),
            ]),
        );
        assert_eq!(
            out,
            "Retrying parallel stage 'panel': re-running 4 failed branch(es); finished branches are kept.\n\
             \x20 one: resuming its interrupted session (sess-1).\n\
             \x20 two: from scratch, in a fresh session: a fresh start was asked for.\n\
             \x20 three: resuming its interrupted session.\n\
             \x20 four: from scratch, in a fresh session.\n\
             See `choco task status task-1`."
        );
        // Without branches the output is the single-stage sentence.
        let plain = super::retried("task-1", &outcome(Vec::new()));
        assert_eq!(
            plain,
            "Retrying stage 'panel' from scratch, in a fresh session. See `choco task status task-1`."
        );
    }

    use serde_json::json;

    /// One `stage_entered` event per entry, shaped as the daemon serializes
    /// them, with the hop arrow reconstructed from consecutive entries.
    fn stage_entry(stage: &str, outcome: Value, at: &str) -> Value {
        json!({
            "id": format!("e-{stage}-{at}"),
            "task_id": "t1",
            "session_id": Value::Null,
            "event_type": "stage_entered",
            "payload": {"stage": stage, "outcome": outcome},
            "created_at": at,
        })
    }

    fn test_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-08-02T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn table_of(trail: &[Value], current: Option<&str>, width: Option<usize>) -> ProgressTable {
        stage_progress_table(trail, current, test_now(), width)
    }

    /// Header and rows, as the CLI prints them.
    fn lines_of(t: &ProgressTable) -> Vec<String> {
        t.header.iter().chain(&t.rows).cloned().collect()
    }

    /// Character offset of `needle` in `line`.
    fn col(line: &str, needle: &str) -> usize {
        let byte = line
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} in {line:?}"));
        line[..byte].chars().count()
    }

    fn long_trail() -> Vec<Value> {
        let stages = ["coding", "internal_review", "awaiting_human_review", "ci"];
        let mut trail = vec![stage_entry("coding", Value::Null, "2026-08-01T08:00:00Z")];
        for i in 1..12 {
            trail.push(stage_entry(
                stages[i % 4],
                json!(["done", "changes_requested", "green"][i % 3]),
                &format!("2026-08-01T08:{i:02}:00Z"),
            ));
        }
        trail
    }

    /// The `to` and `at` cells of every row start at the header's offsets,
    /// and the `#` cells end where the header's `#` does.
    fn assert_aligned(t: &ProgressTable) {
        let header = t.header.as_deref().unwrap();
        let to = col(header, "to");
        let at = col(header, "at (UTC)");
        let num_end = col(header, "#") + 1;
        for row in &t.rows {
            // A row with an empty time cell is trimmed short.
            let mut chars: Vec<char> = row.chars().collect();
            chars.resize(chars.len().max(at + 1), ' ');
            assert_eq!(chars[to - 2..to], [' ', ' '], "to column: {row:?}");
            assert_eq!(chars[at - 2..at], [' ', ' '], "at column: {row:?}");
            // The `#` cell is right-aligned: a digit (or arrow) right before
            // the two-space gutter that ends at the `from` column.
            assert_ne!(chars[num_end - 1], ' ', "# column: {row:?}");
            assert_eq!(chars[num_end..num_end + 2], [' ', ' '], "# gutter: {row:?}");
        }
    }

    /// `task status` prints the helper's header and rows, unshrunk, right
    /// under `Progress`.
    #[test]
    fn task_detail_prints_the_progress_table_under_the_heading() {
        let trail = long_trail();
        let detail = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": {
                "task_id": "t1", "current_stage": "ci", "loop_counters": {},
                "payload": {}, "updated_at": "2026-08-01T12:00:00Z",
            },
            "stage_trail": trail,
        });
        let table = stage_progress_table(&trail, Some("ci"), test_now(), None);
        let expected = format!("Progress\n{}", lines_of(&table).join("\n"));
        assert!(
            task_detail(&detail, test_now()).contains(&expected),
            "{}",
            task_detail(&detail, test_now())
        );
    }

    #[test]
    fn the_table_aligns_columns_for_mixed_width_stages_and_two_digit_steps() {
        let mut trail = long_trail();
        trail.push(stage_entry("ci", json!("green"), "2026-08-01T09:00:00Z"));
        let t = table_of(&trail, Some("ci"), None);
        assert_eq!(t.rows.len(), 13);
        assert_aligned(&t);
        assert!(t.header.as_deref().unwrap().ends_with("at (UTC)"));
        for line in lines_of(&t) {
            assert_eq!(line, line.trim_end(), "trailing space");
        }
    }

    #[test]
    fn a_start_row_has_no_from_and_says_start() {
        let trail = [stage_entry("chatting", Value::Null, "2026-08-02T09:00:00Z")];
        let t = table_of(&trail, Some("chatting"), None);
        let tokens: Vec<&str> = t.rows[0].split_whitespace().collect();
        assert_eq!(
            tokens,
            ["1", "start", "chatting", "09:00:00", "◀", "current"]
        );
        assert!(!t.rows[0].contains('?'), "no phantom predecessor");
    }

    #[test]
    fn a_hop_names_the_previous_stage_the_outcome_and_the_stage() {
        let trail = [
            stage_entry("gate", Value::Null, "2026-08-02T09:00:00Z"),
            stage_entry("review", json!("resumed"), "2026-08-02T09:01:00Z"),
        ];
        let t = table_of(&trail, Some("review"), None);
        let tokens: Vec<&str> = t.rows[1].split_whitespace().collect();
        assert_eq!(
            tokens,
            ["2", "gate", "resumed", "review", "09:01:00", "◀", "current"]
        );
        // The marker is on the last row only, in place — no trailing arrow.
        assert!(!t.rows[0].contains('◀'));
        assert_eq!(t.rows.len(), 2);
    }

    /// Retention prunes `stage_entered` rows like any other event, so the
    /// first surviving entry can be one the task was transitioned into.
    /// Labelling it "start" would assert a beginning that never happened and
    /// throw away the recorded outcome, so the outcome decides.
    #[test]
    fn a_pruned_trail_head_is_not_claimed_to_be_the_start() {
        let trail = [
            stage_entry("review", json!("changes_requested"), "2026-08-02T09:00:00Z"),
            stage_entry("gate", json!("rejected"), "2026-08-02T09:01:00Z"),
        ];
        let t = table_of(&trail, Some("gate"), None);
        let head: Vec<&str> = t.rows[0].split_whitespace().collect();
        assert_eq!(head[..4], ["1", "…", "changes_requested", "review"]);
        assert!(!t.rows[0].contains("start"), "{}", t.rows[0]);
        let next: Vec<&str> = t.rows[1].split_whitespace().collect();
        assert_eq!(next[..4], ["2", "review", "rejected", "gate"]);
    }

    /// Retention ages events out, so a stale last hop must not be rendered
    /// as "where the task is" when it disagrees with `current_stage`.
    #[test]
    fn a_stale_trail_gets_an_arrow_row_for_the_current_stage() {
        let trail = [stage_entry("gate", Value::Null, "2026-08-02T09:00:00Z")];
        let t = table_of(&trail, Some("done"), None);
        assert_eq!(t.rows.len(), 2);
        assert!(!t.rows[0].contains('◀'), "{}", t.rows[0]);
        let tokens: Vec<&str> = t.rows[1].split_whitespace().collect();
        assert_eq!(tokens, ["→", "done", "◀", "current"]);
        assert_aligned(&t);
    }

    /// A task that ran before X-3 has no `stage_entered` events and no
    /// backfill, so an absent trail must read as "nothing recorded".
    #[test]
    fn an_empty_trail_has_no_table() {
        let t = table_of(&[], Some("chatting"), None);
        assert!(t.header.is_none());
        assert_eq!(t.rows, ["  → chatting (current, no transitions yet)"]);
        let t = table_of(&[], None, None);
        assert!(t.header.is_none());
        assert_eq!(t.rows, ["  (none)"]);
    }

    #[test]
    fn a_current_stage_with_odd_whitespace_matches_the_last_row() {
        let trail = [stage_entry(
            "two  words",
            Value::Null,
            "2026-08-02T09:00:00Z",
        )];
        let t = table_of(&trail, Some("two  words"), None);
        assert_eq!(t.rows.len(), 1, "{:?}", t.rows);
        assert!(t.rows[0].ends_with("◀ current"));
    }

    #[test]
    fn a_trail_without_a_current_stage_marks_nothing() {
        let trail = [stage_entry("gate", Value::Null, "2026-08-02T09:00:00Z")];
        let t = table_of(&trail, None, None);
        assert_eq!(t.rows.len(), 1);
        assert!(!t.rows[0].contains('◀'));
    }

    #[test]
    fn times_are_clock_only_today_and_dated_otherwise() {
        let trail = [
            stage_entry("a", Value::Null, "2026-08-02T09:00:00Z"),
            stage_entry("b", json!("done"), "2026-08-01T08:00:00Z"),
            stage_entry("c", json!("done"), "2026-08-01T23:59:59Z"),
            stage_entry("d", json!("done"), "2026-08-02T11:30:00+02:00"),
        ];
        let t = table_of(&trail, None, None);
        assert!(t.rows[0].ends_with("  09:00:00"), "{}", t.rows[0]);
        assert!(t.rows[1].ends_with("2026-08-01 08:00:00"), "{}", t.rows[1]);
        assert!(t.rows[2].ends_with("2026-08-01 23:59:59"), "{}", t.rows[2]);
        // An offset time is converted to UTC before comparing dates.
        assert!(t.rows[3].ends_with("  09:30:00"), "{}", t.rows[3]);
        assert!(!t.rows[3].contains("2026-08-02"), "{}", t.rows[3]);
    }

    #[test]
    fn a_missing_or_unparseable_time_is_an_empty_cell() {
        let mut no_time = stage_entry("b", json!("done"), "x");
        no_time.as_object_mut().unwrap().remove("created_at");
        let trail = [
            stage_entry("a", Value::Null, "not-a-time"),
            no_time,
            stage_entry("c", json!("done"), "2026-08-02T09:00:00Z"),
        ];
        let t = table_of(&trail, Some("c"), None);
        assert_eq!(t.rows.len(), 3);
        assert_eq!(t.rows[0].split_whitespace().last(), Some("a"));
        assert!(!t.rows[0].contains("not-a-time"));
        assert_eq!(t.rows[1].split_whitespace().last(), Some("b"));
        assert_aligned(&t);
    }

    fn wide_trail() -> Vec<Value> {
        let a = "a_very_long_stage_name_one";
        let b = "a_very_long_stage_name_two";
        let c = "a_very_long_stage_name_three";
        vec![
            stage_entry(a, Value::Null, "2026-08-01T08:00:00Z"),
            stage_entry(b, json!("outcome_that_is_long_too"), "2026-08-01T09:00:00Z"),
            stage_entry(
                c,
                json!("another_long_outcome_here"),
                "2026-08-01T10:00:00Z",
            ),
        ]
    }

    #[test]
    fn a_width_shrinks_stage_columns_but_keeps_every_time() {
        let trail = wide_trail();
        let t = table_of(&trail, Some("a_very_long_stage_name_three"), Some(60));
        for line in lines_of(&t) {
            assert!(line.chars().count() <= 60, "{line:?}");
        }
        assert!(t.rows.iter().any(|r| r.contains('…')), "{:?}", t.rows);
        for (row, time) in t.rows.iter().zip(["08:00:00", "09:00:00", "10:00:00"]) {
            assert!(row.contains(&format!("2026-08-01 {time}")), "{row}");
        }
        assert!(t.rows[2].ends_with("◀ current"), "{}", t.rows[2]);
        assert_aligned(&t);
    }

    #[test]
    fn no_width_never_truncates() {
        let trail = wide_trail();
        let t = table_of(&trail, Some("a_very_long_stage_name_three"), None);
        assert!(t.rows.iter().all(|r| !r.contains('…')), "{:?}", t.rows);
        assert!(t.rows.iter().any(|r| r.chars().count() > 60));
    }

    #[test]
    fn shrinking_takes_from_the_widest_column_leftmost_first() {
        let trail = [
            stage_entry("aaaaaaaaaa", Value::Null, "2026-08-01T08:00:00Z"),
            stage_entry("bbbbbbbbbb", json!("cccccccccc"), "2026-08-01T09:00:00Z"),
        ];
        let full = table_of(&trail, None, None);
        let natural = full.rows[1].chars().count();
        // One character too wide: the leftmost of the tied columns (from)
        // loses it, not outcome or to.
        let t = table_of(&trail, None, Some(natural - 1));
        assert!(t.rows[1].contains("aaaaaaaa…"), "{}", t.rows[1]);
        assert!(t.rows[1].contains("cccccccccc"), "{}", t.rows[1]);
        assert!(t.rows[1].contains("bbbbbbbbbb"), "{}", t.rows[1]);
    }

    #[test]
    fn the_marker_shortens_only_once_the_columns_are_at_their_floors() {
        let trail = wide_trail();
        let cur = Some("a_very_long_stage_name_three");
        // Floors: from/outcome/to at 5 each.
        let floors = table_of(&trail, cur, Some(0));
        let floor_marker = floors.rows[2].chars().count();
        assert!(floors.rows[2].ends_with("◀"), "{}", floors.rows[2]);
        assert!(!floors.rows[2].ends_with("current"), "{}", floors.rows[2]);
        // With room for the long marker once shrunk, it stays whole.
        let fits = table_of(&trail, cur, Some(floor_marker + "◀ current".len() - 1 + 1));
        assert!(fits.rows[2].ends_with("◀ current"), "{}", fits.rows[2]);
        assert_aligned(&floors);
    }

    /// The trail is a sibling of `workflow_state`, not a field inside it —
    /// reading it from the wrong place would silently render every task as
    /// having no history at all.
    #[test]
    fn task_detail_reads_the_trail_from_the_top_level_not_from_workflow_state() {
        let detail = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": {
                "task_id": "t1", "current_stage": "review",
                "loop_counters": {}, "payload": {},
                "updated_at": "2026-08-01T12:00:00Z",
            },
            "stage_trail": [
                stage_entry("gate", Value::Null, "2026-08-01T11:58:00Z"),
                stage_entry("review", json!("resumed"), "2026-08-01T11:58:18Z"),
            ],
        });
        let rendered = task_detail(&detail, test_now());
        let row = rendered
            .lines()
            .find(|l| l.contains("resumed"))
            .unwrap_or_else(|| panic!("no hop row: {rendered}"));
        let tokens: Vec<&str> = row.split_whitespace().collect();
        assert_eq!(
            tokens,
            [
                "2",
                "gate",
                "resumed",
                "review",
                "2026-08-01",
                "11:58:18",
                "◀",
                "current"
            ]
        );
        assert!(
            !rendered.contains("no transitions yet"),
            "trail was not found: {rendered}"
        );
    }

    #[test]
    fn task_detail_without_workflow_state_does_not_claim_a_stage() {
        let detail = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": null,
        });
        let rendered = task_detail(&detail, test_now());
        assert!(rendered.contains("has not started"), "{rendered}");
        assert!(!rendered.contains("Stage "), "{rendered}");
    }

    #[test]
    fn task_detail_names_the_kept_worktree_and_branch() {
        let detail = json!({
            "id": "t1", "title": "x", "status": "cancelled", "kept_work": true,
            "created_at": "2030-01-01T00:00:00Z", "stage_trail": [],
            "kept": {"worktree_path": "/work/demo-wt-t1", "branch": "task/t1"},
        });
        let rendered = task_detail(&detail, test_now());
        assert!(rendered.contains("/work/demo-wt-t1"), "{rendered}");
        assert!(rendered.contains("task/t1"), "{rendered}");
        let plain = json!({
            "id": "t1", "title": "x", "status": "cancelled", "kept_work": false,
            "created_at": "2030-01-01T00:00:00Z", "stage_trail": [], "kept": null,
        });
        assert!(!task_detail(&plain, test_now()).contains("Kept"));
    }

    fn task_with_config(config: Value) -> Task {
        Task {
            id: "t1".to_string(),
            project_id: "p".to_string(),
            workflow_def: "coding-task".to_string(),
            title: "x".to_string(),
            status: "open".to_string(),
            config,
            worktree_repo: None,
            worktree_project: None,
            stuck_reason: None,
            paused_at: None,
            kept_work: false,
            workflow_path: None,
            workflow_sha256: None,
            base_ref: None,
            base_commit: None,
            closes: vec![],
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// X-4 (#61): the single-task view renders `Stuck` only when the
    /// status is actually `stuck` and a reason is present.
    #[test]
    fn task_renders_the_stuck_line_only_when_stuck() {
        let mut stuck = task_with_config(json!({}));
        stuck.status = "stuck".to_string();
        stuck.stuck_reason = Some("stage 'run': it broke".to_string());
        let rendered = task(&stuck);
        assert!(rendered.contains("Stuck"), "{rendered}");
        assert!(rendered.contains("stage 'run': it broke"), "{rendered}");

        let open = task_with_config(json!({}));
        let rendered = task(&open);
        assert!(!rendered.contains("Stuck"), "{rendered}");
    }

    /// P2-6: a task can configure several roles independently, so human
    /// output has to name each one rather than showing the first or none.
    #[test]
    fn task_lists_every_configured_role_and_the_repo() {
        let rendered = task(&task_with_config(json!({
            "cwd": "/src/app",
            "roles": {
                "reviewer": { "model": "sonnet" },
                "coder": { "model": "opus", "cli": "claude" }
            }
        })));

        assert!(rendered.contains("/src/app"), "{rendered}");
        // Sorted by role name, so output is stable across runs.
        let coder = rendered.find("coder: ").expect("coder missing");
        let reviewer = rendered.find("reviewer: ").expect("reviewer missing");
        assert!(coder < reviewer, "{rendered}");
        assert!(rendered.contains("cli=claude, model=opus"), "{rendered}");
        assert!(rendered.contains("reviewer: model=sonnet"), "{rendered}");
    }

    /// A long or multi-line system prompt must not be dumped into the field
    /// list, and a non-object `roles` must not panic the renderer.
    #[test]
    fn task_summarizes_a_system_prompt_and_tolerates_odd_config_shapes() {
        let rendered = task(&task_with_config(json!({
            "roles": { "coder": { "system_prompt": "line one\nline two" } }
        })));
        assert!(rendered.contains("system_prompt=<text>"), "{rendered}");
        assert!(!rendered.contains("line two"), "{rendered}");

        for odd in [
            json!({}),
            json!({ "roles": 7 }),
            json!({ "roles": { "coder": "nope" } }),
            json!({ "roles": { "coder": {} } }),
        ] {
            let rendered = task(&task_with_config(odd.clone()));
            assert!(rendered.contains("Workflow"), "{odd} -> {rendered}");
        }
    }

    /// `task status` is where an existing task gets inspected, so it has to
    /// show per-role config too — otherwise `task reconfigure`'s effect is
    /// only visible under `--json`.
    #[test]
    fn task_detail_lists_every_configured_role_and_the_repo() {
        let detail = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "two-role",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "config": {
                "cwd": "/src/app",
                "roles": {
                    "reviewer": { "model": "sonnet" },
                    "coder": { "model": "opus", "cli": "claude" }
                }
            },
            "workflow_state": null,
        });

        let rendered = task_detail(&detail, test_now());

        assert!(rendered.contains("/src/app"), "{rendered}");
        assert!(
            rendered.contains("coder: cli=claude, model=opus"),
            "{rendered}"
        );
        assert!(rendered.contains("reviewer: model=sonnet"), "{rendered}");
    }

    /// Loop counters print as counts, from an object or a bare number.
    #[test]
    fn task_detail_renders_loop_counters_as_counts() {
        let detail = json!({
            "id": "t1", "title": "T", "workflow_state": {
                "current_stage": "revising",
                "loop_counters": {"internal_review": {"count": 2}, "revising": 1}
            }
        });
        let rendered = task_detail(&detail, test_now());
        assert!(
            rendered.contains("\n\nLoop counters  internal_review=2 revising=1\n\nCost & time"),
            "{rendered}"
        );
        let none = json!({"id": "t1", "workflow_state": {"loop_counters": {}}});
        assert!(!task_detail(&none, test_now()).contains("Loop counters"));
    }

    /// X-4 (#61): `task_detail` renders the `Stuck` line only when the
    /// status is actually `stuck` and a reason is present.
    #[test]
    fn task_detail_renders_the_stuck_line_only_when_stuck() {
        let stuck = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "stuck", "stuck_reason": "stage 'run': it broke",
            "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": null,
        });
        let rendered = task_detail(&stuck, test_now());
        assert!(rendered.contains("Stuck"), "{rendered}");
        assert!(rendered.contains("stage 'run': it broke"), "{rendered}");

        // An open task with no stuck_reason at all gets no such line.
        let open = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": null,
        });
        let rendered = task_detail(&open, test_now());
        assert!(!rendered.contains("Stuck"), "{rendered}");
    }

    /// Issue #88: `task status` shows the "Workflow file" line only when
    /// `workflow_path` is present, appends the drift suffix from
    /// `workflow_file_status`, and includes a short hash prefix.
    #[test]
    fn task_detail_renders_the_workflow_file_line_with_status_and_hash() {
        let base = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": null,
            "workflow_path": "/repo/.chocofactory/workflows/chat.yaml",
            "workflow_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd",
        });

        // unchanged: the path and short hash show, with no drift suffix.
        let mut unchanged = base.clone();
        unchanged["workflow_file_status"] = json!("unchanged");
        let rendered = task_detail(&unchanged, test_now());
        assert!(
            rendered.contains("Workflow file"),
            "expected a Workflow file line: {rendered}"
        );
        assert!(
            rendered.contains("/repo/.chocofactory/workflows/chat.yaml"),
            "{rendered}"
        );
        assert!(rendered.contains("[0123456789ab]"), "{rendered}");
        assert!(!rendered.contains("changed since task start"), "{rendered}");
        assert!(!rendered.contains("(missing)"), "{rendered}");

        // changed: the drift suffix is appended to the same line.
        let mut changed = base.clone();
        changed["workflow_file_status"] = json!("changed");
        let rendered = task_detail(&changed, test_now());
        assert!(rendered.contains("changed since task start"), "{rendered}");

        // missing: a different suffix, not "changed since task start".
        let mut missing = base.clone();
        missing["workflow_file_status"] = json!("missing");
        let rendered = task_detail(&missing, test_now());
        assert!(rendered.contains("(missing)"), "{rendered}");
        assert!(!rendered.contains("changed since task start"), "{rendered}");
    }

    #[test]
    fn task_detail_labels_a_builtin_and_flags_an_update() {
        let detail = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": null,
            "workflow_path": "builtin:chat@1.0.0",
            "workflow_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd",
            "workflow_file_status": "changed",
        });
        let rendered = task_detail(&detail, test_now());
        assert!(!rendered.contains("Workflow file"), "{rendered}");
        assert!(rendered.contains("builtin:chat@1.0.0"), "{rendered}");
        assert!(
            rendered.contains("(built-in updated since task start)"),
            "{rendered}"
        );
    }

    /// A legacy task (predating issue #88) has `workflow_path: null` and no
    /// `workflow_file_status` at all — no "Workflow file" line at all,
    /// exactly as if the field didn't exist.
    #[test]
    fn task_detail_omits_the_workflow_file_line_for_a_legacy_task() {
        let detail = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": null,
            "workflow_path": null,
        });
        let rendered = task_detail(&detail, test_now());
        assert!(!rendered.contains("Workflow file"), "{rendered}");
    }

    #[test]
    fn task_fields_list_the_closed_issues_right_after_base() {
        let sha = "1e209f7aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut detail = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "base_ref": "origin/main", "base_commit": sha,
            "closes": [152, 126],
        });
        let fields = task_fields(&detail);
        let base = fields.iter().position(|(l, _)| *l == LABEL_BASE).unwrap();
        assert_eq!(fields[base + 1], (LABEL_CLOSES, "#152, #126".to_string()));
        detail["closes"] = json!([]);
        assert!(task_fields(&detail).iter().all(|(l, _)| *l != LABEL_CLOSES));
        detail.as_object_mut().unwrap().remove("closes");
        assert!(task_fields(&detail).iter().all(|(l, _)| *l != LABEL_CLOSES));
    }

    /// One `Review` row, the supplied label and URL, after Stage and before
    /// the queued rows; none without a normalized review.
    #[test]
    fn task_fields_have_one_review_row_from_the_normalized_review_alone() {
        let url = "https://review.example/team/repo/-/merge_requests/42";
        let mut detail = json!({
            "id": "t1", "title": "x", "status": "open",
            "workflow_state": {
                "current_stage": "accept_change",
                "payload": {"stages": {"open_pr": {"number": 99, "url": "https://x/pull/99"}}}
            },
            "reviews": [{"stage": "publish_change", "number": 42, "url": url, "label": "!42"}],
            "queued": [{"stage": "accept_change", "position": 1, "waiting_ms": 0}],
        });
        let reviews = |detail: &Value| -> Vec<String> {
            let rows = task_fields(detail).into_iter();
            rows.filter(|(l, _)| *l == LABEL_REVIEW)
                .map(|(_, v)| v)
                .collect()
        };
        assert_eq!(reviews(&detail), [format!("!42 {url}")]);
        let labels: Vec<&str> = task_fields(&detail).iter().map(|(l, _)| *l).collect();
        assert_eq!(
            labels[labels.len() - 3..],
            [LABEL_STAGE, LABEL_REVIEW, LABEL_QUEUED]
        );
        assert!(task_detail(&detail, test_now()).contains(&format!("!42 {url}")));
        detail["reviews"] = json!([]);
        assert!(reviews(&detail).is_empty());
        assert!(!task_detail(&detail, test_now()).contains("/pull/99"));
    }

    #[test]
    fn task_detail_shows_the_base_line_only_when_a_commit_is_recorded() {
        let sha = "1e209f7aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut detail = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": null,
            "base_ref": "origin/main", "base_commit": sha,
        });
        let rendered = task_detail(&detail, test_now());
        let line = rendered
            .lines()
            .find(|l| l.starts_with("Base"))
            .unwrap_or_else(|| panic!("no Base line:\n{rendered}"));
        let value = line.strip_prefix("Base").unwrap();
        assert!(value.starts_with("  "), "{line:?}");
        assert_eq!(value.trim(), "origin/main @ 1e209f7");

        detail["base_ref"] = Value::Null;
        let rendered = task_detail(&detail, test_now());
        assert!(rendered.contains("- @ 1e209f7"), "{rendered}");

        detail["base_commit"] = Value::Null;
        let rendered = task_detail(&detail, test_now());
        assert!(
            !rendered.lines().any(|l| l.starts_with("Base")),
            "{rendered}"
        );
        // An old daemon sends neither field.
        let old = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": null,
        });
        assert!(
            !task_detail(&old, test_now())
                .lines()
                .any(|l| l.starts_with("Base"))
        );
    }

    /// A task with no config at all must render exactly as before.
    #[test]
    fn task_detail_without_config_adds_no_role_lines() {
        let detail = json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": null,
        });

        let rendered = task_detail(&detail, test_now());

        assert!(!rendered.contains("Role"), "{rendered}");
        assert!(!rendered.contains("Repo"), "{rendered}");
    }

    fn event(event_type: EventType, payload: Value) -> Event {
        Event {
            id: "e1".to_string(),
            task_id: "t1".to_string(),
            session_id: Some("r1".to_string()),
            event_type,
            payload,
            created_at: Utc::now(),
        }
    }

    /// Covers every payload shape `AgentEvent::payload` (`adapter/mod.rs`)
    /// and the engine's `HumanMessage` actually produce. The tool kinds
    /// carry no single "interesting" field, and they dominate a real
    /// coding transcript, so a regression here would make the events view
    /// useless exactly where it matters most.
    #[test]
    fn event_summary_renders_every_real_payload_shape() {
        let cases = [
            (
                EventType::HumanMessage,
                json!({"text": "do the thing"}),
                "do the thing",
            ),
            (
                EventType::AssistantMessage,
                json!({"text": "on it"}),
                "on it",
            ),
            (EventType::Thinking, json!({"text": "hmm"}), "hmm"),
            (
                EventType::SessionMeta,
                json!({"adapter_session_id": "abc-123"}),
                "abc-123",
            ),
            (
                EventType::TurnCompleted,
                json!({"is_error": false}),
                "turn complete",
            ),
            (
                EventType::TurnCompleted,
                json!({"is_error": true}),
                "turn complete (error)",
            ),
            (EventType::Error, json!({"message": "boom"}), "boom"),
            (
                EventType::SessionNote,
                json!({"kind": "nudge", "message": "asked the agent to report"}),
                "[nudge] asked the agent to report",
            ),
            (
                EventType::SessionNote,
                json!({"kind": "job_wait_final", "message": "sent one final message to report"}),
                "[job_wait_final] sent one final message to report",
            ),
            (
                EventType::AssistantMessage,
                json!({"text": "Now the CLI side.", "parent_tool_use_id": "toolu_agent"}),
                "[sub-agent] Now the CLI side.",
            ),
            (
                EventType::AssistantMessage,
                json!({"text": "one more thing", "after_completion": true}),
                "[late] one more thing",
            ),
            (
                EventType::AssistantMessage,
                json!({"text": "hi", "parent_tool_use_id": null}),
                "hi",
            ),
            // A stage transition carries neither text nor a session, so
            // without its own arm it would render as raw JSON.
            (
                EventType::StageEntered,
                json!({"stage": "review", "outcome": "approved"}),
                "review  (via approved)",
            ),
            (
                EventType::StageEntered,
                json!({"stage": "gate", "outcome": null}),
                "gate",
            ),
            // Same for a shell stage's output: the command and whether it
            // worked, not the raw payload object.
            (
                EventType::ShellOutput,
                json!({"stage": "open_pr", "command": "gh pr create --fill",
                       "exit_code": 0, "timed_out": false, "duration_ms": 840,
                       "stdout_tail": "", "stderr_tail": ""}),
                "$ gh pr create --fill → exit 0",
            ),
            (
                EventType::ShellOutput,
                json!({"stage": "open_pr", "command": "gh pr create --fill",
                       "exit_code": 1, "timed_out": false, "duration_ms": 840,
                       "stdout_tail": "", "stderr_tail": "no commits between"}),
                "$ gh pr create --fill → exit 1 no commits between",
            ),
            (
                EventType::ShellOutput,
                json!({"stage": "checks", "command": "sleep 600",
                       "exit_code": null, "timed_out": true, "duration_ms": 300000,
                       "stdout_tail": "", "stderr_tail": ""}),
                "$ sleep 600 → timed out",
            ),
            // The one that matters most: a timed-out command whose process
            // group may have survived. The whole clause has to fit inside
            // `one_line`'s budget alongside a realistic command, or the
            // operator never sees the part that tells them something is
            // still running.
            (
                EventType::ShellOutput,
                json!({"stage": "build", "command": "make build",
                       "exit_code": null, "timed_out": true, "escaped": true,
                       "duration_ms": 300000, "stdout_tail": "", "stderr_tail": "",
                       "note": "could not confirm the process group exited — something may still be running"}),
                "$ make build → timed out could not confirm the process group exited — something may still be running",
            ),
            // A `note` outranks the command's own chatter — it's the part
            // that explains a surprising result.
            (
                EventType::ShellOutput,
                json!({"stage": "run", "command": "./deploy.sh",
                       "exit_code": null, "timed_out": false, "duration_ms": 0,
                       "stdout_tail": "", "stderr_tail": "",
                       "note": "failed to start command: permission denied"}),
                "$ ./deploy.sh → did not exit cleanly failed to start command: permission denied",
            ),
            // A capturing turn (#45): the verdict it produced, and whether
            // the graph actually moved on it.
            (
                EventType::TurnOutcome,
                json!({"stage": "review", "capture": "json", "outcome": "approved",
                       "applied": true, "note": null}),
                "review turn → approved",
            ),
            // The park a reviewer stage relies on: an outcome computed but
            // deliberately not taken. It must not read as a transition.
            (
                EventType::TurnOutcome,
                json!({"stage": "review", "capture": "json", "outcome": "done",
                       "applied": false,
                       "note": "no 'outcome' key; parked"}),
                "review turn ⨯ done no 'outcome' key; parked",
            ),
        ];
        for (event_type, payload, expected) in cases {
            assert_eq!(event_summary(&event(event_type, payload)), expected);
        }

        // Tool events: the tool name leads, then its input/output — never
        // the opaque `tool_use_id`, which would eat the width budget.
        let call = event_summary(&event(
            EventType::ToolCall,
            json!({"tool_use_id": "toolu_01ABCDEFGHIJKLMNOPQRSTUV", "tool": "Bash",
                   "input": {"command": "ls -la"}}),
        ));
        assert!(call.starts_with("Bash"), "{call}");
        assert!(call.contains("ls -la"), "{call}");
        assert!(!call.contains("toolu_01"), "id should not be shown: {call}");

        let result = event_summary(&event(
            EventType::ToolResult,
            json!({"tool_use_id": "toolu_01ABC", "tool": "Bash",
                   "output": "total 0", "is_error": false}),
        ));
        assert!(result.starts_with("Bash"), "{result}");
        assert!(result.contains("total 0"), "{result}");
        assert!(!result.contains("[error]"), "{result}");

        let failed = event_summary(&event(
            EventType::ToolResult,
            json!({"tool_use_id": "t", "tool": "Bash", "output": "nope", "is_error": true}),
        ));
        assert!(failed.contains("[error]"), "{failed}");
    }

    #[test]
    fn event_summary_survives_an_unrecognized_or_empty_payload() {
        assert_eq!(event_summary(&event(EventType::Error, json!({}))), "");
        // An unexpected shape still shows something real rather than blank.
        let odd = event_summary(&event(EventType::Error, json!({"unexpected": 42})));
        assert!(odd.contains("42"), "{odd}");
    }

    #[test]
    fn events_table_has_no_trailing_whitespace_when_a_summary_is_empty() {
        let page = EventsPage {
            events: vec![event(EventType::Error, json!({}))],
            next_token: None,
        };
        for line in events(&page).lines() {
            assert_eq!(line, line.trim_end(), "trailing space: {line:?}");
        }
    }

    #[test]
    fn event_summary_collapses_multiline_text_and_caps_length() {
        let long = "a ".repeat(200);
        assert_eq!(one_line("hello\n  there"), "hello there");
        assert!(one_line(&long).ends_with('…'));
        assert!(one_line(&long).chars().count() <= 101);
    }

    /// Titles and project names reach the API unvalidated, so a newline in
    /// one would otherwise split a row across lines and wreck the layout.
    #[test]
    fn a_title_containing_a_newline_does_not_break_the_table() {
        let task = Task {
            id: "t1".to_string(),
            project_id: "p1".to_string(),
            workflow_def: "chat".to_string(),
            title: "first line\nsecond line".to_string(),
            status: "open".to_string(),
            config: json!({}),
            worktree_repo: None,
            worktree_project: None,
            stuck_reason: None,
            paused_at: None,
            kept_work: false,
            workflow_path: None,
            workflow_sha256: None,
            base_ref: None,
            base_commit: None,
            closes: vec![],
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let summary = TaskSummary {
            task: task.clone(),
            current_stage: None,
            stage_entered_at: None,
            loop_counters: serde_json::json!({}),
            reviews: vec![],
            waiting_on_human: false,
            usage_total: None,
            branch_progress: None,
            queued: Vec::new(),
        };
        let rendered = tasks(std::slice::from_ref(&summary));
        assert_eq!(
            rendered.lines().count(),
            2,
            "header + one row expected, got: {rendered}"
        );
        assert!(rendered.contains("first line second line"), "{rendered}");

        // The single-task view collapses it too, but keeps the full text.
        let detail = super::task(&task);
        assert!(detail.contains("first line second line"), "{detail}");
    }

    #[test]
    fn table_pads_columns_without_trailing_whitespace() {
        let rows = vec![
            vec!["a".to_string(), "1".to_string()],
            vec!["longer".to_string(), "2".to_string()],
        ];
        let rendered = table(&["NAME", "N"], &rows);
        for line in rendered.lines() {
            assert_eq!(line, line.trim_end(), "line has trailing space: {line:?}");
        }
        assert!(rendered.contains("longer  2"), "{rendered}");
    }

    fn usage_detail(label: &str, without_data: u64) -> Value {
        json!({
            "id": "t1", "title": "x", "project_id": "p", "workflow_def": "chat",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": null,
            "usage": {
                "cost_usd": 0.09, "billing_label": label,
                "tokens": {"input": 30, "output": 15, "cache_read": 300, "cache_write": null},
                "wall_time_ms": 7_500_000, "active_time_ms": 4_200_000,
                "sessions_without_data": without_data,
                "by_stage": [
                    {"stage": "implement", "cost_usd": 0.05,
                     "tokens": {"input": 20, "output": 10, "cache_read": 200, "cache_write": 40}},
                    {"stage": "review", "cost_usd": null, "tokens": null},
                ],
                "by_role": [
                    {"role": "coder", "cost_usd": 0.05,
                     "tokens": {"input": 20, "output": 10, "cache_read": 200, "cache_write": 40}},
                ],
                "by_lap": [
                    {"stage": "implement", "lap": 1, "cost_usd": 0.03,
                     "tokens": {"input": 1, "output": 2, "cache_read": 3, "cache_write": 4}},
                    {"stage": "implement", "lap": null, "cost_usd": null, "tokens": null},
                ],
                "by_model": [
                    {"model": "mock-model", "cost_usd": 0.09,
                     "tokens": {"input": 30, "output": 15, "cache_read": 300, "cache_write": 60}},
                ],
            },
        })
    }

    #[test]
    fn task_detail_renders_the_cost_and_time_block() {
        let rendered = task_detail(&usage_detail("api_equivalent", 0), test_now());
        let block = rendered.split("Cost & time").nth(1).expect("block present");
        for expected in [
            "  Total        ≈ $0.09 (API-equivalent)\n",
            "  Tokens       input 30 · output 15 · cache read 300 · cache write ?\n",
            "  Wall time    2h05m\n",
            "  Active time  1h10m\n",
            "  By stage\n",
            "    implement      ≈ $0.05  (in 20 · out 10 · cache read 200 · cache write 40)\n",
            "    review         no data\n",
            "  By role\n",
            "    coder          ≈ $0.05  (in 20",
            "  By lap\n",
            "    implement #1   ≈ $0.03  (in 1 · out 2 · cache read 3 · cache write 4)\n",
            "    implement #?   no data",
            "  By model\n",
            "    mock-model     ≈ $0.09  (in 30",
        ] {
            assert!(block.contains(expected), "missing {expected:?} in {block}");
        }
        assert!(!block.contains("without data)"), "{block}");
    }

    #[test]
    fn an_estimated_total_says_so() {
        let rendered = task_detail(&usage_detail("estimated", 0), test_now());
        assert!(
            rendered.contains("Total        ≈ $0.09 (estimated)"),
            "{rendered}"
        );
    }

    #[test]
    fn turns_without_a_cost_are_counted_on_the_total_line() {
        let mut d = serde_json::json!({"usage": {
            "cost_usd": 0.09, "billing_label": "estimated",
            "tokens": {"input": 1, "output": 1, "cache_read": 1, "cache_write": 1},
            "wall_time_ms": 1000, "active_time_ms": null,
            "sessions_without_data": 0, "turns_without_cost": 2,
            "by_stage": [], "by_role": [], "by_lap": [], "by_model": []}});
        let block = cost_and_time(&d);
        assert!(
            block.contains("(estimated)  (2 turns without a cost)"),
            "{block}"
        );
        d["usage"]["turns_without_cost"] = 1.into();
        assert!(cost_and_time(&d).contains("(1 turn without a cost)"));
        d["usage"]["turns_without_cost"] = 0.into();
        assert!(!cost_and_time(&d).contains("without a cost"));
    }

    #[test]
    fn sessions_without_data_are_counted_on_the_total_line() {
        let one = task_detail(&usage_detail("estimated", 1), test_now());
        assert!(
            one.contains("(estimated)  (1 session without data)"),
            "{one}"
        );
        let two = task_detail(&usage_detail("estimated", 2), test_now());
        assert!(two.contains("(2 sessions without data)"), "{two}");
    }

    #[test]
    fn a_task_without_usage_says_no_data_on_one_line() {
        let mut detail = usage_detail("estimated", 0);
        detail["usage"] = Value::Null;
        let rendered = task_detail(&detail, test_now());
        assert!(rendered.ends_with("\n\nCost & time  no data"), "{rendered}");
    }

    #[test]
    fn a_null_active_time_prints_no_data_and_unknown_cost_says_so() {
        let mut detail = usage_detail("estimated", 0);
        detail["usage"]["active_time_ms"] = Value::Null;
        detail["usage"]["cost_usd"] = Value::Null;
        let rendered = task_detail(&detail, test_now());
        assert!(rendered.contains("Active time  no data"), "{rendered}");
        assert!(rendered.contains("Total        cost unknown"), "{rendered}");
    }

    // ---- parallel groups (#257, PG1-7) -----------------------------------

    fn long_reason() -> String {
        format!("{}\n{}", "a".repeat(39), "b".repeat(40))
    }

    #[test]
    fn the_paused_line_says_when_and_how_to_continue() {
        assert_eq!(
            paused_value(
                "paused",
                Some("2026-08-02T14:05:00Z"),
                "t-1",
                Some("coding")
            )
            .unwrap(),
            "since 14:05 — choco task resume t-1"
        );
        assert_eq!(
            paused_value("pausing", None, "t-1", Some("coding")).unwrap(),
            "waiting for coding's turn to finish"
        );
        for status in chocofactory_core::models::ALL_TASK_STATUSES {
            let line = paused_value(status, None, "t-1", None);
            assert_eq!(
                line.is_some(),
                matches!(status, "pausing" | "paused"),
                "{status}"
            );
        }
        let detail = json!({
            "id": "t-1", "title": "x", "project_id": "p", "workflow_def": "w",
            "status": "paused", "paused_at": "2026-08-02T14:05:00Z",
            "created_at": "2026-08-02T09:00:00Z",
            "workflow_state": {"current_stage": "coding", "loop_counters": {}},
        });
        let fields = task_fields(&detail);
        let paused = fields
            .iter()
            .find(|(label, _)| *label == LABEL_PAUSED)
            .unwrap();
        assert_eq!(paused.1, "since 14:05 — choco task resume t-1");
        // Right after Status.
        let at = fields.iter().position(|(l, _)| *l == LABEL_STATUS).unwrap();
        assert_eq!(fields[at + 1].0, LABEL_PAUSED);
    }

    #[test]
    fn pause_and_resume_say_what_happened() {
        let outcome = |status: &str, mode: &str| PauseOutcome {
            status: status.into(),
            mode: mode.into(),
            stage: "coding".into(),
            running: 1,
            stop_failures: vec!["coding: boom".into()],
        };
        let text = paused("t-1", &outcome("paused", "graceful"));
        assert!(text.contains("paused at 'coding'") && text.contains("choco task resume t-1"));
        assert!(text.contains("Could not stop coding: boom"), "{text}");
        let text = paused("t-1", &outcome("pausing", "graceful"));
        assert!(
            text.contains("waiting for 'coding' to finish") && text.contains("--now"),
            "{text}"
        );
        assert!(paused("t-1", &outcome("pausing", "now")).contains("stopping 1 running"));
        let resumed_text = resumed(
            "t-1",
            &ResumeOutcome {
                stage: "coding".into(),
                started: vec!["coding".into()],
                resumed: vec!["coding".into()],
            },
        );
        assert!(
            resumed_text.contains("coding (resuming its session)"),
            "{resumed_text}"
        );
        let none = resumed(
            "t-1",
            &ResumeOutcome {
                stage: "coding".into(),
                started: vec![],
                resumed: vec![],
            },
        );
        assert!(none.contains("Nothing needed starting"), "{none}");
    }

    #[test]
    fn a_stage_result_reads_as_its_transition_and_never_prints_the_capture() {
        let private = "Please fix A, B and C.\n\nSECRET-CORRECTION-TEXT. Change nothing else.";
        let ev = event(
            EventType::StageResult,
            json!({
                "source_stage": "human_review", "source_kind": "human_gate",
                "outcome": "request_changes", "destination_stage": "coding",
                "capture_present": true, "capture": private,
                "previous_result_id": "r1",
            }),
        );
        let summary = event_summary(&ev);
        assert_eq!(summary, "human_review → coding  (applied request_changes)");
        assert!(!summary.contains("SECRET-CORRECTION-TEXT"));
        assert!(!summary.contains('\n'));
    }

    #[test]
    fn a_stage_result_with_a_missing_or_non_string_field_shows_a_placeholder_not_the_capture() {
        let private = "SECRET-CORRECTION-TEXT. Change nothing else.";
        let full = json!({
            "source_stage": "review", "source_kind": "human_gate",
            "outcome": "approved", "destination_stage": "finished",
            "capture_present": true, "capture": private,
            "previous_result_id": null,
        });
        // Each of the three shown fields, missing, null and of the wrong
        // type, in turn; the other two stay as stored.
        for (key, shown) in [
            ("source_stage", "? → finished  (applied approved)"),
            ("destination_stage", "review → ?  (applied approved)"),
            ("outcome", "review → finished  (applied ?)"),
        ] {
            for broken in [None, Some(json!(null)), Some(json!(7)), Some(json!(["x"]))] {
                let mut payload = full.clone();
                match &broken {
                    None => {
                        payload.as_object_mut().unwrap().remove(key);
                    }
                    Some(value) => payload[key] = value.clone(),
                }
                let summary = event_summary(&event(EventType::StageResult, payload));
                assert_eq!(summary, shown, "{key} = {broken:?}");
                assert!(!summary.contains("SECRET-CORRECTION-TEXT"));
            }
        }
    }

    #[test]
    fn the_pause_events_read_as_one_line_each() {
        let ev = |t, p| event(t, p);
        assert_eq!(
            event_summary(&ev(
                EventType::TaskPausing,
                json!({"mode": "graceful", "stage": "coding", "running": 1, "stop_failures": []})
            )),
            "pause requested at coding: 1 running, left to finish"
        );
        assert!(
            event_summary(&ev(
                EventType::TaskPausing,
                json!({"mode": "now", "stage": "coding", "running": 2, "stop_failures": ["x: boom"]})
            ))
            .contains("stopping 2 running; could not stop: x: boom")
        );
        assert_eq!(
            event_summary(&ev(EventType::TaskPaused, json!({"stage": "coding"}))),
            "paused at coding"
        );
        assert_eq!(
            event_summary(&ev(
                EventType::TaskResumed,
                json!({"stage": "coding", "started": ["coding"]})
            )),
            "resumed at coding: started coding"
        );
        assert_eq!(
            event_summary(&ev(EventType::StageHeld, json!({"stage": "checks"}))),
            "checks  held: the task is paused"
        );
    }

    #[test]
    fn a_branchs_running_time_ticks_while_pausing_but_not_while_paused() {
        let ticking = |status: &str| {
            let table = detail_branches(&group_detail(status), test_now(), None).unwrap();
            let rows = branch_cells(&group_detail(status), None);
            let _ = table;
            rows.iter().any(|row| row.iter().any(|cell| cell == "5m"))
        };
        assert!(ticking("open"));
        assert!(ticking("pausing"));
        assert!(!ticking("paused"));
    }

    fn group_detail(status: &str) -> Value {
        json!({
            "id": "t-7", "title": "x", "project_id": "p", "workflow_def": "review",
            "status": status, "created_at": "2026-08-02T09:00:00Z",
            "workflow_state": {
                "current_stage": "review_panel", "loop_counters": {},
                "branches": [
                    {"name": "security_review", "kind": "agent_turn", "state": "running",
                     "result": null, "reason": null, "entry": 2,
                     "started_at": "2026-08-02T09:55:00Z", "ended_at": null},
                    {"name": "architecture_review", "kind": "agent_turn", "state": "done",
                     "result": "blocking", "reason": null, "entry": 2,
                     "started_at": "2026-08-02T09:50:00Z", "ended_at": "2026-08-02T09:52:00Z"},
                    {"name": "tests", "kind": null, "state": "failed",
                     "result": null, "reason": long_reason(), "entry": 2,
                     "started_at": "2026-08-02T09:50:00Z", "ended_at": "2026-08-02T09:53:00Z"},
                ],
            },
            "stage_trail": [
                {"created_at": "2026-08-02T09:50:00Z",
                 "payload": {"stage": "review_panel", "outcome": null}},
            ],
            "usage": {
                "cost_usd": 0.5, "tokens": {"input": 1, "output": 1, "cache_read": 0, "cache_write": 0},
                "billing_label": "api_equivalent",
                "by_lap": [
                    {"stage": "security_review", "lap": 2, "cost_usd": 0.42,
                     "tokens": {"input": 1, "output": 1, "cache_read": 0, "cache_write": 0}},
                    {"stage": "architecture_review", "lap": 2, "cost_usd": null,
                     "tokens": {"input": 1, "output": 1, "cache_read": 0, "cache_write": 0}},
                    {"stage": "tests", "lap": 1, "cost_usd": 0.1,
                     "tokens": {"input": 1, "output": 1, "cache_read": 0, "cache_write": 0}},
                ],
            },
        })
    }

    fn branch_cells(detail: &Value, width: Option<usize>) -> Vec<Vec<String>> {
        detail_branches(detail, test_now(), width)
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                r.split("  ")
                    .filter(|c| !c.is_empty())
                    .map(|c| c.trim().to_string())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn the_branch_table_renders_state_time_and_cost() {
        let table = detail_branches(&group_detail("open"), test_now(), None).unwrap();
        let rows = branch_cells(&group_detail("open"), None);
        // Running: 5m since start, cost of lap 2.
        assert_eq!(rows[0][..3], ["security_review", "agent_turn", "running"]);
        assert_eq!(rows[0][3..], ["5m", "≈ $0.42"]);
        // Done: ended − started; the element has tokens but a null cost.
        assert_eq!(
            rows[1][..4],
            ["architecture_review", "agent_turn", "done", "blocking"]
        );
        assert_eq!(rows[1][4..], ["2m", "cost unknown"]);
        // Failed with a null kind (`?`): the reason single-lined and cut to
        // 60 characters; the only usage line is for lap 1, not entry 2.
        let reason = format!("{} {}", "a".repeat(39), "b".repeat(40));
        let cut: String = reason.chars().take(59).chain(['…']).collect();
        assert_eq!(rows[2][..4], ["tests", "?", "failed", cut.as_str()]);
        assert_eq!(rows[2][4..], ["3m", "no data"]);
        assert!(table.header.starts_with("  branch"), "{}", table.header);
        let cols = [
            "branch",
            "kind",
            "state",
            "result or reason",
            "time",
            "cost",
        ];
        let mut at = 0;
        for c in cols {
            at += table.header[at..].find(c).expect(&table.header);
        }
        assert!(!table.header.ends_with(' ') && table.rows.iter().all(|r| !r.ends_with(' ')));
    }

    #[test]
    fn a_running_branch_has_no_time_unless_the_task_is_open() {
        for status in ["cancelled", "stuck"] {
            let rows = branch_cells(&group_detail(status), None);
            assert_eq!(rows[0][3..], ["-", "≈ $0.42"], "{status}");
            // A finished branch keeps its time.
            assert_eq!(rows[1][4], "2m", "{status}");
        }
    }

    #[test]
    fn a_missing_start_time_gives_a_dash() {
        let mut d = group_detail("open");
        d["workflow_state"]["branches"][0]["started_at"] = Value::Null;
        d["workflow_state"]["branches"][1]["started_at"] = json!("not a time");
        let rows = branch_cells(&d, None);
        assert_eq!(rows[0][3], "-");
        assert_eq!(rows[1][4], "-");
    }

    #[test]
    fn a_branch_name_with_spaced_runs_still_finds_its_cost() {
        let mut d = group_detail("open");
        let cost = d["usage"]["by_lap"][0].clone();
        let mut line = cost.clone();
        line["stage"] = json!("a  b");
        d["usage"]["by_lap"] = json!([line]);
        let mut b = d["workflow_state"]["branches"][0].clone();
        b["name"] = json!("a  b");
        b["entry"] = cost["lap"].clone();
        d["workflow_state"]["branches"] = json!([b]);
        let rows = branch_cells(&d, None);
        assert_ne!(rows[0].last().unwrap(), "no data", "{rows:?}");
    }

    #[test]
    fn branch_cost_never_invents_a_figure() {
        let mut d = group_detail("open");
        d["usage"]["by_lap"][0]["lap"] = json!(null);
        d["usage"]["by_lap"][1]["tokens"] = json!(null);
        let rows = branch_cells(&d, None);
        assert_eq!(rows[0].last().unwrap(), "no data");
        assert_eq!(rows[1].last().unwrap(), "no data");
        d["usage"] = Value::Null;
        for row in branch_cells(&d, None) {
            assert_eq!(row.last().unwrap(), "no data");
        }
        d.as_object_mut().unwrap().remove("usage");
        for row in branch_cells(&d, None) {
            assert_eq!(row.last().unwrap(), "no data");
        }
    }

    #[test]
    fn the_branch_table_sits_between_the_fields_and_progress() {
        let out = task_detail(&group_detail("open"), test_now());
        let stage = out.find("Stage").expect(&out);
        let branches = out.find("\n\nBranches\n").expect(&out);
        let progress = out.find("\n\nProgress\n").expect(&out);
        assert!(stage < branches && branches < progress, "{out}");
        let after_stage = &out[stage..branches];
        assert_eq!(after_stage.lines().count(), 1, "{out}");
        let progress_rows = out[progress..]
            .lines()
            .filter(|l| l.contains("review_panel"))
            .count();
        assert_eq!(progress_rows, 1, "{out}");
        assert!(out.contains("\n\nCost & time\n"), "{out}");
        let block = &out[branches + 2..progress];
        assert_eq!(
            block,
            "Branches
  branch               kind        state    result or reason                                              time  cost
  security_review      agent_turn  running                                                                5m    ≈ $0.42
  architecture_review  agent_turn  done     blocking                                                      2m    cost unknown
  tests                ?           failed   aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa bbbbbbbbbbbbbbbbbbb…  3m    no data"
        );
    }

    #[test]
    fn a_detail_without_branches_has_no_branch_block() {
        let mut d = group_detail("open");
        d["workflow_state"]["branches"] = json!([]);
        assert!(!task_detail(&d, test_now()).contains("Branches"));
        d["workflow_state"]["branches"] = Value::Null;
        assert!(!task_detail(&d, test_now()).contains("Branches"));
        d["workflow_state"]
            .as_object_mut()
            .unwrap()
            .remove("branches");
        assert!(!task_detail(&d, test_now()).contains("Branches"));
        assert!(detail_branches(&d, test_now(), None).is_none());
        d["workflow_state"]["branches"] = json!("nope");
        assert!(detail_branches(&d, test_now(), None).is_none());
    }

    #[test]
    fn a_workflow_state_without_branches_decodes_to_none() {
        let state: chocofactory_core::models::WorkflowState = serde_json::from_value(json!({
            "task_id": "t", "current_stage": "s", "loop_counters": {}, "payload": {},
            "updated_at": "2026-08-02T09:00:00Z", "stage_entered_at": null,
        }))
        .unwrap();
        assert!(state.branches.is_empty());
    }

    #[test]
    fn a_width_cuts_the_result_column_so_lines_fit() {
        let d = group_detail("open");
        let wide = detail_branches(&d, test_now(), None).unwrap();
        let full = wide.rows.iter().map(|r| r.chars().count()).max().unwrap();
        for width in [full - 10, full - 30, 100, 90] {
            let t = detail_branches(&d, test_now(), Some(width)).unwrap();
            for line in t.rows.iter() {
                assert!(line.chars().count() <= width, "{width}: {line:?}");
            }
        }
        let cut = detail_branches(&d, test_now(), Some(full - 10)).unwrap();
        assert!(cut.rows[2].contains('…'), "{:?}", cut.rows[2]);
        // Wider than the text needs: nothing is cut beyond the 60-column
        // limit the CLI applies.
        let roomy = detail_branches(&d, test_now(), Some(400)).unwrap();
        assert!(roomy.rows[2].contains("aaaa bbbb"), "{:?}", roomy.rows[2]);
    }

    #[test]
    fn branch_events_render_as_one_line_each() {
        let started = |via: Value| {
            event_summary(&event(
                EventType::BranchStarted,
                json!({"group": "review_panel", "branch": "security_review",
                       "kind": "agent_turn", "entry": 2, "via": via}),
            ))
        };
        assert_eq!(
            started(Value::Null),
            "review_panel › security_review  started (agent_turn, entry 2)"
        );
        assert_eq!(
            started(json!("retry")),
            "review_panel › security_review  started (agent_turn, entry 2, via retry)"
        );
        let finished = |payload: Value| event_summary(&event(EventType::BranchFinished, payload));
        assert_eq!(
            finished(
                json!({"group": "review_panel", "branch": "architecture_review",
                            "entry": 2, "state": "done", "result": "blocking"})
            ),
            "review_panel › architecture_review  done: blocking (entry 2)"
        );
        let failed = finished(json!({"group": "g", "branch": "b", "entry": 1,
                                     "state": "failed", "reason": "line one\nline two"}));
        assert_eq!(failed, "g › b  failed: line one line two (entry 1)");
        assert_eq!(
            finished(json!({"group": "g", "branch": "b", "entry": 1, "state": "paused"})),
            "g › b  paused (entry 1)"
        );
        assert_eq!(finished(json!({})), "? › ?  ? (entry ?)");
        let long = finished(json!({"group": "g", "branch": "b", "entry": 1,
                                   "state": "failed", "reason": "x".repeat(120)}));
        assert_eq!(long.chars().count(), 101, "{long}");
        assert!(long.ends_with('…'), "{long}");
        assert_eq!(
            started(Value::Null).matches('{').count() + finished(json!({})).matches('{').count(),
            0
        );
        assert_eq!(
            event_summary(&event(EventType::BranchStarted, json!({}))),
            "? › ?  started (?, entry ?)"
        );
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    use chocofactory_core::models::{AgentPool, ServerQueuedTurn, ServerStatus};
    use serde_json::json;

    fn queued_turn(stage: &str, group: Option<&str>, position: u32, pool: &str) -> QueuedTurn {
        QueuedTurn {
            stage: stage.to_string(),
            group: group.map(str::to_string),
            position,
            pool: pool.to_string(),
            pool_name: if pool == "server" { "server" } else { "acme" }.to_string(),
            limit: Some(2),
            running: 2,
            unlimited_because: None,
            queued_at: "2026-08-01T14:02:09Z".parse().unwrap(),
        }
    }

    fn detail(queued: Value) -> Value {
        json!({
            "id": "t1", "title": "T", "project_id": "p", "workflow_def": "w",
            "status": "open", "created_at": "2026-08-01T12:00:00Z",
            "workflow_state": {"current_stage": "internal_review", "branches": []},
            "queued": queued,
        })
    }

    #[test]
    fn ordinals() {
        let got: Vec<String> = [1, 2, 3, 4, 11, 12, 13, 21, 22, 101, 111]
            .into_iter()
            .map(ordinal)
            .collect();
        assert_eq!(
            got,
            [
                "1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "22nd", "101st",
                "111th"
            ]
        );
    }

    #[test]
    fn task_status_has_a_queued_line_per_waiting_turn() {
        let turn = |stage, group, position, pool| {
            serde_json::to_value(queued_turn(stage, group, position, pool)).unwrap()
        };
        let out = task_detail(
            &detail(json!([
                turn("internal_review", None, 2, "server"),
                turn("security", Some("panel"), 1, "project:p1"),
            ])),
            Utc::now(),
        );
        assert!(
            out.contains(
                "Queued    internal_review, 2nd in line for the server's 2 agent slots (both busy), since 14:02 UTC"
            ),
            "{out}"
        );
        assert!(
            out.contains("Queued    panel › security, 1st in line for project acme's 2 agent slots (both busy)"),
            "{out}"
        );
        // The line sits under Stage.
        assert!(
            out.find("Stage").unwrap() < out.find("Queued").unwrap(),
            "{out}"
        );
    }

    #[test]
    fn task_status_has_no_queued_line_when_nothing_waits() {
        assert!(!task_detail(&detail(json!([])), Utc::now()).contains("Queued"));
        let mut old = detail(json!([]));
        old.as_object_mut().unwrap().remove("queued");
        assert!(!task_detail(&old, Utc::now()).contains("Queued"));
    }

    #[test]
    fn a_pool_with_a_free_slot_says_how_busy_it_is() {
        let mut turn = queued_turn("coding", None, 1, "server");
        turn.running = 1;
        turn.limit = Some(3);
        let line = queued_line(&serde_json::to_value(&turn).unwrap());
        assert!(
            line.contains("the server's 3 agent slots (1 of 3 busy)"),
            "{line}"
        );
        turn.limit = Some(1);
        turn.running = 1;
        let line = queued_line(&serde_json::to_value(&turn).unwrap());
        assert!(line.contains("the server's 1 agent slot (busy)"), "{line}");
        turn.limit = None;
        let line = queued_line(&serde_json::to_value(&turn).unwrap());
        assert!(line.contains("(no limit now)"), "{line}");
        turn.unlimited_because = Some("stopping".to_string());
        let line = queued_line(&serde_json::to_value(&turn).unwrap());
        assert!(line.contains("(the daemon is stopping)"), "{line}");
        turn.unlimited_because =
            Some("config: failed to parse global config /x/config.yaml: bad".to_string());
        let line = queued_line(&serde_json::to_value(&turn).unwrap());
        assert!(
            line.contains(
                "(the limit cannot be read: failed to parse global config /x/config.yaml: bad)"
            ),
            "{line}"
        );
        assert!(!line.contains("stopping"), "{line}");
    }

    #[test]
    fn a_queued_branch_reads_queued_with_its_place_and_no_time() {
        let mut d = detail(json!([]));
        d["workflow_state"]["branches"] = json!([
            {"name": "a", "kind": "agent_turn", "state": "running",
             "started_at": "2026-08-01T12:00:00Z", "entry": 1},
            {"name": "b", "kind": "agent_turn", "state": "queued", "queued_position": 2,
             "started_at": "2026-08-01T12:00:00Z", "entry": 1},
        ]);
        let table = detail_branches(&d, "2026-08-01T12:05:00Z".parse().unwrap(), None).unwrap();
        let running = table.rows[0].split_whitespace().collect::<Vec<_>>();
        assert_eq!(running[2], "running");
        assert_eq!(running[3], "5m");
        let queued = &table.rows[1];
        assert!(queued.contains("queued (2nd)"), "{queued}");
        // The time cell is `-`: the branch is not running.
        assert!(queued.contains(" -  "), "{queued}");
    }

    #[test]
    fn the_task_list_marks_queued_tasks_in_the_status_cell() {
        let mut waiting = TaskSummary {
            task: serde_json::from_value(json!({
                "id": "t1", "project_id": "p", "workflow_def": "w", "title": "add x",
                "status": "open", "config": {}, "worktree_repo": null,
                "worktree_project": null, "stuck_reason": null, "workflow_path": null,
                "workflow_sha256": null, "created_at": "2026-08-01T12:33:51Z",
                "updated_at": "2026-08-01T12:33:51Z"
            }))
            .unwrap(),
            current_stage: Some("internal_review".into()),
            stage_entered_at: None,
            loop_counters: json!({}),
            reviews: vec![],
            waiting_on_human: false,
            usage_total: None,
            branch_progress: None,
            queued: vec![queued_turn("internal_review", None, 2, "server")],
        };
        let out = tasks(&[waiting.clone()]);
        assert!(out.contains("open · queued 2"), "{out}");
        waiting
            .queued
            .push(queued_turn("b", Some("panel"), 4, "server"));
        assert!(tasks(&[waiting.clone()]).contains("open · queued 2,4"));
        waiting.queued.clear();
        let plain = tasks(&[waiting]);
        assert!(!plain.contains("queued"), "{plain}");
    }

    #[test]
    fn project_list_has_a_max_agents_column() {
        let project = |name: &str, cap| Project {
            id: format!("id-{name}"),
            name: name.to_string(),
            repo_path: None,
            created_at: "2026-08-01T12:33:51Z".parse().unwrap(),
            max_agents: cap,
        };
        let out = projects(&[project("acme", Some(2)), project("shared", None)]);
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[0].contains("MAX AGENTS"), "{out}");
        assert!(lines[0].contains("FOLDER"), "{out}");
        assert!(lines[1].split_whitespace().any(|c| c == "2"), "{out}");
        // `-` for a project that shares the server's cap (FOLDER is `-` too).
        assert_eq!(
            lines[2].split_whitespace().filter(|c| *c == "-").count(),
            2,
            "{out}"
        );
        assert!(super::project(&project("acme", Some(3))).contains("Max agents  3"));
        assert!(super::project(&project("acme", None)).contains("\nFolder      -"));
    }

    fn pools_status() -> ServerStatus {
        let mut s = crate::render::tests_support_status();
        s.in_flight.clear();
        s.agent_pools = vec![
            AgentPool {
                pool: "server".into(),
                name: "server".into(),
                limit: Some(2),
                running: 2,
                queued: 3,
            },
            AgentPool {
                pool: "project:p1".into(),
                name: "foo".into(),
                limit: Some(1),
                running: 1,
                queued: 0,
            },
        ];
        s.queued = vec![ServerQueuedTurn {
            task_id: "t9".into(),
            title: "do\nit".into(),
            turn: queued_turn("coding", None, 1, "server"),
        }];
        s
    }

    #[test]
    fn server_status_prints_each_pool_and_every_queued_turn() {
        let s = pools_status();
        let out = server_status(&s, std::path::Path::new("/log"), s.started_at);
        assert!(
            out.contains(
                "agent slots   server 2/2 running, 3 queued; project foo 1/1 running, 0 queued"
            ),
            "{out}"
        );
        assert!(
            out.contains("queued        t9  coding (1st in line, server)  do it"),
            "{out}"
        );
        assert!(!out.contains("queued turns cannot start"), "{out}");
    }

    #[test]
    fn server_status_always_prints_the_server_limit_even_when_unset() {
        let mut s = pools_status();
        s.agent_pools = vec![AgentPool {
            pool: "server".into(),
            name: "server".into(),
            limit: None,
            running: 1,
            queued: 0,
        }];
        s.queued.clear();
        let out = server_status(&s, std::path::Path::new("/log"), s.started_at);
        assert!(
            out.contains("agent slots   server 1 running, no limit, 0 queued"),
            "{out}"
        );
        // An older daemon sends no pools at all.
        s.agent_pools.clear();
        let out = server_status(&s, std::path::Path::new("/log"), s.started_at);
        assert!(out.contains("agent slots   server: no limit"), "{out}");
    }

    #[test]
    fn server_status_with_a_queue_error_and_nothing_queued_does_not_say_turns_cannot_start() {
        let mut s = pools_status();
        s.queued.clear();
        s.queue_error = Some("failed to parse global config /h/config.yaml: bad".into());
        let out = server_status(&s, std::path::Path::new("/log"), s.started_at);
        assert!(!out.contains("queued turns cannot start"), "{out}");
        assert!(
            out.contains("warning: config.yaml cannot be read: failed to parse global config /h/config.yaml: bad"),
            "{out}"
        );
    }

    #[test]
    fn server_status_shows_the_queue_error() {
        let mut s = pools_status();
        s.queue_error = Some("failed to parse global config /h/config.yaml: bad".into());
        let out = server_status(&s, std::path::Path::new("/log"), s.started_at);
        assert!(
            out.contains("warning: queued turns cannot start: failed to parse global config /h/config.yaml: bad"),
            "{out}"
        );
        // The limit is unknown, not "no limit".
        assert!(out.contains("server 2/2 running"), "{out}");
        s.agent_pools[0].limit = None;
        let out = server_status(&s, std::path::Path::new("/log"), s.started_at);
        assert!(
            out.contains("server 2 running, limit unknown, 3 queued"),
            "{out}"
        );
    }

    #[test]
    fn the_restart_note_counts_queued_turns() {
        assert_eq!(queued_restart_note(0), None);
        assert_eq!(
            queued_restart_note(1).unwrap(),
            "1 queued turn will wait and start in order after the restart."
        );
        assert_eq!(
            queued_restart_note(3).unwrap(),
            "3 queued turns will wait and start in order after the restart."
        );
    }

    #[test]
    fn retry_output_says_where_a_queued_turn_stands() {
        let outcome = RetryOutcome {
            stage: "coding".into(),
            resumed: false,
            adapter_session_id: None,
            fresh_reason: None,
            rewatched: false,
            branches: Vec::new(),
            queued: Some(2),
        };
        let out = retried("t1", &outcome);
        assert!(
            out.contains("It is queued, 2nd in line. See `choco task status t1`."),
            "{out}"
        );
        let started = RetryOutcome {
            queued: None,
            ..outcome
        };
        assert!(!retried("t1", &started).contains("queued"));
    }

    #[test]
    fn retry_output_marks_queued_branches() {
        let outcome = RetryOutcome {
            stage: "panel".into(),
            resumed: false,
            adapter_session_id: None,
            fresh_reason: None,
            rewatched: false,
            branches: vec![
                chocofactory_core::models::RetriedBranch {
                    branch: "a".into(),
                    resumed: false,
                    adapter_session_id: None,
                    fresh_reason: None,
                    queued: Some(1),
                },
                chocofactory_core::models::RetriedBranch {
                    branch: "b".into(),
                    resumed: false,
                    adapter_session_id: None,
                    fresh_reason: None,
                    queued: None,
                },
            ],
            queued: None,
        };
        let out = retried("t1", &outcome);
        assert!(
            out.contains("a: from scratch, in a fresh session. Queued, 1st in line."),
            "{out}"
        );
        assert!(
            !out.contains("b: from scratch, in a fresh session. Queued"),
            "{out}"
        );
    }

    fn event(event_type: EventType, payload: Value) -> Event {
        Event {
            id: "e".into(),
            task_id: "t".into(),
            session_id: None,
            event_type,
            payload,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn queue_events_are_one_readable_line_each() {
        let queued = event_summary(&event(
            EventType::TurnQueued,
            json!({"stage": "coding", "group": null, "entry": null, "pool": "server",
                   "limit": 2, "running": 2, "position": 3}),
        ));
        assert_eq!(queued, "coding  queued, 3rd in line (server, limit 2)");
        let unlimited = event_summary(&event(
            EventType::TurnQueued,
            json!({"stage": "coding", "pool": "server", "limit": null, "position": 1}),
        ));
        assert!(unlimited.contains("no limit"), "{unlimited}");
        let dequeued = event_summary(&event(
            EventType::TurnDequeued,
            json!({"stage": "three", "group": "panel", "waited_ms": 125_000, "session_id": "s"}),
        ));
        assert_eq!(
            dequeued,
            "panel › three  started after waiting 2m5s in the queue"
        );
        let withdrawn = event_summary(&event(
            EventType::TurnWithdrawn,
            json!({"stage": "coding", "group": null, "reason": "retry"}),
        ));
        assert_eq!(withdrawn, "coding  left the queue without starting: retry");
    }
}

/// `render::tests::sample_status` for the sibling test module.
#[cfg(test)]
pub(crate) fn tests_support_status() -> chocofactory_core::models::ServerStatus {
    tests::sample_status_pub()
}
