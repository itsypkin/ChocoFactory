//! Brings back a lost agent of a plan: `reopen` resumes its saved conversation
//! in a new tab, and `retry` starts a new agent. Both first show that the old
//! one is absent: no live tab is labelled for its session, or only one that is
//! reported gone, and the saved address, if there is one, is gone too. Anything
//! else, including doubt, opens nothing. No tab is typed into or closed.
//!
//! A request goes over a channel to the plan loop ([`super::dispatch`]), which
//! handles one at a time between its passes. So no launch of the same step is
//! still in flight, two requests can't both open a tab, and a client that goes
//! away doesn't cancel a request that was taken.

use std::fmt;
use std::path::Path;

use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot};

use crate::api::ServerInfo;
use crate::db::plans::{self, Recoverable, Recovery, StoreError};
use crate::plans::dispatch::{Stop, stopped};
use crate::plans::launch::open_and_record;
use crate::plans::launcher::{Launcher, Lookup, OpenRequest, Presence};
use crate::plans::{config, prompt};

/// How many requests can wait for the loop before a sender waits too.
const WAITING: usize = 16;

/// Why a step was not recovered.
#[derive(Debug)]
pub enum RecoverError {
    Store(StoreError),
    /// Nothing was opened, and why.
    Refused(String),
    /// The open failed, and this is the reason the step was blocked with.
    LaunchFailed(String),
    /// The daemon is stopping. What became of the request is not known.
    Stopping,
}

impl fmt::Display for RecoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecoverError::Store(err) => err.fmt(f),
            RecoverError::Refused(why) | RecoverError::LaunchFailed(why) => f.write_str(why),
            RecoverError::Stopping => {
                f.write_str("the daemon is stopping; read status after it starts again")
            }
        }
    }
}

impl std::error::Error for RecoverError {}

impl From<StoreError> for RecoverError {
    fn from(err: StoreError) -> Self {
        RecoverError::Store(err)
    }
}

/// A recovery whose tab was opened.
#[derive(Debug, PartialEq, Eq)]
pub struct Recovered {
    /// The row's own ID: `@follower` is resolved.
    pub step_id: String,
    pub address: String,
}

/// One request, as the loop takes it.
pub(crate) struct Request {
    pub(crate) recovery: Recovery,
    pub(crate) plan_id: String,
    pub(crate) target: String,
    pub(crate) reply: oneshot::Sender<Result<Recovered, RecoverError>>,
}

/// Where the API hands its requests to the plan loop.
#[derive(Clone)]
pub struct Recoveries {
    pub(crate) requests: mpsc::Sender<Request>,
    stop: Stop,
}

/// The two ends of the channel between the API and the plan loop.
pub(crate) fn channel(stop: Stop) -> (Recoveries, mpsc::Receiver<Request>) {
    let (requests, waiting) = mpsc::channel(WAITING);
    (Recoveries { requests, stop }, waiting)
}

/// [`channel`], for the daemon: the loop's end is for [`super::dispatch::run`].
pub fn recoveries(stop: Stop) -> (Recoveries, Requests) {
    let (recoveries, waiting) = channel(stop);
    (recoveries, Requests(waiting))
}

/// The requests the plan loop has yet to take.
pub struct Requests(pub(crate) mpsc::Receiver<Request>);

