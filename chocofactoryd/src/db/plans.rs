//! Plans and their steps (`plans`, `plan_steps`). A plan's two controls, the
//! planner and the follower, are rows of `plan_steps` under [`PLANNER_ID`]
//! and [`FOLLOWER_ID`]; every other row is a worker.
//!
//! Every write is one transaction whose first statement is a write, so it
//! holds SQLite's writer lock before it reads anything it decides on.
//!
//! A step is claimed for a launch before anything is asked of the terminal:
//! [`claim`] takes a pending step, and [`recovery_claim`] a lost agent's step,
//! as [`recoverable`] saw it. Each commits the row as `starting`, and
//! [`record_launch`] records what was learnt of that launch.

use std::collections::HashMap;
use std::fmt;

use chocofactory_core::duration::parse_duration;
use chocofactory_core::plans::{
    CreatePlan, FOLLOWER_ID, PLANNER_ID, PlanContact, PlanDetail, PlanState, PlanStep, PlanSummary,
    ReplacePending, ReportBlocked, ReportDone, ReportProgress, StepReadiness, StepSpec, StepState,
};
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::types::Json;
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use uuid::Uuid;

use crate::plans::config::{ConfigError, SelectedRole};
use crate::plans::dispatch::Stop;
use crate::plans::{PlanError, is_https_url, validate_pending};

/// The `position` of each control; workers start at 0.
const PLANNER_POSITION: i64 = -2;
const FOLLOWER_POSITION: i64 = -1;

/// The role and CLI a control conversation was resolved to.
pub struct ControlAssignment<'a> {
    pub role: &'a str,
    pub cli: &'a str,
}

impl ControlAssignment<'_> {
    fn spec(&self, id: &str) -> StepSpec {
        StepSpec {
            id: id.to_string(),
            role: self.role.to_string(),
            cli: Some(self.cli.to_string()),
            brief: String::new(),
            needs: Vec::new(),
            delay: None,
            ticket_url: None,
        }
    }
}

/// Why a plan was not created or changed.
#[derive(Debug)]
pub enum StoreError {
    MissingPlan,
    StaleRevision,
    FinishedPlan,
    CancelledPlan,
    BlankReport,
    MissingStep,
    /// The step is a control, isn't started and unfinished, or has another
    /// session.
    ReportNotAccepted,
    /// A report of a ready mark for a step that has no pull request.
    ReadyWithoutPullRequest,
    /// A reported link that is not an `https` URL; `option` is what gave it.
    InvalidProgressUrl {
        option: &'static str,
    },
    /// A claim of a step that is not pending.
    NotPending,
    /// A claim of a pending step that can't start yet, and why.
    NotReady(StepReadiness),
    /// A claim whose role could not be resolved.
    Config(ConfigError),
    /// A reopen of a step that is neither running nor blocked.
    NotReopenable,
    /// A retry of a step that is not blocked.
    NotBlocked,
    /// A recovery of a step, or a plan, that is no longer as it was inspected.
    StepChanged,
    /// A recovery that shutdown overtook.
    Stopping,
    InvalidGraph(PlanError),
    Database(sqlx::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::MissingPlan => f.write_str("no such plan"),
            StoreError::StaleRevision => f.write_str("plan changed; read status and apply again"),
            StoreError::FinishedPlan => f.write_str("the plan is finished"),
            StoreError::CancelledPlan => f.write_str("the plan is cancelled"),
            StoreError::BlankReport => f.write_str("report text must not be blank"),
            StoreError::MissingStep => f.write_str("no such step"),
            StoreError::ReportNotAccepted => {
                f.write_str("the step cannot accept a report for this session")
            }
            StoreError::ReadyWithoutPullRequest => {
                f.write_str("the step has no pull request: add --pr URL to mark it ready")
            }
            StoreError::InvalidProgressUrl { option } => write!(f, "{option} needs an https URL"),
            StoreError::NotPending => f.write_str("the step is not pending"),
            StoreError::NotReady(StepReadiness::Ready) => f.write_str("the step is not ready"),
            StoreError::NotReady(held) => held.fmt(f),
            StoreError::Config(err) => err.fmt(f),
            StoreError::NotReopenable => f.write_str("the step is not running or blocked"),
            StoreError::NotBlocked => f.write_str("the step is not blocked"),
            StoreError::StepChanged => f.write_str("the step changed; read status and try again"),
            StoreError::Stopping => {
                f.write_str("the daemon is stopping; read status after it starts again")
            }
            StoreError::InvalidGraph(err) => err.fmt(f),
            StoreError::Database(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StoreError::Config(err) => Some(err),
            StoreError::InvalidGraph(err) => Some(err),
            StoreError::Database(err) => Some(err),
            _ => None,
        }
    }
}

impl From<PlanError> for StoreError {
    fn from(err: PlanError) -> Self {
        StoreError::InvalidGraph(err)
    }
}

impl From<sqlx::Error> for StoreError {
    fn from(err: sqlx::Error) -> Self {
        StoreError::Database(err)
    }
}

macro_rules! summary_columns {
    () => {
        "id, project_id, title, paused, cancelled, revision, created_at"
    };
}

/// The columns of `plans` that a summary is made from. A listing keeps no
/// others: a prompt can be large.
#[derive(FromRow)]
struct SummaryRow {
    id: String,
    project_id: String,
    title: String,
    paused: bool,
    cancelled: bool,
    revision: i64,
    created_at: DateTime<Utc>,
}

#[derive(FromRow)]
struct PlanRow {
    #[sqlx(flatten)]
    header: SummaryRow,
    prompt: String,
    ticket: Option<String>,
    space_id: String,
    cwd: String,
}

impl SummaryRow {
    /// The one derivation of a plan's state, from its flags and its workers.
    fn summary(
        &self,
        has_workers: bool,
        has_unfinished: bool,
        blocked_workers: i64,
    ) -> PlanSummary {
        let state = if self.cancelled {
            PlanState::Cancelled
        } else if !has_workers {
            PlanState::Planning
        } else if !has_unfinished {
            PlanState::Done
        } else if self.paused {
            PlanState::Paused
        } else {
            PlanState::Active
        };
        PlanSummary {
            id: self.id.clone(),
            project_id: self.project_id.clone(),
            title: self.title.clone(),
            state,
            paused: self.paused,
            blocked_workers,
            revision: self.revision,
            created_at: self.created_at,
        }
    }
}

#[derive(Debug, FromRow)]
pub struct StepRow {
    pub(crate) id: String,
    position: i64,
    pub(crate) role: String,
    pub(crate) cli: Option<String>,
    brief: String,
    needs: Json<Vec<String>>,
    delay: Option<String>,
    ticket_url: Option<String>,
    pr_url: Option<String>,
    ready: bool,
    state: Json<StepState>,
    result: Option<String>,
    reason: Option<String>,
    finished_at: Option<DateTime<Utc>>,
    pub(crate) session_id: Option<String>,
    pub(crate) terminal: Option<String>,
    launch_error: Option<String>,
    /// When a launch of this row first succeeded.
    first_opened_at: Option<DateTime<Utc>>,
    /// The stored base command, as its JSON text.
    pub(crate) argv: Option<String>,
}

impl StepRow {
    fn is_worker(&self) -> bool {
        self.id != PLANNER_ID && self.id != FOLLOWER_ID
    }

    fn spec(&self) -> StepSpec {
        StepSpec {
            id: self.id.clone(),
            role: self.role.clone(),
            cli: self.cli.clone(),
            brief: self.brief.clone(),
            needs: self.needs.0.clone(),
            delay: self.delay.clone(),
            ticket_url: self.ticket_url.clone(),
        }
    }

    fn step(&self) -> PlanStep {
        PlanStep {
            spec: self.spec(),
            state: self.state.0,
            session: self.session_id.clone(),
            terminal: self.terminal.clone(),
            result: self.result.clone(),
            reason: self.reason.clone(),
            launch_error: self.launch_error.clone(),
            finished_at: self.finished_at,
            pr_url: self.pr_url.clone(),
            ready: self.ready,
            readiness: None,
        }
    }

    fn contact(&self) -> Result<PlanContact, sqlx::Error> {
        let cli = self.cli.clone().ok_or_else(|| {
            sqlx::Error::Decode(format!("plan control {} has no cli", self.id).into())
        })?;
        Ok(PlanContact {
            id: self.id.clone(),
            role: self.role.clone(),
            cli,
            state: self.state.0,
            session: self.session_id.clone(),
            terminal: self.terminal.clone(),
            reason: self.reason.clone(),
            launch_error: self.launch_error.clone(),
        })
    }
}

/// A plan's header and all its rows, in `(position, id)` order.
struct Plan {
    row: PlanRow,
    steps: Vec<StepRow>,
}

impl Plan {
    fn summary(&self) -> PlanSummary {
        let workers = self.steps.iter().filter(|step| step.is_worker());
        let has_workers = workers.clone().next().is_some();
        let has_unfinished = workers.clone().any(|step| step.state.0 != StepState::Done);
        let blocked = workers.filter(|step| step.state.0 == StepState::Blocked);
        let blocked = blocked.count() as i64;
        self.row
            .header
            .summary(has_workers, has_unfinished, blocked)
    }

    fn workers(&self) -> WorkerIndex<'_> {
        let workers = self.steps.iter().filter(|step| step.is_worker());
        workers
            .map(|row| (row.id.as_str(), (row.state.0, row.finished_at)))
            .collect()
    }

    /// The contact that workers still wait for: the follower, or the planner
    /// where there is no follower, if it has never been opened successfully.
    /// It need not be open now.
    fn unopened_contact(&self) -> Option<&str> {
        let row = |id| self.steps.iter().find(|step| step.id == id);
        let contact = row(FOLLOWER_ID).or_else(|| row(PLANNER_ID))?;
        contact
            .first_opened_at
            .is_none()
            .then_some(contact.id.as_str())
    }

    fn detail(self, now: DateTime<Utc>) -> Result<PlanDetail, sqlx::Error> {
        let summary = self.summary();
        let contact = |id| {
            let row = self.steps.iter().find(|step| step.id == id);
            row.map(StepRow::contact).transpose()
        };
        let planner = contact(PLANNER_ID)?.ok_or_else(|| {
            sqlx::Error::Decode(format!("plan {} has no planner", self.row.header.id).into())
        })?;
        let follower = contact(FOLLOWER_ID)?;
        let index = self.workers();
        let unopened = self.unopened_contact();
        let header = &self.row.header;
        let workers = self.steps.iter().filter(|step| step.is_worker());
        let steps = workers.map(|row| {
            let mut step = row.step();
            if step.state == StepState::Pending {
                let (paused, cancelled) = (header.paused, header.cancelled);
                let held = readiness(&step.spec, &index, paused, cancelled, unopened, now);
                step.readiness = Some(held);
            }
            step
        });
        let steps = steps.collect();
        Ok(PlanDetail {
            summary,
            steps,
            planner,
            follower,
            prompt: self.row.prompt,
            ticket: self.row.ticket,
            space_id: self.row.space_id,
            cwd: self.row.cwd,
        })
    }
}

/// Each worker's state and finish time, by its ID. Controls aren't in it.
pub type WorkerIndex<'a> = HashMap<&'a str, (StepState, Option<DateTime<Utc>>)>;

/// Whether the worker `spec` can start at `now`, given its plan's flags and
/// workers and the contact it still waits for, if any. The worker's own state
/// is the caller's to check.
pub fn readiness(
    spec: &StepSpec,
    workers: &WorkerIndex,
    paused: bool,
    cancelled: bool,
    unopened_contact: Option<&str>,
    now: DateTime<Utc>,
) -> StepReadiness {
    if cancelled {
        return StepReadiness::Cancelled;
    }
    if paused {
        return StepReadiness::Paused;
    }
    if let Some(id) = unopened_contact {
        return StepReadiness::Contact { id: id.to_string() };
    }
    let done = |id: &String| {
        let worker = workers.get(id.as_str());
        worker.is_some_and(|&(state, _)| state == StepState::Done)
    };
    let unmet: Vec<String> = spec.needs.iter().filter(|id| !done(id)).cloned().collect();
    if !unmet.is_empty() {
        return StepReadiness::Needs { ids: unmet };
    }
    let Some(delay) = &spec.delay else {
        return StepReadiness::Ready;
    };
    match due_at(&spec.needs, delay, workers) {
        None => StepReadiness::UnusableDueTime,
        Some(due_at) if now < due_at => StepReadiness::Delay { due_at },
        Some(_) => StepReadiness::Ready,
    }
}

/// `delay` after the latest finish of `needs`, or `None` if that is no instant:
/// there is no needed step, one has no finish time, or the delay can't be read
/// or added.
fn due_at(needs: &[String], delay: &str, workers: &WorkerIndex) -> Option<DateTime<Utc>> {
    let finished = needs.iter().map(|id| workers.get(id.as_str())?.1);
    let latest = finished.collect::<Option<Vec<_>>>()?.into_iter().max()?;
    let delay = TimeDelta::from_std(parse_duration(delay).ok()?).ok()?;
    latest.checked_add_signed(delay)
}

