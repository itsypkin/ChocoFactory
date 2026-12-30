//! Shared HTTP error mapping (P1-9, design §6). One `ApiError` enum for
//! every handler rather than a per-handler status-code match, with `From`
//! impls translating the engine/db error types the handlers actually see.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chocofactory_core::models::SendOutcome;
use chocofactory_core::plan_launchers::LaunchersError;
use serde_json::json;

use crate::db::plans::StoreError;
use crate::engine::{
    CancelTaskError, CreateTaskError, EngineError, InitWorkflowsError, LoadTaskWorkflowError,
    PauseTaskError, ResolveError, ResumeTaskError, RetryTaskError, SendMessageError,
    SendMessageOrResumeError,
};
use crate::plans::launcher::SpaceError;
use crate::session::SessionError;
use crate::workflow_def::WorkflowDefError;
use crate::worktree::{BaseError, WorktreeError};

#[derive(Debug)]
pub enum ApiError {
    /// A send that failed after its message committed: `error`'s status and
    /// message, with `recorded` beside them in the body.
    Recorded {
        error: Box<ApiError>,
        recorded: Box<SendOutcome>,
    },
    NotFound(String),
    BadRequest(String),
    Conflict(String),
    /// A remote the daemon had to reach (to resolve a task's base) failed.
    BadGateway(String),
    /// The daemon is stopping and can't answer for the request.
    Unavailable(String),
    Internal(String),
}

impl ApiError {
    fn parts(self) -> (StatusCode, String, Option<Box<SendOutcome>>) {
        let (status, message) = match self {
            ApiError::Recorded { error, recorded } => {
                let (status, message, _) = error.parts();
                return (status, message, Some(recorded));
            }
            ApiError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            ApiError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            ApiError::Conflict(msg) => (StatusCode::CONFLICT, msg),
            ApiError::BadGateway(msg) => (StatusCode::BAD_GATEWAY, msg),
            ApiError::Unavailable(msg) => (StatusCode::SERVICE_UNAVAILABLE, msg),
            ApiError::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
        };
        (status, message, None)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message, recorded) = self.parts();
        let mut body = json!({ "error": message });
        if let Some(recorded) = recorded {
            body["recorded"] = json!(recorded);
        }
        (status, Json(body)).into_response()
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        ApiError::Internal(err.to_string())
    }
}

impl From<StoreError> for ApiError {
    fn from(err: StoreError) -> Self {
        let message = err.to_string();
        match err {
            StoreError::MissingPlan | StoreError::MissingStep => ApiError::NotFound(message),
            StoreError::BlankReport
            | StoreError::InvalidProgressUrl { .. }
            | StoreError::Config(_)
            | StoreError::InvalidGraph(_) => ApiError::BadRequest(message),
            StoreError::StaleRevision
            | StoreError::FinishedPlan
            | StoreError::CancelledPlan
            | StoreError::ReportNotAccepted
            | StoreError::ReadyWithoutPullRequest
            | StoreError::NotPending
            | StoreError::NotReady(_)
            | StoreError::NotReopenable
            | StoreError::NotBlocked
            | StoreError::StepChanged => ApiError::Conflict(message),
            StoreError::Stopping => ApiError::Unavailable(message),
            StoreError::Database(_) => ApiError::Internal(message),
        }
    }
}

/// The start commands are part of what a new agent is started from, so a bad
/// file refuses the request as a bad plan configuration does.
impl From<LaunchersError> for ApiError {
    fn from(err: LaunchersError) -> Self {
        ApiError::BadRequest(err.to_string())
    }
}

impl From<SpaceError> for ApiError {
    fn from(err: SpaceError) -> Self {
        match err {
            SpaceError::Unknown(message)
            | SpaceError::Ambiguous(message)
            | SpaceError::Remote(message) => ApiError::BadRequest(message),
            SpaceError::Query(message) => ApiError::BadGateway(message),
        }
    }
}