impl Recoveries {
    /// Asks the loop to recover `target` and waits for its answer, or until
    /// shutdown is asked for. A request that was sent is carried out even if
    /// this is dropped.
    pub async fn submit(
        &self,
        recovery: Recovery,
        plan_id: String,
        target: String,
    ) -> Result<Recovered, RecoverError> {
        let (reply, answer) = oneshot::channel();
        let request = Request {
            recovery,
            plan_id,
            target,
            reply,
        };
        let answered = async {
            let sent = self.requests.send(request).await;
            sent.map_err(|_| RecoverError::Stopping)?;
            answer.await.map_err(|_| RecoverError::Stopping)?
        };
        let mut stop = self.stop.clone();
        tokio::select! {
            biased;
            _ = stopped(&mut stop) => Err(RecoverError::Stopping),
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
) -> Result<Recovered, RecoverError> {
    let seen = plans::recoverable(pool, plan_id, target, recovery).await?;
    // Without these there is nothing to look for, which is not an absence.
    let (Some(session), Some(cli)) = (seen.session.as_deref(), seen.cli.as_deref()) else {
        return Err(unsure("the step has no saved session or CLI"));
    };
    absent(launcher, &seen, session, cli).await?;

    // What was awaited to prepare the claim is over: nothing is claimed once
    // shutdown is asked for.
    let admit = || match stop.borrow().is_some() {
        true => Err(RecoverError::Stopping),
        false => Ok(()),
    };
    let cwd = Path::new(&seen.cwd);
    let (outcome, blocked) = match recovery {
        Recovery::Reopen => {
            let saved = seen.argv.as_deref();
            let saved = saved.and_then(|argv| serde_json::from_str::<Vec<String>>(argv).ok());
            let Some(mut argv) = saved.filter(|argv| !argv.is_empty()) else {
                return Err(RecoverError::Refused(
                    "the step has no saved launch command; use retry if it is blocked".to_string(),
                ));
            };
            argv.extend(["--resume", session].map(String::from));
            admit()?;
            plans::reopen_claim(pool, &seen).await?;
            let request = OpenRequest {
                space_id: &seen.space_id,
                cwd,
                session,
                argv: &argv,
            };
            let step = &seen.step_id;
            open_and_record(pool, launcher, plan_id, step, cli, &request).await?
        }
        Recovery::Retry => {
            let registration = plans::registration(pool, plan_id).await;
            let (_, repo_path) = registration.map_err(StoreError::Database)?;
            let config = config::load(repo_path.as_deref(), Some(&seen.cwd));
            let config = config.map_err(StoreError::Config)?;
            let role = config.select(&seen.role, Some(cli));
            let role = role.map_err(StoreError::Config)?;
            admit()?;
            let claim = plans::retry_claim(pool, &seen, role).await?;
            let prompt = prompt::compose(&claim, config.role_names(), server);
            let mut argv = claim.role().argv.to_vec();
            argv.extend(["--session-id", claim.session()].map(String::from));
            argv.push(prompt);
            let request = OpenRequest {
                space_id: &seen.space_id,
                cwd,
                session: claim.session(),
                argv: &argv,
            };
            let (step, cli) = (claim.step_id(), claim.role().cli);
            open_and_record(pool, launcher, plan_id, step, cli, &request).await?
        }
    };
    match outcome {
        plans::LaunchOutcome::Running { address } => Ok(Recovered {
            step_id: seen.step_id,
            address,
        }),
        plans::LaunchOutcome::Blocked { reason, .. } if blocked => {
            Err(RecoverError::LaunchFailed(reason))
        }
        // A report got there first: the failure is not what the step says.
        plans::LaunchOutcome::Blocked { .. } => Err(StoreError::StepChanged.into()),
    }
}

fn unsure(why: &str) -> RecoverError {
    RecoverError::Refused(format!(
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
) -> Result<(), RecoverError> {
    match launcher.find(session, cli).await {
        Lookup::Absent => {}
        Lookup::One { address, presence } => gone(&address, presence)?,
        Lookup::Unresolved(why) => return Err(unsure(&why)),
    }
    // A tab whose label hc doesn't list is still at its address.
    if let Some(address) = &seen.terminal {
        gone(address, launcher.inspect(address, session, cli).await)?;
    }
    Ok(())
}

/// Refuses unless the reading of the tab at `address` says it is gone.
fn gone(address: &str, presence: Presence) -> Result<(), RecoverError> {
    let refusal = match presence {
        Presence::Gone => return Ok(()),
        Presence::Running => format!("the agent is running in {address}"),
        Presence::NoAgent => {
            "the tab is open but the agent is not running; close the tab, then reopen".to_string()
        }
        Presence::Unknown(why) => return Err(unsure(&why)),
    };
    Err(RecoverError::Refused(refusal))
}
