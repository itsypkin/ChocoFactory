//! Opens the tab of a claimed plan step and records what came of it.
//!
//! A claim gets at most one open attempt. After a failed open, and for a row
//! that is still `starting` at [`reconcile`], the tab is looked for by its
//! session label: a `starting` row is recorded running only if an agent is seen
//! in the tab, and blocked otherwise. A row that a report has moved on keeps
//! what the report said.

use std::path::Path;

use chocofactory_core::plans::FOLLOWER_ID;
use sqlx::SqlitePool;

use crate::db::plans::{self, Claim, LaunchOutcome, StoreError};
use crate::plans::launcher::{Launcher, Lookup, OpenRequest, Presence};
use crate::plans::{config, notify_attention};

/// The `launch_error` of a start that [`reconcile`] settles as blocked.
const INTERRUPTED: &str = "the launch was interrupted before its result was recorded";

/// Which mod to open beside the tab, if the tab is the follower's.
#[derive(Debug, Clone, Copy)]
pub enum FollowerPane<'a> {
    /// The `follower_pane` of the configuration the launch was prepared from.
    Known(Option<&'a str>),
    /// Nobody has read the configuration: a reopen runs the saved command
    /// without it.
    Unread,
}

/// Opens a tab for `claim` and records the outcome. A step that ends up blocked
/// is recorded, not an error. Returns the outcome, and whether it is what
/// blocked the step: a blocked outcome that didn't was beaten by a report.
///
/// With a `prompt` the agent starts the claimed session and is told it; with
/// none it resumes that session.
///
/// `prompt` is passed as it is, as the last argument, and the agent's own
/// command line reads it: a leading `-` can be taken for an option, a leading
/// `@` for a file (by omp), and a single word for a subcommand. The caller has
/// to compose a prompt that the selected CLI reads as text.
///
/// Dropping this may leave a tab. A drop before the outcome's commit is sent
/// records nothing; a commit already sent may still land. [`reconcile`] settles
/// only a row that is still `starting`.
///
/// Once a follower's tab is recorded running, a task of its own tries once to
/// open its pane (`pane`), if one is set. It may open nothing, and neither this
/// call nor its caller waits for it.
pub async fn launch<'a>(
    pool: &SqlitePool,
    launcher: &Launcher,
    claim: Claim<'_>,
    prompt: impl Into<Option<&'a str>>,
    pane: FollowerPane<'_>,
) -> Result<(LaunchOutcome, bool), StoreError> {
    let prompt = prompt.into();
    let plan = claim.detail();
    let session = claim.session();
    let mut argv = claim.role().argv.to_vec();
    let flag = prompt.map_or("--resume", |_| "--session-id");
    argv.extend([flag, session].map(String::from));
    argv.extend(prompt.map(String::from));
    let request = OpenRequest {
        space_id: &plan.space_id,
        cwd: Path::new(&plan.cwd),
        session,
        argv: &argv,
    };
    let outcome = match launcher.open(&request).await {
        Ok(address) => LaunchOutcome::Running { address },
        Err(error) => {
            let lookup = launcher.find(session, claim.role().cli).await;
            interpret(lookup, error.address.clone(), error.to_string())
        }
    };
    let blocked = record(pool, &plan.summary.id, claim.step_id(), session, &outcome).await?;
    if let LaunchOutcome::Running { address } = &outcome
        && claim.step_id() == FOLLOWER_ID
    {
        open_pane(pool, launcher, pane, &plan.summary.id, session, address);
    }
    Ok((outcome, blocked))
}

/// Tries once to open the follower's pane beside `address`, on a task of its
/// own. A failure is logged and changes nothing else. Nothing about it is
/// stored, so a task that is dropped is not taken up again.
fn open_pane(
    pool: &SqlitePool,
    launcher: &Launcher,
    pane: FollowerPane<'_>,
    plan_id: &str,
    session: &str,
    address: &str,
) {
    let known = match pane {
        FollowerPane::Known(None) => return,
        FollowerPane::Known(Some(name)) => Some(name.to_string()),
        FollowerPane::Unread => None,
    };
    let (pool, launcher) = (pool.clone(), launcher.clone());
    let [plan_id, session, address] = [plan_id, session, address].map(String::from);
    tokio::spawn(async move {
        let name = match known {
            Some(name) => Ok(Some(name)),
            None => configured_pane(&pool, &plan_id).await,
        };
        let opened = match name {
            Ok(None) => return,
            Ok(Some(name)) => {
                launcher
                    .split_beside(&address, &session, &name, &plan_id)
                    .await
            }
            Err(why) => Err(format!("could not read follower_pane: {why}")),
        };
        if let Err(reason) = opened {
            tracing::warn!(
                plan_id,
                address,
                session,
                reason,
                "could not confirm a pane beside the plan follower"
            );
        }
    });
}

