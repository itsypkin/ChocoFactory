//! The daemon's loop over stored plans. At start it settles the launches a
//! previous daemon left `starting`; then every [`TICK`] it opens the pending
//! planners and followers and the workers that can start. It also checks the
//! tabs of running workers and of the plan's contact about once a minute, and
//! blocks one whose tab is gone, or showed only a shell on two checks.
//!
//! It also carries out the requests to recover a lost agent ([`recover`]), one
//! at a time, between passes. A request waits behind the pass or recovery in
//! flight. One taken before the `starting` rows are settled is refused.
//!
//! When shutdown is asked for it admits nothing more. A launch already
//! admitted has [`STOP_GRACE`] to record its outcome. Then the pass is dropped,
//! and with it `run_command` has its helper's process group killed. A claimed
//! row that has no outcome yet and no report stays `starting` for the next
//! daemon; a report, or a commit already sent, stands.
//!
//! Accepted costs: the loop makes its helper calls one at a time, and a launch
//! already admitted is not preempted when shutdown is asked for. The kill is
//! sent but the daemon doesn't wait to see the helper gone. Choco kills only its
//! own helpers: a terminal tab may outlive them. The calls that open a
//! follower's pane ([`super::launch`]) are not the loop's: they run beside it,
//! and stopping the daemon does not wait for them. It does wait for a read of
//! the configuration file that a reopen's pane work has started.

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use chocofactory_core::plan_launchers::StartCommands;
use chocofactory_core::plans::{FOLLOWER_ID, PLANNER_ID, PlanDetail, StepReadiness};
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior};

use crate::api::{ApiError, ServerInfo};
use crate::db::plans::{self, Candidate, RunningTab, StoreError, Tab};
use crate::db::projects;
use crate::plans::launch::{FollowerPane, ReconcileError, launch, reconcile};
use crate::plans::launcher::{Launcher, Presence};
use crate::plans::recover::{self, Request};
use crate::plans::{config, notify_attention, prompt};

/// The time between passes.
pub const TICK: Duration = Duration::from_secs(5);

/// The time from the first request to shut down until a launch still in flight
/// is dropped and its helper killed.
pub const STOP_GRACE: Duration = Duration::from_secs(5);

const PRESENCE_EVERY: Duration = Duration::from_secs(60);

/// The operations a fault is kept for.
const RECOVERY_QUERY: &str = "recovery query";
const RECOVERY_RECEIPT: &str = "recovery receipt";
const SCAN: &str = "candidate scan";
const READ_PLAN: &str = "read plan";
const READ_PROJECT: &str = "read project";
const LOAD_CONFIG: &str = "load config";
const LOAD_START_COMMANDS: &str = "load start commands";
const CLAIM: &str = "claim";
const RECORD: &str = "record launch";
const PRESENCE_SCAN: &str = "presence scan";
const PRESENCE_BLOCK: &str = "record presence block";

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
    presence_due: Instant,
    /// Keep the first shell reading for this tab.
    shells: HashSet<Tab>,
}

impl Context {
    pub(crate) fn new(launcher: Launcher, stop: Stop) -> Self {
        Context {
            launcher,
            stop,
            faults: Faults::default(),
            recovered: false,
            presence_due: Instant::now() + PRESENCE_EVERY,
            shells: HashSet::new(),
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
        self.check_presence(pool, Instant::now()).await;
        dispatch_once(pool, server, Utc::now(), self).await;
    }

    /// The loop: a pass every [`TICK`] and the recoveries asked for, one thing
    /// at a time, until shutdown is asked for.
    pub(crate) async fn serve(
        &mut self,
        pool: &SqlitePool,
        server: &ServerInfo,
        requests: &mut mpsc::Receiver<Request>,
    ) {
        let mut idle = self.stop.clone();
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            // Not biased: a slow pass must not starve the requests, nor a
            // queue of requests the passes.
            let next = async {
                tokio::select! {
                    _ = ticks.tick() => None,
                    Some(request) = requests.recv() => Some(request),
                }
            };
            let request = tokio::select! {
                biased;
                _ = stopped(&mut idle) => return,
                request = next => request,
            };
            match request {
                Some(request) => self.recover(pool, server, request).await,
                None => self.tick(pool, server).await,
            }
        }
    }

    /// Carries out one request and answers it, whether or not anyone still
    /// waits for the answer.
    async fn recover(&mut self, pool: &SqlitePool, server: &ServerInfo, request: Request) {
        let outcome = if self.recovered {
            let (launcher, stop) = (&self.launcher, &self.stop);
            recover::recover(pool, server, launcher, stop, &request).await
        } else {
            let why = "the daemon is still settling earlier launches; try again";
            Err(ApiError::Conflict(why.to_string()))
        };
        // Its client is gone, so the log alone says what became of it.
        if let Err(outcome) = request.reply.send(outcome) {
            let (plan_id, target) = (request.plan_id, request.target);
            tracing::warn!(plan_id, target, ?outcome, "nobody waited for a recovery");
        }
    }

