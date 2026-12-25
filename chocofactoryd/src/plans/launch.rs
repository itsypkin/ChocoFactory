//! Opens the tab of a claimed plan step and records what came of it.
//!
//! A claim gets at most one open attempt. After a failed open, and for a row
//! that is still `starting` at [`reconcile`], the tab is looked for by its
//! session label: a `starting` row is recorded running only if an agent is seen
//! in the tab, and blocked otherwise. A row that a report has moved on keeps
//! what the report said.

use std::path::Path;

use sqlx::SqlitePool;

use crate::db::plans::{self, Claim, LaunchOutcome, StoreError};
use crate::plans::launcher::{Launcher, Lookup, OpenRequest, Presence};

/// The `launch_error` of a start that [`reconcile`] settles as blocked.
const INTERRUPTED: &str = "the launch was interrupted before its result was recorded";

/// Opens a tab for `claim` with `prompt` and records the outcome. A step that
/// ends up blocked is recorded, not an error. The prompt is sent as
/// [`as_argument`] gives it.
///
/// Dropping this may leave a tab and writes no outcome: a row that is still
/// `starting` stays so, for [`reconcile`].
pub async fn launch(
    pool: &SqlitePool,
    launcher: &Launcher,
    claim: Claim<'_>,
    prompt: &str,
) -> Result<(), StoreError> {
    let plan = claim.detail();
    let session = claim.session();
    let mut argv = claim.role().argv.to_vec();
    argv.extend(["--session-id", session].map(String::from));
    argv.push(as_argument(prompt));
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
    plans::record_launch(pool, &plan.summary.id, claim.step_id(), session, &outcome).await
}

/// `prompt` as an argument that claude and omp both take for a message. As it
/// stands, one that starts with `-` is read as an option, one that starts with
/// `@` names a file to omp, and a single word can name a subcommand, which
/// claude runs even after `--`. A newline in front makes it none of these.
fn as_argument(prompt: &str) -> String {
    let misread = prompt.starts_with(['-', '@']) || !prompt.contains(char::is_whitespace);
    if misread {
        format!("\n{prompt}")
    } else {
        prompt.to_string()
    }
}

