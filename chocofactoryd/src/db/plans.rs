//! Plans and their steps (`plans`, `plan_steps`). A plan's two controls, the
//! planner and the follower, are rows of `plan_steps` under [`PLANNER_ID`]
//! and [`FOLLOWER_ID`]; every other row is a worker.
//!
//! Every write is one transaction whose first statement is a write, so it
//! holds SQLite's writer lock before it reads anything it decides on.

use std::fmt;

use chocofactory_core::plans::{
    CreatePlan, FOLLOWER_ID, PLANNER_ID, PlanContact, PlanDetail, PlanState, PlanStep, PlanSummary,
    ReplacePending, StepSpec, StepState,
};
use chrono::{DateTime, Utc};
use sqlx::types::Json;
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use uuid::Uuid;

use crate::plans::{PlanError, validate_pending};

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
            StoreError::InvalidGraph(err) => err.fmt(f),
            StoreError::Database(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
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

macro_rules! columns {
    () => {
        "id, project_id, title, prompt, ticket, space_id, cwd, paused, cancelled, revision, \
         created_at"
    };
}

#[derive(FromRow)]
struct PlanRow {
    id: String,
    project_id: String,
    title: String,
    prompt: String,
    ticket: Option<String>,
    space_id: String,
    cwd: String,
    paused: bool,
    cancelled: bool,
    revision: i64,
    created_at: DateTime<Utc>,
}

impl PlanRow {
    /// The one derivation of a plan's state, from its flags and its workers.
    fn summary(&self, has_workers: bool, has_unfinished: bool) -> PlanSummary {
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
            revision: self.revision,
            created_at: self.created_at,
        }
    }
}

#[derive(FromRow)]
struct StepRow {
    id: String,
    position: i64,
    role: String,
    cli: Option<String>,
    brief: String,
    needs: Json<Vec<String>>,
    delay: Option<String>,
    state: Json<StepState>,
    result: Option<String>,
    reason: Option<String>,
    finished_at: Option<DateTime<Utc>>,
    session_id: Option<String>,
    terminal: Option<String>,
    launch_error: Option<String>,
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
        let mut workers = self.steps.iter().filter(|step| step.is_worker());
        let has_workers = workers.clone().next().is_some();
        let has_unfinished = workers.any(|step| step.state.0 != StepState::Done);
        self.row.summary(has_workers, has_unfinished)
    }

    fn detail(self) -> Result<PlanDetail, sqlx::Error> {
        let summary = self.summary();
        let contact = |id| {
            let row = self.steps.iter().find(|step| step.id == id);
            row.map(StepRow::contact).transpose()
        };
        let planner = contact(PLANNER_ID)?.ok_or_else(|| {
            sqlx::Error::Decode(format!("plan {} has no planner", self.row.id).into())
        })?;
        let follower = contact(FOLLOWER_ID)?;
        let workers = self.steps.iter().filter(|step| step.is_worker());
        Ok(PlanDetail {
            summary,
            steps: workers.map(StepRow::step).collect(),
            planner,
            follower,
            prompt: self.row.prompt,
            ticket: self.row.ticket,
            space_id: self.row.space_id,
            cwd: self.row.cwd,
        })
    }
}

/// Reads one plan on `conn`, which must be in a transaction for the header and
/// the rows to be of the same moment.
async fn load(conn: &mut SqliteConnection, plan_id: &str) -> Result<Option<Plan>, sqlx::Error> {
    let row =
        sqlx::query_as::<_, PlanRow>(concat!("SELECT ", columns!(), " FROM plans WHERE id = ?"))
            .bind(plan_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let steps = sqlx::query_as::<_, StepRow>(
        "SELECT id, position, role, cli, brief, needs, delay, json_quote(state) AS state, \
         result, reason, finished_at, session_id, terminal, launch_error \
         FROM plan_steps WHERE plan_id = ? ORDER BY position, id",
    )
    .bind(plan_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Some(Plan { row, steps }))
}

/// A mutation's own view of the plan it wrote, read before it commits.
async fn written(conn: &mut SqliteConnection, plan_id: &str) -> Result<PlanDetail, sqlx::Error> {
    let plan = load(conn, plan_id).await?;
    plan.ok_or(sqlx::Error::RowNotFound)?.detail()
}

async fn insert_pending(
    conn: &mut SqliteConnection,
    plan_id: &str,
    position: i64,
    step: &StepSpec,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO plan_steps (plan_id, id, position, role, cli, brief, needs, delay, state) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'pending')",
    )
    .bind(plan_id)
    .bind(&step.id)
    .bind(position)
    .bind(&step.role)
    .bind(&step.cli)
    .bind(&step.brief)
    .bind(Json(&step.needs))
    .bind(&step.delay)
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
    .bind(Utc::now())
    .execute(&mut *tx)
    .await?;
    insert_pending(&mut tx, &id, PLANNER_POSITION, &planner.spec(PLANNER_ID)).await?;
    let detail = written(&mut tx, &id).await?;
    tx.commit().await?;
    Ok(detail)
}

