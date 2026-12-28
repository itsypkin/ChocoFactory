//! Brings back a lost agent of a plan: `reopen` resumes its saved conversation
//! in a new tab, and `retry` starts a new agent. Both first show that the old
//! one is absent: no live tab is labelled for its session, or only one that is
//! reported gone, and the saved address, if there is one, is gone too. Anything
//! else, including doubt, opens nothing. No tab is typed into or closed.
//!
//! A request goes over a channel to the plan loop ([`super::dispatch`]), which
//! handles one at a time between its passes. So no launch of the same step is
//! still in flight and two requests never launch at once: the later one looks
//! again, and opens a tab only if the earlier one's is gone by then. A client
//! that goes away doesn't cancel its request.

use std::path::Path;

use chocofactory_core::plans::{PlanAck, PlanAction};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot};

use crate::api::{ApiError, ServerInfo};
use crate::db::plans::{self, Recoverable, Recovery, StoreError};
use crate::plans::dispatch::{Stop, stopped};
use crate::plans::launch::{launch, open_and_record};
use crate::plans::launcher::{Launcher, Lookup, OpenRequest, Presence};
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
        let stopping = || ApiError::from(StoreError::Stopping);
        let (reply, answer) = oneshot::channel();
        let request = Request {
            recovery,
            plan_id,
            target,
            reply,
        };
        let answered = async {
            let sent = self.requests.send(request).await;
            sent.map_err(|_| stopping())?;
            answer.await.map_err(|_| stopping())?
        };
        let mut stop = self.stop.clone();
        tokio::select! {
            biased;
            _ = stopped(&mut stop) => Err(stopping()),
            answered = answered => answered,
        }
    }
}

/// Carries out one request. No launch may be in flight, as between the passes
/// of the loop.
pub(crate) async fn recover(
    pool: &SqlitePool,
    server: &ServerInfo,
    launcher: &Launcher,
    stop: &Stop,
    recovery: Recovery,
    plan_id: &str,
    target: &str,
) -> Answer {
    let seen = plans::recoverable(pool, plan_id, target, recovery).await?;
    let step = &seen.step;
    // Without these there is nothing to look for, which is not an absence.
    let (Some(session), Some(cli)) = (step.session_id.as_deref(), step.cli.as_deref()) else {
        return Err(unsure("the step has no saved session or CLI"));
    };
    absent(launcher, &seen, session, cli).await?;

    let (recorded, (outcome, blocked)) = match recovery {
        Recovery::Reopen => {
            let saved = seen.argv.as_deref();
            let saved = saved.and_then(|argv| serde_json::from_str::<Vec<String>>(argv).ok());
            let Some(mut argv) = saved.filter(|argv| !argv.is_empty()) else {
                let why = "the step has no saved launch command; use retry if it is blocked";
                return Err(ApiError::Conflict(why.to_string()));
            };
            argv.extend(["--resume", session].map(String::from));
            plans::reopen_claim(pool, &seen, stop).await?;
            let request = OpenRequest {
                space_id: &seen.space_id,
                cwd: Path::new(&seen.cwd),
                session,
                argv: &argv,
            };
            let opened = open_and_record(pool, launcher, plan_id, &step.id, cli, &request).await?;
            (PlanAction::Reopened, opened)
        }
        Recovery::Retry => {
            let registration = plans::registration(pool, plan_id).await;
            let (_, repo_path) = registration.map_err(StoreError::Database)?;
            let config = config::load(repo_path.as_deref(), Some(&seen.cwd));
            let config = config.map_err(StoreError::Config)?;
            let role = config.select(&step.role, Some(cli));
            let role = role.map_err(StoreError::Config)?;
            let claim = plans::retry_claim(pool, &seen, role, stop).await?;
            let prompt = prompt::compose(&claim, config.role_names(), server);
            let opened = launch(pool, launcher, claim, &prompt).await?;
            (PlanAction::Retried, opened)
        }
    };
    match outcome {
        plans::LaunchOutcome::Running { address } => Ok(PlanAck {
            plan_id: plan_id.to_string(),
            step_id: Some(step.id.clone()),
            recorded,
            terminal: Some(address),
        }),
        plans::LaunchOutcome::Blocked { reason, .. } if blocked => {
            Err(ApiError::BadGateway(reason))
        }
        // A report got there first: the failure is not what the step says.
        plans::LaunchOutcome::Blocked { .. } => Err(StoreError::StepChanged.into()),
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
    seen: &Recoverable,
    session: &str,
    cli: &str,
) -> Result<(), ApiError> {
    match launcher.find(session, cli).await {
        Lookup::Absent => {}
        Lookup::One { address, presence } => gone(&address, presence)?,
        Lookup::Unresolved(why) => return Err(unsure(&why)),
    }
    // A tab whose label hc doesn't list is still at its address.
    if let Some(address) = &seen.step.terminal {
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
