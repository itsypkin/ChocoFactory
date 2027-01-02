//! Plan handlers (`choco plan …`). The store, [`crate::db::plans`], decides
//! what is allowed; a handler loads the project's plan configuration where
//! the store needs it and answers with what the store committed.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use chocofactory_core::plan_launchers::StartCommands;
use chocofactory_core::plans::{
    CreatePlan, PlanAck, PlanAction, PlanDetail, PlanRoles, PlanSummary, RecoverStep,
    ReplacePending, ReportBlocked, ReportDone, ReportProgress,
};
use chrono::Utc;
use serde::Deserialize;

use super::{ApiError, AppState};
use crate::db::plans::{self, ControlAssignment, Recovery, StoreError};
use crate::db::projects;
use crate::plans::launcher::Launcher;
use crate::plans::{config, notify_attention};

/// Stores a plan. It opens nothing: the daemon's plan loop does that on its
/// own schedule.
pub async fn create(
    State(state): State<AppState>,
    Json(body): Json<CreatePlan>,
) -> Result<(StatusCode, Json<PlanDetail>), ApiError> {
    for (name, text) in [("title", &body.title), ("prompt", &body.prompt)] {
        if text.trim().is_empty() {
            return Err(ApiError::BadRequest(format!("{name} must not be blank")));
        }
    }
    let project = projects::get(&state.pool, &body.project_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("no such project '{}'", body.project_id)))?;
    let config = config::load(project.repo_path.as_deref(), None).map_err(StoreError::Config)?;
    let role = body.role.as_deref();
    let role = role.unwrap_or_else(|| config.planner_role());
    let selected = config
        .select(role, body.cli.as_deref())
        .map_err(StoreError::Config)?;
    // Only checked: the plan loop reads it again when it claims the planner.
    StartCommands::load(&state.server.config_root)?;
    let space_id = Launcher::default().resolve_space(&body.space).await?;
    let planner = ControlAssignment {
        role,
        cli: selected.cli,
    };
    let detail = plans::create(&state.pool, &body, &space_id, config.cwd(), planner).await?;
    Ok((StatusCode::CREATED, Json(detail)))
}

/// The roles a plan of this project can use. It reads no prompt's text and not
/// this computer's start commands.
pub async fn roles(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
) -> Result<Json<PlanRoles>, ApiError> {
    let project = projects::get(&state.pool, &project_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("no such project '{project_id}'")))?;
    let config = config::load(project.repo_path.as_deref(), None).map_err(StoreError::Config)?;
    Ok(Json(config.plan_roles()))
}

#[derive(Deserialize)]
pub struct ListQuery {
    pub project_id: String,
}

pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<PlanSummary>>, ApiError> {
    Ok(Json(plans::list(&state.pool, &query.project_id).await?))
}

pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PlanDetail>, ApiError> {
    let detail = plans::detail(&state.pool, &id).await?;
    Ok(Json(detail.ok_or(StoreError::MissingPlan)?))
}

pub async fn replace_pending(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ReplacePending>,
) -> Result<Json<PlanDetail>, ApiError> {
    let registration = plans::registration(&state.pool, &id).await;
    let (cwd, repo_path) = registration.map_err(|err| match err {
        sqlx::Error::RowNotFound => StoreError::MissingPlan,
        other => StoreError::Database(other),
    })?;
    let config = config::load(repo_path.as_deref(), Some(&cwd)).map_err(StoreError::Config)?;
    let role = config.follower_role();
    let selected = config.select(role, None).map_err(StoreError::Config)?;
    let follower = ControlAssignment {
        role,
        cli: selected.cli,
    };
    let role_clis = |role: &str| config.role_clis(role);
    let detail = plans::replace_pending(&state.pool, &id, &body, follower, role_clis).await?;
    Ok(Json(detail))
}