/// Reads one plan on `conn`, which must be in a transaction for the header and
/// the rows to be of the same moment.
async fn load(conn: &mut SqliteConnection, plan_id: &str) -> Result<Option<Plan>, sqlx::Error> {
    let row = sqlx::query_as::<_, PlanRow>(concat!(
        "SELECT ",
        summary_columns!(),
        ", prompt, ticket, space_id, cwd FROM plans WHERE id = ?"
    ))
    .bind(plan_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let steps = sqlx::query_as::<_, StepRow>(
        "SELECT id, position, role, cli, brief, needs, delay, ticket_url, pr_url, ready, \
         json_quote(state) AS state, result, reason, finished_at, session_id, terminal, \
         launch_error, first_opened_at, argv \
         FROM plan_steps WHERE plan_id = ? ORDER BY position, id",
    )
    .bind(plan_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Some(Plan { row, steps }))
}

/// A mutation's own view of the plan it wrote, read before it commits.
async fn written(
    conn: &mut SqliteConnection,
    plan_id: &str,
    now: DateTime<Utc>,
) -> Result<PlanDetail, sqlx::Error> {
    let plan = load(conn, plan_id).await?;
    plan.ok_or(sqlx::Error::RowNotFound)?.detail(now)
}

async fn insert_pending(
    conn: &mut SqliteConnection,
    plan_id: &str,
    position: i64,
    step: &StepSpec,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO plan_steps \
         (plan_id, id, position, role, cli, brief, needs, delay, ticket_url, state) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending')",
    )
    .bind(plan_id)
    .bind(&step.id)
    .bind(position)
    .bind(&step.role)
    .bind(&step.cli)
    .bind(&step.brief)
    .bind(Json(&step.needs))
    .bind(&step.delay)
    .bind(&step.ticket_url)
    .execute(conn)
    .await?;
    Ok(())
}

/// Stores a new plan with its pending planner. The caller has resolved
/// `space_id`, `cwd` and `planner`, so `input`'s `space`, `role` and `cli` are
/// not read.
pub async fn create(
    pool: &SqlitePool,
    input: &CreatePlan,
    space_id: &str,
    cwd: &str,
    planner: ControlAssignment<'_>,
) -> Result<PlanDetail, StoreError> {
    let id = Uuid::new_v4().to_string();
    let mut tx = pool.begin().await?;
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO plans (id, project_id, title, prompt, ticket, space_id, cwd, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&input.project_id)
    .bind(&input.title)
    .bind(&input.prompt)
    .bind(&input.ticket)
    .bind(space_id)
    .bind(cwd)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    insert_pending(&mut tx, &id, PLANNER_POSITION, &planner.spec(PLANNER_ID)).await?;
    let detail = written(&mut tx, &id, now).await?;
    tx.commit().await?;
    Ok(detail)
}

/// A project's plans, oldest first.
pub async fn list(pool: &SqlitePool, project_id: &str) -> Result<Vec<PlanSummary>, sqlx::Error> {
    #[derive(FromRow)]
    struct Listed {
        #[sqlx(flatten)]
        row: SummaryRow,
        has_workers: bool,
        has_unfinished: bool,
        blocked_workers: i64,
    }
    let plans = sqlx::query_as::<_, Listed>(concat!(
        "SELECT ",
        summary_columns!(),
        ", EXISTS (SELECT 1 FROM plan_steps s WHERE s.plan_id = plans.id \
         AND s.id NOT IN (?1, ?2)) AS has_workers, \
         EXISTS (SELECT 1 FROM plan_steps s WHERE s.plan_id = plans.id \
         AND s.id NOT IN (?1, ?2) AND s.state != 'done') AS has_unfinished, \
         (SELECT count(*) FROM plan_steps s WHERE s.plan_id = plans.id \
         AND s.id NOT IN (?1, ?2) AND s.state = 'blocked') AS blocked_workers \
         FROM plans WHERE project_id = ?3 ORDER BY created_at, id"
    ))
    .bind(PLANNER_ID)
    .bind(FOLLOWER_ID)
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(plans
        .iter()
        .map(|plan| {
            let (has, unfinished) = (plan.has_workers, plan.has_unfinished);
            plan.row.summary(has, unfinished, plan.blocked_workers)
        })
        .collect())
}

/// One plan in full, or `None` if there is no such plan.
pub async fn detail(pool: &SqlitePool, plan_id: &str) -> Result<Option<PlanDetail>, sqlx::Error> {
    detail_at(pool, plan_id, Utc::now()).await
}

/// [`detail`], with its pending steps' readiness as of `now`.
pub async fn detail_at(
    pool: &SqlitePool,
    plan_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<PlanDetail>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let plan = load(&mut tx, plan_id).await?;
    tx.commit().await?;
    plan.map(|plan| plan.detail(now)).transpose()
}

/// Replaces every pending worker with `input.pending`, if the plan is still at
/// `input.revision`. Started workers and both controls are left as they are; a
/// follower is added once the plan has more than one worker.
pub async fn replace_pending(
    pool: &SqlitePool,
    plan_id: &str,
    input: &ReplacePending,
    follower: ControlAssignment<'_>,
    role_clis: impl Fn(&str) -> Option<Vec<String>>,
) -> Result<PlanDetail, StoreError> {
    let mut tx = pool.begin().await?;
    // The first statement, so the deferred BEGIN takes the writer lock here and
    // everything read below stays true until the commit.
    let matched =
        sqlx::query("UPDATE plans SET revision = revision + 1 WHERE id = ? AND revision = ?")
            .bind(plan_id)
            .bind(input.revision)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    if matched == 0 {
        let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM plans WHERE id = ?)")
            .bind(plan_id)
            .fetch_one(&mut *tx)
            .await?;
        return Err(if exists {
            StoreError::StaleRevision
        } else {
            StoreError::MissingPlan
        });
    }

    let plan = load(&mut tx, plan_id).await?;
    let plan = plan.ok_or(sqlx::Error::RowNotFound)?;
    match plan.summary().state {
        PlanState::Cancelled => return Err(StoreError::CancelledPlan),
        PlanState::Done => return Err(StoreError::FinishedPlan),
        PlanState::Planning | PlanState::Active | PlanState::Paused => {}
    }
    let retained: Vec<&StepRow> = plan
        .steps
        .iter()
        .filter(|step| step.is_worker() && step.state.0 != StepState::Pending)
        .collect();
    let specs: Vec<StepSpec> = retained.iter().map(|step| step.spec()).collect();
    validate_pending(&specs, &input.pending, role_clis)?;

    sqlx::query(
        "DELETE FROM plan_steps WHERE plan_id = ? AND state = 'pending' AND id NOT IN (?, ?)",
    )
    .bind(plan_id)
    .bind(PLANNER_ID)
    .bind(FOLLOWER_ID)
    .execute(&mut *tx)
    .await?;
    let last = retained.iter().map(|step| step.position).max();
    let first = last.map_or(0, |last| last + 1);
    for (position, step) in (first..).zip(&input.pending) {
        insert_pending(&mut tx, plan_id, position, step).await?;
    }
    let has_follower = plan.steps.iter().any(|step| step.id == FOLLOWER_ID);
    if retained.len() + input.pending.len() > 1 && !has_follower {
        let follower = follower.spec(FOLLOWER_ID);
        insert_pending(&mut tx, plan_id, FOLLOWER_POSITION, &follower).await?;
    }
    let detail = written(&mut tx, plan_id, Utc::now()).await?;
    tx.commit().await?;
    Ok(detail)
}

/// Which row a report may change: the worker `?2` of plan `?1`, not a control
/// (`?3`, `?4`), that has the session `?5` and unfinished work, in a plan that
/// isn't cancelled. No terminal or receipt is needed, and a pause doesn't stop
/// it.
macro_rules! reportable {
    () => {
        "plan_id = ?1 AND id = ?2 AND id NOT IN (?3, ?4) \
         AND session_id = ?5 AND state IN ('starting', 'running', 'blocked') \
         AND EXISTS (SELECT 1 FROM plans WHERE plans.id = ?1 AND NOT plans.cancelled)"
    };
}

/// The write of a report that finishes or blocks a step: `$set`, where the row
/// is [`reportable`].
macro_rules! report_update {
    ($set:literal) => {
        concat!(
            "UPDATE plan_steps SET ",
            $set,
            ", launch_error = NULL WHERE ",
            reportable!()
        )
    };
}

/// Records that the step's current session finished its work at `now`.
pub async fn report_done(
    pool: &SqlitePool,
    plan_id: &str,
    step_id: &str,
    input: &ReportDone,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let update = report_update!("state = 'done', result = ?6, reason = NULL, finished_at = ?7");
    let (session, text) = (&input.session, &input.result);
    report(pool, plan_id, step_id, update, session, text, Some(now)).await?;
    Ok(())
}

/// Records that the step's current session can't go on. Returns whether this
/// report is what blocked the step; a repeat returns false, but still stores
/// its reason, clears any launch error and raises the plan's revision.
pub async fn report_blocked(
    pool: &SqlitePool,
    plan_id: &str,
    step_id: &str,
    input: &ReportBlocked,
) -> Result<bool, StoreError> {
    let update = report_update!("state = 'blocked', reason = ?6, ready = 0");
    let (session, text) = (&input.session, &input.reason);
    report(pool, plan_id, step_id, update, session, text, None).await
}

/// Runs a [`report_update`] with `text` and, for a finished step, its time,
/// and counts it in the plan's revision. For a report without a finish time,
/// which is a block, returns whether the step was not blocked before; for any
/// other it returns true.
async fn report(
    pool: &SqlitePool,
    plan_id: &str,
    step_id: &str,
    update: &'static str,
    session: &str,
    text: &str,
    finished_at: Option<DateTime<Utc>>,
) -> Result<bool, StoreError> {
    if text.trim().is_empty() {
        return Err(StoreError::BlankReport);
    }
    let blocking = finished_at.is_none();
    let mut update = sqlx::query(update)
        .bind(plan_id)
        .bind(step_id)
        .bind(PLANNER_ID)
        .bind(FOLLOWER_ID)
        .bind(session)
        .bind(text);
    if let Some(finished_at) = finished_at {
        update = update.bind(finished_at);
    }
    let mut tx = pool.begin().await?;
    let mut was_blocked = false;
    if blocking {
        // A block has to know the state it replaces, so it takes the writer
        // lock first, with a write that matches nothing: the state read here
        // is then the one the update below changes.
        sqlx::query("UPDATE plans SET revision = revision WHERE 0")
            .execute(&mut *tx)
            .await?;
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM plan_steps WHERE plan_id = ? AND id = ?")
                .bind(plan_id)
                .bind(step_id)
                .fetch_optional(&mut *tx)
                .await?;
        was_blocked = state.as_deref() == Some("blocked");
    }
    // For a finished step the first statement, as in `replace_pending`.
    let matched = update.execute(&mut *tx).await?.rows_affected();
    if matched == 0 {
        return Err(refused_report(&mut tx, plan_id, step_id).await?);
    }
    bump_revision(&mut tx, plan_id).await?;
    tx.commit().await?;
    Ok(!was_blocked)
}

/// Why a report's write matched no row, read on the writer's own connection: the
/// plan is missing or cancelled, the step is missing, or else the step doesn't
/// accept the report.
async fn refused_report(
    conn: &mut SqliteConnection,
    plan_id: &str,
    step_id: &str,
) -> Result<StoreError, sqlx::Error> {
    let found: Option<(bool, bool)> = sqlx::query_as(
        "SELECT p.cancelled, s.id IS NOT NULL FROM plans p \
         LEFT JOIN plan_steps s ON s.plan_id = p.id AND s.id = ?2 WHERE p.id = ?1",
    )
    .bind(plan_id)
    .bind(step_id)
    .fetch_optional(conn)
    .await?;
    Ok(match found {
        None => StoreError::MissingPlan,
        Some((true, _)) => StoreError::CancelledPlan,
        Some((false, false)) => StoreError::MissingStep,
        Some((false, true)) => StoreError::ReportNotAccepted,
    })
}