/// The `follower_pane` of the plan's project, as its configuration reads now.
async fn configured_pane(pool: &SqlitePool, plan_id: &str) -> Result<Option<String>, String> {
    let registration = plans::registration(pool, plan_id).await;
    let (cwd, repo_path) = registration.map_err(|err| err.to_string())?;
    let load = move || config::load(repo_path.as_deref(), Some(&cwd));
    let loaded = tokio::task::spawn_blocking(load).await;
    let config = loaded.map_err(|err| err.to_string())?;
    let config = config.map_err(|err| err.to_string())?;
    Ok(config.follower_pane().map(String::from))
}

async fn record(
    pool: &SqlitePool,
    plan_id: &str,
    step_id: &str,
    session: &str,
    outcome: &LaunchOutcome,
) -> Result<bool, StoreError> {
    let blocked = plans::record_launch(pool, plan_id, step_id, session, outcome).await?;
    if blocked && let LaunchOutcome::Blocked { reason, .. } = outcome {
        notify_attention(pool, plan_id, step_id, reason).await;
    }
    Ok(blocked)
}

/// Why [`reconcile`] stopped.
#[derive(Debug)]
pub struct ReconcileError {
    /// The plan and step whose outcome could not be recorded. `None`: the
    /// `starting` rows could not be listed.
    pub row: Option<(String, String)>,
    pub error: StoreError,
}

/// Settles every `starting` step, of every plan, from what its tab shows now.
/// It opens nothing. No launch may be in flight, as at daemon start: a start
/// that is still being opened would be settled from under it.
///
/// Stops at the first database error. What was recorded before it stays, and
/// a row that is still `starting` waits for another call.
pub async fn reconcile(pool: &SqlitePool, launcher: &Launcher) -> Result<(), ReconcileError> {
    let starts = plans::starting(pool).await;
    let starts = starts.map_err(|error| ReconcileError {
        row: None,
        error: error.into(),
    })?;
    for start in starts {
        let lookup = launcher.find(&start.session, &start.cli).await;
        let outcome = interpret(lookup, None, INTERRUPTED.to_string());
        let (plan, step) = (&start.plan_id, &start.step_id);
        record(pool, plan, step, &start.session, &outcome)
            .await
            .map_err(|error| ReconcileError {
                row: Some((plan.clone(), step.clone())),
                error,
            })?;
    }
    Ok(())
}