/// The answer to a committed report or flag change, from the request alone:
/// the plan is not read again.
fn ack(plan_id: String, step_id: Option<String>, recorded: PlanAction) -> Json<PlanAck> {
    Json(PlanAck {
        plan_id,
        step_id,
        recorded,
        terminal: None,
    })
}

/// Resumes a lost agent's saved conversation in a new tab. Like [`retry`], it
/// is carried out by the plan loop, and the reply waits for the launch to be
/// recorded.
pub async fn reopen(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<RecoverStep>,
) -> Result<Json<PlanAck>, ApiError> {
    recover(state, id, body, Recovery::Reopen).await
}

/// Starts a new agent for a blocked step.
pub async fn retry(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<RecoverStep>,
) -> Result<Json<PlanAck>, ApiError> {
    recover(state, id, body, Recovery::Retry).await
}

async fn recover(
    state: AppState,
    id: String,
    body: RecoverStep,
    recovery: Recovery,
) -> Result<Json<PlanAck>, ApiError> {
    let answer = state.recoveries.submit(recovery, id, body.target).await?;
    Ok(Json(answer))
}

pub async fn done(
    State(state): State<AppState>,
    Path((id, step)): Path<(String, String)>,
    Json(body): Json<ReportDone>,
) -> Result<Json<PlanAck>, ApiError> {
    plans::report_done(&state.pool, &id, &step, &body, Utc::now()).await?;
    Ok(ack(id, Some(step), PlanAction::Done))
}

/// After a report that newly blocks a step is committed, the project's
/// attention command, if it has one, is tried once. The reply waits for that
/// attempt; its failure is logged and does not undo or fail the report. Client
/// loss may cut the command short, and the saved report does not run it again.
pub async fn block(
    State(state): State<AppState>,
    Path((id, step)): Path<(String, String)>,
    Json(body): Json<ReportBlocked>,
) -> Result<Json<PlanAck>, ApiError> {
    let newly = plans::report_blocked(&state.pool, &id, &step, &body).await?;
    if newly {
        notify_attention(&state.pool, &id, &step, &body.reason).await;
    }
    Ok(ack(id, Some(step), PlanAction::Blocked))
}

/// Stores what a step's agent says of its ticket and pull request. It runs no
/// attention command and starts nothing.
pub async fn progress(
    State(state): State<AppState>,
    Path((id, step)): Path<(String, String)>,
    Json(body): Json<ReportProgress>,
) -> Result<Json<PlanAck>, ApiError> {
    plans::report_progress(&state.pool, &id, &step, &body).await?;
    Ok(ack(id, Some(step), PlanAction::Progress))
}

pub async fn pause(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PlanAck>, ApiError> {
    plans::pause(&state.pool, &id).await?;
    Ok(ack(id, None, PlanAction::Paused))
}

pub async fn resume(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PlanAck>, ApiError> {
    plans::resume(&state.pool, &id).await?;
    Ok(ack(id, None, PlanAction::Resumed))
}

pub async fn cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PlanAck>, ApiError> {
    plans::cancel(&state.pool, &id).await?;
    Ok(ack(id, None, PlanAction::Cancelled))
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::response::IntoResponse;
    use serde_json::{Value, json};

    use super::*;
    use crate::plans::PlanError;

    /// `err` answers with `status`, and its own text as the error.
    async fn answers(err: StoreError, status: u16) {
        let text = err.to_string();
        let response = ApiError::from(err).into_response();
        assert_eq!(response.status().as_u16(), status, "{text}");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body, json!({ "error": text }));
    }

    #[tokio::test]
    async fn refusals_answer_with_their_status_and_text() {
        let graph = StoreError::InvalidGraph(PlanError::InvalidId { id: "-x".into() });
        for (err, status) in [
            (StoreError::MissingPlan, 404),
            (StoreError::MissingStep, 404),
            (StoreError::StaleRevision, 409),
            (StoreError::ReportNotAccepted, 409),
            (StoreError::BlankReport, 400),
            (graph, 400),
        ] {
            answers(err, status).await;
        }
    }
}
