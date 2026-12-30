//! Brings back a lost agent of a plan: `reopen` resumes its saved conversation
//! in a new tab, and `retry` starts a new agent. Both first look for the old
//! one: a live tab labelled for its session must be absent or reported gone, and
//! so must the saved address, if there is one. Anything else, doubt included,
//! opens nothing. No tab is typed into or closed.
//!
//! The plan loop ([`super::dispatch`]) handles requests one at a time between
//! its passes, so no launch is in flight and two never run at once. Each looks
//! again and goes by what the terminal tools report then: a tab they don't list,
//! whose address was never saved, is not seen.

use chocofactory_core::plan_launchers::StartCommands;
use chocofactory_core::plans::{PlanAck, PlanAction};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::api::{ApiError, ServerInfo};
use crate::db::plans::{self, LaunchOutcome, Recovery, StoreError};
use crate::plans::config::SelectedRole;
use crate::plans::dispatch::{Stop, stopped};
use crate::plans::launch::{FollowerPane, launch};
use crate::plans::launcher::{Launcher, Lookup, Presence};
use crate::plans::{config, prompt};

/// What a request is answered with.
type Answer = Result<PlanAck, ApiError>;

/// One request, as the loop takes it.
pub struct Request {
    pub(crate) recovery: Recovery,
    pub(crate) plan_id: String,
    pub(crate) target: String,
    pub(crate) reply: oneshot::Sender<Answer>,
}

/// Where the API hands its requests to the plan loop.
#[derive(Clone)]
pub struct Recoveries {
    pub(crate) requests: mpsc::Sender<Request>,
    stop: Stop,
}

/// The two ends of the channel between the API and the plan loop. Once 16
/// requests wait for the loop, a sender waits too.
pub fn channel(stop: Stop) -> (Recoveries, mpsc::Receiver<Request>) {
    let (requests, waiting) = mpsc::channel(16);
    (Recoveries { requests, stop }, waiting)
}

impl Recoveries {
    /// Asks the loop to recover `target` and waits for its answer, or until
    /// shutdown is asked for. Dropping this doesn't cancel a request that was
    /// sent, but shutdown can: one still waiting then is not carried out.
    pub async fn submit(&self, recovery: Recovery, plan_id: String, target: String) -> Answer {
        let (reply, answer) = oneshot::channel();
        let request = Request {
            recovery,
            plan_id,
            target,
            reply,
        };
        // `None` once the loop no longer takes or answers requests.
        let answered = async {
            self.requests.send(request).await.ok()?;
            answer.await.ok()
        };
        let mut stop = self.stop.clone();
        let answered = tokio::select! {
            biased;
            _ = stopped(&mut stop) => None,
            answered = answered => answered,
        };
        answered.unwrap_or_else(|| Err(StoreError::Stopping.into()))
    }
}

/// Carries out one request. No launch may be in flight, as between the passes
/// of the loop.
pub(crate) async fn recover(
    pool: &SqlitePool,
    server: &ServerInfo,
    launcher: &Launcher,
    stop: &Stop,
    request: &Request,
) -> Answer {
    let (recovery, plan_id) = (request.recovery, request.plan_id.as_str());
    let step = plans::recoverable(pool, plan_id, &request.target, recovery).await?;
    // Only a fresh agent starts from this computer's commands, which are read
    // before anything is looked for or written. A reopen runs the saved one.
    let commands = (recovery == Recovery::Retry)
        .then(|| StartCommands::load(&server.config_root))
        .transpose()?;
    // Without these there is nothing to look for, which is not an absence.
    let (Some(session), Some(cli)) = (step.session_id.as_deref(), step.cli.as_deref()) else {
        return Err(unsure("the step has no saved session or CLI"));
    };
    absent(launcher, step.terminal.as_deref(), session, cli).await?;

    let (recorded, (outcome, blocked)) = match commands {
        None => {
            let saved = step.argv.as_deref();
            let saved = saved.and_then(|argv| serde_json::from_str::<Vec<String>>(argv).ok());
            let Some(argv) = saved.filter(|argv| !argv.is_empty()) else {
                let why = "the step has no saved launch command; use retry if it is blocked";
                return Err(ApiError::Conflict(why.to_string()));
            };
            // The saved conversation has its prompts already.
            let role = SelectedRole {
                cli,
                argv: argv.into(),
                role_prompt: String::new(),
                project_prompt: None,
            };
            let session = session.to_string();
            let claim = plans::recovery_claim(pool, plan_id, &step, session, role, stop).await?;
            let opened = launch(pool, launcher, claim, None, FollowerPane::Unread).await?;
            (PlanAction::Reopened, opened)
        }
        Some(commands) => {
            let registration = plans::registration(pool, plan_id).await;
            let (cwd, repo_path) = registration.map_err(StoreError::Database)?;
            let config = config::load(repo_path.as_deref(), Some(&cwd));
            let config = config.map_err(StoreError::Config)?;
            let role = config.select(&step.role, Some(cli));
            let role = role.map_err(StoreError::Config)?.started_with(&commands);
            let session = Uuid::new_v4().to_string();
            let claim = plans::recovery_claim(pool, plan_id, &step, session, role, stop).await?;
            let prompt = prompt::compose(&claim, config.role_names(), server);
            let pane = FollowerPane::Known(config.follower_pane());
            let opened = launch(pool, launcher, claim, prompt.as_str(), pane).await?;
            (PlanAction::Retried, opened)
        }
    };
    match outcome {
        LaunchOutcome::Running { address } => Ok(PlanAck {
            plan_id: plan_id.to_string(),
            step_id: Some(step.id),
            recorded,
            terminal: Some(address),
        }),
        LaunchOutcome::Blocked { reason, .. } if blocked => Err(ApiError::BadGateway(reason)),
        // A report got there first: the failure is not what the step says.
        LaunchOutcome::Blocked { .. } => Err(StoreError::StepChanged.into()),
    }
}

fn unsure(why: &str) -> ApiError {
    ApiError::Conflict(format!(
        "could not tell whether the agent is running: {why}"
    ))
}

/// Refuses unless both the session's label and the step's saved address show
/// that the agent is gone.
async fn absent(
    launcher: &Launcher,
    saved: Option<&str>,
    session: &str,
    cli: &str,
) -> Result<(), ApiError> {
    match launcher.find(session, cli).await {
        Lookup::Absent => {}
        Lookup::One { address, presence } => gone(&address, presence)?,
        Lookup::Unresolved(why) => return Err(unsure(&why)),
    }
    // A tab whose label hc doesn't list is still at its address.
    if let Some(address) = saved {
        gone(address, launcher.inspect(address, session, cli).await)?;
    }
    Ok(())
}

/// Refuses unless the reading of the tab at `address` says it is gone.
fn gone(address: &str, presence: Presence) -> Result<(), ApiError> {
    let refusal = match presence {
        Presence::Gone => return Ok(()),
        Presence::Running => format!("the agent is running in {address}"),
        Presence::NoAgent => {
            "the tab is open but the agent is not running; close the tab, then reopen".to_string()
        }
        Presence::Unknown(why) => return Err(unsure(&why)),
    };
    Err(ApiError::Conflict(refusal))
}
