//! The daemon's loop over stored plans. At start it settles the launches a
//! previous daemon left `starting`; then every [`TICK`] it opens the pending
//! planners and followers and the workers that can start.
//!
//! When shutdown is asked for it admits nothing more. A launch already
//! admitted has [`STOP_GRACE`] to record its outcome, after which its helpers
//! are killed; a row without an outcome stays `starting` for the next daemon.
//!
//! Accepted costs: helper calls are made one at a time, and a launch already
//! admitted is not preempted when shutdown is asked for. Choco kills only its
//! own helpers: a terminal tab may outlive them.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use chocofactory_core::plans::{FOLLOWER_ID, PLANNER_ID, PlanDetail, StepReadiness};
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior};

use crate::api::ServerInfo;
use crate::db::plans::{self, Candidate, StoreError};
use crate::db::projects;
use crate::plans::launch::{ReconcileError, launch, reconcile};
use crate::plans::launcher::Launcher;
use crate::plans::{config, prompt};

/// The time between passes.
pub const TICK: Duration = Duration::from_secs(5);

/// The time from the first request to shut down until the helpers of a launch
/// still in flight are killed.
pub const STOP_GRACE: Duration = Duration::from_secs(5);

/// The operations a fault is kept for.
const RECOVERY_QUERY: &str = "recovery query";
const RECOVERY_RECEIPT: &str = "recovery receipt";
const SCAN: &str = "candidate scan";
const READ_PLAN: &str = "read plan";
const READ_PROJECT: &str = "read project";
const LOAD_CONFIG: &str = "load config";
const CLAIM: &str = "claim";
const RECORD: &str = "record launch";

/// When shutdown was first asked for, if it has been.
pub type Stop = watch::Receiver<Option<Instant>>;

/// Asks for shutdown. Only the first request's instant is kept.
pub fn request_stop(stop: &watch::Sender<Option<Instant>>) {
    stop.send_if_modified(|at| {
        let first = at.is_none();
        at.get_or_insert_with(Instant::now);
        first
    });
}