/// Settles every `starting` step, of every plan, from what its tab shows now.
/// It opens nothing. No launch may be in flight, as at daemon start: a start
/// that is still being opened would be settled from under it.
///
/// Stops at the first database error. What was recorded before it stays, and
/// a row that is still `starting` waits for another call.
pub async fn reconcile(pool: &SqlitePool, launcher: &Launcher) -> Result<(), StoreError> {
    for start in plans::starting(pool).await? {
        let lookup = launcher.find(&start.session, &start.cli).await;
        let outcome = interpret(lookup, None, INTERRUPTED.to_string());
        let (plan, step) = (&start.plan_id, &start.step_id);
        plans::record_launch(pool, plan, step, &start.session, &outcome).await?;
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
    use std::ffi::{c_int, c_void};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, LazyLock, Mutex};
    use std::time::Duration;

    use chocofactory_core::plans::{
        CreatePlan, FOLLOWER_ID, PLANNER_ID, PlanDetail, PlanState, ReplacePending, ReportBlocked,
        ReportDone, StepReadiness, StepSpec,
    };
    use chrono::Utc;
    use serde_json::{Value, json};
    use sqlx::sqlite::SqlitePoolOptions;
    use uuid::Uuid;

    use libsqlite3_sys::{SQLITE_OK, sqlite3_busy_handler};

    use super::*;
    use crate::db::plans::ControlAssignment;
    use crate::db::plans::tests::{database, stored};
    use crate::db::{connect, projects};
    use crate::plans::config::{self, SelectedRole};
    use crate::plans::launcher::tests::Fixture;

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
            argv: &ARGV,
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

        /// One connection to the same file, set up as the others are, and a
        /// flag that goes up when a statement on it finds the file locked.
        async fn watched(&self) -> (SqlitePool, &'static AtomicBool) {
            let options = (*self.pool.connect_options()).clone();
            let pool = SqlitePoolOptions::new().max_connections(1);
            let pool = pool.connect_with(options).await.unwrap();
            let blocked: &'static AtomicBool = Box::leak(Box::default());
            let mut connection = pool.acquire().await.unwrap();
            let mut handle = connection.lock_handle().await.unwrap();
            let database = handle.as_raw_handle().as_ptr();
            let flag = std::ptr::from_ref(blocked).cast_mut().cast();
            // SAFETY: the connection is locked for this call, and the flag
            // that `on_busy` is given is never freed.
            let code = unsafe { sqlite3_busy_handler(database, Some(on_busy), flag) };
            assert_eq!(code, SQLITE_OK);
            drop(handle);
            drop(connection);
            (pool, blocked)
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

    /// SQLite calls this while another connection holds the lock it needs.
    unsafe extern "C" fn on_busy(blocked: *mut c_void, tries: c_int) -> c_int {
        // SAFETY: `watched` passes an `AtomicBool` that is never freed.
        let blocked = unsafe { &*blocked.cast::<AtomicBool>() };
        blocked.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(10));
        // Try again, for up to a minute or so.
        c_int::from(tries < 6000)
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
            launch(&rig.pool, launcher, claim, prompt).await.unwrap();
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
            let (claimant, blocked) = rig.watched().await;
            let mut writer = other.begin().await.unwrap();
            sqlx::raw_sql(change).execute(&mut *writer).await.unwrap();

            let asked = Arc::new(Mutex::new(Vec::new()));
            let (plan, seen) = (rig.plan.clone(), asked.clone());
            let claim = tokio::spawn(async move {
                plans::claim(&claimant, &plan, "a", Utc::now(), |name, cli| {
                    let wanted = (name.to_string(), cli.map(String::from));
                    seen.lock().unwrap().push(wanted);
                    Ok(role())
                })
                .await
            });
            // The writer commits only after a statement of the claim has found
            // the file locked, or the claim is over without having waited.
            tokio::time::timeout(Duration::from_secs(60), async {
                while !blocked.load(Ordering::SeqCst) && !claim.is_finished() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the claim neither waited nor ended");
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
            assert!(blocked.load(Ordering::SeqCst), "the claim never waited");
        }
    }

    #[tokio::test]
    async fn a_prompt_is_never_read_as_anything_else() {
        let steps = ["a", "b", "c", "d", "e"];
        let prompts = [
            ("- first, read the brief", "\n- first, read the brief"),
            ("@notes.md and then build", "\n@notes.md and then build"),
            ("mcp", "\nmcp"),
            ("--help", "\n--help"),
            ("Build - it @ once", "Build - it @ once"),
        ];
        let rig = Rig::new(&steps).await;
        rig.open(FOLLOWER_ID).await;
        rig.reply("hc.run", "0", json!({ "address": "t49", "state": "live" }));
        for (step, (prompt, sent)) in steps.into_iter().zip(prompts) {
            let claim = rig.claim(step).await.unwrap();
            let session = claim.session().to_string();
            let launcher = &rig.fixture.launcher;
            launch(&rig.pool, launcher, claim, prompt).await.unwrap();
            let log = rig.fixture.log("hc");
            let end = ["--session-id", &session, sent].map(String::from);
            assert_eq!(log[log.len() - 3..], end, "{prompt:?}");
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
        launch(&rig.pool, launcher, claim, "Follow").await.unwrap();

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
        receipt().await.unwrap();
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
            plans::record_launch(&rig.pool, &rig.plan, step, session, &outcome)
                .await
                .unwrap();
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
        launch(&rig.pool, launcher, claim, "Work").await.unwrap();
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
            launch(&rig.pool, launcher, claim, "Work").await.unwrap();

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
        launch(&rig.pool, launcher, claim, "Work").await.unwrap();
        let row = rig.row("b").await;
        assert_eq!(
            (&row["state"], &row["terminal"]),
            (&json!("running"), &json!("t49"))
        );
        assert_eq!(rig.detail().await.summary.state, PlanState::Cancelled);
    }
}