/// Records what the step's current session says of its ticket and pull request.
/// It finishes and blocks nothing: the step's state, result, reason, finish
/// time and launch error are left as they are.
///
/// A field left out keeps its stored value, with one exception: a ready mark
/// that the report doesn't give is cleared by a pull request other than the
/// stored one. Saying ready needs a pull request, reported or stored.
pub async fn report_progress(
    pool: &SqlitePool,
    plan_id: &str,
    step_id: &str,
    input: &ReportProgress,
) -> Result<(), StoreError> {
    for (option, url) in [("--pr", &input.pr_url), ("--ticket", &input.ticket_url)] {
        if url.as_deref().is_some_and(|url| !is_https_url(url)) {
            return Err(StoreError::InvalidProgressUrl { option });
        }
    }
    let mut tx = pool.begin().await?;
    // The first statement, as in `replace_pending`. Every right-hand side reads
    // the row as it was before this write.
    let matched = sqlx::query(concat!(
        "UPDATE plan_steps SET ticket_url = COALESCE(?8, ticket_url), \
         pr_url = COALESCE(?6, pr_url), \
         ready = COALESCE(?7, CASE WHEN ?6 IS NOT NULL AND ?6 IS NOT pr_url THEN 0 \
         ELSE ready END) \
         WHERE (?7 IS NOT TRUE OR COALESCE(?6, pr_url) IS NOT NULL) AND ",
        reportable!()
    ))
    .bind(plan_id)
    .bind(step_id)
    .bind(PLANNER_ID)
    .bind(FOLLOWER_ID)
    .bind(&input.session)
    .bind(&input.pr_url)
    .bind(input.ready)
    .bind(&input.ticket_url)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if matched == 0 {
        // An eligible row was left out only for want of a pull request.
        let eligible: bool = sqlx::query_scalar(concat!(
            "SELECT EXISTS (SELECT 1 FROM plan_steps WHERE ",
            reportable!(),
            ")"
        ))
        .bind(plan_id)
        .bind(step_id)
        .bind(PLANNER_ID)
        .bind(FOLLOWER_ID)
        .bind(&input.session)
        .fetch_one(&mut *tx)
        .await?;
        return Err(if eligible {
            StoreError::ReadyWithoutPullRequest
        } else {
            refused_report(&mut tx, plan_id, step_id).await?
        });
    }
    bump_revision(&mut tx, plan_id).await?;
    tx.commit().await?;
    Ok(())
}

/// Counts a change to a plan's rows.
async fn bump_revision(conn: &mut SqliteConnection, plan_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE plans SET revision = revision + 1 WHERE id = ?")
        .bind(plan_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// A committed claim of one step: the authority to open one tab for it. Only
/// [`claim`] and [`recovery_claim`] make one, and a launch uses it up.
pub struct Claim<'a> {
    detail: PlanDetail,
    step_id: String,
    session: String,
    role: SelectedRole<'a>,
}

impl<'a> Claim<'a> {
    /// The plan as the claim wrote it.
    pub fn detail(&self) -> &PlanDetail {
        &self.detail
    }

    pub fn step_id(&self) -> &str {
        &self.step_id
    }

    /// The new session ID the step was claimed for.
    pub fn session(&self) -> &str {
        &self.session
    }

    pub fn role(&self) -> &SelectedRole<'a> {
        &self.role
    }
}

/// Takes the pending step `step_id`, a worker or a control, for one launch: it
/// becomes `starting` with a new session, and the CLI and command that
/// `resolve` gives for its current role and CLI are stored with it. `resolve`
/// runs inside the transaction, only for a step that can start at `now`.
///
/// A dropped call may or may not have committed. A claim that did has opened
/// nothing, and leaves a `starting` row for [`crate::plans::launch::reconcile`].
pub async fn claim<'a>(
    pool: &SqlitePool,
    plan_id: &str,
    step_id: &str,
    now: DateTime<Utc>,
    resolve: impl FnOnce(&str, Option<&str>) -> Result<SelectedRole<'a>, ConfigError>,
) -> Result<Claim<'a>, StoreError> {
    let session = Uuid::new_v4().to_string();
    let mut tx = pool.begin().await?;
    // The first statement, as in `replace_pending`.
    let matched = sqlx::query(
        "UPDATE plan_steps SET state = 'starting', session_id = ? \
         WHERE plan_id = ? AND id = ? AND state = 'pending'",
    )
    .bind(&session)
    .bind(plan_id)
    .bind(step_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if matched == 0 {
        let step_exists: Option<bool> = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM plan_steps s WHERE s.plan_id = p.id AND s.id = ?2) \
             FROM plans p WHERE p.id = ?1",
        )
        .bind(plan_id)
        .bind(step_id)
        .fetch_optional(&mut *tx)
        .await?;
        return Err(match step_exists {
            None => StoreError::MissingPlan,
            Some(false) => StoreError::MissingStep,
            Some(true) => StoreError::NotPending,
        });
    }

    let plan = load(&mut tx, plan_id).await?;
    let plan = plan.ok_or(sqlx::Error::RowNotFound)?;
    if plan.summary().state == PlanState::Done {
        return Err(StoreError::FinishedPlan);
    }
    let step = plan.steps.iter().find(|step| step.id == step_id);
    let step = step.ok_or(sqlx::Error::RowNotFound)?;
    let (paused, cancelled) = (plan.row.header.paused, plan.row.header.cancelled);
    // A control is what workers wait for, so it waits for no contact.
    let unopened = step.is_worker().then(|| plan.unopened_contact()).flatten();
    let index = plan.workers();
    let held = readiness(&step.spec(), &index, paused, cancelled, unopened, now);
    if held != StepReadiness::Ready {
        return Err(StoreError::NotReady(held));
    }
    let role = resolve(&step.role, step.cli.as_deref()).map_err(StoreError::Config)?;
    sqlx::query("UPDATE plan_steps SET cli = ?, argv = ? WHERE plan_id = ? AND id = ?")
        .bind(role.cli)
        .bind(Json(&role.argv[..]))
        .bind(plan_id)
        .bind(step_id)
        .execute(&mut *tx)
        .await?;
    bump_revision(&mut tx, plan_id).await?;
    let detail = written(&mut tx, plan_id, now).await?;
    tx.commit().await?;
    Ok(Claim {
        detail,
        step_id: step_id.to_string(),
        session,
        role,
    })
}

/// How a claimed step's launch went, as far as could be told.
#[derive(Debug)]
pub enum LaunchOutcome {
    Running {
        address: String,
    },
    Blocked {
        /// `None`: no tab address is known.
        address: Option<String>,
        reason: String,
        launch_error: String,
    },
}

/// Records the outcome of the launch of `session`, on a row that still has that
/// session and is `starting`; a blocked outcome clears the ready mark. Where
/// the agent had already reported it done or blocked, only a missing tab address
/// is filled in, if the outcome has one. An outcome that matches no write
/// changes nothing and is not an error.
/// A pause or cancellation does not stop the record of what happened.
/// Returns whether the outcome changed the step to blocked. Filling an address
/// is not a new block.
pub async fn record_launch(
    pool: &SqlitePool,
    plan_id: &str,
    step_id: &str,
    session: &str,
    outcome: &LaunchOutcome,
) -> Result<bool, StoreError> {
    let mut tx = pool.begin().await?;
    let (state, address, reason, launch_error, opened_at) = match outcome {
        LaunchOutcome::Running { address } => {
            ("running", Some(address), None, None, Some(Utc::now()))
        }
        LaunchOutcome::Blocked {
            address,
            reason,
            launch_error,
        } => (
            "blocked",
            address.as_ref(),
            Some(reason),
            Some(launch_error),
            None,
        ),
    };
    // The first statement, as in `replace_pending`.
    let mut changed = sqlx::query(
        "UPDATE plan_steps SET state = ?4, terminal = ?5, reason = ?6, launch_error = ?7, \
         first_opened_at = COALESCE(first_opened_at, ?8), \
         ready = CASE WHEN ?4 = 'blocked' THEN 0 ELSE ready END \
         WHERE plan_id = ?1 AND id = ?2 AND session_id = ?3 AND state = 'starting'",
    )
    .bind(plan_id)
    .bind(step_id)
    .bind(session)
    .bind(state)
    .bind(address)
    .bind(reason)
    .bind(launch_error)
    .bind(opened_at)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let blocked = changed > 0 && matches!(outcome, LaunchOutcome::Blocked { .. });
    if changed == 0
        && let Some(address) = address
    {
        changed = sqlx::query(
            "UPDATE plan_steps SET terminal = ?4 \
             WHERE plan_id = ?1 AND id = ?2 AND session_id = ?3 \
             AND state IN ('blocked', 'done') AND terminal IS NULL",
        )
        .bind(plan_id)
        .bind(step_id)
        .bind(session)
        .bind(address)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    if changed > 0 {
        bump_revision(&mut tx, plan_id).await?;
    }
    tx.commit().await?;
    Ok(blocked)
}

/// A claimed step whose launch has no recorded outcome.
pub struct Start {
    pub plan_id: String,
    pub step_id: String,
    pub session: String,
    pub cli: String,
}

/// Every `starting` row of every plan, controls included, in plan and step ID
/// order. A row without a session or CLI is a decode error: it can't be looked
/// for, and it must not pass for a tab that isn't there.
pub async fn starting(pool: &SqlitePool) -> Result<Vec<Start>, sqlx::Error> {
    let rows: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT plan_id, id, session_id, cli FROM plan_steps WHERE state = 'starting' \
         ORDER BY plan_id, id",
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(plan_id, step_id, session, cli)| {
            let missing = |what| {
                let problem = format!("starting step {step_id} of plan {plan_id} has no {what}");
                sqlx::Error::Decode(problem.into())
            };
            let session = session.ok_or_else(|| missing("session"))?;
            let cli = cli.ok_or_else(|| missing("cli"))?;
            Ok(Start {
                plan_id,
                step_id,
                session,
                cli,
            })
        })
        .collect()
}

/// A pending row the dispatcher may try to claim.
#[derive(Debug, PartialEq, Eq, FromRow)]
pub struct Candidate {
    pub plan_id: String,
    #[sqlx(rename = "id")]
    pub step_id: String,
}

macro_rules! unfinished_plan {
    () => {
        "(NOT EXISTS (SELECT 1 FROM plan_steps w WHERE w.plan_id = p.id \
         AND w.id NOT IN (?1, ?2)) \
         OR EXISTS (SELECT 1 FROM plan_steps w WHERE w.plan_id = p.id \
         AND w.id NOT IN (?1, ?2) AND w.state != 'done'))"
    };
}

/// The way to recover a lost agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// The saved conversation, in a new tab.
    Reopen,
    /// A new agent.
    Retry,
}

/// The step `target` names, its `id` the row's own, if the plan and the step
/// allow `recovery`. It writes nothing: the claim decides again under the writer.
pub async fn recoverable(
    pool: &SqlitePool,
    plan_id: &str,
    target: &str,
    recovery: Recovery,
) -> Result<StepRow, StoreError> {
    let mut tx = pool.begin().await?;
    let plan = load(&mut tx, plan_id).await?;
    tx.commit().await?;
    let mut plan = plan.ok_or(StoreError::MissingPlan)?;
    let row = |id: &str| plan.steps.iter().position(|step| step.id == id);
    let planner = || row(PLANNER_ID).filter(|_| target == FOLLOWER_ID);
    let found = row(target).or_else(planner);
    let found = found.ok_or(StoreError::MissingStep)?;
    match plan.summary().state {
        PlanState::Cancelled => return Err(StoreError::CancelledPlan),
        PlanState::Done => return Err(StoreError::FinishedPlan),
        PlanState::Planning | PlanState::Active | PlanState::Paused => {}
    }
    let step = plan.steps.swap_remove(found);
    match (recovery, step.state.0) {
        (Recovery::Reopen, StepState::Running | StepState::Blocked)
        | (Recovery::Retry, StepState::Blocked) => Ok(step),
        (Recovery::Reopen, _) => Err(StoreError::NotReopenable),
        (Recovery::Retry, _) => Err(StoreError::NotBlocked),
    }
}

/// The one write of a recovery: claims the step `seen` for one launch of
/// `session` with `role`'s CLI and command. It becomes `starting` if its state,
/// session and saved address are still those seen and its plan is neither
/// cancelled nor finished. Another step's change doesn't count. A new session
/// clears the ready mark; a reopened one keeps it.
///
/// The look at `stop`, with the writer held, is where a recovery is admitted: a
/// stop asked for by then refuses it, and one asked for later lets it go on for
/// the shutdown grace.
pub async fn recovery_claim<'a>(
    pool: &SqlitePool,
    plan_id: &str,
    seen: &StepRow,
    session: String,
    role: SelectedRole<'a>,
    stop: &Stop,
) -> Result<Claim<'a>, StoreError> {
    let mut tx = pool.begin().await?;
    // The writer lock first, so that no wait for it follows the look at `stop`.
    sqlx::query("UPDATE plans SET revision = revision WHERE 0")
        .execute(&mut *tx)
        .await?;
    if stop.borrow().is_some() {
        return Err(StoreError::Stopping);
    }
    let matched = sqlx::query(concat!(
        "UPDATE plan_steps SET state = 'starting', session_id = ?8, cli = ?9, argv = ?10, \
         terminal = NULL, reason = NULL, launch_error = NULL, \
         ready = CASE WHEN session_id IS ?8 THEN ready ELSE 0 END \
         WHERE plan_id = ?3 AND id = ?4 AND json_quote(state) = ?5 \
         AND session_id IS ?6 AND terminal IS ?7 \
         AND EXISTS (SELECT 1 FROM plans p WHERE p.id = ?3 AND NOT p.cancelled AND ",
        unfinished_plan!(),
        ")"
    ))
    .bind(PLANNER_ID)
    .bind(FOLLOWER_ID)
    .bind(plan_id)
    .bind(&seen.id)
    .bind(Json(seen.state.0))
    .bind(&seen.session_id)
    .bind(&seen.terminal)
    .bind(&session)
    .bind(role.cli)
    .bind(Json(&role.argv[..]))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if matched == 0 {
        return Err(StoreError::StepChanged);
    }
    bump_revision(&mut tx, plan_id).await?;
    let detail = written(&mut tx, plan_id, Utc::now()).await?;
    tx.commit().await?;
    Ok(Claim {
        detail,
        step_id: seen.id.clone(),
        session,
        role,
    })
}