impl From<CreateTaskError> for ApiError {
    fn from(err: CreateTaskError) -> Self {
        match &err {
            CreateTaskError::Resolve(ResolveError::InvalidName(_)) => {
                ApiError::BadRequest(err.to_string())
            }
            CreateTaskError::Resolve(ResolveError::NotFound(_)) => {
                ApiError::NotFound(err.to_string())
            }
            CreateTaskError::WorkflowFileNotAbsolute(_) => ApiError::BadRequest(err.to_string()),
            // The caller picked the workflow or the config that names the
            // unknown CLI. A task that already exists and is stuck on one
            // (global config edited since daemon start) is the same fault.
            CreateTaskError::InvalidCloses(_)
            | CreateTaskError::UnknownCli(_)
            | CreateTaskError::RoleRejected(_)
            | CreateTaskError::WorkflowDef(
                WorkflowDefError::UnknownCli(_)
                | WorkflowDefError::RoleRejected(_)
                | WorkflowDefError::InvalidClaudeSettings { .. },
            )
            | CreateTaskError::Start {
                source: EngineError::UnknownCli(_) | EngineError::RoleRejected(_),
                ..
            } => ApiError::BadRequest(err.to_string()),
            CreateTaskError::NoSuchProject(_) => ApiError::NotFound(err.to_string()),
            CreateTaskError::Start {
                source: EngineError::MissingAgentTurnInput(_),
                ..
            } => ApiError::BadRequest(err.to_string()),
            // The task row is written before `start_task` runs, so a cancel
            // can land in that window and `start_task`'s guard will refuse
            // to start it (#69). Someone cancelled the task out from under
            // the create — a conflict, not a server fault.
            CreateTaskError::Start {
                source: EngineError::TaskCancelled(_),
                ..
            } => ApiError::Conflict(err.to_string()),
            CreateTaskError::Base(BaseError::Remote { .. }) => {
                ApiError::BadGateway(err.to_string())
            }
            CreateTaskError::Base(BaseError::Git(
                WorktreeError::Spawn(_) | WorktreeError::Io(_) | WorktreeError::GitFailed { .. },
            )) => ApiError::Internal(err.to_string()),
            // Every other base failure is about what the caller asked for.
            CreateTaskError::Base(_)
            | CreateTaskError::BaseWithoutWorktree
            | CreateTaskError::NoRepo { .. } => ApiError::BadRequest(err.to_string()),
            // A daemon-side file fault, not a bad request.
            CreateTaskError::GlobalConfig(_) => ApiError::Internal(err.to_string()),
            _ => ApiError::Internal(err.to_string()),
        }
    }
}

impl From<SendMessageOrResumeError> for ApiError {
    fn from(err: SendMessageOrResumeError) -> Self {
        // The status is that of what failed; the committed record rides along.
        let err = match err {
            SendMessageOrResumeError::AfterCommit { recorded, source } => {
                return ApiError::Recorded {
                    error: Box::new(ApiError::from(*source)),
                    recorded,
                };
            }
            other => other,
        };
        match &err {
            SendMessageOrResumeError::NoSuchTask | SendMessageOrResumeError::NoWorkflowState => {
                ApiError::NotFound(err.to_string())
            }
            // A cancelled or closed task refusing further input (#69): the
            // request was well-formed, the task just isn't in a state that
            // can take it. A task stuck before its first stage, and a status
            // this daemon doesn't know, are the same shape.
            SendMessageOrResumeError::TaskCancelled
            | SendMessageOrResumeError::TaskClosed
            | SendMessageOrResumeError::UnknownTaskStatus(_)
            | SendMessageOrResumeError::StuckWithoutStage { .. } => {
                ApiError::Conflict(err.to_string())
            }
            // The reply itself is wrong (#175): it lacks the marker line the
            // gate reads its verdict from, or carries markers for different
            // outcomes. Nothing was recorded, so the caller can just resend.
            SendMessageOrResumeError::ReplyNeedsMarker { .. }
            | SendMessageOrResumeError::ReplyHasConflictingMarkers { .. }
            | SendMessageOrResumeError::ReplyIsOnlyMarkers { .. } => {
                ApiError::BadRequest(err.to_string())
            }
            // A gate reply whose transition was refused before anything was
            // written: the stage declares no edge for the outcome, say.
            // `EngineError::is_benign_resume_race` is the single production
            // definition of this list, also used by `reply_to_gate_locked`
            // (issue #61) to decide when *not* to mark the task `stuck` —
            // anything outside it there is a real wedge this mapping falls
            // through to `Internal` for below.
            SendMessageOrResumeError::Advance(engine_err) if engine_err.is_benign_resume_race() => {
                ApiError::Conflict(err.to_string())
            }
            // This task's recorded workflow file (issue #88) is gone — a
            // conflict with the task's own state (someone deleted the file
            // out from under it), not a request the caller could have made
            // differently and not a server fault.
            SendMessageOrResumeError::MissingWorkflowFile(_)
            | SendMessageOrResumeError::BuiltinWorkflowGone(_)
            // The session was recorded on a CLI this daemon no longer has.
            | SendMessageOrResumeError::SendMessage(SendMessageError::Session(
                SessionError::UnknownCli(_) | SessionError::RoleRejected(_),
            )) => {
                ApiError::Conflict(err.to_string())
            }
            _ => ApiError::Internal(err.to_string()),
        }
    }
}