/// A project's plans, oldest first.
pub async fn list(pool: &SqlitePool, project_id: &str) -> Result<Vec<PlanSummary>, sqlx::Error> {
    #[derive(FromRow)]
    struct Listed {
        #[sqlx(flatten)]
        row: PlanRow,
        has_workers: bool,
        has_unfinished: bool,
    }
    let plans = sqlx::query_as::<_, Listed>(concat!(
        "SELECT ",
        columns!(),
        ", EXISTS (SELECT 1 FROM plan_steps s WHERE s.plan_id = plans.id \
         AND s.id NOT IN (?1, ?2)) AS has_workers, \
         EXISTS (SELECT 1 FROM plan_steps s WHERE s.plan_id = plans.id \
         AND s.id NOT IN (?1, ?2) AND s.state != 'done') AS has_unfinished \
         FROM plans WHERE project_id = ?3 ORDER BY created_at, id"
    ))
    .bind(PLANNER_ID)
    .bind(FOLLOWER_ID)
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(plans
        .iter()
        .map(|plan| plan.row.summary(plan.has_workers, plan.has_unfinished))
        .collect())
}

/// One plan in full, or `None` if there is no such plan.
pub async fn detail(pool: &SqlitePool, plan_id: &str) -> Result<Option<PlanDetail>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let plan = load(&mut tx, plan_id).await?;
    tx.commit().await?;
    plan.map(Plan::detail).transpose()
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
    let detail = written(&mut tx, plan_id).await?;
    tx.commit().await?;
    Ok(detail)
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
    use std::error::Error as _;
    use std::path::PathBuf;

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

    /// Puts a row in `state` with the identity, receipt and progress data
    /// that later writers would leave.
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
    async fn stored(pool: &SqlitePool, plan_id: &str) -> Vec<String> {
        let mut rows = Vec::new();
        for sql in [
            "SELECT json_array(id, project_id, title, prompt, ticket, space_id, cwd, paused, \
             cancelled, revision) FROM plans WHERE id = ?",
            "SELECT json_array(id, position, role, cli, brief, needs, delay, state, result, \
             reason, finished_at, session_id, argv, terminal, launch_error, first_opened_at) \
             FROM plan_steps WHERE plan_id = ? ORDER BY position, id",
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

    fn database(err: &StoreError) -> &dyn DatabaseError {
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

        let plan = seed(&pool, &project).await;
        let id = &plan.summary.id;
        assert_eq!(Uuid::parse_str(id).unwrap().to_string(), *id);
        assert_eq!(
            stored(&pool, id).await,
            [
                format!(
                    r#"["{id}","{project}","Ship it","Build the whole thing","T-7","space-7f3a","/Users/me/projects/demo",0,0,0]"#
                ),
                r#"["@planner",-2,"planner-role","claude","","[]",null,"pending",null,null,null,null,null,null,null,null]"#
                    .to_string(),
            ]
        );
        assert_eq!(plan.summary.state, PlanState::Planning);
        assert_eq!(plan.planner.role, "planner-role");
        assert_eq!((plan.follower.as_ref(), plan.steps.len()), (None, 0));
        assert_eq!(read(&pool, id).await, plan);
        assert_eq!(list(&pool, &project).await.unwrap(), [plan.summary]);
        assert!(has_for_project(&pool, &project).await.unwrap());
        assert!(!has_for_project(&pool, &gone).await.unwrap());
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
        let controls: Vec<(String, i64)> = sqlx::query_as(
            "SELECT id, position FROM plan_steps WHERE id LIKE '@%' ORDER BY position",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            controls,
            [(PLANNER_ID.into(), -2), (FOLLOWER_ID.into(), -1)]
        );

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
        }
        let summary = |plan: &str, title: &str, created_at| PlanSummary {
            id: plan.into(),
            project_id: project.clone(),
            title: title.into(),
            state: PlanState::Planning,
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

        // A missing or malformed control is an error, not a made-up contact.
        let err = detail(&pool, "zzzz-older").await.unwrap_err();
        assert!(matches!(err, sqlx::Error::Decode(_)), "{err:?}");
        assert!(err.to_string().contains("has no planner"), "{err}");
        exec(
            &pool,
            "UPDATE plan_steps SET cli = NULL WHERE id = '@follower'",
        )
        .await;
        let err = detail(&pool, &id).await.unwrap_err();
        assert!(matches!(err, sqlx::Error::Decode(_)), "{err:?}");
        assert!(err.to_string().contains("@follower has no cli"), "{err}");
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
        assert_eq!(err.to_string(), "the plan has no steps");
        assert!(err.source().is_some_and(|source| source.is::<PlanError>()));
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
        assert_eq!(err.to_string(), "the plan is finished");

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
            assert_eq!(err.to_string(), "the plan is cancelled");
        }

        assert_eq!(detail(&pool, "no-such-plan").await.unwrap(), None);
        let err = replace(&pool, "no-such-plan", 0, &[step("y", &[])])
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::MissingPlan), "{err:?}");
        assert_eq!(err.to_string(), "no such plan");
        assert!(err.source().is_none());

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
        assert!(err.to_string().ends_with("revision refused"), "{err}");
        assert!(
            err.source()
                .is_some_and(|source| source.is::<sqlx::Error>())
        );
    }
}