/// Every pending row, controls included, of the plans that are not paused,
/// cancelled or finished: plans in `(created_at, id)` order, and each plan's
/// rows in `(position, id)` order. A snapshot for [`claim`] to decide on.
pub async fn pending(pool: &SqlitePool) -> Result<Vec<Candidate>, sqlx::Error> {
    sqlx::query_as(concat!(
        "SELECT s.plan_id, s.id FROM plan_steps s JOIN plans p ON p.id = s.plan_id \
         WHERE s.state = 'pending' AND NOT p.paused AND NOT p.cancelled AND ",
        unfinished_plan!(),
        " ORDER BY p.created_at, p.id, s.position, s.id"
    ))
    .bind(PLANNER_ID)
    .bind(FOLLOWER_ID)
    .fetch_all(pool)
    .await
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Tab {
    pub plan_id: String,
    pub step_id: String,
    pub session: String,
    pub address: String,
}

pub struct RunningTab {
    pub tab: Tab,
    pub cli: String,
}

pub async fn running_tabs(pool: &SqlitePool) -> Result<Vec<RunningTab>, sqlx::Error> {
    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "SELECT s.plan_id, s.id, s.session_id, s.terminal, s.cli \
         FROM plan_steps s JOIN plans p ON p.id = s.plan_id \
         WHERE s.state = 'running' AND NOT p.cancelled AND ",
        unfinished_plan!(),
        " AND (s.id != ?1 OR NOT EXISTS (SELECT 1 FROM plan_steps f \
         WHERE f.plan_id = p.id AND f.id = ?2)) \
         ORDER BY p.created_at, p.id, s.position, s.id"
    ))
    .bind(PLANNER_ID)
    .bind(FOLLOWER_ID)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(plan_id, step_id, session, address, cli)| {
            let missing = |column| sqlx::Error::ColumnDecode {
                index: format!("{plan_id}/{step_id}/{column}"),
                source: Box::new(sqlx::error::UnexpectedNullError),
            };
            let session = session.ok_or_else(|| missing("session_id"))?;
            let address = address.ok_or_else(|| missing("terminal"))?;
            let cli = cli.ok_or_else(|| missing("cli"))?;
            let tab = Tab {
                plan_id,
                step_id,
                session,
                address,
            };
            Ok(RunningTab { tab, cli })
        })
        .collect()
}

pub async fn block_lost(pool: &SqlitePool, tab: &Tab, reason: &str) -> Result<bool, StoreError> {
    let mut tx = pool.begin().await?;
    let matched = sqlx::query(
        "UPDATE plan_steps SET state = 'blocked', reason = ?5, ready = 0 \
         WHERE plan_id = ?1 AND id = ?2 AND state = 'running' \
         AND session_id = ?3 AND terminal = ?4 \
         AND EXISTS (SELECT 1 FROM plans WHERE plans.id = ?1 AND NOT plans.cancelled)",
    )
    .bind(&tab.plan_id)
    .bind(&tab.step_id)
    .bind(&tab.session)
    .bind(&tab.address)
    .bind(reason)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if matched > 0 {
        bump_revision(&mut tx, &tab.plan_id).await?;
    }
    tx.commit().await?;
    Ok(matched > 0)
}

pub async fn registration(
    pool: &SqlitePool,
    plan_id: &str,
) -> Result<(String, Option<String>), sqlx::Error> {
    sqlx::query_as(
        "SELECT p.cwd, r.repo_path FROM plans p \
         LEFT JOIN projects r ON r.id = p.project_id WHERE p.id = ?",
    )
    .bind(plan_id)
    .fetch_one(pool)
    .await
}

/// The write of a change to an unfinished plan's flags: `$set`, refused once
/// the plan is cancelled or all of its workers are done.
macro_rules! lifecycle_update {
    ($set:literal) => {
        concat!(
            "UPDATE plans SET ",
            $set,
            ", revision = revision + 1 WHERE id = ?1 AND NOT cancelled \
             AND (NOT EXISTS (SELECT 1 FROM plan_steps s WHERE s.plan_id = ?1 \
             AND s.id NOT IN (?2, ?3)) \
             OR EXISTS (SELECT 1 FROM plan_steps s WHERE s.plan_id = ?1 \
             AND s.id NOT IN (?2, ?3) AND s.state != 'done'))"
        )
    };
}

/// Holds an unfinished plan's automatic starts. Reports and edits go on.
pub async fn pause(pool: &SqlitePool, plan_id: &str) -> Result<(), StoreError> {
    change_flags(pool, plan_id, lifecycle_update!("paused = 1")).await
}

/// Ends a pause.
pub async fn resume(pool: &SqlitePool, plan_id: &str) -> Result<(), StoreError> {
    change_flags(pool, plan_id, lifecycle_update!("paused = 0")).await
}

/// Ends an unfinished plan for good, keeping its history.
pub async fn cancel(pool: &SqlitePool, plan_id: &str) -> Result<(), StoreError> {
    change_flags(pool, plan_id, lifecycle_update!("cancelled = 1")).await
}

async fn change_flags(
    pool: &SqlitePool,
    plan_id: &str,
    update: &'static str,
) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    let matched = sqlx::query(update)
        .bind(plan_id)
        .bind(PLANNER_ID)
        .bind(FOLLOWER_ID)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if matched == 0 {
        let cancelled: Option<bool> =
            sqlx::query_scalar("SELECT cancelled FROM plans WHERE id = ?")
                .bind(plan_id)
                .fetch_optional(&mut *tx)
                .await?;
        return Err(match cancelled {
            None => StoreError::MissingPlan,
            Some(true) => StoreError::CancelledPlan,
            Some(false) => StoreError::FinishedPlan,
        });
    }
    tx.commit().await?;
    Ok(())
}