impl From<CancelTaskError> for ApiError {
    fn from(err: CancelTaskError) -> Self {
        match &err {
            // A missing `workflow_state` row deliberately isn't an error
            // here (see `cancel_task_locked`), so `NoSuchTask` is the only
            // 404 this operation can produce.
            CancelTaskError::NoSuchTask => ApiError::NotFound(err.to_string()),
            // Already `cancelled` or already `closed`. A conflict rather
            // than a silent `202`: answering "accepted" to a cancel of work
            // that already finished would claim the daemon stopped
            // something it didn't.
            CancelTaskError::NotCancellable(_) => ApiError::Conflict(err.to_string()),
            // A session for this task is mid-spawn, so there was no process
            // to kill *yet* — retrying once it settles will find one. A
            // conflict, not a 500: nothing is broken, the caller just
            // arrived in the one-call-wide window where the answer would
            // have been a lie.
            //
            // `cancel_task` no longer propagates this (it logs instead, so
            // a failed kill can't strand an already-cancelled task), so
            // this arm is unreachable today and kept only so the mapping
            // stays right if that ever changes.
            CancelTaskError::Session(SessionError::AlreadyStarting) => {
                ApiError::Conflict(err.to_string())
            }
            _ => ApiError::Internal(err.to_string()),
        }
    }
}

impl From<RetryTaskError> for ApiError {
    fn from(err: RetryTaskError) -> Self {
        match &err {
            RetryTaskError::NoSuchTask => ApiError::NotFound(err.to_string()),
            // The task isn't `stuck`, has no `workflow_state`, its
            // `current_stage` names a stage the definition no longer
            // declares, or its stage's run is still active — every one of
            // these is "well-formed request, task isn't in a retryable
            // state right now", the same conflict shape `CancelTaskError`
            // uses for its own state-mismatch cases.
            RetryTaskError::NotStuck(_)
            // Paused or pausing (#295): `resume` is what continues it.
            | RetryTaskError::Paused { .. }
            | RetryTaskError::Queued { .. }
            | RetryTaskError::NoWorkflowState
            | RetryTaskError::UnknownStage(_)
            | RetryTaskError::RunStillActive(_)
            // A group retry refused: a branch still runs, the group has no
            // branch state, or nothing failed. The task's state, not the request.
            | RetryTaskError::BranchStillActive { .. }
            | RetryTaskError::GroupStateMissing { .. }
            | RetryTaskError::NothingToRetry { .. }
            // Same shape: `--resume` was asked for and this task's last run
            // is not one that can be resumed (#92). The caller could retry
            // without it, so it is the task's state that conflicts, not the
            // request that is malformed.
            | RetryTaskError::NotResumable(_)
            | RetryTaskError::RewatchTakesNoMode { .. } => ApiError::Conflict(err.to_string()),
            // The workflow file backing this task's `workflow_def` is gone,
            // so the retry cannot happen — a conflict with the task's own
            // state, not a request the caller could reasonably have made
            // differently, and not a server fault either.
            RetryTaskError::Resolve(ResolveError::NotFound(_))
            // Same shape, for a task created from a recorded workflow path
            // (issue #88) whose file has since been deleted.
            | RetryTaskError::MissingWorkflowFile(_)
            | RetryTaskError::BuiltinWorkflowGone(_)
            // The role's CLI (from the global config edited since daemon
            // start) is unknown: a conflict with the task's config, not a
            // server fault. Create reports the same fault as 400.
            | RetryTaskError::Enter(EngineError::UnknownCli(_) | EngineError::RoleRejected(_)) => {
                ApiError::Conflict(err.to_string())
            }
            _ => ApiError::Internal(err.to_string()),
        }
    }
}

