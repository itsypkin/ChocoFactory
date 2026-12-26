//! Plan handlers (`choco plan …`). The store, [`crate::db::plans`], decides
//! what is allowed; a handler loads the project's plan configuration where
//! the store needs it and answers with what the store committed.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use chocofactory_core::plans::{
    CreatePlan, PlanAck, PlanAction, PlanDetail, PlanSummary, ReplacePending, ReportBlocked,
    ReportDone,
};
use chrono::Utc;
use serde::Deserialize;

use super::{ApiError, AppState};
use crate::db::plans::{self, ControlAssignment, StoreError};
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
    let space_id = Launcher::default().resolve_space(&body.space).await?;
    let planner = ControlAssignment {
        role,
        cli: selected.cli,
    };
    let detail = plans::create(&state.pool, &body, &space_id, config.cwd(), planner).await?;
    Ok((StatusCode::CREATED, Json(detail)))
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
    })
}

pub async fn done(
    State(state): State<AppState>,
    Path((id, step)): Path<(String, String)>,
    Json(body): Json<ReportDone>,
) -> Result<Json<PlanAck>, ApiError> {
    plans::report_done(&state.pool, &id, &step, &body, Utc::now()).await?;
    Ok(ack(id, Some(step), PlanAction::Done))
}

/// A report that newly blocks a step runs the project's attention command,
/// after the report is committed. The reply waits for it; its failure is
/// logged and does not undo or fail the report. A caller that goes away
/// while it runs cuts it short, and it is not run again.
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
    use std::fmt::Display;

    use axum::body::to_bytes;
    use axum::response::IntoResponse;
    use chocofactory_core::plans::StepReadiness;
    use serde_json::{Value, json};

    use super::*;
    use crate::plans::PlanError;
    use crate::plans::launcher::SpaceError;

    /// `err` answers with `status`, and its own text as the error.
    async fn answers(err: impl Into<ApiError> + Display, status: u16) {
        let text = err.to_string();
        let response = err.into().into_response();
        assert_eq!(response.status().as_u16(), status, "{text}");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body, json!({ "error": text }));
    }

    #[tokio::test]
    async fn refusals_answer_with_their_status_and_text() {
        // The one readiness whose refusal is worded apart from the others.
        let ready = StoreError::NotReady(StepReadiness::Ready);
        assert_eq!(ready.to_string(), "the step is not ready");
        let graph = StoreError::InvalidGraph(PlanError::InvalidId { id: "-x".into() });
        let config = StoreError::Config(config::load(None, None).unwrap_err());
        for (err, status) in [
            (StoreError::MissingPlan, 404),
            (StoreError::MissingStep, 404),
            (StoreError::StaleRevision, 409),
            (StoreError::ReportNotAccepted, 409),
            (StoreError::BlankReport, 400),
            (graph, 400),
            (config, 400),
            (StoreError::FinishedPlan, 409),
            (StoreError::CancelledPlan, 409),
            (StoreError::NotPending, 409),
            (StoreError::NotReady(StepReadiness::Paused), 409),
            (StoreError::Database(sqlx::Error::PoolTimedOut), 500),
        ] {
            answers(err, status).await;
        }
        for (err, status) in [
            (SpaceError::Unknown("unknown".into()), 400),
            (SpaceError::Ambiguous("ambiguous".into()), 400),
            (SpaceError::Remote("remote".into()), 400),
            (SpaceError::Query("query".into()), 502),
        ] {
            answers(err, status).await;
        }
    }
}