    async fn check_presence(&mut self, pool: &SqlitePool, now: Instant) {
        if now < self.presence_due {
            return;
        }
        self.presence_due = now + PRESENCE_EVERY;
        let running = match plans::running_tabs(pool).await {
            Ok(running) => running,
            Err(error) => {
                self.faults.failed(PRESENCE_SCAN, None, None, error);
                return;
            }
        };
        self.faults.succeeded(PRESENCE_SCAN, None, None);
        self.shells
            .retain(|tab| running.iter().any(|row| row.tab == *tab));
        for RunningTab { tab, cli } in running {
            let presence = self.launcher.inspect(&tab.address, &tab.session, &cli);
            let reason = match presence.await {
                Presence::Gone => "terminal finished or not found",
                Presence::NoAgent => {
                    if self.shells.insert(tab.clone()) {
                        continue;
                    }
                    "the tab showed only a shell; close it before reopening"
                }
                Presence::Running => {
                    self.shells.remove(&tab);
                    continue;
                }
                Presence::Unknown(_) => continue,
            };
            let (plan_id, step_id) = (tab.plan_id.as_str(), tab.step_id.as_str());
            let (plan, step) = (Some(plan_id), Some(step_id));
            match plans::block_lost(pool, &tab, reason).await {
                Ok(blocked) => {
                    self.faults.succeeded(PRESENCE_BLOCK, plan, step);
                    self.shells.remove(&tab);
                    if blocked {
                        notify_attention(pool, plan_id, step_id, reason).await;
                    }
                }
                Err(error) => self.faults.failed(PRESENCE_BLOCK, plan, step, error),
            }
        }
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
            // Read for every claim, so that an edit needs no restart. A file
            // that can't be read leaves the step pending.
            let commands = match StartCommands::load(&server.config_root) {
                Ok(commands) => commands,
                Err(error) => {
                    self.faults.failed(LOAD_START_COMMANDS, plan, None, error);
                    continue;
                }
            };
            self.faults.succeeded(LOAD_START_COMMANDS, plan, None);
            // Here, after everything that was awaited to prepare the claim.
            if self.stop.borrow().is_some() {
                return;
            }
            let resolve = |role: &str, cli: Option<&str>| {
                let selected = config.select(role, cli)?;
                Ok(selected.started_with(&commands))
            };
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
            let pane = FollowerPane::Known(config.follower_pane());
            let launched = launch(pool, &self.launcher, claim, prompt.as_str(), pane).await;
            if let Err(error) = launched {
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
pub(crate) async fn stopped(stop: &mut Stop) -> Instant {
    // A sender that is gone is a process that is ending: stop now.
    let at = stop.wait_for(Option::is_some).await.ok().and_then(|at| *at);
    at.unwrap_or_else(Instant::now)
}

/// Runs the loop until `stop`, and returns once the pass or recovery in flight
/// has ended, or [`STOP_GRACE`] after the request with it dropped and its helper
/// killed. The requests still waiting are dropped unanswered.
pub async fn run(
    pool: SqlitePool,
    server: Arc<ServerInfo>,
    mut stop: Stop,
    mut requests: mpsc::Receiver<Request>,
) {
    let mut context = Context::new(Launcher::default(), stop.clone());
    let passes = async move { context.serve(&pool, &server, &mut requests).await };
    let grace = async {
        let at = stopped(&mut stop).await;
        tokio::time::sleep_until(at + STOP_GRACE).await;
    };
    // When `grace` ends first this drops the pass still in flight, and
    // `run_command` SIGKILLs its helper's process group as it is dropped: before
    // this returns, so before the daemon lock is released. `grace` is polled
    // first, so that a pass woken at the same time runs nothing more.
    tokio::select! {
        biased;
        () = grace => {}
        () = passes => {}
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use axum::body::to_bytes;
    use axum::response::IntoResponse;
    use chocofactory_core::plans::{
        CreatePlan, PlanAck, PlanAction, ReplacePending, ReportBlocked, ReportDone, StepSpec,
    };
    use serde_json::json;

    use super::*;
    use uuid::Uuid;

    use crate::db::connect;
    use crate::db::plans::tests::stored;
    use crate::db::plans::{ControlAssignment, LaunchOutcome, Recovery};
    use crate::plans::config::SelectedRole;
    use crate::plans::launcher::tests::{Fixture, copies, settled};
    use crate::test_support::{LOAD_ALLOWANCE, LogBuf, write_executable};

    const SHELL_REASON: &str = "the tab showed only a shell; close it before reopening";
    const GONE_REASON: &str = "terminal finished or not found";
    const ABSENT_REASON: &str = "hc listed no live tab labelled for this session";
    const LITERAL: &str = "say \"$HOME\"; done";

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
                ticket_url: None,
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

        fn hook(&self, project: &(String, PathBuf), program: &Path) {
            let command = [program.to_str().unwrap(), "notify", LITERAL];
            let command = serde_json::to_string(&command).unwrap();
            let config = project.1.join(".chocofactory/plans/config.yaml");
            std::fs::write(config, format!("{CONFIG}on_attention: {command}\n")).unwrap();
        }

        async fn claim(&self, plan: &str, step: &str) -> String {
            let argv = ["claude".to_string()];
            let resolve = |_: &str, cli: Option<&str>| {
                Ok(SelectedRole {
                    cli: if cli == Some("omp") { "omp" } else { "claude" },
                    argv: argv[..].into(),
                    role_prompt: String::new(),
                    project_prompt: None,
                })
            };
            let claim = plans::claim(&self.pool, plan, step, Utc::now(), resolve).await;
            claim.unwrap().session().to_string()
        }

        async fn open(&self, plan: &str, step: &str) {
            let session = self.claim(plan, step).await;
            let outcome = LaunchOutcome::Running {
                address: format!("tab-{step}-{plan}"),
            };
            plans::record_launch(&self.pool, plan, step, &session, &outcome)
                .await
                .unwrap();
        }

        async fn column(&self, plan: &str, step: &str, column: &str) -> Option<String> {
            let sql = format!("SELECT {column} FROM plan_steps WHERE plan_id = ? AND id = ?");
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(plan)
                .bind(step)
                .fetch_one(&self.pool)
                .await
                .unwrap()
        }

        async fn revision(&self, plan: &str) -> i64 {
            let detail = plans::detail(&self.pool, plan).await;
            detail.unwrap().unwrap().summary.revision
        }

        async fn tabs(&self, rows: &[(&str, &str, &str)]) -> Vec<Vec<String>> {
            let count = std::fs::read_to_string(self.fixture.dir.join("hc.get.n"));
            let count: usize = count.map_or(0, |count| count.trim().parse().unwrap());
            let mut expected = Vec::new();
            for (nth, &(plan, step, shown)) in (count + 1..).zip(rows) {
                let session = self.column(plan, step, "session_id").await;
                let address = self.column(plan, step, "terminal").await.unwrap();
                let front = match shown {
                    "agent" => vec![self.column(plan, step, "cli").await.unwrap()],
                    "shell" => vec!["/bin/zsh".into(), "-l".into()],
                    "wrapper" => ["/x/aig", "omp", "--session-id"]
                        .map(String::from)
                        .into_iter()
                        .chain(session.clone())
                        .collect(),
                    _ => vec!["vim".into()],
                };
                let state = if shown == "finished" { shown } else { "live" };
                let tab = json!({
                    "state": state,
                    "status": null,
                    "labels": { "choco.session": session },
                    "foreground": { "argv": front },
                });
                let code = if shown == "missing" { "3" } else { "0" };
                let call = format!("hc.get.{nth}");
                self.fixture.answer(&call, code, tab.to_string());
                let get = ["hc", "get", "--json", "--", &address].map(String::from);
                expected.push(get.to_vec());
            }
            expected
        }

        async fn scan_at(&mut self, at: Instant, rows: &[(&str, &str, &str)]) {
            let expected = self.tabs(rows).await;
            let before = gets(&self.fixture).len();
            self.context.check_presence(&self.pool, at).await;
            assert_eq!(gets(&self.fixture)[before..], expected, "{rows:?}");
        }

        async fn scan(&mut self, rows: &[(&str, &str, &str)]) {
            self.scan_at(self.context.presence_due, rows).await;
        }

        /// Asks the running loop to recover `step`, as the API does.
        async fn ask(
            &mut self,
            recovery: Recovery,
            plan: &str,
            step: &str,
        ) -> Result<PlanAck, ApiError> {
            let (recoveries, mut requests) = recover::channel(self.context.stop.clone());
            let asked = recoveries.submit(recovery, plan.into(), step.into());
            tokio::select! {
                () = self.context.serve(&self.pool, &self.server, &mut requests) => {
                    panic!("the loop ended")
                }
                answer = asked => answer,
            }
        }

        /// A new plan whose planner was launched and is now blocked.
        async fn lost_planner(&mut self) -> String {
            let project = self.project("demo").await;
            let plan = self.plan(&project).await;
            self.open(&plan, PLANNER_ID).await;
            self.sql(&format!(
                "UPDATE plan_steps SET state = 'blocked' WHERE plan_id = '{plan}'"
            ))
            .await;
            plan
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

    fn calls_of(fixture: &Fixture, words: &[&str]) -> Vec<Vec<String>> {
        let mut calls = fixture.calls();
        calls.retain(|call| call.iter().zip(words).filter(|(a, b)| a == b).count() == words.len());
        calls
    }

    fn gets(fixture: &Fixture) -> Vec<Vec<String>> {
        calls_of(fixture, &["hc", "get"])
    }

    fn alerts(fixture: &Fixture) -> Vec<Vec<String>> {
        calls_of(fixture, &["attention"])
    }

    fn alert(plan: &str, step: &str, reason: &str) -> Vec<String> {
        ["attention", "notify", LITERAL, plan, step, reason]
            .map(String::from)
            .to_vec()
    }

    async fn until(done: impl Fn() -> bool) {
        tokio::time::timeout(LOAD_ALLOWANCE, async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the held call was not made");
    }

    fn hook_failures(log: &LogBuf) -> Vec<String> {
        let text = log.text();
        let lines = text.lines();
        let failed = lines.filter(|line| line.contains("plan attention command"));
        failed.map(String::from).collect()
    }

    /// The HTTP status and error of a refused recovery.
    async fn refusal(answer: Result<PlanAck, ApiError>) -> (u16, String) {
        let response = answer.expect_err("recovered").into_response();
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        (status, body["error"].as_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn recovery_opens_nothing_unless_the_agent_is_shown_absent() {
        let mut world = World::new().await;
        let project = world.project("demo").await;
        let plan = world.plan(&project).await;
        world.workers(&plan, &[("w1", &[], None)]).await;
        world.open(&plan, PLANNER_ID).await;
        world.open(&plan, "w1").await;
        world
            .sql("UPDATE plan_steps SET state = 'blocked' WHERE id = 'w1'")
            .await;
        world.tick().await;
        let session = world.column(&plan, "w1", "session_id").await.unwrap();

        let tab = |front: &[&str]| {
            json!({ "state": "live", "status": null, "labels": { "choco.session": session },
                "foreground": { "argv": front } })
            .to_string()
        };
        // What `hc get` says next, one reading to a call. Where the first is
        // not the last, the saved address would read as gone.
        let gone = ("3", String::new());
        let agent = vec![("0", tab(&["claude"])), gone.clone()];
        let shell = vec![("0", tab(&["/bin/zsh", "-l"])), gone.clone()];
        let unlabelled = vec![("0", json!({ "state": "live" }).to_string())];
        let one = r#"{"terminals":[{"address":"tab-labelled"}]}"#;
        let two = r#"{"terminals":[{"address":"tab-first"},{"address":"tab-second"}]}"#;
        let none = r#"{"terminals":[]}"#;
        let running = "the agent is running in tab-labelled";
        let only_shell = "the tab is open but the agent is not running; close the tab, then reopen";
        let several = format!(
            "could not tell whether the agent is running: more than one tab is labelled \
             choco.session={session}: tab-first, tab-second"
        );
        let unknown = "could not tell whether the agent is running: hc get did not report this \
                       session's label";
        for (recovery, listed, readings, error) in [
            (Recovery::Retry, one, &agent, running),
            (Recovery::Reopen, one, &shell, only_shell),
            (Recovery::Retry, one, &shell, only_shell),
            (Recovery::Retry, two, &vec![gone.clone()], &several),
            (Recovery::Retry, none, &unlabelled, unknown),
        ] {
            world.fixture.answer("hc.ls", "0", listed);
            let asked = std::fs::read_to_string(world.fixture.dir.join("hc.get.n"));
            let asked: usize = asked.map_or(0, |count| count.trim().parse().unwrap());
            for (nth, (code, reply)) in (asked + 1..).zip(readings) {
                world.fixture.answer(&format!("hc.get.{nth}"), code, reply);
            }
            let before = stored(&world.pool, &plan).await;
            let answer = world.ask(recovery, &plan, "w1").await;
            assert!(answer.is_err(), "{recovery:?} went on despite: {error}");
            assert_eq!(refusal(answer).await, (409, error.to_string()));
            assert_eq!(stored(&world.pool, &plan).await, before, "{error}");
            assert_eq!(world.runs(), [], "{error}");
        }
    }

    /// A project whose configuration also names a follower's pane.
    async fn paned(world: &World) -> (String, PathBuf) {
        let project = world.project("paned").await;
        let config = project.1.join(".chocofactory/plans/config.yaml");
        std::fs::write(config, format!("{CONFIG}follower_pane: choco\n")).unwrap();
        project
    }

    /// `herdr-app ls` showing each of `addresses` in a tab of its own.
    fn show(world: &World, addresses: &[&str]) {
        let tabs: Vec<_> = addresses
            .iter()
            .map(|address| {
                json!({ "id": format!("adopt:tb:{address}"), "terminals":
                    [{ "terminal": address, "pane": format!("adopt:p:{address}") }] })
            })
            .collect();
        let listing = json!({ "spaces": [{ "machine": null, "tabs": tabs }] });
        world
            .fixture
            .answer("herdr-app.ls", "0", listing.to_string());
    }

    /// `hc get` of `address` reads a live tab of the step's committed session,
    /// with its harness in front.
    async fn tab_of(pool: &SqlitePool, hc: &Fixture, plan: &str, step: &str, address: &str) {
        let sql = "SELECT session_id, cli FROM plan_steps WHERE plan_id = ? AND id = ?";
        let row = sqlx::query_as(sql).bind(plan).bind(step);
        let (session, cli): (String, String) = row.fetch_one(pool).await.unwrap();
        let tab = json!({ "state": "live", "status": null,
            "labels": { "choco.session": session }, "foreground": { "argv": [cli] } });
        hc.answer(&format!("hc.get.@{address}"), "0", tab.to_string());
    }

    /// The request of each split asked for.
    fn splits(world: &World) -> Vec<serde_json::Value> {
        let calls = calls_of(&world.fixture, &["herdr-app", "do"]);
        calls
            .iter()
            .map(|call| serde_json::from_str(&call[3]).unwrap())
            .collect()
    }

    fn split_of(plan: &str, address: &str) -> serde_json::Value {
        json!({ "pane": format!("adopt:p:{address}"), "direction": "right", "mod": "choco",
            "props": { "plan_id": plan, "tab_id": format!("adopt:tb:{address}") } })
    }

    #[tokio::test]
    async fn only_configured_fresh_follower_gets_a_pane() {
        let mut world = World::new().await;
        let paned = paned(&world).await;
        let plain = world.project("plain").await;
        let two: [(&str, &[&str], Option<&str>); 2] = [("w1", &[], None), ("w2", &[], None)];
        let fresh = world.plan(&paned).await;
        let unconfigured = world.plan(&plain).await;
        let unrecorded = world.plan(&paned).await;
        let left = world.plan(&paned).await;
        for plan in [&fresh, &unconfigured, &unrecorded, &left] {
            world.workers(plan, &two).await;
        }
        // A follower an earlier daemon left `starting`, in a plan that
        // dispatch leaves alone.
        world.open(&left, PLANNER_ID).await;
        world.claim(&left, FOLLOWER_ID).await;
        world
            .sql(&format!("UPDATE plans SET paused = 1 WHERE id = '{left}'"))
            .await;
        world
            .sql(&format!(
                "CREATE TRIGGER unrecorded BEFORE UPDATE ON plan_steps \
                 WHEN NEW.plan_id = '{unrecorded}' AND NEW.id = '{FOLLOWER_ID}' \
                 AND NEW.state = 'running' BEGIN SELECT RAISE(ABORT, 'no record'); END"
            ))
            .await;
        for nth in 1..=10 {
            let receipt = json!({ "address": format!("t{}", 50 + nth), "state": "live" });
            let call = format!("hc.run.{nth}");
            world.fixture.answer(&call, "0", receipt.to_string());
        }
        // The second open, the configured fresh follower's, fails; its tab is
        // found by label at another address.
        let failed = r#"{"address":"t48","state":"live"}"#;
        world.fixture.answer("hc.run.2", "1", failed);
        let found = |address| format!(r#"{{"terminals":[{{"address":"{address}"}}]}}"#);
        world.fixture.answer("hc.ls.1", "0", found("t70"));
        world.fixture.answer("hc.ls.2", "0", found("t49"));
        tab_of(&world.pool, &world.fixture, &left, FOLLOWER_ID, "t70").await;
        show(&world, &["t51", "t49", "t53", "t55", "t56", "t60", "t70"]);
        let hold = world.fixture.dir.join("hc.run.2.hold");
        std::fs::write(&hold, "").unwrap();

        let before = copies(&world.fixture.launcher);
        let (pool, hc) = (&world.pool, &world.fixture);
        let prepared = async {
            let ran = hc.dir.join("hc.run.n");
            until(|| std::fs::read_to_string(&ran).is_ok_and(|n| n.trim() == "2")).await;
            tab_of(pool, hc, &fresh, FOLLOWER_ID, "t49").await;
            std::fs::remove_file(&hold).unwrap();
        };
        let ticked = world.context.tick(pool, &world.server);
        tokio::join!(ticked, prepared);
        settled(&world.fixture.launcher, before).await;

        for (plan, step, state) in [
            (&fresh, PLANNER_ID, "running"),
            (&fresh, FOLLOWER_ID, "running"),
            (&fresh, "w1", "running"),
            (&unconfigured, FOLLOWER_ID, "running"),
            (&unrecorded, FOLLOWER_ID, "starting"),
            (&left, FOLLOWER_ID, "running"),
        ] {
            assert_eq!(world.state(plan, step).await, state, "{plan} {step}");
        }
        // One reading settles the old start, one the failed open, and the only
        // other is the pane's.
        let mut read: Vec<String> = gets(&world.fixture).iter().map(|c| c[4].clone()).collect();
        read.sort();
        assert_eq!(read, ["t49", "t49", "t70"]);
        assert_eq!(splits(&world), [split_of(&fresh, "t49")]);
    }

    #[tokio::test]
    async fn follower_reopen_and_retry_do_not_wait_for_pane() {
        let log = LogBuf::default();
        let _capture = log.capture();
        let mut world = World::new().await;
        let project = paned(&world).await;
        let plan = world.plan(&project).await;
        world
            .workers(&plan, &[("w1", &[], None), ("w2", &[], None)])
            .await;
        world.open(&plan, PLANNER_ID).await;
        world.open(&plan, FOLLOWER_ID).await;
        world
            .sql(&format!("UPDATE plans SET paused = 1 WHERE id = '{plan}'"))
            .await;
        world.tick().await;
        world.fixture.answer("hc.get", "3", "");
        show(&world, &["t49", "t51"]);
        let session = world.column(&plan, FOLLOWER_ID, "session_id").await;
        let session = session.unwrap();
        let block = format!(
            "UPDATE plan_steps SET state = 'blocked' WHERE plan_id = '{plan}' \
             AND id = '{FOLLOWER_ID}'"
        );
        let before = copies(&world.fixture.launcher);
        // The ack is given while the pane's first query is still held.
        let ack = |action, terminal: &str| PlanAck {
            plan_id: plan.clone(),
            step_id: Some(FOLLOWER_ID.into()),
            recorded: action,
            terminal: Some(terminal.into()),
        };
        let soon = LOAD_ALLOWANCE / 2;

        for (recovery, action, address) in [
            (Recovery::Reopen, PlanAction::Reopened, "t49"),
            (Recovery::Retry, PlanAction::Retried, "t51"),
        ] {
            world.sql(&block).await;
            let receipt = json!({ "address": address, "state": "live" }).to_string();
            world.fixture.answer("hc.run", "0", receipt);
            let held = world.fixture.dir.join(format!("hc.get.@{address}.hold"));
            std::fs::write(&held, "").unwrap();
            if recovery == Recovery::Retry {
                // The split is refused, which changes nothing else.
                world.fixture.answer("herdr-app.do", "1", "");
                std::fs::write(world.fixture.dir.join("herdr-app.do.err"), "no window").unwrap();
            }
            let answer = tokio::time::timeout(soon, world.ask(recovery, &plan, FOLLOWER_ID)).await;
            let answer = answer.expect("the ack waited for the pane");
            assert_eq!(answer.unwrap(), ack(action, address));
            assert_eq!(world.state(&plan, FOLLOWER_ID).await, "running");
            tab_of(&world.pool, &world.fixture, &plan, FOLLOWER_ID, address).await;
            // Held at its query, unless there is no pane work at all.
            until(|| {
                gets(&world.fixture).iter().any(|call| call[4] == address)
                    || copies(&world.fixture.launcher) == before
            })
            .await;
            std::fs::remove_file(&held).unwrap();
            settled(&world.fixture.launcher, before).await;
            assert_eq!(world.state(&plan, FOLLOWER_ID).await, "running");
            assert_eq!(splits(&world).last(), Some(&split_of(&plan, address)));
            // That tab is lost too before the next recovery.
            let call = format!("hc.get.@{address}");
            world.fixture.answer(&call, "3", "");
        }
        assert!(
            log.text()
                .contains("exited with status 1; stderr: no window")
        );
        let [reopen, retry] = &world.runs()[..] else {
            panic!("not two opens: {:?}", world.runs());
        };
        assert_eq!(reopen.0, session);
        assert_eq!(reopen.1, argv(&["claude", "--resume", &session]));
        assert_ne!(retry.0, session);
        assert_eq!(retry.1[..3], ["omp", "--model", "watch-model"]);
        let retry_session = retry.0.clone();

        // A reopen reads the configuration only for the pane: no setting is
        // said nothing of, and a failure to read one is only logged.
        let config = project.1.join(".chocofactory/plans/config.yaml");
        let warned = |needle: &str| log.text().matches(needle).count();
        world
            .fixture
            .answer("hc.run", "0", r#"{"address":"t52","state":"live"}"#);
        for (written, sql, warnings, why) in [
            (CONFIG, "SELECT 1", 0, "follower_pane"),
            ("roles: [", "SELECT 1", 1, "config.yaml"),
            (
                CONFIG,
                "ALTER TABLE projects RENAME TO gone",
                1,
                "no such table",
            ),
        ] {
            std::fs::write(&config, written).unwrap();
            world.sql(&block).await;
            world.sql(sql).await;
            let already = warned("could not confirm a pane");
            let answer = world.ask(Recovery::Reopen, &plan, FOLLOWER_ID).await;
            assert_eq!(answer.unwrap(), ack(PlanAction::Reopened, "t52"), "{why}");
            settled(&world.fixture.launcher, before).await;
            assert_eq!(splits(&world).len(), 2, "{why}");
            assert_eq!(
                warned("could not confirm a pane"),
                already + warnings,
                "{why}"
            );
            let saved = argv(&["omp", "--model", "watch-model", "--resume", &retry_session]);
            assert_eq!(world.runs().last().unwrap().1, saved, "{why}");
            if warnings == 1 {
                let text = log.text();
                let line = text
                    .lines()
                    .rfind(|line| line.contains("could not confirm a pane"));
                let line = line.unwrap();
                assert!(line.contains("could not read follower_pane"), "{line}");
                assert!(line.contains(why), "{line}");
            }
        }
    }

    #[tokio::test]
    async fn recovery_waits_for_earlier_launches_to_be_settled() {
        let mut world = World::new().await;
        let plan = world.lost_planner().await;
        world.fixture.answer("hc.get", "3", "");
        // A launch that was left `starting` and that can't be looked for.
        let project = world.project("other").await;
        let unreadable = world.plan(&project).await;
        world.claim(&unreadable, PLANNER_ID).await;
        world
            .sql(&format!(
                "UPDATE plan_steps SET cli = NULL WHERE plan_id = '{unreadable}'"
            ))
            .await;

        let before = stored(&world.pool, &plan).await;
        let answer = world.ask(Recovery::Retry, &plan, PLANNER_ID).await;
        let error = "the daemon is still settling earlier launches; try again";
        assert_eq!(refusal(answer).await, (409, error.to_string()));
        assert_eq!(stored(&world.pool, &plan).await, before);
        assert_eq!(world.runs(), []);
    }

    #[tokio::test]
    async fn recoveries_run_one_at_a_time() {
        let mut world = World::new().await;
        let plan = world.lost_planner().await;
        world.fixture.answer("hc.get", "3", "");
        world.tick().await;
        let hold = world.fixture.dir.join("hc.run.hold");
        std::fs::write(&hold, "").unwrap();

        let (recoveries, mut requests) = recover::channel(world.context.stop.clone());
        let ask = || recoveries.submit(Recovery::Retry, plan.clone(), PLANNER_ID.into());
        let held = async {
            // The first open is held, and the second request is still waiting.
            let queue = &recoveries.requests;
            until(|| {
                calls_of(&world.fixture, &["hc", "run"]).len() == 1
                    && queue.max_capacity() - queue.capacity() == 1
            })
            .await;
            let state: String = sqlx::query_scalar("SELECT state FROM plan_steps")
                .fetch_one(&world.pool)
                .await
                .unwrap();
            assert_eq!(state, "starting");
            // The first one's `ls`, `get` and `run`, and nothing of the second's.
            assert_eq!(world.fixture.calls().len(), 3);
            std::fs::remove_file(&hold).unwrap();
        };
        let (first, second) = tokio::select! {
            () = world.context.serve(&world.pool, &world.server, &mut requests) => {
                panic!("the loop ended")
            }
            (first, second, ()) = async { tokio::join!(ask(), ask(), held) } => (first, second),
        };
        assert_eq!(first.unwrap().terminal.as_deref(), Some("t49"));
        let error = "the step is not blocked".to_string();
        assert_eq!(refusal(second).await, (409, error));
        assert_eq!(world.fixture.calls().len(), 3);
    }

    #[tokio::test]
    async fn recovery_goes_on_when_nobody_waits_for_it() {
        let mut world = World::new().await;
        let plan = world.lost_planner().await;
        world.fixture.answer("hc.get", "3", "");
        world.tick().await;

        let (recoveries, mut requests) = recover::channel(world.context.stop.clone());
        // Sent, and then given up on, as by a client that goes away.
        let ask = recoveries.submit(Recovery::Retry, plan.clone(), FOLLOWER_ID.into());
        assert!(tokio::time::timeout(Duration::ZERO, ask).await.is_err());
        assert_eq!(recoveries.requests.capacity() + 1, requests.max_capacity());
        // Answered once the one before it has been carried out.
        let after = recoveries.submit(Recovery::Retry, "no-such-plan".into(), PLANNER_ID.into());
        let after = tokio::select! {
            () = world.context.serve(&world.pool, &world.server, &mut requests) => {
                panic!("the loop ended")
            }
            answer = after => answer,
        };
        assert_eq!(refusal(after).await, (404, "no such plan".to_string()));
        assert_eq!(world.state(&plan, PLANNER_ID).await, "running");
        let terminal = world.column(&plan, PLANNER_ID, "terminal").await;
        assert_eq!(terminal.as_deref(), Some("t49"));
        assert_eq!(world.runs().len(), 1);
    }

    #[tokio::test]
    async fn presence_blocks_confirmed_loss_once() {
        let log = LogBuf::default();
        let _capture = log.capture();
        let start = Instant::now();
        let mut world = World::new().await;
        let made = Instant::now();
        let demo = world.project("demo").await;
        let quiet = world.project("quiet").await;
        let broken = world.project("broken").await;
        let program = Fixture::install(&world.fixture.dir, "attention");
        world.hook(&demo, &program);
        world.hook(&broken, &program);

        let multi = world.plan(&demo).await;
        let three: [(&str, &[&str], Option<&str>); 3] =
            [("w1", &[], None), ("w2", &["w1"], None), ("w3", &[], None)];
        world.workers(&multi, &three).await;
        for step in [PLANNER_ID, FOLLOWER_ID, "w1"] {
            world.open(&multi, step).await;
        }
        let solo = world.plan(&quiet).await;
        let paused = world.plan(&broken).await;
        let cancelled = world.plan(&demo).await;
        let finished = world.plan(&demo).await;
        world.workers(&finished, &[("f1", &[], None)]).await;
        for plan in [&solo, &paused, &cancelled, &finished] {
            world.open(plan, PLANNER_ID).await;
        }
        world
            .sql(&format!(
                "UPDATE plans SET paused = 1 WHERE id = '{paused}'; \
                 UPDATE plans SET cancelled = 1 WHERE id = '{cancelled}'; \
                 UPDATE plan_steps SET state = 'done' \
                 WHERE plan_id = '{finished}' AND id = 'f1'"
            ))
            .await;
        std::fs::remove_file(broken.1.join(".chocofactory/plans/config.yaml")).unwrap();

        let rows = |follower, worker| {
            [
                (multi.as_str(), FOLLOWER_ID, follower),
                (multi.as_str(), "w1", worker),
                (solo.as_str(), PLANNER_ID, "agent"),
                (paused.as_str(), PLANNER_ID, "agent"),
            ]
        };
        world.scan_at(start + Duration::from_secs(59), &[]).await;
        let first = made + PRESENCE_EVERY;
        world.scan_at(first, &rows("agent", "agent")).await;
        let later = first + Duration::from_secs(300);
        world.scan_at(later, &rows("agent", "agent")).await;
        world.scan_at(later, &[]).await;

        let revision = world.revision(&multi).await;
        let readings = [
            ("shell", "shell"),
            ("agent", "unknown"),
            ("shell", "agent"),
            ("agent", "shell"),
            ("agent", "unknown"),
        ];
        for (nth, (follower, worker)) in readings.into_iter().enumerate() {
            world.scan(&rows(follower, worker)).await;
            for step in [FOLLOWER_ID, "w1"] {
                assert_eq!(world.state(&multi, step).await, "running", "{nth} {step}");
            }
            assert_eq!(alerts(&world.fixture), Vec::<Vec<String>>::new(), "{nth}");
        }
        world.scan(&rows("agent", "shell")).await;
        assert_eq!(world.state(&multi, "w1").await, "blocked");
        let reason = world.column(&multi, "w1", "reason").await;
        assert_eq!(reason.as_deref(), Some(SHELL_REASON));
        assert_eq!(world.revision(&multi).await, revision + 1);
        let mut expected = vec![alert(&multi, "w1", SHELL_REASON)];
        assert_eq!(alerts(&world.fixture), expected);

        world
            .sql(&format!(
                "CREATE TRIGGER refuse BEFORE UPDATE ON plan_steps \
                 WHEN OLD.plan_id = '{solo}' BEGIN SELECT RAISE(ABORT, 'loss refused'); END"
            ))
            .await;
        let before = stored(&world.pool, &solo).await;
        let losses = [
            (multi.as_str(), FOLLOWER_ID, "finished"),
            (solo.as_str(), PLANNER_ID, "missing"),
            (paused.as_str(), PLANNER_ID, "missing"),
        ];
        world.hook(&quiet, &program);
        world.scan(&losses).await;
        let config = quiet.1.join(".chocofactory/plans/config.yaml");
        std::fs::write(config, CONFIG).unwrap();
        assert_eq!(stored(&world.pool, &solo).await, before, "refused row");
        for (plan, step) in [(&multi, FOLLOWER_ID), (&paused, PLANNER_ID)] {
            assert_eq!(world.state(plan, step).await, "blocked", "{step}");
            let reason = world.column(plan, step, "reason").await;
            assert_eq!(reason.as_deref(), Some(GONE_REASON), "{step}");
        }
        assert_eq!(world.revision(&multi).await, revision + 2);
        expected.push(alert(&multi, FOLLOWER_ID, GONE_REASON));
        assert_eq!(alerts(&world.fixture), expected);
        let refusals = failures(&log);
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        for part in [
            "operation=\"record presence block\"",
            &format!("plan_id=\"{solo}\""),
            "step_id=\"@planner\"",
            "loss refused",
        ] {
            assert!(refusals[0].contains(part), "{part}: {}", refusals[0]);
        }
        world.sql("DROP TRIGGER refuse").await;

        for column in ["session_id", "terminal", "cli"] {
            let value = world.column(&solo, PLANNER_ID, column).await.unwrap();
            let set = |value: String| {
                format!("UPDATE plan_steps SET {column} = {value} WHERE plan_id = '{solo}'")
            };
            world.sql(&set("NULL".into())).await;
            world.scan(&[]).await;
            let found = failures(&log);
            let last = found.last().unwrap();
            assert!(last.contains("operation=\"presence scan\""), "{last}");
            assert!(
                last.contains(&format!("{solo}/@planner/{column}")),
                "{last}"
            );
            world.sql(&set(format!("'{value}'"))).await;
        }

        assert_eq!(world.state(&multi, "w3").await, "pending");
        let address = world.column(&solo, PLANNER_ID, "terminal").await.unwrap();
        world
            .sql(&format!(
                "UPDATE plan_steps SET terminal = NULL WHERE plan_id = '{solo}'"
            ))
            .await;
        let asked = gets(&world.fixture).len();
        world.context.presence_due = Instant::now();
        world.tick().await;
        assert_eq!(world.state(&multi, "w3").await, "running");
        assert_eq!(world.state(&multi, "w2").await, "pending");
        world
            .sql(&format!(
                "UPDATE plan_steps SET terminal = '{address}' WHERE plan_id = '{solo}'"
            ))
            .await;
        world.tick().await;
        assert_eq!(gets(&world.fixture).len(), asked, "not due again");

        let last = [
            (multi.as_str(), "w3", "agent"),
            (solo.as_str(), PLANNER_ID, "missing"),
        ];
        let calls = world.tabs(&last).await;
        world.context.presence_due = Instant::now();
        world.tick().await;
        assert_eq!(gets(&world.fixture)[asked..], calls);
        assert_eq!(world.state(&solo, PLANNER_ID).await, "blocked");
        let revisions = [world.revision(&multi).await, world.revision(&solo).await];
        world.scan(&last[..1]).await;
        let after = [world.revision(&multi).await, world.revision(&solo).await];
        assert_eq!(after, revisions);
        assert_eq!(alerts(&world.fixture), expected, "once for each block");
        let found = hook_failures(&log);
        assert_eq!(found.len(), 1, "{found:?}");
        for part in [
            "could not load plan attention command",
            &format!("plan_id=\"{paused}\""),
            "step_id=\"@planner\"",
            "cannot read the file",
        ] {
            assert!(found[0].contains(part), "{part}: {}", found[0]);
        }
    }

    #[tokio::test]
    async fn presence_scan_preserves_racing_report() {
        for race in ["report", "cancel", "session", "address"] {
            let mut world = World::new().await;
            let project = world.project("demo").await;
            let program = Fixture::install(&world.fixture.dir, "attention");
            world.hook(&project, &program);
            let plan = world.plan(&project).await;
            world.workers(&plan, &[("w1", &[], None)]).await;
            world.open(&plan, PLANNER_ID).await;
            world
                .sql("UPDATE plan_steps SET state = 'done' WHERE id = '@planner'")
                .await;
            world.open(&plan, "w1").await;
            let rows = |shown| [(plan.as_str(), "w1", shown)];
            world.scan(&rows("shell")).await;

            let session = world.column(&plan, "w1", "session_id").await.unwrap();
            let expected = world.tabs(&rows("finished")).await;
            let hold = world.fixture.dir.join("hc.get.hold");
            std::fs::write(&hold, "").unwrap();
            let other = connect(&world.fixture.dir.join("plans.db")).await.unwrap();
            let due = world.context.presence_due;
            let ((), before) =
                tokio::join!(world.context.check_presence(&world.pool, due), async {
                    until(|| gets(&world.fixture).len() == 2).await;
                    let replace = match race {
                        "report" => {
                            let report = ReportDone {
                                session,
                                result: "Shipped".into(),
                            };
                            let now = Utc::now();
                            let done = plans::report_done(&other, &plan, "w1", &report, now);
                            done.await.unwrap();
                            None
                        }
                        "cancel" => {
                            plans::cancel(&other, &plan).await.unwrap();
                            None
                        }
                        "session" => Some("session_id = 'replaced'"),
                        _ => Some("terminal = 'tab-new'"),
                    };
                    if let Some(set) = replace {
                        let sql = format!("UPDATE plan_steps SET {set} WHERE id = 'w1'");
                        let sql = sqlx::AssertSqlSafe(sql);
                        sqlx::raw_sql(sql).execute(&other).await.unwrap();
                    }
                    let before = stored(&other, &plan).await;
                    std::fs::remove_file(&hold).unwrap();
                    before
                });
            assert_eq!(gets(&world.fixture)[1..], expected, "{race}");
            assert_eq!(stored(&other, &plan).await, before, "{race}");
            assert_eq!(alerts(&world.fixture), Vec::<Vec<String>>::new(), "{race}");

            if race != "address" {
                continue;
            }
            for address in ["tab-new", "tab-next", "tab-new"] {
                world
                    .sql(&format!(
                        "UPDATE plan_steps SET terminal = '{address}' WHERE id = 'w1'"
                    ))
                    .await;
                world.scan(&rows("shell")).await;
                assert_eq!(world.state(&plan, "w1").await, "running", "{address}");
            }
            world.scan(&rows("shell")).await;
            assert_eq!(world.state(&plan, "w1").await, "blocked");
            assert_eq!(alerts(&world.fixture), [alert(&plan, "w1", SHELL_REASON)]);
        }
    }

    #[tokio::test]
    async fn failed_and_interrupted_starts_notify() {
        let log = LogBuf::default();
        let _capture = log.capture();
        let mut world = World::new().await;
        let demo = world.project("demo").await;
        let program = Fixture::install(&world.fixture.dir, "attention");
        world.hook(&demo, &program);
        let interrupted = world.plan(&demo).await;
        world.claim(&interrupted, PLANNER_ID).await;
        let failed = world.plan(&demo).await;
        let healthy = world.plan(&demo).await;
        world.fixture.answer("hc.run.1", "1", "{}");
        world.fixture.answer("attention.notify.2", "23", "");
        // Longer than the log keeps, in characters of more than one byte.
        let said = format!("cut{} said the hook", "é".repeat(400));
        std::fs::write(world.fixture.dir.join("attention.notify.err"), &said).unwrap();
        let hold = world.fixture.dir.join("attention.notify.hold");
        std::fs::write(&hold, "").unwrap();
        let revision = world.revision(&interrupted).await;
        let other = connect(&world.fixture.dir.join("plans.db")).await.unwrap();

        tokio::join!(world.context.tick(&world.pool, &world.server), async {
            until(|| alerts(&world.fixture).len() == 1).await;
            let seen: (String, Option<String>, i64) = sqlx::query_as(
                "SELECT s.state, s.reason, p.revision FROM plan_steps s \
                 JOIN plans p ON p.id = s.plan_id WHERE p.id = ?",
            )
            .bind(&interrupted)
            .fetch_one(&other)
            .await
            .unwrap();
            let committed = ("blocked".into(), Some(ABSENT_REASON.into()), revision + 1);
            assert_eq!(seen, committed, "committed before the hook");
            std::fs::remove_file(&hold).unwrap();
        });

        for (plan, state) in [
            (&interrupted, "blocked"),
            (&failed, "blocked"),
            (&healthy, "running"),
        ] {
            assert_eq!(world.state(plan, PLANNER_ID).await, state);
        }
        for (plan, error) in [
            (
                &interrupted,
                "the launch was interrupted before its result was recorded",
            ),
            (&failed, "hc run: exited with status 1"),
        ] {
            let found = world.column(plan, PLANNER_ID, "launch_error").await;
            assert_eq!(found.as_deref(), Some(error));
        }
        let mut expected = vec![
            alert(&interrupted, PLANNER_ID, ABSENT_REASON),
            alert(&failed, PLANNER_ID, ABSENT_REASON),
        ];
        assert_eq!(alerts(&world.fixture), expected);
        let ran_in = std::fs::read_to_string(world.fixture.dir.join("attention.notify.pwd"));
        let cwd = std::fs::canonicalize(&demo.1).unwrap();
        assert_eq!(Path::new(ran_in.unwrap().trim_end()), cwd);
        world.tick().await;
        assert_eq!(alerts(&world.fixture), expected, "no replay");

        let late = world.plan(&demo).await;
        world.workers(&late, &[("w1", &[], None)]).await;
        world.open(&late, PLANNER_ID).await;
        let receipt = r#"{"address":"t9","state":"live"}"#;
        world.fixture.answer("hc.run.3", "1", receipt);
        let hold = world.fixture.dir.join("hc.run.hold");
        std::fs::write(&hold, "").unwrap();
        tokio::join!(world.context.tick(&world.pool, &world.server), async {
            until(|| calls_of(&world.fixture, &["hc", "run"]).len() == 3).await;
            let session: String =
                sqlx::query_scalar("SELECT session_id FROM plan_steps WHERE id = 'w1'")
                    .fetch_one(&other)
                    .await
                    .unwrap();
            let report = ReportBlocked {
                session,
                reason: "No access".into(),
            };
            plans::report_blocked(&other, &late, "w1", &report)
                .await
                .unwrap();
            std::fs::remove_file(&hold).unwrap();
        });
        let terminal = world.column(&late, "w1", "terminal").await;
        assert_eq!(terminal.as_deref(), Some("t9"));
        let reason = world.column(&late, "w1", "reason").await;
        assert_eq!(reason.as_deref(), Some("No access"));
        assert_eq!(
            alerts(&world.fixture),
            expected,
            "an address is no new block"
        );

        let absent = world.project("absent").await;
        world.hook(&absent, &world.fixture.dir.join("no-such-program"));
        let unheard = world.plan(&absent).await;
        world.fixture.answer("hc.run.4", "1", "{}");
        world.tick().await;
        assert_eq!(world.state(&unheard, PLANNER_ID).await, "blocked");
        expected.truncate(2);
        assert_eq!(alerts(&world.fixture), expected);

        let found = hook_failures(&log);
        assert_eq!(found.len(), 2, "{found:?}");
        for ((plan, detail), line) in [
            (&failed, "exit_code=Some(23)"),
            (&unheard, "failed to start command"),
        ]
        .into_iter()
        .zip(&found)
        {
            for part in [
                "plan attention command failed",
                &format!("plan_id=\"{plan}\""),
                "step_id=\"@planner\"",
                detail,
            ] {
                assert!(line.contains(part), "{part}: {line}");
            }
        }
        // The last 400 characters of what the failed command said.
        let kept = format!("stderr=\"{} said the hook\"", "é".repeat(400 - 14));
        assert!(found[0].contains(&kept), "{kept}: {}", found[0]);
        assert!(!found[1].contains("stderr="), "{}", found[1]);
    }

    #[tokio::test]
    async fn dispatches_control_before_workers() {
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
            (&fresh, PLANNER_ID),
        ]);
        assert_eq!(scanned, candidates, "candidate membership");
        assert_eq!(world.state(&multi, PLANNER_ID).await, "blocked");
        assert_eq!(world.state(&multi, "mid").await, "pending");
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
        // `w` has a ticket of its own and `w2` has none, in a plan with one.
        world
            .sql(&format!(
                "UPDATE plan_steps SET ticket_url = 'https://tracker.test/T-7' \
                 WHERE plan_id = '{plan}' AND id = 'w'"
            ))
            .await;
        // A `choco` that records what the shell gave it.
        let bin = world.fixture.dir.join("it's a bin dir");
        std::fs::create_dir(&bin).unwrap();
        let choco = bin.join("choco");
        write_executable(
            &choco,
            "#!/bin/sh\nfor arg in \"$@\"; do printf '%s\\000' \"$arg\"; done > \"${0%/*}/argv\"\n",
        );
        world.server.choco_binary = choco.to_str().unwrap().to_string();
        world.tick().await;

        let runs = world.runs();
        let opened = world.opened().await;
        let steps: Vec<&str> = opened.iter().map(|(_, step)| step.as_str()).collect();
        assert_eq!(steps, [PLANNER_ID, FOLLOWER_ID, "w", "w2"]);
        let programs = [
            ["claude", "--model", "lead-model"],
            ["omp", "--model", "watch-model"],
            ["claude", "--model", "writer-model"],
            ["omp", "--model", "writer-omp"],
        ];
        let mut prompts = Vec::new();
        for ((step, (session, argv)), program) in steps.iter().zip(&runs).zip(programs) {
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
            for tool in ["`hc --skill`", "`herdr-app --skill`"] {
                assert!(prompt.contains(tool), "{tool}");
            }
            // The follower is the contact, so it is not told how to send to it.
            if *step == FOLLOWER_ID {
                prompts.push(prompt);
                continue;
            }
            for (what, needed) in [
                (
                    "label",
                    "the tab's `choco.session` label is the contact's session ID",
                ),
                ("live", "the tab's `state` is `live`"),
                (
                    "agent in front",
                    "the file name of `foreground.argv[0]` is the contact's CLI, `claude` or \
                     `omp`, or one of the other `foreground.argv` entries is exactly the \
                     contact's session ID. Do not judge",
                ),
                ("all three", "Send only if all three of these are true"),
                (
                    "uncertain",
                    "uncertain, or only a bare shell is in front, send nothing",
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
            assert!(control.contains(
                "Plan title: Ship the thing\nTicket: https://tracker.test/T-42\nThe request:\n"
            ));
            assert!(!control.contains("Step ticket:"), "{control}");
            assert!(!control.contains("Plan ticket:"), "{control}");
            assert!(control.contains("BEGIN REQUEST\nBuild the whole thing\nEND REQUEST\n"));
            assert!(control.contains("The configured roles are: \"lead\", \"watch\", \"writer\"."));
            assert!(!control.contains("BEGIN RESULT"), "{control}");
        }
        assert!(planner.contains("You are the planner"));
        assert!(
            planner.contains(
                "The order of the list does not make a step wait. Of the other steps, a step \
                 waits only for the step IDs in its `needs`, and receives only their results. \
                 Steps without `needs` don't wait for each other to finish."
            ),
            "order does not make a step wait"
        );
        assert!(
            planner.contains(
                "Applying the list starts the work: ready steps are opened soon after, without \
                 asking again, and a step that has started can't be changed or removed, so \
                 agree the plan with the owner before you apply it. Pausing the plan stops \
                 further steps from starting."
            ),
            "applying starts the work"
        );
        assert!(follower.contains("You are the follower"));
        assert!(follower.contains("`reopen` resumes the saved conversation if that is possible"));
        assert!(follower.contains("ask the owner before you repeat its work"));

        assert!(
            worker.contains(
                "## Your assignment\n\nStep ticket: https://tracker.test/T-7\n\
                 Plan ticket: https://tracker.test/T-42\nYour brief:\n"
            ),
            "both tickets: {worker}"
        );
        assert!(
            second_worker.contains(
                "## Your assignment\n\nPlan ticket: https://tracker.test/T-42\nYour brief:\n"
            ),
            "the plan's ticket alone: {second_worker}"
        );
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
                    "progress",
                    id,
                    "w",
                    "--session",
                    session,
                    "--pr",
                    "URL",
                    "--ready",
                    "no"
                ],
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

        // A step's ticket in a plan without one.
        let bare = world.plan(&project).await;
        world.workers(&bare, &[("s", &[], None)]).await;
        world
            .sql(&format!(
                "UPDATE plans SET ticket = NULL WHERE id = '{bare}'"
            ))
            .await;
        world
            .sql(&format!(
                "UPDATE plan_steps SET ticket_url = 'https://tracker.test/T-8' \
                 WHERE plan_id = '{bare}' AND id = 's'"
            ))
            .await;
        world.tick().await;
        let header = format!("Choco plan {bare}, step s\n");
        let runs = world.runs();
        let alone = runs
            .iter()
            .map(|(_, argv)| &argv[5])
            .find(|prompt| prompt.starts_with(&header))
            .expect("the step was started");
        assert!(
            alone.contains(
                "## Your assignment\n\nStep ticket: https://tracker.test/T-8\nYour brief:\n"
            ),
            "the step's ticket alone: {alone}"
        );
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

        // In plan order: no configuration, a refused claim, and then healthy
        // work.
        let one: [(&str, &[&str], Option<&str>); 1] = [("w1", &[], None)];
        let mut broken = Vec::new();
        for name in ["no-config", "refused"] {
            let project = world.project(name).await;
            let plan = world.plan(&project).await;
            world.workers(&plan, &one).await;
            broken.push((plan, project.1));
        }
        let [(bad, bad_dir), (refused, _)] = <[_; 2]>::try_from(broken).unwrap();
        let healthy_project = world.project("healthy").await;
        let healthy = world.plan(&healthy_project).await;
        world.workers(&healthy, &[("due", &[], None)]).await;

        let config = bad_dir.join(".chocofactory/plans/config.yaml");
        std::fs::remove_file(&config).unwrap();
        world
            .sql(&format!(
                "CREATE TRIGGER refuse BEFORE UPDATE ON plan_steps \
                 WHEN OLD.plan_id = '{refused}' AND OLD.id = 'w1' \
                 BEGIN SELECT RAISE(ABORT, 'claim refused'); END"
            ))
            .await;

        world.tick().await;
        for step in [PLANNER_ID, "due"] {
            assert_eq!(
                world.state(&healthy, step).await,
                "running",
                "healthy receipt while both fail"
            );
        }
        let opened = world.opened().await;
        assert!(opened.iter().all(|(plan, _)| *plan != bad), "{opened:?}");
        assert!(!opened.contains(&(refused.clone(), "w1".into())));
        for plan in [&bad, &refused] {
            assert_eq!(world.state(plan, "w1").await, "pending");
        }
        world.tick().await;

        let expected = [
            (&bad, "load config", "cannot read the file"),
            (&refused, "claim", "claim refused"),
        ];
        let found = failures(&log);
        assert_eq!(
            found.len(),
            2,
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

        std::fs::write(&config, CONFIG).unwrap();
        world.sql("DROP TRIGGER refuse").await;
        world.tick().await;
        for plan in [&bad, &refused] {
            assert_eq!(world.state(plan, "w1").await, "running", "{plan}");
        }
    }

    /// Writes this computer's start commands where the daemon reads them.
    fn set_start_commands(world: &World, json: &str) {
        let file = world.server.config_root.join("plan-launchers.json");
        std::fs::write(file, json).unwrap();
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    /// The command saved for `step`.
    async fn saved(world: &World, plan: &str, step: &str) -> Vec<String> {
        let saved = world.column(plan, step, "argv").await.unwrap();
        serde_json::from_str(&saved).unwrap()
    }

    #[tokio::test]
    async fn agents_start_from_this_computers_command_and_reopen_runs_the_saved_one() {
        let mut world = World::new().await;
        let project = world.project("demo").await;
        let config = project.1.join(".chocofactory/plans/config.yaml");
        let lead = "commands: { claude: [claude, --model, lead-model] }";
        let both = "commands: { claude: [claude], omp: [omp, --model, lead-omp] }";
        std::fs::write(config, CONFIG.replace(lead, both)).unwrap();
        set_start_commands(&world, r#"{"omp": "aig omp"}"#);
        for nth in 1..=4 {
            let receipt = format!(r#"{{"address":"t5{nth}","state":"live"}}"#);
            world.fixture.answer(&format!("hc.run.{nth}"), "0", receipt);
        }
        let plan = world.plan(&project).await;
        world
            .sql("UPDATE plan_steps SET cli = 'omp' WHERE id = '@planner'")
            .await;
        world.workers(&plan, &[("w1", &[], Some("omp"))]).await;
        world.tick().await;

        let runs = world.runs();
        let steps = [(PLANNER_ID, "lead-omp"), ("w1", "writer-omp")];
        assert_eq!(runs.len(), steps.len(), "{runs:?}");
        for ((step, model), (session, run)) in steps.into_iter().zip(&runs) {
            let base = argv(&["aig", "omp", "--model", model]);
            assert_eq!(saved(&world, &plan, step).await, base, "{step}");
            let own = world.column(&plan, step, "session_id").await.unwrap();
            assert_eq!(*session, own, "{step}");
            assert_eq!(run.len(), 7, "{run:?}");
            assert_eq!(run[..4], base[..], "{step}");
            assert_eq!(run[4..6], argv(&["--session-id", session])[..], "{step}");
        }
        let session = world.column(&plan, "w1", "session_id").await.unwrap();
        let old = argv(&["aig", "omp", "--model", "writer-omp"]);

        // A shell, the wrapper, a shell: the wrapper was taken for the agent,
        // so the two shell readings are not two in a row.
        let rows = |planner, worker| [(&*plan, PLANNER_ID, planner), (&*plan, "w1", worker)];
        world.scan(&rows("shell", "wrapper")).await;
        world.scan(&rows("wrapper", "wrapper")).await;
        world.scan(&rows("shell", "finished")).await;
        assert_eq!(world.state(&plan, PLANNER_ID).await, "running");
        assert_eq!(world.state(&plan, "w1").await, "blocked");

        set_start_commands(&world, r#"{"omp": "wrap2 run omp"}"#);
        // Nothing listed and nothing at the saved address: the agent is gone.
        world.fixture.answer("hc.get", "3", "");
        let ack = world.ask(Recovery::Reopen, &plan, "w1").await.unwrap();
        assert_eq!(ack.terminal.as_deref(), Some("t53"));
        let runs = world.runs();
        assert_eq!(runs.len(), 3, "{runs:?}");
        let mut resumed = old.clone();
        resumed.extend(argv(&["--resume", &session]));
        assert_eq!(runs[2], (session.clone(), resumed), "the saved command");
        assert_eq!(saved(&world, &plan, "w1").await, old);

        world.scan(&rows("wrapper", "finished")).await;
        assert_eq!(world.state(&plan, "w1").await, "blocked");
        world.fixture.answer("hc.get", "3", "");
        let ack = world.ask(Recovery::Retry, &plan, "w1").await.unwrap();
        assert_eq!(ack.terminal.as_deref(), Some("t54"));
        let runs = world.runs();
        assert_eq!(runs.len(), 4, "{runs:?}");
        let (fresh, run) = &runs[3];
        assert_ne!(*fresh, session);
        let new = argv(&["wrap2", "run", "omp", "--model", "writer-omp"]);
        assert_eq!(run[..5], new[..], "the current command");
        assert_eq!(run.len(), 8, "{run:?}");
        assert_eq!(run[5..7], argv(&["--session-id", fresh])[..]);
        assert!(run[7].starts_with(&format!("Choco plan {plan}, step w1\n")));
        assert_eq!(saved(&world, &plan, "w1").await, new);
    }

    #[tokio::test]
    async fn an_invalid_start_command_file_holds_new_agents_and_nothing_else() {
        let log = LogBuf::default();
        let _capture = log.capture();
        let mut world = World::new().await;
        let project = world.project("demo").await;
        let plan = world.plan(&project).await;
        let steps: [(&str, &[&str], Option<&str>); 4] = [
            ("healthy", &[], None),
            ("lost", &[], None),
            ("waiting", &[], None),
            ("next", &["waiting"], None),
        ];
        world.workers(&plan, &steps).await;
        for step in [PLANNER_ID, FOLLOWER_ID, "healthy", "lost"] {
            world.open(&plan, step).await;
        }
        world
            .sql("UPDATE plan_steps SET state = 'blocked' WHERE id = 'lost'")
            .await;
        let bad = r#"{"claude": "aig claude""#;
        set_start_commands(&world, bad);
        let file = world.server.config_root.join("plan-launchers.json");
        let file = file.display().to_string();
        let reason = "not valid JSON";
        // Saved addresses read as gone unless a call says otherwise.
        world.fixture.answer("hc.get", "3", "");

        world.tick().await;
        assert_eq!(world.state(&plan, "waiting").await, "pending");
        assert_eq!(world.column(&plan, "waiting", "session_id").await, None);
        assert_eq!(world.runs(), [], "nothing opened");

        let before = stored(&world.pool, &plan).await;
        let answer = world.ask(Recovery::Retry, &plan, "lost").await;
        let (status, error) = refusal(answer).await;
        assert_eq!(status, 400, "{error}");
        assert!(error.starts_with(&format!("{file}: ")), "{error}");
        assert!(error.contains(reason), "{error}");
        assert_eq!(stored(&world.pool, &plan).await, before);
        assert_eq!(world.runs(), []);

        // A running step is inspected as usual.
        let rows = [(&*plan, FOLLOWER_ID, "agent"), (&*plan, "healthy", "agent")];
        let expected = world.tabs(&rows).await;
        let asked = gets(&world.fixture).len();
        world.context.presence_due = Instant::now();
        world.tick().await;
        assert_eq!(gets(&world.fixture)[asked..], expected);
        assert_eq!(world.state(&plan, "healthy").await, "running");
        assert_eq!(world.state(&plan, "waiting").await, "pending");
        let found = failures(&log);
        assert_eq!(found.len(), 1, "logged once: {found:?}");
        for part in [
            "operation=\"load start commands\"",
            &format!("plan_id=\"{plan}\""),
            &file,
            reason,
        ] {
            assert!(found[0].contains(part), "{part}: {}", found[0]);
        }

        // A reopen runs the saved command, whatever the file holds.
        let ack = world.ask(Recovery::Reopen, &plan, "lost").await.unwrap();
        assert_eq!(ack.terminal.as_deref(), Some("t49"));
        let session = world.column(&plan, "lost", "session_id").await.unwrap();
        let resumed = argv(&["claude", "--resume", &session]);
        assert_eq!(world.runs(), [(session, resumed)]);

        set_start_commands(&world, r#"{"claude": "aig claude"}"#);
        world.tick().await;
        assert_eq!(world.state(&plan, "waiting").await, "running");
        let runs = world.runs();
        assert_eq!(runs.len(), 2, "{runs:?}");
        let base = argv(&["aig", "claude", "--model", "writer-model"]);
        assert_eq!(runs[1].1[..4], base[..]);

        // The fault was retired, so the same one is said again.
        set_start_commands(&world, bad);
        world
            .sql("UPDATE plan_steps SET state = 'done' WHERE id = 'waiting'")
            .await;
        world.tick().await;
        assert_eq!(world.state(&plan, "next").await, "pending");
        assert_eq!(failures(&log).len(), 2, "{:?}", failures(&log));
    }
}