impl From<PauseTaskError> for ApiError {
    fn from(err: PauseTaskError) -> Self {
        match &err {
            PauseTaskError::NoSuchTask => ApiError::NotFound(err.to_string()),
            // The task's status, not the request: well formed, wrong state.
            PauseTaskError::Refused(_) => ApiError::Conflict(err.to_string()),
            PauseTaskError::Db(_) => ApiError::Internal(err.to_string()),
        }
    }
}

impl From<ResumeTaskError> for ApiError {
    fn from(err: ResumeTaskError) -> Self {
        match &err {
            ResumeTaskError::NoSuchTask => ApiError::NotFound(err.to_string()),
            ResumeTaskError::Refused(_)
            | ResumeTaskError::NoWorkflowState
            | ResumeTaskError::UnknownStage(_)
            | ResumeTaskError::Load(
                LoadTaskWorkflowError::MissingFile(_) | LoadTaskWorkflowError::BuiltinGone(_),
            )
            | ResumeTaskError::Enter(EngineError::UnknownCli(_) | EngineError::RoleRejected(_)) => {
                ApiError::Conflict(err.to_string())
            }
            _ => ApiError::Internal(err.to_string()),
        }
    }
}

impl From<InitWorkflowsError> for ApiError {
    fn from(err: InitWorkflowsError) -> Self {
        match &err {
            InitWorkflowsError::NoSuchProject(_) => ApiError::NotFound(err.to_string()),
            // No repo path, or a repo path that no longer exists on disk —
            // both are "well-formed request, the project isn't set up for
            // this yet", the same conflict shape every other state-mismatch
            // case in this file uses.
            InitWorkflowsError::NoRepoPath(_) | InitWorkflowsError::RepoPathMissing(_) => {
                ApiError::Conflict(err.to_string())
            }
            _ => ApiError::Internal(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sends_refusal_for_the_tasks_state_is_409_and_a_storage_failure_500() {
        use SendMessageOrResumeError as Send;
        for err in [
            Send::TaskCancelled,
            Send::TaskClosed,
            Send::UnknownTaskStatus("lost".into()),
            Send::StuckWithoutStage {
                task_id: "t".into(),
                reason: "r".into(),
            },
        ] {
            let said = err.to_string();
            let mapped = ApiError::from(err);
            assert!(matches!(mapped, ApiError::Conflict(_)), "{said}");
        }
        let failed = || Send::NotRecorded(EngineError::OperatorHistory("x".into()));
        for err in [failed(), Send::RescueFailed(Box::new(failed()))] {
            let mapped = ApiError::from(err);
            assert!(matches!(mapped, ApiError::Internal(_)), "{mapped:?}");
        }
    }

    #[test]
    fn group_retry_refusals_map_to_409() {
        for err in [
            RetryTaskError::BranchStillActive {
                stage: "g".into(),
                branch: "b".into(),
            },
            RetryTaskError::GroupStateMissing { stage: "g".into() },
            RetryTaskError::NothingToRetry { stage: "g".into() },
        ] {
            assert!(matches!(ApiError::from(err), ApiError::Conflict(_)));
        }
    }

    #[test]
    fn rewatch_and_marker_only_errors_map_to_409_and_400() {
        let err = RetryTaskError::RewatchTakesNoMode {
            task_id: "t".into(),
            stage: "s".into(),
        };
        assert!(matches!(ApiError::from(err), ApiError::Conflict(_)));
        let err = SendMessageOrResumeError::ReplyIsOnlyMarkers {
            task_id: "t".into(),
            stage: "s".into(),
            found: vec!["/approve".into()],
            resumes_to: None,
            rewatch: false,
        };
        assert!(matches!(ApiError::from(err), ApiError::BadRequest(_)));
    }
}

#[cfg(test)]
mod base_error_mapping_tests {
    use super::*;

    #[test]
    fn base_git_io_failures_are_server_errors_and_a_non_repo_is_a_bad_request() {
        let io = CreateTaskError::Base(BaseError::Git(WorktreeError::Io(std::io::Error::other(
            "boom",
        ))));
        assert!(matches!(ApiError::from(io), ApiError::Internal(_)));
        let not_repo = CreateTaskError::Base(BaseError::Git(WorktreeError::NotAGitRepo {
            path: "/x".into(),
            source: Box::new(WorktreeError::GitFailed {
                args: vec![],
                stderr: String::new(),
            }),
        }));
        assert!(matches!(ApiError::from(not_repo), ApiError::BadRequest(_)));
    }
}