/// What a lookup says of a launch whose outcome is not known. A found tab's
/// address counts before `address`, the one the failed open named.
fn interpret(lookup: Lookup, address: Option<String>, launch_error: String) -> LaunchOutcome {
    let (address, reason) = match lookup {
        Lookup::One {
            address: found,
            presence,
        } => {
            let reason = match presence {
                Presence::Running => return LaunchOutcome::Running { address: found },
                Presence::NoAgent => format!(
                    "hc reported a shell in front in tab {found}, \
                     so the agent is not confirmed running"
                ),
                Presence::Gone => format!("hc reported tab {found} finished or not found"),
                Presence::Unknown(why) => {
                    format!("could not tell whether the agent is running in {found}: {why}")
                }
            };
            (Some(found), reason)
        }
        Lookup::Absent => (
            address,
            "hc listed no live tab labelled for this session".to_string(),
        ),
        Lookup::Unresolved(why) => (
            address,
            format!("could not identify this session's tab: {why}"),
        ),
    };
    LaunchOutcome::Blocked {
        address,
        reason,
        launch_error,
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::path::PathBuf;
    use std::sync::{Arc, LazyLock, Mutex};
    use std::time::Duration;

    use chocofactory_core::plans::{
        CreatePlan, FOLLOWER_ID, PLANNER_ID, PlanDetail, PlanState, ReplacePending, ReportBlocked,
        ReportDone, StepReadiness, StepSpec,
    };
    use chrono::Utc;
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::*;
    use crate::db::plans::tests::{database, stored};
    use crate::db::plans::{ControlAssignment, Tab};
    use crate::db::{connect, projects};
    use crate::plans::config::{self, SelectedRole};
    use crate::plans::launcher::tests::{Fixture, copies, settled};
    use crate::test_support::LogBuf;

    const NO_PANE: FollowerPane<'static> = FollowerPane::Known(None);

    static ARGV: LazyLock<Vec<String>> = LazyLock::new(|| {
        ["omp", "--model", "anthropic/claude-opus-5", "--thinking"]
            .map(String::from)
            .to_vec()
    });

    /// What every claim here resolves to. No worker asks for `omp`, and the
    /// controls are created with `claude`.
    fn role() -> SelectedRole<'static> {
        SelectedRole {
            cli: "omp",
            argv: ARGV[..].into(),
            role_prompt: "Write it".into(),
            project_prompt: None,
        }
    }

    /// A file-backed plan, in a project whose path has a space, and the
    /// recording `hc`.
    struct Rig {
        fixture: Fixture,
        pool: SqlitePool,
        plan: String,
        cwd: PathBuf,
    }

    impl Rig {
        /// With more than one worker the plan has a follower.
        async fn new(workers: &[&str]) -> Self {
            let fixture = Fixture::new();
            let cwd = fixture.dir.join("my project");
            std::fs::create_dir(&cwd).unwrap();
            let pool = connect(&fixture.dir.join("plans.db")).await.unwrap();
            let project = projects::create(&pool, "demo", None).await.unwrap().id;
            let input = CreatePlan {
                project_id: project,
                space: "Demo".into(),
                title: "Ship it".into(),
                prompt: "Build the whole thing".into(),
                ticket: None,
                role: None,
                cli: None,
            };
            let control = |role| ControlAssignment {
                role,
                cli: "claude",
            };
            let dir = cwd.to_str().unwrap();
            let planner = control("planner");
            let plan = plans::create(&pool, &input, "space-7f3a", dir, planner).await;
            let plan = plan.unwrap().summary.id;
            let pending = workers.iter().map(|&id| StepSpec {
                id: id.into(),
                role: "writer".into(),
                cli: None,
                brief: "Write it".into(),
                needs: Vec::new(),
                delay: None,
            });
            let input = ReplacePending {
                revision: 0,
                pending: pending.collect(),
            };
            let clis = |_: &str| Some(vec!["claude".into()]);
            plans::replace_pending(&pool, &plan, &input, control("follower"), clis)
                .await
                .unwrap();
            Rig {
                fixture,
                pool,
                plan,
                cwd,
            }
        }

        /// Connections of its own to the same file.
        async fn connect(&self) -> SqlitePool {
            connect(&self.fixture.dir.join("plans.db")).await.unwrap()
        }

        async fn claim(&self, step: &str) -> Result<Claim<'static>, StoreError> {
            let resolve = |_: &str, _: Option<&str>| Ok(role());
            plans::claim(&self.pool, &self.plan, step, Utc::now(), resolve).await
        }

        /// A successful launch of `step`, with no helper involved.
        async fn open(&self, step: &str) {
            let session = self.claim(step).await.unwrap().session().to_string();
            let address = format!("tab-of-{step}");
            let outcome = LaunchOutcome::Running { address };
            plans::record_launch(&self.pool, &self.plan, step, &session, &outcome)
                .await
                .unwrap();
        }

        async fn sql(&self, sql: &str) {
            let sql = sqlx::AssertSqlSafe(sql.to_string());
            sqlx::raw_sql(sql).execute(&self.pool).await.unwrap();
        }

        /// A row's stored progress and launch columns, read apart from the
        /// writer's connections.
        async fn row(&self, step: &str) -> Value {
            let row: String = sqlx::query_scalar(
                "SELECT json_object('state', state, 'result', result, 'reason', reason, \
                 'finished_at', finished_at, 'session', session_id, 'cli', cli, 'argv', argv, \
                 'terminal', terminal, 'launch_error', launch_error, \
                 'first_opened_at', first_opened_at) FROM plan_steps \
                 WHERE plan_id = ? AND id = ?",
            )
            .bind(&self.plan)
            .bind(step)
            .fetch_one(&self.connect().await)
            .await
            .unwrap();
            serde_json::from_str(&row).unwrap()
        }

        async fn detail(&self) -> PlanDetail {
            let detail = plans::detail(&self.pool, &self.plan).await;
            detail.unwrap().unwrap()
        }

        /// Whether the worker `step` can start, as the plan's status says.
        async fn readiness(&self, step: &str) -> Option<StepReadiness> {
            let steps = self.detail().await.steps;
            let step = steps.into_iter().find(|found| found.spec.id == step);
            step.unwrap().readiness
        }

        fn reply(&self, call: &str, code: &str, reply: Value) {
            self.fixture.answer(call, code, reply.to_string());
        }

        /// `hc` lists one tab, at `address`, with the row's committed session
        /// and `front` in front.
        async fn show_tab(&self, step: &str, address: &str, front: &[&str]) {
            let session = self.row(step).await["session"].clone();
            let listing = json!({ "terminals": [{ "address": address }] });
            self.reply("hc.ls", "0", listing);
            let tab = json!({
                "address": address,
                "state": "live",
                "status": null,
                "labels": { "choco.session": session },
                "foreground": { "argv": front },
            });
            self.reply("hc.get", "0", tab);
        }

        /// What `hc ls` and then `hc get` are asked for `session`'s tab.
        fn lookup(session: &str, address: &str) -> [String; 8] {
            let label = format!("choco.session={session}");
            [
                "ls", "--json", "--label", &label, "get", "--json", "--", address,
            ]
            .map(String::from)
        }
    }

    /// The refusal of a claim that must not have been given.
    fn refused(result: Result<Claim<'_>, StoreError>) -> StoreError {
        result.err().expect("the step was claimed")
    }

    #[track_caller]
    fn assert_not_ready(error: &StoreError, expected: &StepReadiness, message: &str) {
        assert!(
            matches!(error, StoreError::NotReady(why) if why == expected),
            "{error:?}"
        );
        assert_eq!(error.to_string(), message);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_one_claim_opens() {
        let rig = Rig::new(&["a"]).await;
        rig.open(PLANNER_ID).await;
        rig.reply("hc.run", "0", json!({ "address": "t49", "state": "live" }));
        let second = rig.connect().await;
        let revision = rig.detail().await.summary.revision;
        let now = Utc::now();
        // Both claims are answered before either is launched.
        let (a, b) = tokio::join!(
            plans::claim(&rig.pool, &rig.plan, "a", now, |_, _| Ok(role())),
            plans::claim(&second, &rig.plan, "a", now, |_, _| Ok(role())),
        );
        let (mut won, mut lost) = (Vec::new(), Vec::new());
        for result in [a, b] {
            match result {
                Ok(claim) => won.push(claim),
                Err(error) => lost.push(error),
            }
        }
        let committed = plans::detail_at(&second, &rig.plan, now).await;
        let committed = committed.unwrap().unwrap();
        let saved = rig.row("a").await;
        let prompt = "Build \"it\":\nit's 'quoted' $(stop)";
        let mut claimed = Vec::new();
        for claim in won {
            claimed.push((claim.session().to_string(), claim.detail().clone()));
            let launcher = &rig.fixture.launcher;
            launch(&rig.pool, launcher, claim, prompt, NO_PANE)
                .await
                .unwrap();
        }
        let log = rig.fixture.log("hc");
        let runs = log.iter().filter(|arg| *arg == "--bg").count();
        assert_eq!(runs, 1, "{lost:?}");
        assert!(matches!(lost[..], [StoreError::NotPending]), "{lost:?}");
        assert_eq!(lost[0].to_string(), "the step is not pending");

        let [(session, detail)] = &claimed[..] else {
            panic!("{} claims", claimed.len());
        };
        assert_eq!(Uuid::parse_str(session).unwrap().to_string(), *session);
        assert_eq!(*detail, committed);
        assert_eq!(detail.summary.revision, revision + 1);
        assert_eq!(detail.steps[0].session.as_ref(), Some(session));
        assert_eq!(detail.steps[0].spec.cli.as_deref(), Some("omp"));
        let argv = serde_json::to_string(&*ARGV).unwrap();
        assert_eq!(
            saved,
            json!({ "state": "starting", "session": session, "cli": "omp", "argv": argv,
                "result": null, "reason": null, "finished_at": null, "terminal": null,
                "launch_error": null, "first_opened_at": null })
        );

        let label = format!("choco.session={session}");
        let cwd = rig.cwd.to_str().unwrap();
        let mut expected = vec!["run", "--json", "--bg", "--no-parent", "--cwd", cwd];
        expected.extend(["--label", "herdr.space=space-7f3a", "--label", &label, "--"]);
        expected.extend(ARGV.iter().map(String::as_str));
        expected.extend(["--session-id", session, prompt]);
        assert_eq!(log, expected);
        let row = rig.row("a").await;
        assert_eq!(
            (&row["state"], &row["terminal"]),
            (&json!("running"), &json!("t49"))
        );
        assert!(row["first_opened_at"].is_string(), "{row}");
        assert_eq!(rig.detail().await.summary.revision, revision + 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn claim_reads_under_the_writer() {
        let pause = "UPDATE plans SET paused = 1, revision = revision + 1";
        let cancel = "UPDATE plans SET cancelled = 1, revision = revision + 1";
        let edit = "DELETE FROM plan_steps WHERE id = 'a'; \
            INSERT INTO plan_steps (plan_id, id, position, role, cli, brief, needs, state) \
            SELECT id, 'a', 0, 'reviewer', 'claude', 'Review it instead', '[]', 'pending' \
            FROM plans; \
            UPDATE plans SET revision = revision + 1";
        for (change, refusal) in [
            (pause, Some((StepReadiness::Paused, "the plan is paused"))),
            (
                cancel,
                Some((StepReadiness::Cancelled, "the plan is cancelled")),
            ),
            (edit, None),
        ] {
            let rig = Rig::new(&["a"]).await;
            rig.open(PLANNER_ID).await;
            let revision = rig.detail().await.summary.revision;
            let other = rig.connect().await;
            let mut writer = other.begin().await.unwrap();
            sqlx::raw_sql(change).execute(&mut *writer).await.unwrap();

            let asked = Arc::new(Mutex::new(Vec::new()));
            let (pool, plan, seen) = (rig.pool.clone(), rig.plan.clone(), asked.clone());
            let claim = tokio::spawn(async move {
                plans::claim(&pool, &plan, "a", Utc::now(), |name, cli| {
                    let wanted = (name.to_string(), cli.map(String::from));
                    seen.lock().unwrap().push(wanted);
                    Ok(role())
                })
                .await
            });
            // Time to reach the lock the writer holds.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!claim.is_finished(), "the claim did not wait");
            writer.commit().await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(60), claim).await;
            let result = result.expect("the claim is stuck").unwrap();

            let row = rig.row("a").await;
            if let Some((held, message)) = refusal {
                assert_not_ready(&refused(result), &held, message);
                assert_eq!(*asked.lock().unwrap(), []);
                assert_eq!(
                    (&row["state"], &row["session"], &row["argv"]),
                    (&json!("pending"), &Value::Null, &Value::Null)
                );
                assert_eq!(rig.detail().await.summary.revision, revision + 1);
            } else {
                let claim = result.unwrap();
                assert_eq!(claim.detail().steps[0].spec.brief, "Review it instead");
                let edited = ("reviewer".to_string(), Some("claude".to_string()));
                assert_eq!(*asked.lock().unwrap(), [edited]);
                let argv = serde_json::to_string(&*ARGV).unwrap();
                assert_eq!((&row["cli"], &row["argv"]), (&json!("omp"), &json!(argv)));
            }
        }
    }

    #[tokio::test]
    async fn workers_wait_for_the_contacts_first_launch() {
        for (workers, contact) in [(&["a", "b"][..], FOLLOWER_ID), (&["a"], PLANNER_ID)] {
            let rig = Rig::new(workers).await;
            // Where there is a follower, the planner's launch is not enough.
            if contact == FOLLOWER_ID {
                rig.open(PLANNER_ID).await;
            }
            let held = StepReadiness::Contact { id: contact.into() };
            assert_eq!(rig.readiness("a").await, Some(held.clone()), "{contact}");
            let message = format!("waiting for the first successful launch of {contact}");
            assert_not_ready(&refused(rig.claim("a").await), &held, &message);

            rig.open(contact).await;
            // Losing the contact later takes nothing back.
            rig.sql(&format!(
                "UPDATE plan_steps SET state = 'blocked', terminal = NULL WHERE id = '{contact}'"
            ))
            .await;
            assert_eq!(rig.readiness("a").await, Some(StepReadiness::Ready));
            assert!(rig.claim("a").await.is_ok(), "{contact}");
        }
    }

    #[tokio::test]
    async fn a_failed_launch_with_an_address_is_not_success() {
        let rig = Rig::new(&["a", "b"]).await;
        rig.reply("hc.run", "1", json!({ "address": "t50", "state": "live" }));
        rig.reply("hc.ls", "0", json!({ "terminals": [] }));
        let claim = rig.claim(FOLLOWER_ID).await.unwrap();
        let launcher = &rig.fixture.launcher;
        launch(&rig.pool, launcher, claim, "Follow", NO_PANE)
            .await
            .unwrap();

        let row = rig.row(FOLLOWER_ID).await;
        assert_eq!(
            (&row["state"], &row["terminal"]),
            (&json!("blocked"), &json!("t50"))
        );
        assert_eq!(row["first_opened_at"], Value::Null, "{row}");
        let held = StepReadiness::Contact {
            id: FOLLOWER_ID.into(),
        };
        assert_eq!(rig.readiness("a").await, Some(held.clone()));
        let message = "waiting for the first successful launch of @follower";
        assert_not_ready(&refused(rig.claim("a").await), &held, message);
    }

    #[tokio::test]
    async fn a_finished_plan_refuses_its_follower() {
        let rig = Rig::new(&["a", "b"]).await;
        rig.sql("UPDATE plan_steps SET state = 'done' WHERE id IN ('a', 'b')")
            .await;
        let before = stored(&rig.pool, &rig.plan).await;
        let error = refused(rig.claim(FOLLOWER_ID).await);
        assert!(matches!(error, StoreError::FinishedPlan), "{error:?}");
        assert_eq!(stored(&rig.pool, &rig.plan).await, before);
    }

    /// `write` changes the worker `a` and its plan's revision, and leaves
    /// neither behind when the other is refused. `written` is true of the row
    /// once its own write is in.
    async fn commits_together<T>(
        rig: &Rig,
        written: &str,
        write: impl AsyncFn() -> Result<T, StoreError>,
    ) {
        let observer = rig.connect().await;
        // One connection for the triggers: another may not have seen a drop yet.
        let mut triggers = observer.acquire().await.unwrap();
        let step = "CREATE TRIGGER refuse BEFORE UPDATE ON plan_steps \
                    BEGIN SELECT RAISE(ABORT, 'step refused'); END";
        let revision = format!(
            "CREATE TRIGGER refuse BEFORE UPDATE OF revision ON plans BEGIN SELECT CASE \
             WHEN EXISTS (SELECT 1 FROM plan_steps WHERE plan_id = NEW.id AND id = 'a' \
             AND {written}) THEN RAISE(ABORT, 'revision refused after step write') \
             ELSE RAISE(ABORT, 'revision refused before step write') END; END"
        );
        for (trigger, diagnostic) in [
            (step, "step refused"),
            (&revision, "revision refused after step write"),
        ] {
            let trigger = sqlx::AssertSqlSafe(trigger.to_string());
            sqlx::raw_sql(trigger)
                .execute(&mut *triggers)
                .await
                .unwrap();
            let before = stored(&observer, &rig.plan).await;
            let error = write().await.err().expect(diagnostic);
            assert_eq!(database(&error).message(), diagnostic);
            let after = stored(&observer, &rig.plan).await;
            assert_eq!(after, before, "{diagnostic}");
            sqlx::raw_sql("DROP TRIGGER refuse")
                .execute(&mut *triggers)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn step_and_revision_commit_together() {
        let rig = Rig::new(&["a"]).await;
        rig.open(PLANNER_ID).await;

        let claim = async || rig.claim("a").await;
        commits_together(&rig, "state = 'starting' AND argv IS NOT NULL", claim).await;

        let before = stored(&rig.pool, &rig.plan).await;
        let cause = config::load(None, None).unwrap_err();
        let message = cause.to_string();
        let resolve = |_: &str, _: Option<&str>| Err(cause);
        let error = refused(plans::claim(&rig.pool, &rig.plan, "a", Utc::now(), resolve).await);
        assert!(matches!(error, StoreError::Config(_)), "{error:?}");
        assert_eq!(error.to_string(), message);
        assert_eq!(error.source().unwrap().to_string(), message);
        assert_eq!(stored(&rig.pool, &rig.plan).await, before);

        let session = claim().await.unwrap().session().to_string();
        let outcome = LaunchOutcome::Running {
            address: "t49".into(),
        };
        let receipt =
            async || plans::record_launch(&rig.pool, &rig.plan, "a", &session, &outcome).await;
        commits_together(&rig, "state = 'running'", receipt).await;
        assert!(!receipt().await.unwrap(), "a running receipt is no block");

        let tab = Tab {
            plan_id: rig.plan.clone(),
            step_id: "a".into(),
            session: session.clone(),
            address: "t49".into(),
        };
        let loss = async || plans::block_lost(&rig.pool, &tab, "gone").await;
        commits_together(&rig, "state = 'blocked'", loss).await;
        assert!(loss().await.unwrap());
    }

    #[tokio::test]
    async fn an_early_report_owns_progress() {
        let rig = Rig::new(&["a", "b"]).await;
        rig.open(FOLLOWER_ID).await;
        let a = rig.claim("a").await.unwrap().session().to_string();
        let b = rig.claim("b").await.unwrap().session().to_string();
        let report = ReportDone {
            session: a.clone(),
            result: "Shipped".into(),
        };
        plans::report_done(&rig.pool, &rig.plan, "a", &report, Utc::now())
            .await
            .unwrap();
        let report = ReportBlocked {
            session: b.clone(),
            reason: "No access".into(),
        };
        plans::report_blocked(&rig.pool, &rig.plan, "b", &report)
            .await
            .unwrap();
        let revision = rig.detail().await.summary.revision;

        // A late success for one, and a late failure for the other.
        let running = LaunchOutcome::Running {
            address: "t60".into(),
        };
        let blocked = LaunchOutcome::Blocked {
            address: Some("t61".into()),
            reason: "late reason".into(),
            launch_error: "late error".into(),
        };
        for (step, session, outcome, address) in
            [("a", &a, running, "t60"), ("b", &b, blocked, "t61")]
        {
            let mut expected = rig.row(step).await;
            expected["terminal"] = json!(address);
            let blocked = plans::record_launch(&rig.pool, &rig.plan, step, session, &outcome)
                .await
                .unwrap();
            assert!(!blocked, "{step}: filling an address is not a new block");
            assert_eq!(rig.row(step).await, expected);
        }
        assert_eq!(rig.detail().await.summary.revision, revision + 2);
    }

    #[tokio::test]
    async fn a_lost_reply_is_recovered() {
        let rig = Rig::new(&["a", "b"]).await;
        rig.open(FOLLOWER_ID).await;
        rig.reply("hc.run", "1", json!({ "address": "t50", "state": "live" }));
        let launcher = &rig.fixture.launcher;
        let running_at = |row: &Value, address: &str| {
            assert_eq!(
                (&row["state"], &row["terminal"]),
                (&json!("running"), &json!(address))
            );
            assert_eq!(
                (&row["reason"], &row["launch_error"]),
                (&Value::Null, &Value::Null)
            );
            assert!(row["first_opened_at"].is_string(), "{row}");
        };

        // A worker, through its launch.
        let claim = rig.claim("a").await.unwrap();
        let session = claim.session().to_string();
        rig.show_tab("a", "t77", &["/Users/me/.bun/bin/omp"]).await;
        launch(&rig.pool, launcher, claim, "Work", NO_PANE)
            .await
            .unwrap();
        running_at(&rig.row("a").await, "t77");
        let log = rig.fixture.log("hc");
        assert_eq!(log[0], "run");
        assert_eq!(log.iter().filter(|arg| *arg == "--bg").count(), 1);
        assert_eq!(log[log.len() - 8..], Rig::lookup(&session, "t77"));

        // The planner, claimed and then only reconciled.
        let claim = rig.claim(PLANNER_ID).await.unwrap();
        rig.show_tab(PLANNER_ID, "t88", &["omp"]).await;
        reconcile(&rig.pool, launcher).await.unwrap();
        running_at(&rig.row(PLANNER_ID).await, "t88");
        let since = &rig.fixture.log("hc")[log.len()..];
        assert_eq!(since, Rig::lookup(claim.session(), "t88"));
    }

    #[tokio::test]
    async fn only_a_confirmed_agent_restores() {
        let rig = Rig::new(&["none", "two", "failed", "shell"]).await;
        rig.open(FOLLOWER_ID).await;
        rig.reply("hc.run", "1", json!({ "address": "t50", "state": "live" }));
        for step in ["none", "two", "failed", "shell"] {
            let claim = rig.claim(step).await.unwrap();
            let session = claim.session().to_string();
            let (address, reason) = match step {
                "none" => {
                    rig.reply("hc.ls", "0", json!({ "terminals": [] }));
                    let reason = "hc listed no live tab labelled for this session";
                    ("t50", reason.to_string())
                }
                "two" => {
                    let tabs = json!([{ "address": "t7" }, { "address": "t8" }]);
                    rig.reply("hc.ls", "0", json!({ "terminals": tabs }));
                    let reason = format!(
                        "could not identify this session's tab: more than one tab is labelled \
                         choco.session={session}: t7, t8"
                    );
                    ("t50", reason)
                }
                "failed" => {
                    rig.reply("hc.ls", "1", json!({ "terminals": [] }));
                    let reason =
                        "could not identify this session's tab: hc ls: exited with status 1";
                    ("t50", reason.to_string())
                }
                _ => {
                    rig.show_tab(step, "t9", &["/bin/zsh", "-l"]).await;
                    let reason = "hc reported a shell in front in tab t9, so the agent is \
                                  not confirmed running";
                    ("t9", reason.to_string())
                }
            };
            let from = rig.fixture.log("hc").len();
            let launcher = &rig.fixture.launcher;
            launch(&rig.pool, launcher, claim, "Work", NO_PANE)
                .await
                .unwrap();

            let row = rig.row(step).await;
            assert_eq!(
                (&row["state"], &row["reason"], &row["terminal"]),
                (&json!("blocked"), &json!(reason), &json!(address)),
                "{step}"
            );
            assert_eq!(
                row["launch_error"], "hc run: exited with status 1",
                "{step}"
            );
            assert_eq!(row["first_opened_at"], Value::Null, "{step}");
            let mut calls = rig.fixture.log("hc").split_off(from);
            calls.retain(|arg| ["--bg", "ls", "get"].contains(&arg.as_str()));
            let got: &[&str] = if step == "shell" {
                &["--bg", "ls", "get"]
            } else {
                &["--bg", "ls"]
            };
            assert_eq!(calls, got, "{step}");
        }
    }

    #[tokio::test]
    async fn an_interrupted_start_is_settled_and_a_cancelled_one_recorded() {
        let rig = Rig::new(&["a", "b"]).await;
        rig.open(FOLLOWER_ID).await;
        let session = rig.claim("a").await.unwrap().session().to_string();
        rig.reply("hc.ls", "0", json!({ "terminals": [] }));
        let launcher = &rig.fixture.launcher;
        reconcile(&rig.pool, launcher).await.unwrap();

        let row = rig.row("a").await;
        assert_eq!(
            (&row["state"], &row["reason"], &row["launch_error"]),
            (
                &json!("blocked"),
                &json!("hc listed no live tab labelled for this session"),
                &json!("the launch was interrupted before its result was recorded")
            )
        );
        assert_eq!(
            (&row["terminal"], &row["first_opened_at"]),
            (&Value::Null, &Value::Null)
        );
        // One lookup, and nothing opened.
        let label = format!("choco.session={session}");
        assert_eq!(rig.fixture.log("hc"), ["ls", "--json", "--label", &label]);

        // Cancelled between the claim and the launch.
        let claim = rig.claim("b").await.unwrap();
        plans::cancel(&rig.pool, &rig.plan).await.unwrap();
        rig.reply("hc.run", "0", json!({ "address": "t49", "state": "live" }));
        launch(&rig.pool, launcher, claim, "Work", NO_PANE)
            .await
            .unwrap();
        let row = rig.row("b").await;
        assert_eq!(
            (&row["state"], &row["terminal"]),
            (&json!("running"), &json!("t49"))
        );
        assert_eq!(rig.detail().await.summary.state, PlanState::Cancelled);
    }

    #[tokio::test]
    async fn a_rejected_pane_split_is_logged_once() {
        let log = LogBuf::default();
        let _capture = log.capture();
        let rig = Rig::new(&["a", "b"]).await;
        rig.open(PLANNER_ID).await;
        rig.reply("hc.run", "0", json!({ "address": "t49", "state": "live" }));
        let claim = rig.claim(FOLLOWER_ID).await.unwrap();
        let session = claim.session().to_string();
        let labels = json!({ "choco.session": session });
        rig.reply("hc.get", "0", json!({ "state": "live", "labels": labels }));
        let tab = json!({ "id": "adopt:tb:t49",
            "terminals": [{ "terminal": "t49", "pane": "adopt:p:t49" }] });
        let spaces = json!([{ "machine": null, "tabs": [tab] }]);
        rig.reply("herdr-app.ls", "0", json!({ "spaces": spaces }));
        // herdr-app's answer to a command it refuses: status 1, and why on stdout.
        let refused = "{\n  \"error\": \"pane.split: argument pane must be a string \
                       (or null to omit it)\"\n}\n";
        rig.fixture.answer("herdr-app.do", "1", refused);
        std::fs::write(rig.fixture.dir.join("herdr-app.do.err"), "and on stderr").unwrap();

        let launcher = &rig.fixture.launcher;
        let before = copies(launcher);
        let pane = FollowerPane::Known(Some("choco"));
        launch(&rig.pool, launcher, claim, "Follow", pane)
            .await
            .unwrap();
        settled(launcher, before).await;

        let asked = rig.fixture.log("herdr-app");
        assert_eq!(
            asked.iter().filter(|arg| *arg == "do").count(),
            1,
            "{asked:?}"
        );
        let text = log.text();
        let warned: Vec<&str> = text.lines().filter(|line| line.contains("pane")).collect();
        let [line] = warned[..] else {
            panic!("not one line about the pane: {text}");
        };
        for needle in [
            "WARN",
            "could not confirm a pane beside the plan follower",
            &rig.plan,
            &session,
            "t49",
            "herdr-app do pane.split: exited with status 1; stdout: {",
            "pane.split: argument pane must be a string (or null to omit it)",
            "; stderr: and on stderr",
        ] {
            assert!(line.contains(needle), "no {needle:?} in: {line}");
        }
    }
}