/// Whether the project has any plan, whatever its state.
pub async fn has_for_project(pool: &SqlitePool, project_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM plans WHERE project_id = ?)")
        .bind(project_id)
        .fetch_one(pool)
        .await
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use serde_json::{Value, json};
    use sqlx::error::DatabaseError;

    use super::*;
    use crate::db::{connect, connect_in_memory, projects};

    const PLANNER: ControlAssignment<'static> = ControlAssignment {
        role: "planner-role",
        cli: "claude",
    };
    const FOLLOWER: ControlAssignment<'static> = ControlAssignment {
        role: "follower-role",
        cli: "omp",
    };

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn role_clis(role: &str) -> Option<Vec<String>> {
        match role {
            "writer" => Some(vec!["claude".into()]),
            "reviewer" => Some(vec!["claude".into(), "omp".into()]),
            _ => None,
        }
    }

    fn input(project_id: &str) -> CreatePlan {
        CreatePlan {
            project_id: project_id.into(),
            space: "space-as-typed".into(),
            title: "Ship it".into(),
            prompt: "Build the whole thing".into(),
            ticket: Some("T-7".into()),
            role: Some("role-override".into()),
            cli: Some("cli-override".into()),
        }
    }

    async fn try_create(pool: &SqlitePool, project: &str) -> Result<PlanDetail, StoreError> {
        let cwd = "/Users/me/projects/demo";
        create(pool, &input(project), "space-7f3a", cwd, PLANNER).await
    }

    /// A new plan in `project`, holding only its planner.
    pub(crate) async fn seed(pool: &SqlitePool, project: &str) -> PlanDetail {
        try_create(pool, project).await.unwrap()
    }

    /// A new project with a new plan: the plan's ID.
    async fn new_plan(pool: &SqlitePool) -> String {
        let project = projects::create(pool, "demo", None).await.unwrap();
        seed(pool, &project.id).await.summary.id
    }

    fn step(id: &str, needs: &[&str]) -> StepSpec {
        StepSpec {
            id: id.into(),
            role: "writer".into(),
            cli: None,
            brief: format!("Write the {id} part"),
            needs: needs.iter().map(|&need| need.into()).collect(),
            delay: None,
            ticket_url: None,
        }
    }

    async fn replace(
        pool: &SqlitePool,
        plan_id: &str,
        revision: i64,
        pending: &[StepSpec],
    ) -> Result<PlanDetail, StoreError> {
        let input = ReplacePending {
            revision,
            pending: pending.to_vec(),
        };
        replace_pending(pool, plan_id, &input, FOLLOWER, role_clis).await
    }

    async fn read(pool: &SqlitePool, plan_id: &str) -> PlanDetail {
        detail(pool, plan_id).await.unwrap().unwrap()
    }

    fn ids(plan: &PlanDetail) -> Vec<&str> {
        plan.steps
            .iter()
            .map(|step| step.spec.id.as_str())
            .collect()
    }

    fn pending(plan: &PlanDetail) -> Vec<StepSpec> {
        let pending = plan.steps.iter().filter(|s| s.state == StepState::Pending);
        pending.map(|s| s.spec.clone()).collect()
    }

    async fn exec(pool: &SqlitePool, sql: &'static str) {
        sqlx::raw_sql(sql).execute(pool).await.unwrap();
    }

    /// Puts a row in `state` with every identity, receipt and outcome column
    /// filled, whether or not a real writer would leave that state so.
    async fn set_state(pool: &SqlitePool, plan_id: &str, step_id: &str, state: &str) {
        sqlx::query(
            "UPDATE plan_steps SET state = ?, session_id = 'sess-' || id, \
             argv = json_array('claude', '--resume', id), terminal = 'term-' || id, \
             launch_error = 'launch-' || id, first_opened_at = '2026-03-04T05:06:07+00:00', \
             result = 'result-' || id, reason = 'reason-' || id, \
             finished_at = '2026-04-05T06:07:08+00:00' WHERE plan_id = ? AND id = ?",
        )
        .bind(state)
        .bind(plan_id)
        .bind(step_id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Every stored column of the plan and then of its rows, in order.
    pub(crate) async fn stored(pool: &SqlitePool, plan_id: &str) -> Vec<String> {
        let mut rows = Vec::new();
        for sql in [
            "SELECT json_array(id, project_id, title, prompt, ticket, space_id, cwd, paused, \
             cancelled, revision, created_at) FROM plans WHERE id = ?",
            "SELECT json_array(id, position, role, cli, brief, needs, delay, state, result, \
             reason, finished_at, session_id, argv, terminal, launch_error, first_opened_at, \
             ticket_url, pr_url, ready) FROM plan_steps WHERE plan_id = ? ORDER BY position, id",
        ] {
            let query = sqlx::query_scalar::<_, String>(sql).bind(plan_id);
            rows.extend(query.fetch_all(pool).await.unwrap());
        }
        rows
    }

    /// How many plan rows and step rows there are.
    async fn counts(pool: &SqlitePool) -> (i64, i64) {
        sqlx::query_as("SELECT (SELECT count(*) FROM plans), (SELECT count(*) FROM plan_steps)")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    pub(crate) fn database(err: &StoreError) -> &dyn DatabaseError {
        match err {
            StoreError::Database(err) => err.as_database_error().expect("a database error"),
            other => panic!("not a database error: {other:?}"),
        }
    }

    /// The refusal of an edit that must leave the stored plan alone.
    async fn refusal(
        pool: &SqlitePool,
        plan_id: &str,
        revision: i64,
        pending: &[StepSpec],
    ) -> StoreError {
        let before = stored(pool, plan_id).await;
        let result = replace(pool, plan_id, revision, pending).await;
        let err = result.expect_err("edit accepted");
        assert_eq!(stored(pool, plan_id).await, before, "{err:?}");
        err
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_edit_does_not_replace_winner() {
        let dir = TempDir(std::env::temp_dir().join(format!("choco-plans-{}", Uuid::new_v4())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let file = dir.0.join("plans.db");
        let first = connect(&file).await.unwrap();
        let second = connect(&file).await.unwrap();
        let id = new_plan(&first).await;
        // Both editors write against the one revision they read.
        let seen = read(&second, &id).await.summary.revision;
        let one = [step("alpha", &[])];
        let two = [step("beta", &[]), step("gamma", &["beta"])];
        let (a, b) = tokio::join!(
            replace(&first, &id, seen, &one),
            replace(&second, &id, seen, &two)
        );

        let mut won = Vec::new();
        let mut lost = Vec::new();
        for (wanted, result) in [(&one[..], a), (&two[..], b)] {
            match result {
                Ok(plan) => won.push((wanted, plan)),
                Err(err) => lost.push(err),
            }
        }
        assert_eq!(won.len(), 1, "accepted {won:?}; refused {lost:?}");
        assert!(matches!(lost[0], StoreError::StaleRevision), "{lost:?}");
        assert_eq!(
            lost[0].to_string(),
            "plan changed; read status and apply again"
        );
        let (wanted, winner) = &won[0];
        assert_eq!(pending(winner), *wanted);
        assert_eq!(winner.summary.revision, seen + 1);
        let third = connect(&file).await.unwrap();
        assert_eq!(read(&third, &id).await, *winner);
    }

    #[tokio::test]
    async fn create_rolls_back_plan_and_planner() {
        let pool = connect_in_memory().await.unwrap();
        let project = projects::create(&pool, "demo", None).await.unwrap().id;
        for (trigger, diagnostic) in [
            (
                "CREATE TRIGGER refuse BEFORE INSERT ON plans \
                 BEGIN SELECT RAISE(ABORT, 'plan refused'); END",
                "plan refused",
            ),
            (
                "CREATE TRIGGER refuse BEFORE INSERT ON plan_steps WHEN NEW.id = '@planner' \
                 BEGIN SELECT RAISE(ABORT, 'planner refused'); END",
                "planner refused",
            ),
        ] {
            exec(&pool, trigger).await;
            let err = try_create(&pool, &project).await.unwrap_err();
            assert_eq!(database(&err).message(), diagnostic);
            assert_eq!(counts(&pool).await, (0, 0), "{diagnostic}");
            exec(&pool, "DROP TRIGGER refuse").await;
        }

        // No control can be stored without its plan.
        let orphan = sqlx::query(
            "INSERT INTO plan_steps (plan_id, id, position, role, cli, brief, needs, state) \
             VALUES ('nowhere', '@planner', -2, 'planner-role', 'claude', '', '[]', 'pending')",
        );
        let err = orphan
            .execute(&pool)
            .await
            .expect_err("orphan control accepted");
        assert!(err.as_database_error().unwrap().is_foreign_key_violation());

        let gone = projects::create(&pool, "gone", None).await.unwrap().id;
        assert!(projects::delete(&pool, &gone).await.unwrap());
        let err = try_create(&pool, &gone).await.unwrap_err();
        assert!(database(&err).is_foreign_key_violation(), "{err}");
        assert_eq!(counts(&pool).await, (0, 0));

        let earliest = Utc::now();
        let plan = seed(&pool, &project).await;
        let latest = Utc::now();
        let id = &plan.summary.id;
        assert_eq!(Uuid::parse_str(id).unwrap().to_string(), *id);
        let created: String = sqlx::query_scalar("SELECT created_at FROM plans WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        // Read with its offset: decoding straight to UTC would hide a wrong one.
        let at = DateTime::parse_from_rfc3339(&created).unwrap();
        assert_eq!(at.offset().local_minus_utc(), 0, "created at {created}");
        assert!(earliest <= at && at <= latest, "created at {created}");
        assert_eq!(plan.summary.created_at, at);
        assert_eq!(
            stored(&pool, id).await,
            [
                format!(
                    r#"["{id}","{project}","Ship it","Build the whole thing","T-7","space-7f3a","/Users/me/projects/demo",0,0,0,"{created}"]"#
                ),
                r#"["@planner",-2,"planner-role","claude","","[]",null,"pending",null,null,null,null,null,null,null,null,null,null,0]"#
                    .to_string(),
            ]
        );
        assert_eq!(plan.summary.state, PlanState::Planning);
        assert_eq!(plan.planner.role, "planner-role");
        assert_eq!((plan.follower.as_ref(), plan.steps.len()), (None, 0));
    }

    #[tokio::test]
    async fn create_is_timed_after_the_wait_for_a_connection() {
        let pool = connect_in_memory().await.unwrap();
        let project = projects::create(&pool, "demo", None).await.unwrap().id;
        // The pool's only connection.
        let taken = pool.acquire().await.unwrap();
        let mut creating = std::pin::pin!(try_create(&pool, &project));
        let waits = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(creating.as_mut().poll(cx).is_pending())
        });
        assert!(waits.await);
        std::thread::sleep(std::time::Duration::from_millis(2));
        let released = Utc::now();
        drop(taken);
        let plan = creating.await.unwrap();
        let created = plan.summary.created_at;
        assert!(created >= released, "{created} is before {released}");
    }

    #[tokio::test]
    async fn failed_growth_leaves_previous_plan_intact() {
        let pool = connect_in_memory().await.unwrap();
        let id = new_plan(&pool).await;
        let before = replace(&pool, &id, 0, &[step("old", &[])]).await.unwrap();
        assert_eq!(before.follower, None);
        let growth = [step("new-a", &[]), step("new-b", &["new-a"])];
        for (trigger, diagnostic) in [
            (
                "CREATE TRIGGER refuse BEFORE INSERT ON plan_steps WHEN NEW.id = 'new-b' \
                 BEGIN SELECT RAISE(ABORT, 'worker refused'); END",
                "worker refused",
            ),
            (
                "CREATE TRIGGER refuse BEFORE INSERT ON plan_steps WHEN NEW.id = '@follower' \
                 BEGIN SELECT RAISE(ABORT, 'follower refused'); END",
                "follower refused",
            ),
        ] {
            exec(&pool, trigger).await;
            let err = replace(&pool, &id, 1, &growth).await.unwrap_err();
            assert_eq!(database(&err).message(), diagnostic);
            let after = read(&pool, &id).await;
            assert_eq!(after.follower, None, "{diagnostic}");
            assert_eq!(after, before, "{diagnostic}");
            exec(&pool, "DROP TRIGGER refuse").await;
        }
    }

    #[tokio::test]
    async fn replacement_preserves_started_work() {
        let pool = connect_in_memory().await.unwrap();
        let id = new_plan(&pool).await;
        // Another plan at the same revision, reusing the same step IDs.
        let other = new_plan(&pool).await;
        let theirs = [step("old-gone", &[]), step("reused", &[])];
        replace(&pool, &other, 0, &theirs).await.unwrap();
        let untouched = stored(&pool, &other).await;
        let old = [
            "s-start", "old-gone", "s-run", "s-block", "s-done", "reused",
        ];
        let old = old.map(|id| step(id, &[]));
        replace(&pool, &id, 0, &old).await.unwrap();
        for (step, state) in [
            ("s-start", "starting"),
            ("s-run", "running"),
            ("s-block", "blocked"),
            ("s-done", "done"),
        ] {
            set_state(&pool, &id, step, state).await;
        }
        let started = async || {
            let mut rows = stored(&pool, &id).await;
            rows.retain(|row| row.starts_with(r#"["s-"#));
            rows
        };
        let positions = async || -> Vec<(String, i64)> {
            sqlx::query_as(
                "SELECT id, position FROM plan_steps WHERE plan_id = ? AND id NOT LIKE '@%' \
                 ORDER BY position",
            )
            .bind(&id)
            .fetch_all(&pool)
            .await
            .unwrap()
        };
        let at = |rows: &[(&str, i64)]| -> Vec<(String, i64)> {
            rows.iter().map(|&(id, at)| (id.into(), at)).collect()
        };
        assert_eq!(
            positions().await,
            at(&[
                ("s-start", 0),
                ("old-gone", 1),
                ("s-run", 2),
                ("s-block", 3),
                ("s-done", 4),
                ("reused", 5),
            ])
        );
        let before = started().await;
        assert_eq!(before.len(), 4);

        let join = step("join", &["s-done", "s-start", "s-block"]);
        let reused = StepSpec {
            role: "reviewer".into(),
            cli: Some("omp".into()),
            brief: "Review it again".into(),
            ..step("reused", &["join"])
        };
        let wanted = [join, reused];
        let after = replace(&pool, &id, 1, &wanted).await.unwrap();
        assert_eq!(started().await, before);
        assert_eq!(
            ids(&after),
            ["s-start", "s-run", "s-block", "s-done", "join", "reused"]
        );
        assert_eq!(pending(&after), wanted);
        assert_eq!(
            positions().await,
            at(&[
                ("s-start", 0),
                ("s-run", 2),
                ("s-block", 3),
                ("s-done", 4),
                ("join", 5),
                ("reused", 6),
            ])
        );
        assert_eq!(stored(&pool, &other).await, untouched);
        let running = &after.steps[1];
        assert_eq!(
            *running,
            PlanStep {
                spec: step("s-run", &[]),
                state: StepState::Running,
                session: Some("sess-s-run".into()),
                terminal: Some("term-s-run".into()),
                result: Some("result-s-run".into()),
                reason: Some("reason-s-run".into()),
                launch_error: Some("launch-s-run".into()),
                finished_at: Some("2026-04-05T06:07:08Z".parse().unwrap()),
                pr_url: None,
                ready: false,
                readiness: None,
            }
        );
    }

    #[tokio::test]
    async fn invalid_edit_preserves_graph_and_revision() {
        let pool = connect_in_memory().await.unwrap();
        let id = new_plan(&pool).await;
        replace(&pool, &id, 0, &[step("old", &[])]).await.unwrap();
        set_state(&pool, &id, PLANNER_ID, "running").await;
        let pending = [step("free", &[]), step("waits", &[PLANNER_ID])];
        let err = refusal(&pool, &id, 1, &pending).await;
        let StoreError::InvalidGraph(err) = err else {
            panic!("{err:?}");
        };
        let unknown = PlanError::UnknownNeed {
            step: "waits".into(),
            need: PLANNER_ID.into(),
        };
        assert_eq!(err, unknown);
    }

    #[tokio::test]
    async fn detail_round_trips_pending_and_keeps_follower() {
        let pool = connect_in_memory().await.unwrap();
        let project = projects::create(&pool, "demo", None).await.unwrap().id;
        let id = seed(&pool, &project).await.summary.id;
        // Started, so an edit that wrongly takes the controls with the pending
        // work doesn't fail for a missing planner before the follower shows it.
        set_state(&pool, &id, PLANNER_ID, "running").await;
        let first = StepSpec {
            cli: Some("claude".into()),
            ..step("first", &[])
        };
        let one = replace(&pool, &id, 0, std::slice::from_ref(&first))
            .await
            .unwrap();
        let planner = PlanContact {
            id: PLANNER_ID.into(),
            role: "planner-role".into(),
            cli: "claude".into(),
            state: StepState::Running,
            session: Some("sess-@planner".into()),
            terminal: Some("term-@planner".into()),
            reason: Some("reason-@planner".into()),
            launch_error: Some("launch-@planner".into()),
        };
        assert_eq!((&one.planner, one.follower.as_ref()), (&planner, None));

        set_state(&pool, &id, "first", "running").await;
        let later = StepSpec {
            delay: Some("90m".into()),
            ..step("later", &["first"])
        };
        let grown = replace(&pool, &id, 1, std::slice::from_ref(&later))
            .await
            .unwrap();
        let follower = grown.follower.expect("a follower for two workers");
        let expected = PlanContact {
            id: FOLLOWER_ID.into(),
            role: "follower-role".into(),
            cli: "omp".into(),
            state: StepState::Pending,
            session: None,
            terminal: None,
            reason: None,
            launch_error: None,
        };
        assert_eq!(follower, expected);

        // Every later edit proposes another follower, which must not be taken.
        let edit = async |revision, steps: &[StepSpec]| {
            let input = ReplacePending {
                revision,
                pending: steps.to_vec(),
            };
            let other = ControlAssignment {
                role: "other-follower",
                cli: "claude",
            };
            replace_pending(&pool, &id, &input, other, role_clis)
                .await
                .unwrap()
        };
        let read_back = pending(&read(&pool, &id).await);
        assert_eq!(read_back, std::slice::from_ref(&later));
        let again = edit(2, &read_back).await;
        let specs: Vec<&StepSpec> = again.steps.iter().map(|step| &step.spec).collect();
        assert_eq!(specs, [&first, &later]);

        let zeta = StepSpec {
            role: "reviewer".into(),
            cli: Some("omp".into()),
            ..step("zeta", &["first"])
        };
        let two = [zeta, step("alpha", &["zeta", "first"])];
        assert_eq!(pending(&edit(3, &two).await), two);
        let shrunk = edit(4, &[]).await;
        assert_eq!(ids(&shrunk), ["first"]);
        assert_eq!(shrunk.follower.as_ref(), Some(&follower));
        let regrown = edit(5, &[step("again", &["first"])]).await;
        assert_eq!(regrown.follower.as_ref(), Some(&follower));

        // Listed by creation time and then ID, in this project only.
        let other = projects::create(&pool, "other", None).await.unwrap().id;
        let older: DateTime<Utc> = "2026-01-02T03:04:05Z".parse().unwrap();
        let tied: DateTime<Utc> = "2026-01-02T03:04:05.5Z".parse().unwrap();
        sqlx::query("UPDATE plans SET created_at = ? WHERE id = ?")
            .bind(tied)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        for (plan, project, title, created) in [
            ("0000-tie", &project, "Tied", tied),
            ("zzzz-older", &project, "Older", older),
            ("0000-decoy", &other, "Elsewhere", older),
        ] {
            sqlx::query(
                "INSERT INTO plans (id, project_id, title, prompt, space_id, cwd, created_at) \
                 VALUES (?, ?, ?, 'p', 's', '/Users/me', ?)",
            )
            .bind(plan)
            .bind(project)
            .bind(title)
            .bind(created)
            .execute(&pool)
            .await
            .unwrap();
            insert_pending(
                &mut pool.acquire().await.unwrap(),
                plan,
                PLANNER_POSITION,
                &PLANNER.spec(PLANNER_ID),
            )
            .await
            .unwrap();
        }
        let summary = |plan: &str, title: &str, created_at| PlanSummary {
            id: plan.into(),
            project_id: project.clone(),
            title: title.into(),
            state: PlanState::Planning,
            paused: false,
            blocked_workers: 0,
            revision: 0,
            created_at,
        };
        let fixture = PlanSummary {
            created_at: tied,
            ..regrown.summary
        };
        assert_eq!(fixture.state, PlanState::Active);
        assert_eq!(
            list(&pool, &project).await.unwrap(),
            [
                summary("zzzz-older", "Older", older),
                summary("0000-tie", "Tied", tied),
                fixture,
            ]
        );
        assert_eq!(list(&pool, "no-plans-here").await.unwrap(), []);
    }

    #[tokio::test]
    async fn edits_respect_empty_and_terminal_plans() {
        let pool = connect_in_memory().await.unwrap();
        let id = new_plan(&pool).await;
        // Empty is refused for a new plan and for one with only pending work.
        let err = refusal(&pool, &id, 0, &[]).await;
        assert!(
            matches!(err, StoreError::InvalidGraph(PlanError::Empty)),
            "{err:?}"
        );
        let pending = [step("a", &[]), step("b", &[])];
        replace(&pool, &id, 0, &pending).await.unwrap();
        let err = refusal(&pool, &id, 1, &[]).await;
        assert!(
            matches!(err, StoreError::InvalidGraph(PlanError::Empty)),
            "{err:?}"
        );

        // Paused with work left is editable; clearing what is left finishes it.
        set_state(&pool, &id, "a", "done").await;
        exec(&pool, "UPDATE plans SET paused = 1").await;
        assert_eq!(read(&pool, &id).await.summary.state, PlanState::Paused);
        let edited = replace(&pool, &id, 1, &[step("c", &["a"])]).await.unwrap();
        assert_eq!(edited.summary.state, PlanState::Paused);
        let done = replace(&pool, &id, 2, &[]).await.unwrap();
        assert_eq!(done.summary.state, PlanState::Done);
        assert!(done.follower.is_some());
        let listed = list(&pool, &done.summary.project_id).await.unwrap();
        assert_eq!(listed, [done.summary]);
        let err = refusal(&pool, &id, 3, &[step("d", &[])]).await;
        assert!(matches!(err, StoreError::FinishedPlan), "{err:?}");

        // Cancelled comes first: for an unfinished plan and a finished one.
        let unfinished = new_plan(&pool).await;
        replace(&pool, &unfinished, 0, &[step("x", &[])])
            .await
            .unwrap();
        exec(&pool, "UPDATE plans SET paused = 1, cancelled = 1").await;
        for (plan, revision) in [(&unfinished, 1), (&id, 3)] {
            assert_eq!(read(&pool, plan).await.summary.state, PlanState::Cancelled);
            let err = refusal(&pool, plan, revision, &[step("y", &[])]).await;
            assert!(matches!(err, StoreError::CancelledPlan), "{err:?}");
        }

        assert_eq!(detail(&pool, "no-such-plan").await.unwrap(), None);
        let err = replace(&pool, "no-such-plan", 0, &[step("y", &[])])
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::MissingPlan), "{err:?}");

        // A failure of the revision write itself is not a stale revision.
        let refused = new_plan(&pool).await;
        exec(
            &pool,
            "CREATE TRIGGER refuse BEFORE UPDATE OF revision ON plans \
             BEGIN SELECT RAISE(ABORT, 'revision refused'); END",
        )
        .await;
        let err = refusal(&pool, &refused, 0, &[step("y", &[])]).await;
        assert_eq!(database(&err).message(), "revision refused");
    }

    const MINE: &str = "0d6f7c1e-3b8a-4c52-9a57-2f4b6a1d9e10";
    const SECOND: &str = "9a2b4c6d-1e3f-4a5b-8c7d-0e1f2a3b4c5d";
    const THIRD: &str = "5e8d1f20-77aa-4b0c-a1d2-3c4b5a697887";
    const FOURTH: &str = "c3b2a190-8f7e-4d6c-b5a4-938271605f4e";
    const TEXT: &str = "  Done: the \"alpha\" part.\n\nSee the notes:\n- it's 'quoted'  \n";
    const REASON: &str = "\tNo access to \"deploy\".\nAsk for it.\n";
    const NOT_ACCEPTED: &str =
        "ReportNotAccepted: the step cannot accept a report for this session";

    /// A new plan with these workers, at revision 1.
    async fn planned(pool: &SqlitePool, workers: &[StepSpec]) -> String {
        let id = new_plan(pool).await;
        replace(pool, &id, 0, workers).await.unwrap();
        id
    }

    /// What a claim leaves on a row whose launch got no tab receipt.
    async fn seed_claim(
        pool: &SqlitePool,
        plan_id: &str,
        step_id: &str,
        state: &str,
        session: &str,
    ) {
        sqlx::query(
            "UPDATE plan_steps SET state = ?1, session_id = ?2, \
             argv = json_array('claude', '--session-id', ?2) WHERE plan_id = ?3 AND id = ?4",
        )
        .bind(state)
        .bind(session)
        .bind(plan_id)
        .bind(step_id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Marks a contact as once launched successfully.
    async fn mark_opened(pool: &SqlitePool, plan_id: &str, step_id: &str) {
        sqlx::query(
            "UPDATE plan_steps SET first_opened_at = '2026-03-04T05:06:07+00:00' \
             WHERE plan_id = ? AND id = ?",
        )
        .bind(plan_id)
        .bind(step_id)
        .execute(pool)
        .await
        .unwrap();
    }

    fn argv(session: &str) -> String {
        format!(r#"["claude","--session-id","{session}"]"#)
    }

    /// A row's stored progress and launch columns.
    async fn progress(pool: &SqlitePool, plan_id: &str, step_id: &str) -> Value {
        let row: String = sqlx::query_scalar(
            "SELECT json_array(state, result, reason, finished_at, session_id, argv, terminal, \
             launch_error, first_opened_at) FROM plan_steps WHERE plan_id = ? AND id = ?",
        )
        .bind(plan_id)
        .bind(step_id)
        .fetch_one(pool)
        .await
        .unwrap();
        serde_json::from_str(&row).unwrap()
    }

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    async fn done(
        pool: &SqlitePool,
        plan_id: &str,
        step_id: &str,
        session: &str,
        result: &str,
    ) -> Result<(), StoreError> {
        let input = ReportDone {
            session: session.into(),
            result: result.into(),
        };
        report_done(pool, plan_id, step_id, &input, time("2026-05-06T07:08:09Z")).await
    }

    /// A refusal's variant and message.
    fn said(err: StoreError) -> String {
        format!("{err:?}: {err}")
    }

    fn eligible(plan: &PlanDetail) -> Vec<&str> {
        let ready = Some(StepReadiness::Ready);
        let steps = plan.steps.iter().filter(|step| step.readiness == ready);
        steps.map(|step| step.spec.id.as_str()).collect()
    }

    fn why(plan: &PlanDetail, step_id: &str) -> Option<StepReadiness> {
        let step = plan.steps.iter().find(|step| step.spec.id == step_id);
        step.unwrap().readiness.clone()
    }

    #[tokio::test]
    async fn reports_without_receipts() {
        let pool = connect_in_memory().await.unwrap();
        let id = planned(&pool, &[step("a", &[]), step("b", &[])]).await;
        seed_claim(&pool, &id, "a", "starting", MINE).await;
        seed_claim(&pool, &id, "b", "blocked", SECOND).await;
        exec(
            &pool,
            "UPDATE plan_steps SET launch_error = 'tab never opened' WHERE id = 'b'",
        )
        .await;

        done(&pool, &id, "a", MINE, TEXT).await.unwrap();
        let input = ReportBlocked {
            session: SECOND.into(),
            reason: REASON.into(),
        };
        report_blocked(&pool, &id, "b", &input).await.unwrap();

        let finished = "2026-05-06T07:08:09+00:00";
        assert_eq!(
            progress(&pool, &id, "a").await,
            json!([
                "done",
                TEXT,
                null,
                finished,
                MINE,
                argv(MINE),
                null,
                null,
                null
            ])
        );
        assert_eq!(
            progress(&pool, &id, "b").await,
            json!([
                "blocked",
                null,
                REASON,
                null,
                SECOND,
                argv(SECOND),
                null,
                null,
                null
            ])
        );
        assert_eq!(read(&pool, &id).await.summary.revision, 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn report_blocked_decides_newness_under_the_writer_lock() {
        let dir = TempDir(std::env::temp_dir().join(format!("choco-plans-{}", Uuid::new_v4())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let file = dir.0.join("plans.db");
        let pool = connect(&file).await.unwrap();
        let other = connect(&file).await.unwrap();
        let id = planned(&pool, &[step("a", &[])]).await;
        set_state(&pool, &id, "a", "running").await;

        // Another writer blocks the step and has not committed yet.
        let mut writer = other.begin().await.unwrap();
        sqlx::query("UPDATE plan_steps SET state = 'blocked' WHERE id = 'a'")
            .execute(&mut *writer)
            .await
            .unwrap();
        let state = "SELECT state FROM plan_steps WHERE id = 'a'";
        let seen: String = sqlx::query_scalar(state).fetch_one(&pool).await.unwrap();
        assert_eq!(seen, "running");
        let (reporting, plan) = (pool.clone(), id.clone());
        let report = tokio::spawn(async move {
            let input = ReportBlocked {
                session: "sess-a".into(),
                reason: "No access".into(),
            };
            report_blocked(&reporting, &plan, "a", &input).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        writer.commit().await.unwrap();

        let newly = report.await.unwrap().unwrap();
        assert!(!newly, "the other writer had blocked the step");
        let row: (String, String) =
            sqlx::query_as("SELECT state, reason FROM plan_steps WHERE id = 'a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row, ("blocked".into(), "No access".into()));
    }

    #[tokio::test]
    async fn stale_report_leaves_plan_unchanged() {
        let pool = connect_in_memory().await.unwrap();
        let workers = [step("a", &[]), step("b", &[])];
        let id = planned(&pool, &workers).await;
        let other = planned(&pool, &workers).await;
        seed_claim(&pool, &id, "a", "starting", MINE).await;
        seed_claim(&pool, &id, "b", "running", SECOND).await;
        seed_claim(&pool, &other, "a", "running", THIRD).await;
        let before = (stored(&pool, &id).await, stored(&pool, &other).await);

        for (plan, step, session, expected) in [
            (id.as_str(), "a", FOURTH, NOT_ACCEPTED),
            (other.as_str(), "a", MINE, NOT_ACCEPTED),
            (id.as_str(), "b", MINE, NOT_ACCEPTED),
            ("no-such-plan", "a", MINE, "MissingPlan: no such plan"),
            (id.as_str(), "ghost", MINE, "MissingStep: no such step"),
        ] {
            let result = done(&pool, plan, step, session, TEXT).await;
            let err = result.expect_err("report accepted");
            assert_eq!(said(err), expected, "{plan} {step}");
            let after = (stored(&pool, &id).await, stored(&pool, &other).await);
            assert_eq!(after, before, "{plan} {step}");
        }
    }

    #[tokio::test]
    async fn ineligible_report_leaves_plan_unchanged() {
        let pool = connect_in_memory().await.unwrap();
        let workers = [step("a", &[]), step("pending", &[]), step("over", &[])];
        let id = planned(&pool, &workers).await;
        seed_claim(&pool, &id, "a", "starting", MINE).await;
        seed_claim(&pool, &id, "over", "running", SECOND).await;
        done(&pool, &id, "over", SECOND, TEXT).await.unwrap();
        seed_claim(&pool, &id, PLANNER_ID, "running", THIRD).await;
        seed_claim(&pool, &id, FOLLOWER_ID, "running", FOURTH).await;
        let before = stored(&pool, &id).await;

        let blank = "BlankReport: report text must not be blank";
        for (step, session, text, expected) in [
            ("pending", MINE, TEXT, NOT_ACCEPTED),
            (PLANNER_ID, THIRD, TEXT, NOT_ACCEPTED),
            (FOLLOWER_ID, FOURTH, TEXT, NOT_ACCEPTED),
            ("over", SECOND, TEXT, NOT_ACCEPTED),
            ("a", MINE, " \n\t ", blank),
        ] {
            let result = done(&pool, &id, step, session, text).await;
            let err = result.expect_err("report accepted");
            assert_eq!(said(err), expected, "{step}");
            assert_eq!(stored(&pool, &id).await, before, "{step}");
        }
    }

    #[tokio::test]
    async fn report_and_revision_roll_back_together() {
        let pool = connect_in_memory().await.unwrap();
        let id = planned(&pool, &[step("a", &[])]).await;
        seed_claim(&pool, &id, "a", "starting", MINE).await;
        let before = stored(&pool, &id).await;
        for (trigger, diagnostic) in [
            (
                "CREATE TRIGGER refuse BEFORE UPDATE OF revision ON plans BEGIN SELECT CASE \
                 WHEN EXISTS (SELECT 1 FROM plan_steps WHERE plan_id = NEW.id AND id = 'a' \
                 AND state = 'done' AND result = 'finished') \
                 THEN RAISE(ABORT, 'revision refused after report write') \
                 ELSE RAISE(ABORT, 'revision refused before report write') END; END",
                "revision refused after report write",
            ),
            (
                "CREATE TRIGGER refuse BEFORE UPDATE ON plan_steps \
                 BEGIN SELECT RAISE(ABORT, 'report step refused'); END",
                "report step refused",
            ),
        ] {
            exec(&pool, trigger).await;
            let err = done(&pool, &id, "a", MINE, "finished").await.unwrap_err();
            assert_eq!(database(&err).message(), diagnostic);
            assert_eq!(stored(&pool, &id).await, before, "{diagnostic}");
            exec(&pool, "DROP TRIGGER refuse").await;
        }

        done(&pool, &id, "a", MINE, "finished").await.unwrap();
        let after = read(&pool, &id).await;
        assert_eq!(after.summary.revision, 2);
        assert_eq!(after.steps[0].result.as_deref(), Some("finished"));
        // An edit written before the report is stale.
        let err = refusal(&pool, &id, 1, &[step("b", &[])]).await;
        assert!(matches!(err, StoreError::StaleRevision), "{err:?}");
    }

    /// No shutdown has been asked for.
    fn running() -> Stop {
        tokio::sync::watch::channel(None).1
    }

    /// How the claim of a reopen that goes by `seen` is refused.
    async fn refused_claim(pool: &SqlitePool, plan_id: &str, seen: &StepRow) -> Option<StoreError> {
        let argv = ["claude".to_string()];
        let role = SelectedRole {
            cli: "claude",
            argv: argv[..].into(),
            role_prompt: String::new(),
            project_prompt: None,
        };
        let stop = running();
        let claim = recovery_claim(pool, plan_id, seen, MINE.into(), role, &stop);
        claim.await.err()
    }

    #[tokio::test]
    async fn recovery_claim_keeps_a_report_made_after_the_inspection() {
        let pool = connect_in_memory().await.unwrap();
        let id = planned(&pool, &[step("a", &[])]).await;
        seed_claim(&pool, &id, "a", "running", MINE).await;
        let seen = recoverable(&pool, &id, "a", Recovery::Reopen).await;
        let seen = seen.unwrap();
        // Only the state changes: the session and address are as they were.
        let report = ReportBlocked {
            session: MINE.into(),
            reason: REASON.into(),
        };
        report_blocked(&pool, &id, "a", &report).await.unwrap();
        let before = stored(&pool, &id).await;
        let err = refused_claim(&pool, &id, &seen).await.expect("claimed");
        assert_eq!(
            said(err),
            "StepChanged: the step changed; read status and try again"
        );
        assert_eq!(stored(&pool, &id).await, before);
    }

    #[tokio::test]
    async fn recovery_is_refused_by_the_state_of_the_plan_or_step() {
        let pool = connect_in_memory().await.unwrap();
        // A plan that ends after the inspection: the inspection now refuses, and
        // so does the claim that goes by the earlier one.
        for (end, refused) in [
            (
                "UPDATE plans SET cancelled = 1 WHERE id = ?",
                "CancelledPlan: the plan is cancelled",
            ),
            (
                "UPDATE plan_steps SET state = 'done' WHERE plan_id = ? AND id = 'a'",
                "FinishedPlan: the plan is finished",
            ),
        ] {
            let id = planned(&pool, &[step("a", &[])]).await;
            seed_claim(&pool, &id, PLANNER_ID, "blocked", MINE).await;
            let seen = recoverable(&pool, &id, PLANNER_ID, Recovery::Retry).await;
            let seen = seen.unwrap();
            sqlx::query(end).bind(&id).execute(&pool).await.unwrap();
            let before = stored(&pool, &id).await;
            let err = recoverable(&pool, &id, PLANNER_ID, Recovery::Retry).await;
            assert_eq!(said(err.expect_err("eligible")), refused);
            let err = refused_claim(&pool, &id, &seen).await.expect(refused);
            assert!(matches!(err, StoreError::StepChanged), "{err:?}");
            assert_eq!(stored(&pool, &id).await, before, "{refused}");
        }

        let workers = ["pending", "done", "starting"].map(|id| step(id, &[]));
        let id = planned(&pool, &workers).await;
        set_state(&pool, &id, "done", "done").await;
        set_state(&pool, &id, "starting", "starting").await;
        let before = stored(&pool, &id).await;
        for target in ["pending", "done", "starting"] {
            for (recovery, refused) in [
                (
                    Recovery::Reopen,
                    "NotReopenable: the step is not running or blocked",
                ),
                (Recovery::Retry, "NotBlocked: the step is not blocked"),
            ] {
                let err = recoverable(&pool, &id, target, recovery).await;
                assert_eq!(said(err.expect_err("eligible")), refused, "{target}");
            }
        }
        assert_eq!(stored(&pool, &id).await, before);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn completion_and_edit_are_serialized() {
        let dir = TempDir(std::env::temp_dir().join(format!("choco-plans-{}", Uuid::new_v4())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let file = dir.0.join("plans.db");
        let first = connect(&file).await.unwrap();
        let second = connect(&file).await.unwrap();
        let old = [step("a", &[]), step("old", &[])];
        let id = planned(&first, &old).await;
        seed_claim(&first, &id, "a", "running", MINE).await;
        let new = [step("new", &[])];

        let (report, edit) = tokio::join!(
            done(&first, &id, "a", MINE, TEXT),
            replace(&second, &id, 1, &new)
        );

        report.unwrap();
        let third = connect(&file).await.unwrap();
        let plan = read(&third, &id).await;
        let (kept, revision) = match edit {
            Ok(_) => (&new[..], 3),
            Err(StoreError::StaleRevision) => (&old[1..], 2),
            Err(err) => panic!("{err:?}"),
        };
        assert_eq!(pending(&plan), kept);
        assert_eq!(plan.summary.revision, revision);
        assert_eq!(plan.steps[0].state, StepState::Done);
        assert_eq!(plan.steps[0].result.as_deref(), Some(TEXT));
    }

    #[tokio::test]
    async fn paused_plan_accepts_progress() {
        let pool = connect_in_memory().await.unwrap();
        let id = planned(&pool, &[step("a", &[]), step("b", &["a"])]).await;
        mark_opened(&pool, &id, FOLLOWER_ID).await;
        seed_claim(&pool, &id, "a", "running", MINE).await;
        exec(
            &pool,
            "UPDATE plan_steps SET terminal = 'tab-7', \
             first_opened_at = '2026-03-04T05:06:07+00:00' WHERE id = 'a'",
        )
        .await;
        let opened = json!("2026-03-04T05:06:07+00:00");
        let flags = |plan: &PlanDetail| {
            let summary = &plan.summary;
            (summary.paused, summary.state, summary.revision)
        };

        pause(&pool, &id).await.unwrap();
        assert_eq!(flags(&read(&pool, &id).await), (true, PlanState::Paused, 2));
        let input = ReportBlocked {
            session: MINE.into(),
            reason: REASON.into(),
        };
        report_blocked(&pool, &id, "a", &input).await.unwrap();
        assert_eq!(progress(&pool, &id, "a").await[8], opened);
        done(&pool, &id, "a", MINE, TEXT).await.unwrap();
        assert_eq!(progress(&pool, &id, "a").await[8], opened);
        assert_eq!(read(&pool, &id).await.summary.revision, 4);
        let edit = [step("b", &["a"]), step("c", &["b"])];
        replace(&pool, &id, 4, &edit).await.unwrap();
        let now = time("2026-06-01T00:00:00Z");
        let held = detail_at(&pool, &id, now).await.unwrap().unwrap();
        assert_eq!(held.summary.revision, 5);
        assert_eq!(why(&held, "b"), Some(StepReadiness::Paused));
        assert_eq!(eligible(&held), [""; 0]);

        resume(&pool, &id).await.unwrap();
        let resumed = detail_at(&pool, &id, now).await.unwrap().unwrap();
        assert_eq!(flags(&resumed), (false, PlanState::Active, 6));
        assert_eq!(eligible(&resumed), ["b"]);
        assert_eq!(pending(&resumed), edit);
        let a = &resumed.steps[0];
        assert_eq!(a.result.as_deref(), Some(TEXT));
        assert_eq!(a.session.as_deref(), Some(MINE));
        assert_eq!(a.terminal.as_deref(), Some("tab-7"));
    }

    #[tokio::test]
    async fn cancelled_plan_keeps_history() {
        let pool = connect_in_memory().await.unwrap();
        let planning = new_plan(&pool).await;
        cancel(&pool, &planning).await.unwrap();
        let plan = read(&pool, &planning).await;
        assert_eq!(plan.summary.state, PlanState::Cancelled);
        assert_eq!(plan.summary.revision, 1);

        let workers = [step("a", &[]), step("root", &[])];
        let id = planned(&pool, &workers).await;
        mark_opened(&pool, &id, FOLLOWER_ID).await;
        seed_claim(&pool, &id, "a", "running", MINE).await;
        assert_eq!(eligible(&read(&pool, &id).await), ["root"]);
        let before = stored(&pool, &id).await;
        cancel(&pool, &id).await.unwrap();
        let after = stored(&pool, &id).await;
        // Paused, cancelled and revision.
        assert_eq!(after[0], before[0].replace(",0,0,1,", ",0,1,2,"));
        assert_eq!(after[1..], before[1..]);
        let plan = read(&pool, &id).await;
        assert_eq!(plan.summary.state, PlanState::Cancelled);
        assert_eq!(why(&plan, "root"), Some(StepReadiness::Cancelled));

        let result = done(&pool, &id, "a", MINE, TEXT).await;
        let err = result.expect_err("report accepted");
        assert_eq!(said(err), "CancelledPlan: the plan is cancelled");
        assert_eq!(stored(&pool, &id).await, after);
        let err = refusal(&pool, &id, 2, &[step("next", &[])]).await;
        assert!(matches!(err, StoreError::CancelledPlan), "{err:?}");

        let finished = planned(&pool, &[step("a", &[])]).await;
        seed_claim(&pool, &finished, "a", "running", MINE).await;
        done(&pool, &finished, "a", MINE, TEXT).await.unwrap();
        // Cancelled outranks paused, and leaves that flag as it was.
        let held = planned(&pool, &[step("a", &[])]).await;
        pause(&pool, &held).await.unwrap();
        cancel(&pool, &held).await.unwrap();
        let plan = read(&pool, &held).await;
        assert!(plan.summary.paused);
        assert_eq!(why(&plan, "a"), Some(StepReadiness::Cancelled));

        for (plan, expected) in [
            (finished.as_str(), "FinishedPlan: the plan is finished"),
            (held.as_str(), "CancelledPlan: the plan is cancelled"),
            ("no-such-plan", "MissingPlan: no such plan"),
        ] {
            let before = stored(&pool, plan).await;
            for result in [
                pause(&pool, plan).await,
                resume(&pool, plan).await,
                cancel(&pool, plan).await,
            ] {
                assert_eq!(said(result.expect_err("change accepted")), expected);
            }
            assert_eq!(stored(&pool, plan).await, before, "{expected}");
        }
    }

    #[tokio::test]
    async fn join_requires_all_needs_and_latest_finish() {
        let pool = connect_in_memory().await.unwrap();
        // `b` finishes last and is listed first.
        let later = StepSpec {
            delay: Some("24h".into()),
            ..step("later", &["b", "a"])
        };
        let workers = [
            step("a", &[]),
            step("b", &[]),
            step("root", &[]),
            step("join", &["b", "a"]),
            later,
        ];
        let id = planned(&pool, &workers).await;
        mark_opened(&pool, &id, FOLLOWER_ID).await;
        seed_claim(&pool, &id, PLANNER_ID, "blocked", THIRD).await;
        seed_claim(&pool, &id, "a", "running", MINE).await;
        seed_claim(&pool, &id, "b", "blocked", SECOND).await;
        exec(
            &pool,
            "UPDATE plan_steps SET reason = 'stuck', launch_error = 'no tab' WHERE id = 'b'",
        )
        .await;
        done(&pool, &id, "a", MINE, TEXT).await.unwrap();

        let plan = read(&pool, &id).await;
        assert_eq!(eligible(&plan), ["root"]);
        let unmet = Some(StepReadiness::Needs {
            ids: vec!["b".into()],
        });
        assert_eq!(
            (why(&plan, "join"), why(&plan, "later")),
            (unmet.clone(), unmet)
        );
        assert_eq!((why(&plan, "a"), why(&plan, "b")), (None, None));
        assert_eq!(plan.planner.state, StepState::Blocked);
        assert_eq!(plan.summary.blocked_workers, 1);
        // A sibling plan counts only its own workers.
        let project = &plan.summary.project_id;
        let sibling = seed(&pool, project).await.summary.id;
        let sibling = replace(&pool, &sibling, 0, &[step("x", &[])])
            .await
            .unwrap();
        assert_eq!(sibling.summary.blocked_workers, 0);
        let listed = list(&pool, project).await.unwrap();
        assert_eq!(listed, [plan.summary, sibling.summary]);

        // An hour after `a`.
        let input = ReportDone {
            session: SECOND.into(),
            result: TEXT.into(),
        };
        let finished = time("2026-05-06T08:08:09Z");
        report_done(&pool, &id, "b", &input, finished)
            .await
            .unwrap();
        let row = progress(&pool, &id, "b").await;
        assert_eq!((&row[2], &row[7]), (&Value::Null, &Value::Null), "{row}");

        let due_at = time("2026-05-07T08:08:09Z");
        let early = due_at - TimeDelta::seconds(1);
        let plan = detail_at(&pool, &id, early).await.unwrap().unwrap();
        assert_eq!(why(&plan, "later"), Some(StepReadiness::Delay { due_at }));
        assert_eq!(eligible(&plan), ["root", "join"]);
        let plan = detail_at(&pool, &id, due_at).await.unwrap().unwrap();
        assert_eq!(eligible(&plan), ["root", "join", "later"]);
        assert_eq!(plan.steps[4].spec.delay.as_deref(), Some("24h"));

        // No instant is an hour after this one.
        let last = DateTime::<Utc>::MAX_UTC - TimeDelta::seconds(1);
        let index = WorkerIndex::from([("a", (StepState::Done, Some(last)))]);
        let spec = StepSpec {
            delay: Some("1h".into()),
            ..step("late", &["a"])
        };
        let held = readiness(&spec, &index, false, false, None, last);
        assert_eq!(held, StepReadiness::UnusableDueTime);
    }

    const PR: &str = "https://github.com/o/r/pull/1";
    const TICKET: &str = "https://linear.app/o/issue/T-1";

    /// A row's stored pull request, ready mark and ticket.
    type Links = (Option<String>, bool, Option<String>);

    async fn links(pool: &SqlitePool, plan_id: &str, step_id: &str) -> Links {
        sqlx::query_as(
            "SELECT pr_url, ready, ticket_url FROM plan_steps WHERE plan_id = ? AND id = ?",
        )
        .bind(plan_id)
        .bind(step_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Gives a row both links and the ready mark.
    async fn seed_links(pool: &SqlitePool, plan_id: &str, step_id: &str) {
        sqlx::query(
            "UPDATE plan_steps SET pr_url = ?, ticket_url = ?, ready = 1 \
             WHERE plan_id = ? AND id = ?",
        )
        .bind(PR)
        .bind(TICKET)
        .bind(plan_id)
        .bind(step_id)
        .execute(pool)
        .await
        .unwrap();
    }

    fn progress_of(
        session: &str,
        pr: Option<&str>,
        ready: Option<bool>,
        ticket: Option<&str>,
    ) -> ReportProgress {
        ReportProgress {
            session: session.into(),
            pr_url: pr.map(String::from),
            ready,
            ticket_url: ticket.map(String::from),
        }
    }

    #[tokio::test]
    async fn progress_is_recorded_and_moves_nothing() {
        let pool = connect_in_memory().await.unwrap();
        let id = planned(&pool, &[step("a", &[]), step("b", &["a"])]).await;
        mark_opened(&pool, &id, FOLLOWER_ID).await;
        seed_claim(&pool, &id, "a", "running", MINE).await;
        let [one, two, three] = [1, 2, 3].map(|n| format!("https://github.com/o/r/pull/{n}"));
        let [one, two, three] = [one.as_str(), two.as_str(), three.as_str()];
        let (t1, t2) = (TICKET, "https://linear.app/o/issue/T-2");

        // What each report sends, and what is stored after it.
        let reports = [
            (Some(one), Some(true), Some(t1), (one, true, t1)),
            (None, None, Some(t2), (one, true, t2)),
            (Some(one), None, None, (one, true, t2)),
            (Some(two), None, None, (two, false, t2)),
            (Some(three), Some(true), None, (three, true, t2)),
            (None, Some(false), None, (three, false, t2)),
        ];
        for (n, (pr, ready, ticket, after)) in reports.into_iter().enumerate() {
            let input = progress_of(MINE, pr, ready, ticket);
            report_progress(&pool, &id, "a", &input).await.unwrap();
            if n == 0 {
                let plan = read(&pool, &id).await;
                let a = &plan.steps[0];
                assert_eq!(a.state, StepState::Running);
                assert_eq!((a.result.as_deref(), a.finished_at), (None, None));
                assert_eq!(plan.steps[1].state, StepState::Pending);
                let needs = Some(StepReadiness::Needs {
                    ids: vec!["a".into()],
                });
                assert_eq!(why(&plan, "b"), needs);
                assert_eq!(plan.summary.revision, 2);
            }
            let (pr, ready, ticket) = after;
            let after = (Some(pr.to_string()), ready, Some(ticket.to_string()));
            assert_eq!(links(&pool, &id, "a").await, after, "report {n}");
        }
    }

    #[tokio::test]
    async fn progress_is_refused_and_changes_nothing() {
        let pool = connect_in_memory().await.unwrap();
        let workers = [step("a", &[]), step("over", &[]), step("held", &[])];
        let id = planned(&pool, &workers).await;
        seed_claim(&pool, &id, "a", "running", MINE).await;
        seed_claim(&pool, &id, "over", "running", SECOND).await;
        done(&pool, &id, "over", SECOND, TEXT).await.unwrap();
        seed_claim(&pool, &id, PLANNER_ID, "running", THIRD).await;
        let gone = planned(&pool, &[step("a", &[])]).await;
        seed_claim(&pool, &gone, "a", "running", MINE).await;
        cancel(&pool, &gone).await.unwrap();

        let http = "http://github.com/o/r/pull/1";
        let needs_pr = "ReadyWithoutPullRequest: the step has no pull request: add --pr URL to \
                        mark it ready";
        let bad_pr = "InvalidProgressUrl { option: \"--pr\" }: --pr needs an https URL";
        let bad_ticket = "InvalidProgressUrl { option: \"--ticket\" }: --ticket needs an https URL";
        let cancelled = "CancelledPlan: the plan is cancelled";
        for (name, plan, step, input, expected) in [
            (
                "another session",
                &id,
                "a",
                progress_of(FOURTH, Some(PR), None, Some(TICKET)),
                NOT_ACCEPTED,
            ),
            (
                "a done step",
                &id,
                "over",
                progress_of(SECOND, Some(PR), None, None),
                NOT_ACCEPTED,
            ),
            (
                "a control",
                &id,
                PLANNER_ID,
                progress_of(THIRD, Some(PR), None, None),
                NOT_ACCEPTED,
            ),
            (
                "ready without a pull request",
                &id,
                "a",
                progress_of(MINE, None, Some(true), None),
                needs_pr,
            ),
            (
                "an http pull request",
                &id,
                "a",
                progress_of(MINE, Some(http), None, None),
                bad_pr,
            ),
            (
                "an http ticket",
                &id,
                "a",
                progress_of(MINE, Some(PR), None, Some(http)),
                bad_ticket,
            ),
            (
                "a cancelled plan",
                &gone,
                "a",
                progress_of(MINE, Some(PR), None, None),
                cancelled,
            ),
        ] {
            let before = stored(&pool, plan).await;
            let result = report_progress(&pool, plan, step, &input).await;
            let err = result.expect_err(name);
            assert_eq!(said(err), expected, "{name}");
            assert_eq!(stored(&pool, plan).await, before, "{name}");
        }

        // Accepted: a blocked worker of a paused plan, with no tab receipt,
        // whose stored pull request lets it say ready.
        seed_claim(&pool, &id, "held", "blocked", FOURTH).await;
        seed_links(&pool, &id, "held").await;
        exec(
            &pool,
            "UPDATE plan_steps SET ready = 0, reason = 'No access', launch_error = 'no tab' \
             WHERE id = 'held'",
        )
        .await;
        pause(&pool, &id).await.unwrap();
        let kept = progress(&pool, &id, "held").await;
        let input = progress_of(FOURTH, None, Some(true), None);
        report_progress(&pool, &id, "held", &input).await.unwrap();
        let after = (Some(PR.to_string()), true, Some(TICKET.to_string()));
        assert_eq!(links(&pool, &id, "held").await, after);
        assert_eq!(progress(&pool, &id, "held").await, kept);
        assert_eq!(
            (&kept[0], &kept[2]),
            (&json!("blocked"), &json!("No access"))
        );
        assert_eq!(kept[7], json!("no tab"));
    }

    #[tokio::test]
    async fn every_block_clears_ready() {
        let pool = connect_in_memory().await.unwrap();
        let workers = ["agent", "lost", "failed", "opened"].map(|id| step(id, &[]));
        let id = planned(&pool, &workers).await;
        for (step, state, session) in [
            ("agent", "running", MINE),
            ("lost", "running", SECOND),
            ("failed", "starting", THIRD),
            ("opened", "starting", FOURTH),
        ] {
            seed_claim(&pool, &id, step, state, session).await;
            seed_links(&pool, &id, step).await;
        }
        exec(
            &pool,
            "UPDATE plan_steps SET terminal = 'tab-9' WHERE id = 'lost'",
        )
        .await;
        let row = async |step: &str| {
            let plan = read(&pool, &id).await;
            let found = plan.steps.into_iter().find(|found| found.spec.id == step);
            let found = found.unwrap();
            let links = (found.pr_url, found.ready, found.spec.ticket_url);
            (found.state, links)
        };
        let links = |ready| (Some(PR.to_string()), ready, Some(TICKET.to_string()));
        let blocked = (StepState::Blocked, links(false));

        let input = ReportBlocked {
            session: MINE.into(),
            reason: REASON.into(),
        };
        report_blocked(&pool, &id, "agent", &input).await.unwrap();
        assert_eq!(row("agent").await, blocked, "the agent's block");

        let tab = Tab {
            plan_id: id.clone(),
            step_id: "lost".into(),
            session: SECOND.into(),
            address: "tab-9".into(),
        };
        assert!(block_lost(&pool, &tab, "the tab is gone").await.unwrap());
        assert_eq!(row("lost").await, blocked, "a lost tab");

        let outcome = LaunchOutcome::Blocked {
            address: None,
            reason: "could not open a tab".into(),
            launch_error: "no tab".into(),
        };
        let newly = record_launch(&pool, &id, "failed", THIRD, &outcome).await;
        assert!(newly.unwrap());
        assert_eq!(row("failed").await, blocked, "a failed launch");

        let outcome = LaunchOutcome::Running {
            address: "tab-4".into(),
        };
        record_launch(&pool, &id, "opened", FOURTH, &outcome)
            .await
            .unwrap();
        assert_eq!(row("opened").await, (StepState::Running, links(true)));
    }

    #[tokio::test]
    async fn recovery_claim_keeps_links_and_clears_ready_only_for_fresh_session() {
        let pool = connect_in_memory().await.unwrap();
        for (recovery, session, ready) in [
            (Recovery::Reopen, MINE, true),
            (Recovery::Retry, SECOND, false),
        ] {
            let id = planned(&pool, &[step("a", &[])]).await;
            seed_claim(&pool, &id, "a", "blocked", MINE).await;
            seed_links(&pool, &id, "a").await;
            let seen = recoverable(&pool, &id, "a", recovery).await.unwrap();
            let argv = ["claude".to_string()];
            let role = SelectedRole {
                cli: "claude",
                argv: argv[..].into(),
                role_prompt: String::new(),
                project_prompt: None,
            };
            let stop = running();
            let claim = recovery_claim(&pool, &id, &seen, session.into(), role, &stop);
            claim.await.map(|_| ()).unwrap();
            let after = (Some(PR.to_string()), ready, Some(TICKET.to_string()));
            assert_eq!(links(&pool, &id, "a").await, after, "{recovery:?}");
            let a = &read(&pool, &id).await.steps[0];
            assert_eq!(a.state, StepState::Starting, "{recovery:?}");
            assert_eq!(a.session.as_deref(), Some(session), "{recovery:?}");
        }
    }

    #[tokio::test]
    async fn progress_and_revision_roll_back_together() {
        let pool = connect_in_memory().await.unwrap();
        let id = planned(&pool, &[step("a", &[])]).await;
        seed_claim(&pool, &id, "a", "running", MINE).await;
        let before = stored(&pool, &id).await;
        let input = progress_of(MINE, Some(PR), Some(true), Some(TICKET));
        for (trigger, diagnostic) in [
            (
                "CREATE TRIGGER refuse BEFORE UPDATE ON plan_steps WHEN OLD.id = 'a' \
                 BEGIN SELECT RAISE(ABORT, 'progress step refused'); END",
                "progress step refused",
            ),
            (
                "CREATE TRIGGER refuse BEFORE UPDATE OF revision ON plans BEGIN SELECT CASE \
                 WHEN EXISTS (SELECT 1 FROM plan_steps WHERE plan_id = NEW.id AND id = 'a' \
                 AND pr_url = 'https://github.com/o/r/pull/1') \
                 THEN RAISE(ABORT, 'revision refused after progress write') \
                 ELSE RAISE(ABORT, 'revision refused before progress write') END; END",
                "revision refused after progress write",
            ),
        ] {
            exec(&pool, trigger).await;
            let err = report_progress(&pool, &id, "a", &input).await.unwrap_err();
            assert_eq!(database(&err).message(), diagnostic);
            assert_eq!(stored(&pool, &id).await, before, "{diagnostic}");
            exec(&pool, "DROP TRIGGER refuse").await;
        }
    }
}