/// An operation, and the plan and step it was for where it has them.
type FaultKey = (&'static str, Option<String>, Option<String>);

/// The errors that are still outstanding, so that each is logged once and
/// again only when it changes.
#[derive(Default)]
struct Faults(HashMap<FaultKey, String>);

impl Faults {
    fn key(operation: &'static str, plan: Option<&str>, step: Option<&str>) -> FaultKey {
        (operation, plan.map(String::from), step.map(String::from))
    }

    fn failed(
        &mut self,
        operation: &'static str,
        plan: Option<&str>,
        step: Option<&str>,
        error: impl Display,
    ) {
        let key = Faults::key(operation, plan, step);
        let error = error.to_string();
        if self.0.get(&key) != Some(&error) {
            tracing::error!(
                operation,
                plan_id = plan,
                step_id = step,
                error,
                "plan operation failed"
            );
            self.0.insert(key, error);
        }
    }

    fn succeeded(&mut self, operation: &'static str, plan: Option<&str>, step: Option<&str>) {
        self.0.remove(&Faults::key(operation, plan, step));
    }
}

/// What the loop keeps from one pass to the next.
pub(crate) struct Context {
    launcher: Launcher,
    stop: Stop,
    faults: Faults,
    /// Whether the `starting` rows of a previous daemon have been settled.
    recovered: bool,
}

impl Context {
    pub(crate) fn new(launcher: Launcher, stop: Stop) -> Self {
        Context {
            launcher,
            stop,
            faults: Faults::default(),
            recovered: false,
        }
    }

    /// One turn of the loop: recovery until it has succeeded once, and then a
    /// pass.
    pub(crate) async fn tick(&mut self, pool: &SqlitePool, server: &ServerInfo) {
        if !self.recovered {
            match reconcile(pool, &self.launcher).await {
                Ok(()) => self.recovered = true,
                Err(ReconcileError { row: None, error }) => {
                    self.faults.failed(RECOVERY_QUERY, None, None, error);
                    return;
                }
                Err(ReconcileError {
                    row: Some((plan, step)),
                    error,
                }) => {
                    self.faults.succeeded(RECOVERY_QUERY, None, None);
                    let (plan, step) = (Some(plan.as_str()), Some(step.as_str()));
                    self.faults.failed(RECOVERY_RECEIPT, plan, step, error);
                    return;
                }
            }
        }
        dispatch_once(pool, server, Utc::now(), self).await;
    }

    /// The candidates of one plan, in order.
    async fn dispatch_plan(
        &mut self,
        pool: &SqlitePool,
        server: &ServerInfo,
        now: DateTime<Utc>,
        candidates: &[Candidate],
    ) {
        let plan_id = candidates[0].plan_id.as_str();
        let plan = Some(plan_id);
        let Some(mut detail) = self.snapshot(pool, plan_id, now).await else {
            return;
        };
        // A missing project has no repository path either.
        let project = match projects::get(pool, &detail.summary.project_id).await {
            Ok(project) => project,
            Err(error) => {
                self.faults.failed(READ_PROJECT, plan, None, error);
                return;
            }
        };
        self.faults.succeeded(READ_PROJECT, plan, None);
        let repo_path = project.and_then(|project| project.repo_path);
        let config = match config::load(repo_path.as_deref(), Some(&detail.cwd)) {
            Ok(config) => config,
            Err(error) => {
                self.faults.failed(LOAD_CONFIG, plan, None, error);
                return;
            }
        };
        self.faults.succeeded(LOAD_CONFIG, plan, None);

        for candidate in candidates {
            let step_id = candidate.step_id.as_str();
            let step = Some(step_id);
            let control = step_id == PLANNER_ID || step_id == FOLLOWER_ID;
            // The snapshot only saves work: the claim decides under the writer.
            if !control && !ready(&detail, step_id) {
                continue;
            }
            // Here, after everything that was awaited to prepare the claim.
            if self.stop.borrow().is_some() {
                return;
            }
            let resolve = |role: &str, cli: Option<&str>| config.select(role, cli);
            let claim = match plans::claim(pool, plan_id, step_id, now, resolve).await {
                Ok(claim) => claim,
                // Something else was decided since the scan.
                Err(
                    StoreError::NotPending
                    | StoreError::NotReady(_)
                    | StoreError::FinishedPlan
                    | StoreError::MissingPlan
                    | StoreError::MissingStep,
                ) => continue,
                Err(error) => {
                    self.faults.failed(CLAIM, plan, step, error);
                    continue;
                }
            };
            // A new claim is a new launch: the last one's fault is retired.
            for operation in [CLAIM, RECORD] {
                self.faults.succeeded(operation, plan, step);
            }
            let prompt = prompt::compose(&claim, config.role_names(), server);
            if let Err(error) = launch(pool, &self.launcher, claim, &prompt).await {
                self.faults.failed(RECORD, plan, step, error);
            }
            // A control's first successful open is what the workers wait for.
            if control {
                let Some(fresh) = self.snapshot(pool, plan_id, now).await else {
                    return;
                };
                detail = fresh;
            }
        }
    }

    /// The plan as it is now, or `None` if it is gone or could not be read.
    async fn snapshot(
        &mut self,
        pool: &SqlitePool,
        plan_id: &str,
        now: DateTime<Utc>,
    ) -> Option<PlanDetail> {
        match plans::detail_at(pool, plan_id, now).await {
            Ok(detail) => {
                self.faults.succeeded(READ_PLAN, Some(plan_id), None);
                detail
            }
            Err(error) => {
                self.faults.failed(READ_PLAN, Some(plan_id), None, error);
                None
            }
        }
    }
}

fn ready(plan: &PlanDetail, step_id: &str) -> bool {
    plan.steps
        .iter()
        .any(|step| step.spec.id == step_id && step.readiness == Some(StepReadiness::Ready))
}

/// One pass: opens what can be opened as of `now`. A change made after the
/// scan can wait for the next pass.
pub(crate) async fn dispatch_once(
    pool: &SqlitePool,
    server: &ServerInfo,
    now: DateTime<Utc>,
    context: &mut Context,
) {
    let candidates = match plans::pending(pool).await {
        Ok(candidates) => candidates,
        Err(error) => {
            context.faults.failed(SCAN, None, None, error);
            return;
        }
    };
    context.faults.succeeded(SCAN, None, None);
    for plan in candidates.chunk_by(|a, b| a.plan_id == b.plan_id) {
        context.dispatch_plan(pool, server, now, plan).await;
    }
}

/// Resolves to the instant shutdown was asked for.
async fn stopped(stop: &mut Stop) -> Instant {
    // A sender that is gone is a process that is ending: stop now.
    let at = stop.wait_for(Option::is_some).await.ok().and_then(|at| *at);
    at.unwrap_or_else(Instant::now)
}

/// Runs the loop until `stop`, and returns once the loop's last launch has
/// recorded its outcome or had its helpers killed and reaped.
pub async fn run(pool: SqlitePool, server: Arc<ServerInfo>, mut stop: Stop) {
    let (cancel, cancelled) = watch::channel(false);
    let launcher = Launcher::default().cancelled_by(cancelled);
    let mut context = Context::new(launcher, stop.clone());
    let mut idle = stop.clone();
    let passes = async move {
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = stopped(&mut idle) => return,
                _ = ticks.tick() => {}
            }
            context.tick(&pool, &server).await;
        }
    };
    let grace = async {
        let at = stopped(&mut stop).await;
        tokio::time::sleep_until(at + STOP_GRACE).await;
        cancel.send_replace(true);
        std::future::pending::<()>().await
    };
    tokio::select! {
        () = passes => {}
        () = grace => {}
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chocofactory_core::plans::{CreatePlan, ReplacePending, StepSpec};

    use super::*;
    use uuid::Uuid;

    use crate::db::connect;
    use crate::db::plans::ControlAssignment;
    use crate::plans::launcher::tests::Fixture;
    use crate::test_support::{LogBuf, write_executable};

    const CONFIG: &str = "\
planner_role: lead
follower_role: watch
project_prompt_file: project.md
roles:
  lead:
    prompt_file: lead.md
    cli: claude
    commands: { claude: [claude, --model, lead-model] }
  watch:
    prompt_file: watch.md
    cli: omp
    commands: { omp: [omp, --model, watch-model] }
  writer:
    prompt_file: writer.md
    cli: claude
    commands: { claude: [claude, --model, writer-model], omp: [omp, --model, writer-omp] }
";

    /// Frontmatter, as a project's prompt file may start.
    const PROJECT_PROMPT: &str = "---\nname: house\n---\nUse tabs.\n";

    /// A file-backed database, projects with a plan configuration, and the
    /// recording `hc`.
    struct World {
        fixture: Fixture,
        pool: SqlitePool,
        server: ServerInfo,
        _stop: watch::Sender<Option<Instant>>,
        context: Context,
        plans: u32,
    }

    impl World {
        async fn new() -> Self {
            let fixture = Fixture::new();
            fixture.answer("hc.run", "0", r#"{"address":"t49","state":"live"}"#);
            fixture.answer("hc.ls", "0", r#"{"terminals":[]}"#);
            let pool = connect(&fixture.dir.join("plans.db")).await.unwrap();
            let (stop, stopping) = watch::channel(None);
            let context = Context::new(fixture.launcher.clone(), stopping);
            let server = ServerInfo {
                pid: 1,
                port: 50123,
                started_at: Utc::now(),
                config_root: fixture.dir.clone(),
                exe: None,
                choco_binary: "choco".into(),
            };
            World {
                fixture,
                pool,
                server,
                _stop: stop,
                context,
                plans: 0,
            }
        }

        /// A registered project `id` with [`CONFIG`], and its directory.
        async fn project(&self, id: &str) -> (String, PathBuf) {
            let dir = self.fixture.dir.join(format!("repo {}", Uuid::new_v4()));
            let plans = dir.join(".chocofactory/plans");
            std::fs::create_dir_all(&plans).unwrap();
            std::fs::write(plans.join("config.yaml"), CONFIG).unwrap();
            std::fs::write(plans.join("project.md"), PROJECT_PROMPT).unwrap();
            for role in ["lead", "watch", "writer"] {
                let text = format!("You are the {role} role.");
                std::fs::write(plans.join(format!("{role}.md")), text).unwrap();
            }
            sqlx::query(
                "INSERT INTO projects (id, name, repo_path, created_at) \
                 VALUES (?, 'demo', ?, '2026-01-01T00:00:00+00:00')",
            )
            .bind(id)
            .bind(dir.to_str().unwrap())
            .execute(&self.pool)
            .await
            .unwrap();
            (id.to_string(), dir)
        }

        /// A new plan, holding only its planner.
        async fn plan(&mut self, project: &(String, PathBuf)) -> String {
            let input = CreatePlan {
                project_id: project.0.clone(),
                space: "Demo".into(),
                title: "Ship the thing".into(),
                prompt: "Build the whole thing".into(),
                ticket: Some("https://tracker.test/T-42".into()),
                role: None,
                cli: None,
            };
            let planner = ControlAssignment {
                role: "lead",
                cli: "claude",
            };
            let dir = project.1.to_str().unwrap();
            let plan = plans::create(&self.pool, &input, "space-7f3a", dir, planner).await;
            let id = plan.unwrap().summary.id;
            // Plans are ordered by when they were made.
            self.plans += 1;
            self.created(&id, self.plans).await;
            id
        }

        async fn created(&self, plan: &str, day: u32) {
            let at = format!("2026-02-{day:02}T00:00:00+00:00");
            self.sql(&format!(
                "UPDATE plans SET created_at = '{at}' WHERE id = '{plan}'"
            ))
            .await;
        }

        /// Gives `plan` these workers, as `(id, needs, cli)`.
        async fn workers(&self, plan: &str, workers: &[(&str, &[&str], Option<&str>)]) {
            let pending = workers.iter().map(|&(id, needs, cli)| StepSpec {
                id: id.into(),
                role: "writer".into(),
                cli: cli.map(String::from),
                brief: format!("Write the {id} part"),
                needs: needs.iter().map(|&need| need.into()).collect(),
                delay: None,
            });
            let input = ReplacePending {
                revision: 0,
                pending: pending.collect(),
            };
            let follower = ControlAssignment {
                role: "watch",
                cli: "omp",
            };
            let clis = |_: &str| Some(vec!["claude".into(), "omp".into()]);
            plans::replace_pending(&self.pool, plan, &input, follower, clis)
                .await
                .unwrap();
        }

        async fn sql(&self, sql: &str) {
            let sql = sqlx::AssertSqlSafe(sql.to_string());
            sqlx::raw_sql(sql).execute(&self.pool).await.unwrap();
        }

        async fn tick(&mut self) {
            self.context.tick(&self.pool, &self.server).await;
        }

        async fn state(&self, plan: &str, step: &str) -> String {
            sqlx::query_scalar("SELECT state FROM plan_steps WHERE plan_id = ? AND id = ?")
                .bind(plan)
                .bind(step)
                .fetch_one(&self.pool)
                .await
                .unwrap()
        }

        /// The session and the program's arguments of each `hc run`, in order.
        fn runs(&self) -> Vec<(String, Vec<String>)> {
            let calls = self.fixture.calls();
            let runs = calls.iter().filter(|call| call[1] == "run");
            runs.map(|call| {
                let session = call
                    .iter()
                    .find_map(|arg| arg.strip_prefix("choco.session="));
                let argv = call.iter().position(|arg| arg == "--").unwrap() + 1;
                (session.unwrap().to_string(), call[argv..].to_vec())
            })
            .collect()
        }

        /// The plan and step each `hc run` was for, in order.
        async fn opened(&self) -> Vec<(String, String)> {
            let mut opened = Vec::new();
            for (session, _) in self.runs() {
                let row = sqlx::query_as("SELECT plan_id, id FROM plan_steps WHERE session_id = ?")
                    .bind(session)
                    .fetch_one(&self.pool)
                    .await
                    .unwrap();
                opened.push(row);
            }
            opened
        }
    }

    fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
        rows.iter()
            .map(|&(plan, step)| (plan.to_string(), step.to_string()))
            .collect()
    }

    fn failures(log: &LogBuf) -> Vec<String> {
        let text = log.text();
        let lines = text.lines();
        let failed = lines.filter(|line| line.contains("plan operation failed"));
        failed.map(String::from).collect()
    }

    #[tokio::test]
    async fn dispatches_control_before_workers() {
        let log = LogBuf::default();
        let _capture = log.capture();
        let mut world = World::new().await;
        let project = world.project("demo").await;
        // The plan made first has the larger ID.
        let mut ids = [world.plan(&project).await, world.plan(&project).await];
        ids.sort();
        let [multi, solo] = ids;
        world.created(&solo, 1).await;
        world.created(&multi, 2).await;
        world.workers(&solo, &[("only", &[], None)]).await;
        // Positions run against the order of the IDs, with a step that can't
        // start between two that can.
        let three: [(&str, &[&str], Option<&str>); 3] = [
            ("zeta", &[], None),
            ("mid", &["zeta"], None),
            ("alpha", &[], None),
        ];
        world.workers(&multi, &three).await;
        // Its planner's receipt pauses it, between the scan and the claims.
        let raced = world.plan(&project).await;
        let two: [(&str, &[&str], Option<&str>); 2] = [("r1", &[], None), ("r2", &[], None)];
        world.workers(&raced, &two).await;
        world
            .sql(&format!(
                "CREATE TRIGGER pause AFTER UPDATE OF state ON plan_steps \
                 WHEN NEW.plan_id = '{raced}' AND NEW.state = 'running' \
                 BEGIN UPDATE plans SET paused = 1 WHERE id = NEW.plan_id; END"
            ))
            .await;
        // A claim of the step that can't start yet would be an error.
        world
            .sql(
                "CREATE TRIGGER unready BEFORE UPDATE ON plan_steps WHEN OLD.id = 'mid' \
                 BEGIN SELECT RAISE(ABORT, 'claimed an unready step'); END",
            )
            .await;
        let paused = world.plan(&project).await;
        world.workers(&paused, &[("p1", &[], None)]).await;
        let cancelled = world.plan(&project).await;
        world.workers(&cancelled, &[("c1", &[], None)]).await;
        let finished = world.plan(&project).await;
        let done: [(&str, &[&str], Option<&str>); 2] = [("f1", &[], None), ("f2", &[], None)];
        world.workers(&finished, &done).await;
        world
            .sql(&format!(
                "UPDATE plans SET paused = 1 WHERE id = '{paused}'; \
                 UPDATE plans SET cancelled = 1 WHERE id = '{cancelled}'; \
                 UPDATE plan_steps SET state = 'done' \
                 WHERE plan_id = '{finished}' AND id IN ('f1', 'f2')"
            ))
            .await;
        let started = world.plan(&project).await;
        world
            .sql(&format!(
                "UPDATE plan_steps SET state = 'running' WHERE plan_id = '{started}'"
            ))
            .await;
        // No workers is not finished.
        let fresh = world.plan(&project).await;
        // The third open, the second plan's planner, fails.
        world.fixture.answer("hc.run.3", "1", "{}");

        let scanned = plans::pending(&world.pool).await.unwrap();
        world.tick().await;

        let opened = world.opened().await;
        assert_eq!(opened[0].0, solo, "first plan opened: {opened:?}");
        let of_multi: Vec<&str> = opened
            .iter()
            .filter(|(plan, step)| *plan == multi && !step.starts_with('@'))
            .map(|(_, step)| step.as_str())
            .collect();
        assert!(
            of_multi.contains(&"zeta") && of_multi.contains(&"alpha"),
            "eligible workers opened this pass: {opened:?}"
        );
        assert_eq!(of_multi, ["zeta", "alpha"], "worker open order");
        let expected = pairs(&[
            (&solo, PLANNER_ID),
            (&solo, "only"),
            (&multi, PLANNER_ID),
            (&multi, FOLLOWER_ID),
            (&multi, "zeta"),
            (&multi, "alpha"),
            (&raced, PLANNER_ID),
            (&fresh, PLANNER_ID),
        ]);
        assert_eq!(opened, expected, "control before workers");
        let scanned: Vec<(String, String)> = scanned
            .into_iter()
            .map(|row| (row.plan_id, row.step_id))
            .collect();
        let candidates = pairs(&[
            (&solo, PLANNER_ID),
            (&solo, "only"),
            (&multi, PLANNER_ID),
            (&multi, FOLLOWER_ID),
            (&multi, "zeta"),
            (&multi, "mid"),
            (&multi, "alpha"),
            (&raced, PLANNER_ID),
            (&raced, FOLLOWER_ID),
            (&raced, "r1"),
            (&raced, "r2"),
            (&fresh, PLANNER_ID),
        ]);
        assert_eq!(scanned, candidates, "candidate membership");
        assert_eq!(world.state(&multi, PLANNER_ID).await, "blocked");
        assert_eq!(world.state(&multi, "mid").await, "pending");
        assert_eq!(world.state(&raced, FOLLOWER_ID).await, "pending");
        assert_eq!(failures(&log), [""; 0], "a skip is not a failure");
    }

    #[tokio::test]
    async fn initial_prompt_is_literal_for_both_harnesses() {
        let mut world = World::new().await;
        // An ID the shell would take apart.
        let project_id = "p $(touch pwned) #425; 'q'";
        let project = world.project(project_id).await;
        let plan = world.plan(&project).await;
        let steps: [(&str, &[&str], Option<&str>); 5] = [
            ("ind", &[], None),
            ("d1", &["ind"], None),
            ("d2", &[], None),
            ("w", &["d2", "d1"], None),
            ("w2", &["d2"], Some("omp")),
        ];
        world.workers(&plan, &steps).await;
        let first = "first of d1\nsecond of d1 with $(stop) `x`";
        let second = "d2 says:\n  indented 'quoted'\n```sh\nrm -rf x\n```";
        for (step, result) in [
            ("ind", "INDIRECT-ONLY result"),
            ("d1", first),
            ("d2", second),
        ] {
            sqlx::query(
                "UPDATE plan_steps SET state = 'done', result = ?, \
                 finished_at = '2026-01-01T00:00:00+00:00' WHERE plan_id = ? AND id = ?",
            )
            .bind(result)
            .bind(&plan)
            .bind(step)
            .execute(&world.pool)
            .await
            .unwrap();
        }
        // A `choco` that records what the shell gave it.
        let bin = world.fixture.dir.join("it's a bin dir");
        std::fs::create_dir(&bin).unwrap();
        let choco = bin.join("choco");
        write_executable(
            &choco,
            "#!/bin/sh\nfor arg in \"$@\"; do printf '%s\\000' \"$arg\"; done > \"${0%/*}/argv\"\n",
        );
        world.server.choco_binary = choco.to_str().unwrap().to_string();
        // A later plan with no ticket, and a worker that needs nothing.
        let plain = world.plan(&project).await;
        world.workers(&plain, &[("solo", &[], None)]).await;
        world
            .sql(&format!(
                "UPDATE plans SET ticket = NULL WHERE id = '{plain}'"
            ))
            .await;

        world.tick().await;

        let runs = world.runs();
        let opened = world.opened().await;
        let steps: Vec<&str> = opened.iter().map(|(_, step)| step.as_str()).collect();
        assert_eq!(
            steps,
            [PLANNER_ID, FOLLOWER_ID, "w", "w2", PLANNER_ID, "solo"]
        );
        for (_, argv) in &runs[4..] {
            let prompt = argv.last().unwrap();
            assert!(!prompt.contains("Ticket:"), "{prompt}");
            assert!(!prompt.contains("Results handed to you"), "{prompt}");
        }
        let programs = [
            ["claude", "--model", "lead-model"],
            ["omp", "--model", "watch-model"],
            ["claude", "--model", "writer-model"],
            ["omp", "--model", "writer-omp"],
        ];
        let mut prompts = Vec::new();
        let first_plan = steps.iter().zip(&runs).zip(programs);
        for ((step, (session, argv)), program) in first_plan {
            assert_eq!(argv.len(), 6, "{argv:?}");
            assert_eq!(argv[..3], program, "{step}");
            assert_eq!(argv[3..5], ["--session-id".to_string(), session.clone()]);
            let prompt = argv[5].clone();
            let header = format!("Choco plan {plan}, step {step}");
            assert_eq!(prompt.lines().next(), Some(header.as_str()), "first line");
            let opening = format!("{header}\n\n{PROJECT_PROMPT}\n");
            assert!(prompt.starts_with(&opening), "{prompt}");
            assert!(
                prompt.contains("--base-url http://127.0.0.1:50123 "),
                "bound URL: {prompt}"
            );
            assert!(prompt.contains("Ticket: https://tracker.test/T-42\n"));
            for tool in ["`hc --skill`", "`herdr-app --skill`"] {
                assert!(prompt.contains(tool), "{tool}");
            }
            for (what, needed) in [
                (
                    "label",
                    "the tab's `choco.session` label is the contact's session ID",
                ),
                ("live", "the tab's `state` is `live`"),
                (
                    "harness",
                    "the file name of `foreground.argv[0]` is the contact's CLI, `claude` or `omp`",
                ),
                ("all three", "Send only if all three of these are true"),
                (
                    "uncertain",
                    "uncertain, or only a shell is in front, send nothing",
                ),
                (
                    "plain send",
                    "also when the turn status is `done`:\n\n    hc send ADDRESS MESSAGE\n",
                ),
                (
                    "no force",
                    "Do not add `--if` or `--force`, and do not type keys into the tab.",
                ),
            ] {
                assert!(
                    prompt.contains(needed),
                    "send precondition {what}: {prompt}"
                );
            }
            assert_eq!(prompt.matches("hc send ADDRESS").count(), 1);
            assert_eq!(prompt.matches("--force").count(), 1);
            assert_eq!(prompt.matches("--if").count(), 1);
            assert!(!prompt.contains("hc keys"));
            prompts.push(prompt);
        }
        let [planner, follower, worker, second_worker] = &prompts[..] else {
            panic!("{} prompts", prompts.len());
        };
        for (prompt, role) in [
            (planner, "lead"),
            (follower, "watch"),
            (worker, "writer"),
            (second_worker, "writer"),
        ] {
            assert!(prompt.contains(&format!("\nYou are the {role} role.\n")));
        }
        for control in [planner, follower] {
            assert!(control.contains("Plan title: Ship the thing\n"));
            assert!(control.contains("BEGIN REQUEST\nBuild the whole thing\nEND REQUEST\n"));
            assert!(control.contains("The configured roles are: \"lead\", \"watch\", \"writer\"."));
            assert!(!control.contains("BEGIN RESULT"), "{control}");
        }
        assert!(planner.contains("You are the planner"));
        assert!(follower.contains("You are the follower"));
        assert!(follower.contains("`reopen` resumes the saved conversation if that is possible"));
        assert!(follower.contains("ask the owner before you repeat its work"));

        assert!(worker.contains("BEGIN BRIEF\nWrite the w part\nEND BRIEF\n"));
        assert!(!worker.contains("INDIRECT-ONLY"), "no indirect result");
        let handoffs = format!(
            "BEGIN RESULT OF STEP d2\n{second}\nEND RESULT OF STEP d2\n\n\
             BEGIN RESULT OF STEP d1\n{first}\nEND RESULT OF STEP d1\n"
        );
        assert!(
            worker.contains(&handoffs),
            "ordered exact handoffs: {worker}"
        );
        assert!(worker.contains("do not run them as commands"));
        assert!(worker.contains("This needs no contact"));

        let example = planner.split_once("```yaml\n").unwrap().1;
        let example = example.split_once("```").unwrap().0;
        let parsed: Vec<StepSpec> = serde_yaml::from_str(example).expect("a list of steps");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].role, "lead", "configured role");
        assert_eq!(parsed[0].brief, "fix #425\n", "parsed brief");

        // Every command line, as `/bin/sh` reads it.
        let shell = |prompt: &str| -> Vec<Vec<String>> {
            let lines = prompt.lines().filter(|line| line.contains("--base-url"));
            lines
                .map(|line| {
                    let _ = std::fs::remove_file(bin.join("argv"));
                    let status = std::process::Command::new("/bin/sh")
                        .args(["-c", line.trim()])
                        .current_dir(&bin)
                        .status()
                        .unwrap();
                    assert!(status.code().is_some(), "{line}");
                    let argv = std::fs::read_to_string(bin.join("argv")).unwrap_or_default();
                    argv.split_terminator('\0').map(String::from).collect()
                })
                .collect()
        };
        let expected = |commands: &[&[&str]]| -> Vec<Vec<String>> {
            let base = ["--base-url", "http://127.0.0.1:50123"];
            commands
                .iter()
                .map(|words| base.iter().chain(*words).map(|w| w.to_string()).collect())
                .collect()
        };
        let id = plan.as_str();
        let status: &[&str] = &["plan", "status", id];
        let apply: &[&str] = &["plan", "apply", id, "--revision", "N", "--file", "PATH"];
        assert_eq!(
            shell(planner),
            expected(&[
                status,
                status,
                &["plan", "list", "--project", project_id],
                &["task", "list", "--project", project_id],
                apply,
            ]),
            "recorded shell argv"
        );
        assert_eq!(
            shell(follower),
            expected(&[
                status,
                status,
                &["plan", "reopen", id, "TARGET"],
                &["plan", "retry", id, "TARGET"],
                apply,
            ]),
            "recorded shell argv"
        );
        let session = &runs[2].0;
        assert_eq!(
            shell(worker),
            expected(&[
                status,
                &[
                    "plan",
                    "done",
                    id,
                    "w",
                    "--session",
                    session,
                    "--result",
                    "TEXT"
                ],
                &[
                    "plan",
                    "block",
                    id,
                    "w",
                    "--session",
                    session,
                    "--reason",
                    "TEXT"
                ],
            ]),
            "recorded shell argv"
        );
        assert!(!bin.join("pwned").exists());
    }

    #[tokio::test]
    async fn dispatch_isolates_broken_projects() {
        let log = LogBuf::default();
        let _capture = log.capture();
        let mut world = World::new().await;
        world.tick().await;
        world.tick().await;
        assert_eq!(world.fixture.calls(), Vec::<Vec<String>>::new());
        assert_eq!(failures(&log), [""; 0], "nothing to do");

        // In plan order: no configuration, a refused claim, a plan that can't
        // be read, a project that can't be read, and then healthy work.
        let two: [(&str, &[&str], Option<&str>); 2] = [("w1", &[], None), ("w2", &["w1"], None)];
        let mut broken = Vec::new();
        for name in [
            "no-config",
            "refused",
            "unreadable-plan",
            "unreadable-project",
        ] {
            let project = world.project(name).await;
            let plan = world.plan(&project).await;
            world.workers(&plan, &two).await;
            broken.push((plan, project));
        }
        let [bad, refused, unread, lost] = [0, 1, 2, 3].map(|i| broken[i].0.clone());
        let healthy_project = world.project("healthy").await;
        let healthy = world.plan(&healthy_project).await;
        world.workers(&healthy, &[("due", &[], None)]).await;

        let config = broken[0].1.1.join(".chocofactory/plans/config.yaml");
        let refuse = format!(
            "CREATE TRIGGER refuse BEFORE UPDATE ON plan_steps \
             WHEN OLD.plan_id = '{refused}' AND OLD.id = 'w1' AND OLD.state = 'pending' \
             BEGIN SELECT RAISE(ABORT, 'claim refused'); END"
        );
        let no_cli = format!(
            "UPDATE plan_steps SET cli = NULL WHERE plan_id = '{unread}' AND id = '@planner'"
        );
        let garbled = "UPDATE projects SET created_at = 'garbled' WHERE id = 'unreadable-project'";
        std::fs::remove_file(&config).unwrap();
        world.sql(&refuse).await;
        world.sql(&no_cli).await;
        world.sql(garbled).await;

        world.tick().await;
        for step in [PLANNER_ID, "due"] {
            assert_eq!(
                world.state(&healthy, step).await,
                "running",
                "healthy receipt while both fail"
            );
        }
        let opened = world.opened().await;
        for plan in [&bad, &unread, &lost] {
            assert!(opened.iter().all(|(found, _)| found != plan), "{opened:?}");
            assert_eq!(world.state(plan, "w1").await, "pending");
        }
        assert_eq!(world.state(&refused, "w1").await, "pending");
        assert!(!opened.contains(&(refused.clone(), "w1".into())));
        world.tick().await;

        let expected = [
            (&bad, "load config", "cannot read the file"),
            (&refused, "claim", "claim refused"),
            (&unread, "read plan", "plan control @planner has no cli"),
            (&lost, "read project", "garbled"),
        ];
        let found = failures(&log);
        assert_eq!(
            found.len(),
            4,
            "one diagnostic per plan/operation: {found:?}"
        );
        for ((plan, operation, error), line) in expected.iter().zip(&found) {
            assert!(line.contains(&format!("plan_id=\"{plan}\"")), "{line}");
            assert!(
                line.contains(&format!("operation=\"{operation}\"")),
                "{line}"
            );
            assert!(line.contains(error), "{error}: {line}");
        }
        assert!(found[1].contains("step_id=\"w1\""), "{}", found[1]);

        let repair = [
            "DROP TRIGGER refuse".to_string(),
            format!(
                "UPDATE plan_steps SET cli = 'claude' \
                 WHERE plan_id = '{unread}' AND id = '@planner'"
            ),
            "UPDATE projects SET created_at = '2026-01-01T00:00:00+00:00' \
             WHERE id = 'unreadable-project'"
                .to_string(),
        ];
        std::fs::write(&config, CONFIG).unwrap();
        for sql in &repair {
            world.sql(sql).await;
        }
        world.tick().await;
        for (plan, _) in &broken {
            assert_eq!(world.state(plan, "w1").await, "running", "{plan}");
        }

        // Each was repaired, so the same fault again is news.
        std::fs::remove_file(&config).unwrap();
        world
            .sql(&format!(
                "UPDATE plan_steps SET state = 'pending', session_id = NULL \
                 WHERE plan_id = '{refused}' AND id = 'w1'"
            ))
            .await;
        for sql in [&refuse, &no_cli, garbled] {
            world.sql(sql).await;
        }
        world.tick().await;
        let found = failures(&log);
        assert_eq!(found.len(), 8, "logged again after a repair: {found:?}");
        std::fs::write(&config, CONFIG).unwrap();
        for sql in &repair {
            world.sql(sql).await;
        }
        world.tick().await;

        // A receipt that can't be written is logged, and the step is not
        // claimed or opened again. A later claim of it retires that fault.
        let project = world.project("receipt").await;
        let receipt = world.plan(&project).await;
        world
            .sql(&format!(
                "CREATE TRIGGER no_receipt BEFORE UPDATE ON plan_steps \
                 WHEN OLD.plan_id = '{receipt}' AND NEW.state IN ('running', 'blocked') \
                 BEGIN SELECT RAISE(ABORT, 'receipt refused'); END"
            ))
            .await;
        let before = world.runs().len();
        world.tick().await;
        world.tick().await;
        assert_eq!(world.runs().len(), before + 1, "no second open");
        assert_eq!(world.state(&receipt, PLANNER_ID).await, "starting");
        let found = failures(&log);
        assert_eq!(found.len(), 9, "{found:?}");
        assert!(
            found[8].contains("operation=\"record launch\""),
            "{found:?}"
        );
        assert!(found[8].contains("receipt refused"), "{found:?}");
        world
            .sql(&format!(
                "UPDATE plan_steps SET state = 'pending' WHERE plan_id = '{receipt}'"
            ))
            .await;
        world.tick().await;
        assert_eq!(failures(&log).len(), 10, "{:?}", failures(&log));

        // The scan itself.
        let rename = "ALTER TABLE plan_steps RENAME COLUMN position TO place";
        let restore = "ALTER TABLE plan_steps RENAME COLUMN place TO position";
        for sql in [rename, restore, rename] {
            world.sql(sql).await;
            world.tick().await;
            world.tick().await;
        }
        world.sql(restore).await;
        let found = failures(&log);
        assert_eq!(found.len(), 12, "{found:?}");
        for line in &found[10..] {
            assert!(line.contains("operation=\"candidate scan\""), "{line}");
        }

        // Recovery, which a new process runs before it admits anything.
        world.context = Context::new(world.fixture.launcher.clone(), world._stop.subscribe());
        world.sql("DROP TRIGGER no_receipt").await;
        let unnamed = format!(
            "UPDATE plan_steps SET state = 'starting', session_id = NULL \
             WHERE plan_id = '{receipt}'"
        );
        world.sql(&unnamed).await;
        let waiting = world.plan(&project).await;
        let calls = world.fixture.calls().len();
        world.tick().await;
        world.tick().await;
        assert_eq!(world.state(&waiting, PLANNER_ID).await, "pending");
        assert_eq!(world.fixture.calls().len(), calls);
        let found = failures(&log);
        assert_eq!(found.len(), 13, "{found:?}");
        assert!(
            found[12].contains("operation=\"recovery query\""),
            "{found:?}"
        );
        assert!(found[12].contains("has no session"), "{found:?}");

        world
            .sql(&format!(
                "UPDATE plan_steps SET session_id = 'sess-7' WHERE plan_id = '{receipt}'; \
                 CREATE TRIGGER no_receipt BEFORE UPDATE ON plan_steps \
                 WHEN OLD.plan_id = '{receipt}' \
                 BEGIN SELECT RAISE(ABORT, 'receipt refused'); END"
            ))
            .await;
        world.tick().await;
        world.tick().await;
        assert_eq!(world.state(&waiting, PLANNER_ID).await, "pending");
        let found = failures(&log);
        assert_eq!(found.len(), 14, "{found:?}");
        assert!(
            found[13].contains("operation=\"recovery receipt\""),
            "{found:?}"
        );
        let row = format!("plan_id=\"{receipt}\" step_id=\"@planner\"");
        assert!(found[13].contains(&row), "{found:?}");

        world.sql("DROP TRIGGER no_receipt").await;
        world.sql(&unnamed).await;
        world.tick().await;
        let found = failures(&log);
        assert_eq!(found.len(), 15, "the query had recovered: {found:?}");

        world
            .sql(&format!(
                "UPDATE plan_steps SET session_id = 'sess-7' WHERE plan_id = '{receipt}'"
            ))
            .await;
        world.tick().await;
        assert_eq!(world.state(&receipt, PLANNER_ID).await, "blocked");
        assert_eq!(world.state(&waiting, PLANNER_ID).await, "running");
        // Once it has succeeded it does not run again.
        world.sql(&unnamed).await;
        let calls = world.fixture.calls().len();
        world.tick().await;
        assert_eq!(world.fixture.calls().len(), calls, "no second recovery");
        assert_eq!(failures(&log).len(), 15);

        // A plan that can't be read again after a control opened is left for
        // the next pass.
        let reread = world.plan(&project).await;
        world.workers(&reread, &two).await;
        world
            .sql(&format!(
                "CREATE TRIGGER unreadable AFTER UPDATE OF state ON plan_steps \
                 WHEN NEW.plan_id = '{reread}' AND NEW.id = '@planner' AND NEW.state = 'running' \
                 BEGIN UPDATE plan_steps SET cli = NULL \
                 WHERE plan_id = NEW.plan_id AND id = '@follower'; END"
            ))
            .await;
        world.tick().await;
        assert_eq!(world.state(&reread, PLANNER_ID).await, "running");
        assert_eq!(world.state(&reread, FOLLOWER_ID).await, "pending");
        let found = failures(&log);
        assert_eq!(found.len(), 16, "{found:?}");
        assert!(found[15].contains("operation=\"read plan\""), "{found:?}");

        // A second request to shut down leaves the first one's instant.
        request_stop(&world._stop);
        let first = *world._stop.borrow();
        tokio::time::sleep(Duration::from_millis(5)).await;
        request_stop(&world._stop);
        assert_eq!(*world._stop.borrow(), first, "first stop instant");
        assert!(first.is_some());
    }
}
