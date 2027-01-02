//! Task create/list/status and send-message handlers (P1-9, design §6.2:
//! `choco task create`/`list`/`status`/`send`).

use std::path::PathBuf;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use chocofactory_core::context::ContextResponse;
use chocofactory_core::models::{
    Event, PauseOutcome, REVIEW_STAGE_KEY, ResumeOutcome, RetryMode, RetryOutcome, ReviewRef,
    SendOutcome, Task, TaskSummary, WorkflowState, review_ref,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ApiError, AppState};
use crate::adapter;
use crate::context::{self, ContextRequest, Lookup};
use crate::db::usage as usage_db;
use crate::db::{events, tasks, workflow_state};
use crate::engine::{ConfigPatchError, WorkflowEngine, WorkflowRef};
use crate::usage::{self, TaskTimes, TaskUsage};

#[derive(Deserialize)]
pub struct CreateTaskRequest {
    pub project_id: String,
    /// A workflow name (repo copy, else built-in). Exactly one of this and
    /// `workflow_file` must be present.
    #[serde(default)]
    pub workflow_def: Option<String>,
    /// An absolute path to a workflow `.yaml` file (#129).
    #[serde(default)]
    pub workflow_file: Option<String>,
    pub title: String,
    /// The task's initial human-typed message (§5.4) — becomes the entry
    /// stage's first input if it's a `prompt_file`-less `agent_turn`.
    pub prompt: String,
    #[serde(default)]
    pub config: Option<Value>,
    /// Commit to fork the task's worktree from (see `choco task create
    /// --base`). Only valid for a workflow that creates a worktree.
    #[serde(default)]
    pub base: Option<String>,
    /// The issues the task's pull request closes; absent means none. The
    /// engine rejects a 0 or a repeat.
    #[serde(default)]
    pub closes: Vec<u64>,
}

pub async fn create(
    State(state): State<AppState>,
    Json(body): Json<CreateTaskRequest>,
) -> Result<(StatusCode, Json<Task>), ApiError> {
    let workflow = match (body.workflow_def, body.workflow_file) {
        (Some(name), None) => WorkflowRef::Name(name),
        (None, Some(file)) => WorkflowRef::File(PathBuf::from(file)),
        _ => {
            return Err(ApiError::BadRequest(
                "pass exactly one of workflow_def and workflow_file".to_string(),
            ));
        }
    };
    // Run the create on its own task: a client that disconnects drops this
    // handler, and a create dropped between the row insert and the first
    // stage would leave an `open` row with no stage. Spawned, it always ends
    // with a complete task or nothing.
    let engine = state.engine.clone();
    let config = body.config.unwrap_or_else(|| json!({}));
    let project_id = body.project_id;
    let title = body.title;
    let prompt = body.prompt;
    let base = body.base;
    let closes = body.closes;
    let task = tokio::spawn(async move {
        engine
            .create_task_from(
                &project_id,
                workflow,
                &title,
                &prompt,
                config,
                base.as_deref(),
                &closes,
            )
            .await
    })
    .await
    .map_err(|e| ApiError::Internal(format!("create task aborted: {e}")))??;
    Ok((StatusCode::CREATED, Json(task)))
}

#[derive(Deserialize)]
pub struct ListTasksQuery {
    pub project_id: Option<String>,
    /// One status, or a comma-separated list (`open,stuck`).
    pub status: Option<String>,
    /// `id` (default) or `updated_desc`.
    pub order: Option<String>,
    /// Clamped to `1..=MAX_LIST_LIMIT`; absent means no limit.
    pub limit: Option<usize>,
}

/// Same ceiling `api/events.rs` puts on its `limit`.
const MAX_LIST_LIMIT: usize = 500;

pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListTasksQuery>,
) -> Result<Json<Vec<TaskSummary>>, ApiError> {
    let statuses: Vec<String> = match query.status.as_deref() {
        None => Vec::new(),
        Some(raw) => raw
            .split(',')
            .map(|item| {
                let item = item.trim();
                if item.is_empty() {
                    Err(ApiError::BadRequest(format!(
                        "empty item in status '{raw}'"
                    )))
                } else {
                    Ok(item.to_string())
                }
            })
            .collect::<Result<_, _>>()?,
    };
    let order = match query.order.as_deref() {
        None | Some("id") => tasks::SummaryOrder::Id,
        Some("updated_desc") => tasks::SummaryOrder::UpdatedDesc,
        Some(other) => {
            return Err(ApiError::BadRequest(format!(
                "unknown order '{other}': expected 'id' or 'updated_desc'"
            )));
        }
    };
    let limit = query.limit.map(|l| l.clamp(1, MAX_LIST_LIMIT) as i64);
    let mut rows = tasks::list_summaries(
        &state.pool,
        query.project_id.as_deref(),
        &statuses,
        order,
        limit,
    )
    .await?;
    // The same read the detail uses, so the list and the detail cannot
    // disagree about who is waiting.
    let queue = state.engine.queue_snapshot().await?;
    for row in &mut rows {
        row.queued = queue.queued_for(&row.task.id);
    }
    Ok(Json(rows))
}

/// A task plus its current `workflow_state` — bare `Task.status` is one of
/// `"open"`, `"pausing"`, `"paused"` (#295, which also carry `paused_at`),
/// `"closed"` (§5.4), `"cancelled"` (#69), or `"stuck"` (X-4, issue #61,
/// which also carries a `stuck_reason` via `Task`'s own flattened fields), so `choco task status <id>` needs `current_stage` too for this
/// to actually be useful as a status view.
#[derive(Serialize)]
pub struct TaskDetail {
    #[serde(flatten)]
    pub task: Task,
    pub workflow_state: Option<WorkflowState>,
    /// The task's published review — zero or one, the same as
    /// `GET /tasks` reports for the row.
    pub reviews: Vec<ReviewRef>,
    /// Every stage this task has entered, oldest first — the replacement
    /// for `workflow_state.stage_history`, which X-3 removed in favour of
    /// the events timeline. Served from here rather than left to the caller
    /// to filter out of `GET /tasks/:id/events` so `choco task status`
    /// stays one request and can't show a page-truncated trail.
    pub stage_trail: Vec<Event>,
    /// Whether `task.workflow_path`'s contents still match the recorded
    /// `workflow_sha256` (issue #88) — `"unchanged"`, `"changed"`, or
    /// `"missing"` when the file can't be re-read right now (deleted,
    /// permissions, ...; any I/O error collapses to this rather than
    /// failing the whole request). `None` when the task has no
    /// `workflow_path` at all (a legacy task, predating this column).
    /// Computed fresh on every request by re-hashing the file — not cached,
    /// same as every other "resolved right now" value this API serves.
    pub workflow_file_status: Option<&'static str>,
    /// Where a task cancelled with `--keep` left its work (#102); `None`
    /// for every other task.
    pub kept: Option<KeptWork>,
    /// What the task has cost and how long it ran; `null` when no turn has
    /// recorded usage.
    pub usage: Option<TaskUsage>,
    /// Set when the task is parked at a gate because a watcher timed out
    /// (#179): which stage stopped watching, after how long, and where a
    /// note goes. `null` otherwise.
    pub watch_timed_out: Option<crate::engine::WatchTimedOutInfo>,
    /// The reply-marker lines of the human gate at
    /// `workflow_state.current_stage`, from the workflow the task runs as it
    /// reads now: an empty list is a gate without markers; `null` is a stage
    /// that isn't a human gate, no workflow state, or a workflow that can't
    /// be read. Not a sign that the task takes a reply (see `status`), nor
    /// that anything watches a forge's comments.
    pub gate_markers: Option<Vec<String>>,
    /// The task's turns waiting for a slot; empty when none is.
    pub queued: Vec<chocofactory_core::models::QueuedTurn>,
}

/// The review the payload's `review_stage` pointer names: the capture of that
/// stage, read the way `GET /tasks` reads it. A missing or mistyped pointer,
/// `stages` or capture means no review, never a lookup anywhere else.
pub(crate) fn reviews_of(payload: &Value) -> Vec<ReviewRef> {
    let Some(stage) = payload.get(REVIEW_STAGE_KEY).and_then(Value::as_str) else {
        return Vec::new();
    };
    payload
        .get("stages")
        .and_then(Value::as_object)
        .and_then(|stages| stages.get(stage))
        .and_then(|capture| review_ref(stage, capture))
        .into_iter()
        .collect()
}

/// The worktree path and branch a `cancel --keep` handed to a person.
#[derive(Serialize)]
pub struct KeptWork {
    pub worktree_path: Option<String>,
    pub branch: String,
}

fn kept_work(task: &Task) -> Option<KeptWork> {
    if !task.kept_work {
        return None;
    }
    // No worktree snapshot means no worktree and no branch were ever
    // created, so there is nothing that was kept.
    let (Some(repo), Some(project)) = (&task.worktree_repo, &task.worktree_project) else {
        return None;
    };
    let worktree_path =
        crate::worktree::worktree_path(std::path::Path::new(repo), project, &task.id)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
    Some(KeptWork {
        worktree_path,
        branch: crate::worktree::branch_name(&task.id),
    })
}

/// Computes [`TaskDetail::workflow_file_status`] for `task`. A pure
/// function of the file on disk right now — re-hashes it and compares
/// against `task.workflow_sha256` — so it's unit-testable without a running
/// server.
///
/// Any read error collapses to `"missing"` so a stale/deleted file never
/// fails the whole `GET /tasks/{id}` request, but the error itself is still
/// logged with the task id and path (issue #88 review, F3) — silently
/// discarding it would violate this repo's own rule that every I/O failure
/// is propagated or logged with context, and would print a misleading
/// "(missing)" for a file that actually exists but, say, hit `EACCES`.
fn workflow_file_status(engine: &WorkflowEngine, task: &Task) -> Option<&'static str> {
    let recorded = task.workflow_path.as_deref()?;
    // A `builtin:<name>@<version>` record is not a path: re-hash the
    // daemon's current copy of that built-in instead.
    let builtin_file =
        crate::engine::parse_builtin_ref(recorded).map(|name| engine.builtin_workflow_file(name));
    let path = match &builtin_file {
        Some(file) => file.display().to_string(),
        None => recorded.to_string(),
    };
    let path = path.as_str();
    let status = match std::fs::read(path) {
        Ok(bytes) => {
            if Some(crate::engine::sha256_hex(&bytes).as_str()) == task.workflow_sha256.as_deref() {
                "unchanged"
            } else {
                "changed"
            }
        }
        Err(err) => {
            tracing::warn!(
                task_id = %task.id, %path, %err,
                "failed to re-read a task's recorded workflow file for workflow_file_status; \
                 reporting \"missing\""
            );
            "missing"
        }
    };
    Some(status)
}

/// Three separate reads, deliberately not one transaction: a transition
/// committing between them can hand back a `current_stage` and a
/// `stage_trail` that disagree by one hop in either direction, since the
/// engine updates `workflow_state` and appends the `stage_entered` event as
/// two writes.
///
/// Both skews are harmless *because the renderer never assumes they agree*:
/// it marks the last trail entry as current only when it actually matches
/// `current_stage`, and otherwise names the current stage on its own line.
/// A poll one moment later shows the settled pair. Wrapping this in a
/// transaction would not fix it either — the engine's own two writes aren't
/// atomic, so the skew is in the data, not in the read.
async fn read_usage(
    state: &AppState,
    id: &str,
    task: &chocofactory_core::models::Task,
    stage_trail: &[chocofactory_core::models::Event],
) -> Result<Option<TaskUsage>, sqlx::Error> {
    // Rows first: every row's session exists, so the session list read
    // afterwards can only be a superset of what the rows refer to.
    let usage_rows = usage_db::list_rows_for_task(&state.pool, id).await?;
    let usage_sessions = usage_db::list_session_facts(&state.pool, id).await?;
    Ok(usage::aggregate(
        TaskTimes {
            status: &task.status,
            created_at: task.created_at,
            updated_at: task.updated_at,
            paused_at: task.paused_at,
        },
        &usage_sessions,
        &usage_rows,
        stage_trail,
        chrono::Utc::now(),
    ))
}

/// `GET /tasks/{id}/context`: one value about a task, read-only. See
/// `docs/context.md` for the query and response shapes.
pub async fn context(
    State(state): State<AppState>,
    Path(id): Path<String>,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Result<(StatusCode, Json<ContextResponse>), ApiError> {
    let Query(pairs) = query.map_err(|err| ApiError::BadRequest(err.to_string()))?;
    let request = parse_context_query(&pairs)?;
    match context::lookup(&state.pool, &id, &request).await? {
        Lookup::NoSuchTask => Err(ApiError::NotFound(format!("no such task '{id}'"))),
        Lookup::Found(answer) => Ok((StatusCode::OK, Json(answer))),
        Lookup::UnknownId(answer) => Ok((StatusCode::NOT_FOUND, Json(answer))),
    }
}

/// Turns a context query string into a request, refusing anything that is
/// not one of the three documented shapes rather than choosing a default.
/// Values are opaque strings: `null` and `7` are just names.
pub(crate) fn parse_context_query(pairs: &[(String, String)]) -> Result<ContextRequest, ApiError> {
    const KEYS: [&str; 5] = ["source", "stage", "outcome", "result_id", "anchor_id"];
    let bad = |message: String| Err(ApiError::BadRequest(message));
    let mut values: [Option<&str>; 5] = [None; 5];
    for (key, value) in pairs {
        let Some(slot) = KEYS.iter().position(|known| known == key) else {
            return bad(format!(
                "unknown query key '{key}'; use source, stage, outcome, result_id, anchor_id"
            ));
        };
        if values[slot].is_some() {
            return bad(format!("query key '{key}' given more than once"));
        }
        if value.trim().is_empty() {
            return bad(format!("query key '{key}' must not be empty"));
        }
        values[slot] = Some(value);
    }
    let [source, stage, outcome, result_id, anchor_id] = values;
    let own = |value: Option<&str>| value.map(str::to_string);
    match source {
        None => bad("missing 'source': use source=task or source=stage".to_string()),
        Some("task") => {
            if stage.is_some() || outcome.is_some() || result_id.is_some() || anchor_id.is_some() {
                return bad("source=task takes no other query keys".to_string());
            }
            Ok(ContextRequest::Task)
        }
        Some("stage") => match (stage, result_id) {
            (Some(_), Some(_)) => bad("pass either 'stage' or 'result_id', not both".to_string()),
            (None, None) => bad("source=stage needs 'stage' or 'result_id'".to_string()),
            (Some(stage), None) => Ok(ContextRequest::StageByName {
                stage: stage.to_string(),
                outcome: own(outcome),
                anchor_id: own(anchor_id),
            }),
            (None, Some(result_id)) => {
                if outcome.is_some() {
                    return bad("'outcome' only narrows a 'stage' lookup".to_string());
                }
                Ok(ContextRequest::StageById {
                    result_id: result_id.to_string(),
                    anchor_id: own(anchor_id),
                })
            }
        },
        Some(other) => bad(format!(
            "unknown source '{other}': use source=task or source=stage"
        )),
    }
}

pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<TaskDetail>, ApiError> {
    let task = tasks::get(&state.pool, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("no such task '{id}'")))?;
    let mut workflow_state = workflow_state::get(&state.pool, &id).await?;
    if let Some(ws) = workflow_state.as_mut() {
        ws.branches = state.engine.branch_statuses(&task, ws).await;
    }
    let stage_trail = events::list_stage_trail(&state.pool, &id).await?;
    let workflow_file_status = workflow_file_status(&state.engine, &task);
    let kept = kept_work(&task);
    // Usage is an add-on: a read that fails (say, an undecodable row) is
    // logged and the task is returned with `usage: null`, so the status and
    // the dashboard detail never depend on it.
    let usage = match read_usage(&state, &id, &task, &stage_trail).await {
        Ok(usage) => usage,
        Err(err) => {
            tracing::error!(task_id = %id, %err, "failed to read task usage");
            None
        }
    };
    let watch_timed_out = match &workflow_state {
        Some(ws) => state.engine.watch_timed_out(&task, ws).await,
        None => None,
    };
    // The same state read the response carries, so the markers can't belong
    // to another stage than the one reported beside them.
    let gate_markers = state
        .engine
        .gate_markers(&task, workflow_state.as_ref())
        .await;
    let queued = state.engine.queue_snapshot().await?.queued_for(&id);
    let reviews = workflow_state
        .as_ref()
        .map(|ws| reviews_of(&ws.payload))
        .unwrap_or_default();
    Ok(Json(TaskDetail {
        reviews,
        queued,
        usage,
        watch_timed_out,
        gate_markers,
        task,
        kept,
        workflow_state,
        stage_trail,
        workflow_file_status,
    }))
}

#[derive(Deserialize)]
pub struct UpdateTaskConfigRequest {
    pub config: Value,
}

/// Merges `config` into the task's existing config (P2-6, §5.5) — the
/// task-level layer `role_config::resolve` reads, so this is how a role's
/// `cli`/`model`/`system_prompt` gets changed after creation.
///
/// Merge rather than replace so overriding one role leaves the task-wide
/// `cwd` and every other role alone; `db::tasks::merge_config` does it in a
/// single statement so concurrent patches can't lose each other's keys.
///
/// A non-object `config` is rejected here, before the DB call: `json_patch`
/// would treat a scalar or array as a wholesale replacement of the column,
/// silently wiping every role. `create` above deliberately doesn't make the
/// same check — it *establishes* a task's config rather than merging into an
/// existing one, so an odd shape there destroys nothing, and `resolve` reads
/// through it as "no overrides"
/// (`role_config::tests::malformed_task_config_falls_through_instead_of_erroring`).
///
/// This is *not* the same check as validating what's *inside* `config.roles` —
/// per the P1-8 LLD, an unknown role name or a wrong-typed field there
/// deliberately means "not overridden" rather than an error, and that leniency
/// is preserved (same test).
///
/// Takes effect on the task's **next** turn: `resolve` re-reads
/// `task.config` on every `enter_agent_turn` and chat relay, and caches
/// nothing, so an in-flight session keeps the config it started with.
pub async fn update_config(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateTaskConfigRequest>,
) -> Result<Json<Task>, ApiError> {
    if !body.config.is_object() {
        return Err(ApiError::BadRequest(
            "'config' must be a JSON object".to_string(),
        ));
    }
    adapter::check_task_config_clis(&body.config, state.engine.registry())
        .map_err(|err| ApiError::BadRequest(err.to_string()))?;
    // A patch that can change a role's CLI or model (including by dropping
    // an override) is checked against the task's workflow and the merged
    // config before anything is merged.
    if sets_a_role_cli_or_model(&body.config) {
        match state.engine.check_config_patch(&id, &body.config).await {
            Ok(()) => {}
            Err(ConfigPatchError::Rejected(message)) => {
                return Err(ApiError::BadRequest(message));
            }
            Err(ConfigPatchError::GlobalConfig(err)) => {
                return Err(ApiError::Internal(format!(
                    "cannot check the roles: the global config failed to load: {err}"
                )));
            }
            Err(ConfigPatchError::Db(err)) => return Err(err.into()),
        }
    }
    let task = tasks::merge_config(&state.pool, &id, body.config)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("no such task '{id}'")))?;
    Ok(Json(task))
}

/// Whether `config` can change any role's effective `cli` or `model`: a
/// `roles` that isn't an object, a role value that isn't an object (`null`
/// drops the whole override), or a role that mentions `cli` or `model` with
/// any value (a string sets it; `null` or any other value drops it).
fn sets_a_role_cli_or_model(config: &serde_json::Value) -> bool {
    match config.get("roles") {
        None => false,
        Some(serde_json::Value::Object(roles)) => roles.values().any(|role| {
            !role.is_object() || role.get("cli").is_some() || role.get("model").is_some()
        }),
        Some(_) => true,
    }
}

#[derive(Deserialize)]
pub struct SendMessageRequest {
    pub text: String,
}

/// Takes an operator's message for `id` via
/// `WorkflowEngine::send_message_or_resume` (P1-9). An unfinished task keeps
/// every accepted message as operator context; at a `human_gate` it also
/// answers the gate, and at a standing chat stage it is also relayed. The
/// `202` body ([`SendOutcome`]) says which of those happened. A failure after the message committed carries the same shape under
/// `recorded`, beside `error`. A chat's reply, if any, arrives over
/// `/tasks/:id/events` (paginated) or `/tasks/:id/events/live` (WS), not in
/// this response.
pub async fn send_message(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SendMessageRequest>,
) -> Result<(StatusCode, Json<SendOutcome>), ApiError> {
    let sent = state.engine.send_message_or_resume(&id, &body.text).await?;
    Ok((StatusCode::ACCEPTED, Json(sent)))
}

/// The optional body of `POST …/cancel` (#102). Absent, `{}` and `{"keep":
/// false}` all mean "clean up as before"; `keep: true` leaves the worktree
/// and branch in place for a person to take over.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct CancelBody {
    keep: bool,
}

/// Stops `id` for good (#69): marks it `cancelled`, kills whatever agent
/// subprocess group it had running, and removes its worktree.
///
/// `POST …/cancel` rather than `DELETE /tasks/{id}` because this ends the
/// task's *work*, not the task's *record* — the row, its events, and the
/// stage it stopped in all remain readable afterwards, which is most of
/// the point of cancelling rather than deleting.
///
/// `202`, not `200`: the kill is a signal. By the time this returns the
/// task is durably un-advanceable and the signal is delivered, but the
/// subprocess's own teardown — final events draining into the timeline,
/// the session landing on `exited` — completes just after. Poll
/// `GET /tasks/{id}` for the settled state.
pub async fn cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<CancelBody>>,
) -> Result<StatusCode, ApiError> {
    let keep = body.map(|Json(body)| body.keep).unwrap_or_default();
    state.engine.cancel_task(&id, keep).await?;
    Ok(StatusCode::ACCEPTED)
}

/// The body carries the retry's `mode` (#92). Optional, and absent means
/// `auto`, so a caller that predates the flag — or one that has no opinion —
/// keeps posting `{}` and gets resume-when-safe.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct RetryBody {
    mode: RetryMode,
}

/// Reopens a `stuck` task and re-enters whatever stage it stopped in (X-4,
/// issue #61), resuming that stage's interrupted agent session when `mode`
/// allows and there is one worth resuming, and starting a fresh one
/// otherwise (#92).
///
/// `202`, not `200`, for the same reason `cancel` is: by the time this
/// returns the stage has been re-entered, but a `shell`/`poll`/`agent_turn`
/// stage's actual work — the command running, the turn's session starting —
/// continues detached. Poll `GET /tasks/{id}` for the settled state. Unlike
/// `cancel`'s, this `202` carries a body, since which of resume and fresh
/// happened is not something the caller can infer from the status alone.
pub async fn retry(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<RetryBody>>,
) -> Result<(StatusCode, Json<RetryOutcome>), ApiError> {
    let mode = body.map(|Json(body)| body.mode).unwrap_or_default();
    let outcome = state.engine.retry_task(&id, mode).await?;
    Ok((StatusCode::ACCEPTED, Json(outcome)))
}

/// The optional body of `POST …/pause` (#295). Absent, `{}` and `{"now":
/// false}` all mean a graceful pause: running turns and commands finish.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PauseBody {
    now: bool,
}

/// Pauses `id`: its watchers stop at once, nothing new starts, and the
/// running work finishes (`now: false`) or is stopped (`now: true`). `202`
/// carries the outcome: `pausing` while work is still running, `paused` when
/// nothing is.
///
/// The call runs on its own task and the handler awaits it, as `create`
/// does: a client that goes away cannot cut a pause short between its write
/// and its stops.
pub async fn pause(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<PauseBody>>,
) -> Result<(StatusCode, Json<PauseOutcome>), ApiError> {
    let now = body.map(|Json(body)| body.now).unwrap_or_default();
    let engine = state.engine.clone();
    let outcome = tokio::spawn(async move { engine.pause_task(&id, now).await })
        .await
        .map_err(|e| ApiError::Internal(format!("pause aborted: {e}")))??;
    Ok((StatusCode::ACCEPTED, Json(outcome)))
}

/// Resumes a `pausing` or `paused` task and starts what was held. `202`
/// carries what was started. Spawned like [`pause`].
pub async fn resume(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<ResumeOutcome>), ApiError> {
    let engine = state.engine.clone();
    let outcome = tokio::spawn(async move { engine.resume_task(&id).await })
        .await
        .map_err(|e| ApiError::Internal(format!("resume aborted: {e}")))??;
    Ok((StatusCode::ACCEPTED, Json(outcome)))
}

#[cfg(test)]
fn tests_support_bad_cli_yaml() -> &'static str {
    "name: bad\nroles:\n  chat:\n    cli: cluade\n    model: sonnet\nstages:\n  chatting:\n    kind: agent_turn\n    role: chat\n    on: {}\n"
}

#[cfg(test)]
mod tests {
    use chocofactory_core::models::{REVIEW_STAGE_KEY, SendAction, SendOutcome};
    use serde_json::{Value, json};

    use super::super::tests::TestServer;

    const PARKED_FLOW: &str = r#"
name: parked
stages:
  review:
    kind: human_gate
    watch:
      command: "echo PENDING"
      interval: 1s
      timeout: 1h
      outcomes:
        - match: 'NEVER_XYZ'
          then: approved
    on: { approved: done, timeout: esc }
  esc:
    kind: human_gate
    on: { resumed: done }
  done:
    kind: terminal
"#;

    #[tokio::test]
    async fn status_reports_a_timed_out_watcher_only_for_a_parked_task() {
        let server = TestServer::start().await;
        server.write_workflow("parked", PARKED_FLOW);
        let project = create_project(&server).await;
        let mut bodies = Vec::new();
        for arrival in [
            json!({ "from": "review", "outcome": "timeout" }),
            json!({ "from": "review", "outcome": "approved" }),
        ] {
            let task: Value = server
                .post(
                    "/tasks",
                    json!({ "project_id": project, "workflow_def": "parked", "title": "t", "prompt": "p", "config": { "cwd": "." } }),
                )
                .await
                .json();
            let id = task["id"].as_str().unwrap().to_string();
            // Whatever the engine started, park the task by hand.
            sqlx::query("DELETE FROM workflow_state WHERE task_id = ?")
                .bind(&id)
                .execute(server.pool())
                .await
                .unwrap();
            crate::db::workflow_state::create(
                server.pool(),
                &id,
                "esc",
                "human_gate",
                json!({ "task": { "title": "t" }, "arrival": arrival }),
            )
            .await
            .unwrap();
            bodies.push(server.get(&format!("/tasks/{id}")).await.json());
        }
        assert_eq!(
            bodies[0]["watch_timed_out"],
            json!({ "stage": "review", "timeout_secs": 3600, "resumes_to": "done" })
        );
        assert!(bodies[1]["watch_timed_out"].is_null(), "{}", bodies[1]);
    }

    async fn post_closes(
        server: &TestServer,
        project_id: &str,
        closes: Value,
    ) -> crate::api::tests::TestResponse {
        server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "chat",
                    "title": "t",
                    "prompt": "hello",
                    "closes": closes,
                }),
            )
            .await
    }

    #[tokio::test]
    async fn create_task_records_closes_in_order_and_status_carries_them() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;

        let response = post_closes(&server, &project_id, json!([152, 126])).await;
        assert_eq!(response.status(), 201);
        let task = response.json();
        assert_eq!(task["closes"], json!([152, 126]));
        let detail = server
            .get(&format!("/tasks/{}", task["id"].as_str().unwrap()))
            .await
            .json();
        assert_eq!(detail["closes"], json!([152, 126]));

        let response = post_closes(&server, &project_id, json!([])).await;
        assert_eq!(response.status(), 201);
        assert_eq!(response.json()["closes"], json!([]));

        let response = server
            .post(
                "/tasks",
                json!({ "project_id": project_id, "workflow_def": "chat", "title": "t", "prompt": "hello" }),
            )
            .await;
        assert_eq!(response.status(), 201);
        assert_eq!(response.json()["closes"], json!([]));
    }

    #[tokio::test]
    async fn create_task_rejects_a_bad_closes_list_and_creates_nothing() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        for (closes, message) in [
            (json!([0]), Some("closes has 0; issue numbers start at 1")),
            (json!([5, 5]), Some("closes names issue 5 twice")),
            (json!([-1]), None),
            (json!(["7"]), None),
        ] {
            let response = post_closes(&server, &project_id, closes.clone()).await;
            assert!(
                response.status() == 400 || response.status() == 422,
                "{closes}: {}",
                response.status()
            );
            if let Some(message) = message {
                assert_eq!(response.status(), 400);
                assert!(
                    response.json().to_string().contains(message),
                    "{closes}: {}",
                    response.json()
                );
            }
            let listed = server.get("/tasks").await.json();
            assert_eq!(
                listed.as_array().map(Vec::len),
                Some(0),
                "{closes}: {listed}"
            );
        }
    }

    async fn create_project(server: &TestServer) -> String {
        let project: Value = server
            .post("/projects", json!({ "name": "demo" }))
            .await
            .json();
        project["id"].as_str().unwrap().to_string()
    }

    const WT_YAML: &str = "name: wt\nworktree: true\nstages:\n  run:\n    kind: shell\n    command: \"true\"\n    on: { done: hold }\n  hold:\n    kind: human_gate\n    on: { resumed: finished }\n  finished:\n    kind: terminal\n";

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn repo_in(server: &TestServer) -> std::path::PathBuf {
        let repo = server.temp_dir().join("repo");
        commit_repo(&repo);
        repo
    }

    fn commit_repo(repo: &std::path::Path) {
        std::fs::create_dir_all(repo).unwrap();
        git(repo, &["init", "-q"]);
        git(repo, &["config", "user.email", "t@example.com"]);
        git(repo, &["config", "user.name", "T"]);
        std::fs::write(repo.join("a"), "a").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "-m", "init"]);
    }

    fn git_stdout(dir: &std::path::Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Everything a task create could leave behind: task rows, and the
    /// repository's task branches and worktrees.
    async fn created_so_far(
        server: &TestServer,
        repo: &std::path::Path,
    ) -> (Value, String, String) {
        let tasks = server.get("/tasks").await;
        assert_eq!(tasks.status(), 200);
        let branches = ["for-each-ref", "--format=%(refname)", "refs/heads/task/"];
        (
            tasks.json(),
            git_stdout(repo, &branches),
            git_stdout(repo, &["worktree", "list", "--porcelain"]),
        )
    }

    const PICK_A_REPO: &str = "; pass --repo with the Git repository the task should work in";

    #[tokio::test]
    async fn create_task_on_a_plain_folder_is_refused_and_says_to_pass_repo() {
        let server = TestServer::start().await;
        server.write_workflow("wt", WT_YAML);
        let parent = server.temp_dir().join("parent");
        let child = parent.join("api");
        commit_repo(&child);
        let elsewhere = server.temp_dir().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let project: Value = server
            .post("/projects", json!({ "name": "demo", "repo_path": parent }))
            .await
            .json();

        // The project's folder by default, then a task cwd that wins over it.
        for (cwd, effective) in [(None, &parent), (Some(&elsewhere), &elsewhere)] {
            let mut body = json!({
                "project_id": project["id"],
                "workflow_def": "wt",
                "title": "t",
                "prompt": "hi",
            });
            if let Some(cwd) = cwd {
                body["config"] = json!({ "cwd": cwd });
            }
            let before = created_so_far(&server, &child).await;

            let response = server.post("/tasks", body).await;
            assert_eq!(response.status(), 400);
            let error = response.json()["error"].as_str().unwrap().to_string();
            let named = format!("not a git repository: {} (", effective.display());
            assert!(error.contains(&named), "{error}");
            assert!(error.contains(PICK_A_REPO), "{error}");
            assert_eq!(created_so_far(&server, &child).await, before);
        }
    }

    /// A broken gitlink is not a plain folder: passing another `--repo` is
    /// not the advice to give, and git's own message stays.
    #[tokio::test]
    async fn create_task_on_a_broken_gitdir_gets_no_repo_advice() {
        let server = TestServer::start().await;
        server.write_workflow("wt", WT_YAML);
        let project_id = create_project(&server).await;
        let broken = server.temp_dir().join("broken");
        let missing = server.temp_dir().join("missing");
        std::fs::create_dir(&broken).unwrap();
        std::fs::write(
            broken.join(".git"),
            format!("gitdir: {}\n", missing.display()),
        )
        .unwrap();
        // Git versions word this differently, so take the words from the
        // `git` the daemon runs.
        let probe = std::process::Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(&broken)
            .args(["rev-parse", "--git-dir"])
            .output()
            .unwrap();
        let said = String::from_utf8(probe.stderr).unwrap();
        let said = said.trim();
        assert!(said.starts_with("fatal: "), "{said}");
        assert!(
            !said.starts_with("fatal: not a git repository (or any "),
            "{said}"
        );

        let response = post_wt(&server, &project_id, "wt", &broken, None).await;
        assert_eq!(response.status(), 400);
        let error = response.json()["error"].as_str().unwrap().to_string();
        assert!(error.contains(said), "{error}");
        assert!(!error.contains("pass --repo"), "{error}");
    }

    async fn post_wt(
        server: &TestServer,
        project_id: &str,
        workflow: &str,
        repo: &std::path::Path,
        base: Option<&str>,
    ) -> crate::api::tests::TestResponse {
        let mut body = json!({
            "project_id": project_id,
            "workflow_def": workflow,
            "title": "t",
            "prompt": "hi",
            "config": { "cwd": repo.to_string_lossy() },
        });
        if let Some(base) = base {
            body["base"] = json!(base);
        }
        server.post("/tasks", body).await
    }

    #[tokio::test]
    async fn create_task_records_the_base_and_status_carries_it() {
        let server = TestServer::start().await;
        server.write_workflow("wt", WT_YAML);
        let project_id = create_project(&server).await;
        let repo = repo_in(&server);

        let response = post_wt(&server, &project_id, "wt", &repo, None).await;
        assert_eq!(response.status(), 201);
        let task = response.json();
        assert_eq!(task["base_ref"], "HEAD");
        let sha = task["base_commit"].as_str().unwrap().to_string();
        assert_eq!(sha.len(), 40);

        let detail = server
            .get(&format!("/tasks/{}", task["id"].as_str().unwrap()))
            .await
            .json();
        assert_eq!(detail["base_ref"], "HEAD");
        assert_eq!(detail["base_commit"], sha.as_str());
    }

    /// A client that disconnects mid-create must not strand an `open` row
    /// with no stage: the handler runs the create on its own task. A
    /// `post-checkout` hook slows `git worktree add`, which runs after the
    /// row insert.
    #[tokio::test]
    async fn a_client_disconnect_mid_create_still_ends_in_a_complete_task() {
        let server = TestServer::start().await;
        server.write_workflow("wt", WT_YAML);
        let project_id = create_project(&server).await;
        let repo = repo_in(&server);
        let hook = repo.join(".git/hooks/post-checkout");
        crate::test_support::write_executable(&hook, "#!/bin/sh\nsleep 3\n");

        let client = server.spawn_post(
            "/tasks",
            json!({
                "project_id": project_id,
                "workflow_def": "wt",
                "title": "t",
                "prompt": "hi",
                "config": { "cwd": repo.to_string_lossy() },
            }),
        );

        // The row exists only once the handler is inside create, past the
        // insert; the hook keeps it there for 3 s, so the client is still
        // waiting when it is aborted.
        let id = crate::test_support::wait_until("the handler to insert the task", || async {
            let tasks = server
                .get(&format!("/tasks?project_id={project_id}"))
                .await
                .json();
            match tasks[0]["id"].as_str() {
                Some(found) => Ok(found.to_string()),
                None => Err(format!("tasks: {tasks}")),
            }
        })
        .await;
        assert!(!client.is_finished(), "the create should still be running");
        client.abort();

        crate::test_support::wait_until("the task to reach a stage", || async {
            let detail = server.get(&format!("/tasks/{id}")).await.json();
            if detail["workflow_state"].is_null() {
                Err(format!("detail: {detail}"))
            } else {
                Ok(())
            }
        })
        .await;
    }

    #[tokio::test]
    async fn create_task_maps_base_failures_to_400_and_502() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        server.write_workflow("wt", WT_YAML);
        let project_id = create_project(&server).await;
        let repo = repo_in(&server);

        let response = post_wt(&server, &project_id, "chat", &repo, Some("HEAD")).await;
        assert_eq!(response.status(), 400);
        assert!(
            response.json()["error"]
                .as_str()
                .unwrap()
                .contains("only applies to a workflow that creates a worktree")
        );

        let response = post_wt(&server, &project_id, "wt", &repo, Some("nope")).await;
        assert_eq!(response.status(), 400);

        let gone = server.temp_dir().join("does-not-exist");
        git(&repo, &["remote", "add", "origin", &gone.to_string_lossy()]);
        let response = post_wt(&server, &project_id, "wt", &repo, Some("origin/main")).await;
        assert_eq!(response.status(), 502);
        let error = response.json()["error"].as_str().unwrap().to_string();
        assert!(
            error.contains("could not fetch from remote 'origin'"),
            "{error}"
        );
        assert!(
            error.contains("does not appear to be a git repository"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn create_task_resolves_the_named_workflow_and_starts_it() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;

        let response = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "chat",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await;
        assert_eq!(response.status(), 201);
        let task = response.json();
        assert_eq!(task["workflow_def"], "chat");
        assert_eq!(task["project_id"], project_id);
    }

    /// P2-6: several roles configured independently on one task, in one
    /// request. The daemon stores `config` verbatim, so this pins that the
    /// role-keyed shape survives the round trip for more than one role —
    /// `choco`'s flags and `role_config::resolve` both depend on it.
    ///
    /// `cwd` is `"."` rather than a made-up path because it's the directory
    /// the agent subprocess is actually spawned in: a non-existent one fails
    /// the spawn with a 500 and tells you nothing about config round-tripping.
    #[tokio::test]
    async fn create_task_round_trips_config_for_more_than_one_role() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;

        let response = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "chat",
                    "title": "t",
                    "prompt": "hello",
                    "config": {
                        "cwd": ".",
                        "roles": {
                            "coder": { "model": "opus" },
                            "reviewer": { "model": "sonnet", "cli": "claude" }
                        }
                    },
                }),
            )
            .await;
        assert_eq!(response.status(), 201, "body: {}", response.json());
        let task = response.json();
        assert_eq!(task["config"]["cwd"], ".");
        assert_eq!(task["config"]["roles"]["coder"]["model"], "opus");
        assert_eq!(task["config"]["roles"]["reviewer"]["model"], "sonnet");
        assert_eq!(task["config"]["roles"]["reviewer"]["cli"], "claude");
    }

    /// Creates a task with two configured roles and returns its id.
    async fn create_two_role_task(server: &TestServer, project_id: &str) -> String {
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "chat",
                    "title": "t",
                    "prompt": "hello",
                    "config": {
                        "cwd": ".",
                        "roles": {
                            "coder": { "model": "sonnet", "cli": "claude" },
                            "reviewer": { "model": "sonnet" }
                        }
                    },
                }),
            )
            .await
            .json();
        task["id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn patch_task_config_merges_rather_than_replacing() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        let task_id = create_two_role_task(&server, &project_id).await;

        let response = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": { "coder": { "model": "opus" } } } }),
            )
            .await;
        assert_eq!(response.status(), 200);
        let task = response.json();

        assert_eq!(task["config"]["roles"]["coder"]["model"], "opus");
        // Everything the patch didn't mention survives.
        assert_eq!(task["config"]["cwd"], ".");
        assert_eq!(task["config"]["roles"]["coder"]["cli"], "claude");
        assert_eq!(task["config"]["roles"]["reviewer"]["model"], "sonnet");
    }

    /// Two roles reconfigured in a single patch — the edit-side counterpart
    /// to `create_task_round_trips_config_for_more_than_one_role`.
    #[tokio::test]
    async fn patch_task_config_can_change_more_than_one_role_at_once() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        let task_id = create_two_role_task(&server, &project_id).await;

        let task: Value = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": {
                    "coder": { "model": "opus" },
                    "reviewer": { "model": "haiku" }
                } } }),
            )
            .await
            .json();

        assert_eq!(task["config"]["roles"]["coder"]["model"], "opus");
        assert_eq!(task["config"]["roles"]["reviewer"]["model"], "haiku");
        assert_eq!(task["config"]["roles"]["coder"]["cli"], "claude");
    }

    /// A scalar or array would make `json_patch` replace the whole column,
    /// wiping every role — so it's a 400 before the DB is touched, not a
    /// silent data loss.
    #[tokio::test]
    async fn patch_task_config_rejects_a_non_object_config() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        let task_id = create_two_role_task(&server, &project_id).await;

        for bad in [json!("nope"), json!([1, 2]), json!(7), json!(null)] {
            let response = server
                .patch(&format!("/tasks/{task_id}"), json!({ "config": bad }))
                .await;
            assert_eq!(response.status(), 400, "expected 400 for config {bad}");
        }

        // The rejected patches left the task untouched.
        let task: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(task["config"]["roles"]["coder"]["model"], "sonnet");
        assert_eq!(task["config"]["cwd"], ".");
    }

    #[tokio::test]
    async fn patch_task_config_on_an_unknown_task_is_404() {
        let server = TestServer::start().await;

        let response = server
            .patch("/tasks/no-such-task", json!({ "config": { "cwd": "." } }))
            .await;
        assert_eq!(response.status(), 404);
    }

    #[tokio::test]
    async fn create_task_with_unknown_workflow_is_404() {
        let server = TestServer::start().await;
        let project_id = create_project(&server).await;

        let response = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "ghost",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await;
        assert_eq!(response.status(), 404);
    }

    /// A `workflow_def` outside the allowlist must be rejected as a 400,
    /// not silently joined onto the project's repo and global workflow
    /// directories and searched for as if it were a normal name (issue #88
    /// review, F1) — `resolve_task_workflow`'s allowlist check is the only
    /// thing standing between this endpoint and path traversal now that the
    /// name is joined onto a caller-controlled `project.repo_path` as well
    /// as the global directory.
    #[tokio::test]
    async fn create_task_with_an_invalid_workflow_name_is_400() {
        let server = TestServer::start().await;
        let project_id = create_project(&server).await;

        let response = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "../etc/passwd",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await;
        assert_eq!(response.status(), 400);
    }

    #[tokio::test]
    async fn create_task_with_a_nonexistent_project_id_is_404_not_500() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();

        let response = server
            .post(
                "/tasks",
                json!({
                    "project_id": "no-such-project",
                    "workflow_def": "chat",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await;
        assert_eq!(response.status(), 404);
    }

    #[tokio::test]
    async fn get_task_returns_task_and_workflow_state() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "chat",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await
            .json();
        let task_id = task["id"].as_str().unwrap();

        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["id"], task_id);
        assert_eq!(detail["workflow_state"]["current_stage"], "chatting");
    }

    /// A task written straight to the database (no engine, so no session of
    /// its own racing the test), with one session and one usage turn.
    async fn seed_task_with_usage(server: &TestServer, with_usage: bool) -> String {
        use crate::adapter::{BillingMode, TokenCounts, TurnUsage, UsageCounting};
        use crate::db::{projects, sessions, tasks, usage};

        let pool = server.pool();
        let project = projects::create(pool, &format!("p{}", uuid::Uuid::new_v4()), None)
            .await
            .unwrap();
        let task = tasks::create(
            pool,
            tasks::NewTask {
                project_id: &project.id,
                workflow_def: "chat",
                title: "t",
                config: json!({}),
                workflow_path: None,
                workflow_sha256: None,
                base_ref: None,
                base_commit: None,
                closes: &[],
            },
        )
        .await
        .unwrap();
        if with_usage {
            let session = sessions::create(
                pool,
                sessions::NewSession {
                    task_id: &task.id,
                    stage: "implement",
                    role: "coder",
                    cli_adapter: "claude",
                    model: "sonnet",
                    cleanup: None,
                },
            )
            .await
            .unwrap();
            let turn = TurnUsage {
                cost_usd: Some(0.09),
                tokens: TokenCounts {
                    input: Some(30),
                    output: Some(15),
                    cache_read: Some(300),
                    cache_write: Some(60),
                },
                models: None,
                wall_time_ms: Some(1),
                model_turns: Some(1),
                billing: BillingMode::Subscription,
                counting: UsageCounting::CumulativePerConversation,
            };
            usage::append_turn_completed(pool, &session.id, json!({ "is_error": false }), &turn)
                .await
                .unwrap();
        }
        task.id
    }

    #[tokio::test]
    async fn get_task_carries_usage_and_list_rows_carry_the_total() {
        let server = TestServer::start().await;
        let with = seed_task_with_usage(&server, true).await;
        let without = seed_task_with_usage(&server, false).await;

        let detail: Value = server.get(&format!("/tasks/{with}")).await.json();
        let usage = &detail["usage"];
        assert!((usage["cost_usd"].as_f64().unwrap() - 0.09).abs() < 1e-9);
        assert_eq!(usage["billing_label"], "api_equivalent");
        assert_eq!(
            usage["tokens"],
            json!({"input": 30, "output": 15, "cache_read": 300, "cache_write": 60})
        );
        assert!(usage["wall_time_ms"].is_i64());
        assert_eq!(usage["active_time_ms"], Value::Null);
        assert_eq!(usage["sessions_without_data"], 0);
        assert_eq!(usage["by_stage"][0]["stage"], "implement");
        assert_eq!(usage["by_role"][0]["role"], "coder");
        assert_eq!(usage["by_lap"][0]["lap"], 1);
        assert_eq!(usage["by_model"], json!([]));

        let detail: Value = server.get(&format!("/tasks/{without}")).await.json();
        assert_eq!(detail["usage"], Value::Null);

        let list: Value = server.get("/tasks").await.json();
        let row = |id: &str| {
            list.as_array()
                .unwrap()
                .iter()
                .find(|t| t["id"] == id)
                .unwrap()
                .clone()
        };
        let total = &row(&with)["usage_total"];
        assert!((total["cost_usd"].as_f64().unwrap() - 0.09).abs() < 1e-9);
        assert_eq!(total["tokens"], 405);
        assert_eq!(total["billing_label"], "api_equivalent");
        assert_eq!(row(&without)["usage_total"], Value::Null);
    }

    #[tokio::test]
    async fn a_turn_without_a_cost_is_counted_in_the_detail_and_the_list_total() {
        use crate::adapter::{BillingMode, TokenCounts, TurnUsage, UsageCounting};
        let server = TestServer::start().await;
        let id = seed_task_with_usage(&server, true).await;
        let session: String = sqlx::query_scalar("SELECT id FROM sessions WHERE task_id = ?")
            .bind(&id)
            .fetch_one(server.pool())
            .await
            .unwrap();
        let turn = TurnUsage {
            cost_usd: None,
            tokens: TokenCounts {
                input: Some(1),
                output: Some(1),
                cache_read: Some(1),
                cache_write: Some(1),
            },
            models: None,
            wall_time_ms: None,
            model_turns: None,
            billing: BillingMode::Subscription,
            counting: UsageCounting::PerTurn,
        };
        crate::db::usage::append_turn_completed(
            server.pool(),
            &session,
            json!({ "is_error": false }),
            &turn,
        )
        .await
        .unwrap();
        let detail: Value = server.get(&format!("/tasks/{id}")).await.json();
        assert_eq!(detail["usage"]["turns_without_cost"], 1);
        let list: Value = server.get("/tasks").await.json();
        let row = list
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id.as_str())
            .unwrap();
        assert_eq!(row["usage_total"]["turns_without_cost"], 1);
    }

    #[tokio::test]
    async fn an_undecodable_usage_row_still_returns_the_task_with_null_usage() {
        let server = TestServer::start().await;
        let id = seed_task_with_usage(&server, true).await;
        sqlx::query("UPDATE turn_usage SET models = 'not json' WHERE task_id = ?")
            .bind(&id)
            .execute(server.pool())
            .await
            .unwrap();
        let resp = server.get(&format!("/tasks/{id}")).await;
        assert_eq!(resp.status(), 200);
        let detail: Value = resp.json();
        assert_eq!(detail["id"], id.as_str());
        assert_eq!(detail["usage"], Value::Null);
    }

    #[tokio::test]
    async fn get_unknown_task_is_404() {
        let server = TestServer::start().await;
        let status = server.get("/tasks/does-not-exist").await.status();
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn send_message_reaches_the_live_session() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "chat",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await
            .json();
        let task_id = task["id"].as_str().unwrap().to_string();

        let response = server
            .post(
                &format!("/tasks/{task_id}/messages"),
                json!({ "text": "again" }),
            )
            .await;
        assert_eq!(response.status(), 202);
        let sent: SendOutcome = serde_json::from_value(response.json()).unwrap();
        assert_eq!((sent.action, sent.held), (SendAction::ChatHandoff, false));
        let event = crate::db::events::get(server.pool(), &sent.message_id)
            .await
            .unwrap()
            .expect("the message's event");
        assert_eq!(
            (event.payload["text"].as_str(), event.created_at),
            (Some("again"), sent.recorded_at)
        );

        // fake_claude.py echoes each line it receives as `echo:<text>` in
        // an assistant message event — proves the HTTP send-message
        // handler actually reached the live session
        // `send_message_or_resume` dispatches to, not just that it
        // returned 202. Checked at the DB layer here (live-over-WS
        // delivery is `ws.rs`'s own test's job).
        crate::test_support::wait_until(
            &format!("the follow-up echo on task {task_id} (follow-up reaching the live session)"),
            || async {
                let events = crate::db::events::list_for_task(server.pool(), &task_id)
                    .await
                    .unwrap();
                if events.iter().any(|e| {
                    e.payload
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t == "echo:again")
                }) {
                    Ok(())
                } else {
                    let texts: Vec<String> = events
                        .iter()
                        .rev()
                        .take(5)
                        .map(|e| format!("{}:{:?}", e.event_type, e.payload.get("text")))
                        .collect();
                    Err(format!("{} events, newest first: {texts:?}", events.len()))
                }
            },
        )
        .await;
    }

    /// A failure after the message committed answers with the error's status
    /// and, beside it, the committed record.
    #[tokio::test]
    async fn a_send_that_fails_after_its_commit_answers_with_the_record() {
        use crate::db::{events, sessions, tasks, workflow_state};

        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        let pool = server.pool();
        let new = tasks::NewTask {
            project_id: &project_id,
            workflow_def: "chat",
            title: "t",
            config: json!({}),
            workflow_path: None,
            workflow_sha256: None,
            base_ref: None,
            base_commit: None,
            closes: &[],
        };
        let task_id = tasks::create(pool, new).await.unwrap().id;
        workflow_state::create(pool, &task_id, "chatting", "agent_turn", json!({}))
            .await
            .unwrap();
        // An idle session of a CLI this daemon lacks: found only at handoff.
        let session = sessions::NewSession {
            task_id: &task_id,
            stage: "chatting",
            role: "chat",
            cli_adapter: "gone-cli",
            model: "sonnet",
            cleanup: None,
        };
        sessions::create(pool, session).await.unwrap();
        sqlx::query("UPDATE sessions SET adapter_session_id = 'cli-7', status = 'idle'")
            .execute(pool)
            .await
            .unwrap();

        let response = server
            .post(
                &format!("/tasks/{task_id}/messages"),
                json!({ "text": "kept" }),
            )
            .await;
        assert_eq!(response.status(), 409);
        let body: Value = response.json();
        assert!(
            body["error"].as_str().unwrap().contains("gone-cli"),
            "{body}"
        );
        let events = events::list_for_task(pool, &task_id).await.unwrap();
        let [event] = &events[..] else {
            panic!("one event: {events:?}")
        };
        assert_eq!(
            body["recorded"],
            json!({"action": "recorded", "message_id": event.id,
                   "recorded_at": event.created_at, "held": false}),
            "{body}"
        );
    }

    #[tokio::test]
    async fn send_message_to_unknown_task_is_404() {
        let server = TestServer::start().await;
        let response = server
            .post("/tasks/does-not-exist/messages", json!({ "text": "hi" }))
            .await;
        assert_eq!(response.status(), 404);
        // Nothing committed, so the body claims no record.
        let body: Value = response.json();
        assert_eq!(body.get("recorded"), None, "{body}");
    }

    #[tokio::test]
    async fn send_message_to_a_terminal_task_is_409() {
        let server = TestServer::start_with_adapter_binary("fake_claude_oneshot.py").await;
        let workflows_dir_yaml = r#"
name: one-shot
roles:
  chat:
    cli: claude
    model: sonnet
stages:
  chatting:
    kind: agent_turn
    role: chat
    on: { done: finished }
  finished:
    kind: terminal
"#;
        server.write_workflow("one-shot", workflows_dir_yaml);
        let project_id = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "one-shot",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await
            .json();
        let task_id = task["id"].as_str().unwrap().to_string();

        // fake_claude_oneshot.py exits cleanly right away, auto-advancing
        // this single-shot turn to "finished" (terminal, §5.2).
        crate::test_support::wait_until(
            &format!("task {task_id} to reach its terminal stage 'finished'"),
            || async {
                let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
                if detail["workflow_state"]["current_stage"] == "finished" {
                    Ok(())
                } else {
                    Err(format!(
                        "stage {}",
                        detail["workflow_state"]["current_stage"]
                    ))
                }
            },
        )
        .await;

        let response = server
            .post(
                &format!("/tasks/{task_id}/messages"),
                json!({ "text": "too late" }),
            )
            .await;
        assert_eq!(response.status(), 409);
    }

    /// Regression test for the P1-9 review: two overlapping resumes of the
    /// same `human_gate` (a plausible double-click/retry against a UI's
    /// "resume" button) must not surface as a 500. `advance()`'s per-task
    /// lock means `workflow_state` itself is never corrupted — the race is
    /// serialized, not lost — but the loser's `advance("resumed")` call
    /// then runs against whatever stage the winner already transitioned
    /// to, which doesn't have "resumed" as a valid outcome (`review`'s
    /// `on:` map below is `approved`/`changes_requested`), and that should
    /// map to 409 (a benign "already resumed" conflict), not 500.
    ///
    /// This doesn't depend on true thread-scheduling luck: regardless of
    /// whether the second call's initial (unlocked) stage read still sees
    /// "gate" or already sees "review", `review` is a `human_gate` too and
    /// neither has "resumed" in its `on:` map, so the second call
    /// converges on the same `UnknownOutcome` -> 409 mapping either way.
    #[tokio::test]
    async fn concurrent_resumes_of_the_same_human_gate_do_not_500() {
        let server = TestServer::start().await;
        server.write_workflow(
            "gated-relay",
            r#"
name: gated-relay
stages:
  gate:
    kind: human_gate
    on: { resumed: review }
  review:
    kind: human_gate
    on:
      approved: done
      changes_requested: gate
  done:
    kind: terminal
"#,
        );
        let project_id = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "gated-relay",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await
            .json();
        let task_id = task["id"].as_str().unwrap().to_string();

        let send = |text: &'static str| {
            let server = &server;
            let task_id = task_id.clone();
            async move {
                server
                    .post(
                        &format!("/tasks/{task_id}/messages"),
                        json!({ "text": text }),
                    )
                    .await
            }
        };
        let (first, second) = tokio::join!(send("go"), send("go"));

        let mut statuses = [first.status(), second.status()];
        statuses.sort_unstable();
        assert_eq!(
            statuses,
            [202, 409],
            "expected exactly one resume to win (202) and the other to conflict (409), got {statuses:?}"
        );
    }

    // ---- cancel (#69) ----

    /// Creates a `chat` task with a live session and returns its id.
    async fn chat_task(server: &TestServer) -> String {
        server.seed_chat_workflow();
        let project_id = create_project(server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "chat",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await
            .json();
        task["id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn cancel_accepts_and_marks_the_task_cancelled() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;

        let response = server
            .post(&format!("/tasks/{task_id}/cancel"), json!({}))
            .await;
        assert_eq!(response.status(), 202);

        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["status"], "cancelled");
        // The stage the task stopped in is still readable — that's the
        // difference between cancelling a task and deleting it.
        assert_eq!(detail["workflow_state"]["current_stage"], "chatting");
    }

    /// `POST …/cancel` takes an optional body (#102): no body, `{}` and
    /// `{"keep": false}` are the old behaviour; `{"keep": true}` also
    /// records the flag, readable on the task with the kept branch.
    #[tokio::test]
    async fn cancel_body_is_optional_and_keep_is_recorded() {
        let server = TestServer::start().await;
        for body in [None, Some(json!({})), Some(json!({"keep": false}))] {
            let task_id = chat_task(&server).await;
            let path = format!("/tasks/{task_id}/cancel");
            let response = match body {
                None => server.post_empty(&path).await,
                Some(body) => server.post(&path, body).await,
            };
            assert_eq!(response.status(), 202);
            let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
            assert_eq!(detail["status"], "cancelled");
            assert_eq!(detail["kept_work"], false);
            assert!(detail["kept"].is_null());
        }

        let task_id = chat_task(&server).await;
        let response = server
            .post(&format!("/tasks/{task_id}/cancel"), json!({"keep": true}))
            .await;
        assert_eq!(response.status(), 202);
        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["status"], "cancelled");
        assert_eq!(detail["kept_work"], true);
        // A chat task never had a worktree, so nothing was kept.
        assert!(detail["kept"].is_null());
    }

    /// With a worktree snapshot, `kept` names the worktree path and branch.
    #[tokio::test]
    async fn keep_cancel_on_a_worktree_task_exposes_the_kept_path_and_branch() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;
        crate::db::tasks::set_worktree(server.pool(), &task_id, "/tmp/some-repo", "demo")
            .await
            .unwrap();
        let response = server
            .post(&format!("/tasks/{task_id}/cancel"), json!({"keep": true}))
            .await;
        assert_eq!(response.status(), 202);
        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        let expected = crate::worktree::worktree_path(
            std::path::Path::new("/tmp/some-repo"),
            "demo",
            &task_id,
        )
        .unwrap();
        assert_eq!(detail["kept_work"], true);
        assert_eq!(
            detail["kept"]["worktree_path"],
            expected.to_string_lossy().as_ref()
        );
        assert_eq!(detail["kept"]["branch"], format!("task/{task_id}"));
    }

    #[tokio::test]
    async fn cancelling_an_unknown_task_is_404() {
        let server = TestServer::start().await;
        let response = server.post("/tasks/no-such-task/cancel", json!({})).await;
        assert_eq!(response.status(), 404);
    }

    #[tokio::test]
    async fn cancelling_an_already_cancelled_task_is_409() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;

        assert_eq!(
            server
                .post(&format!("/tasks/{task_id}/cancel"), json!({}))
                .await
                .status(),
            202
        );
        assert_eq!(
            server
                .post(&format!("/tasks/{task_id}/cancel"), json!({}))
                .await
                .status(),
            409
        );
    }

    /// The hole #69 closes at the HTTP layer: `chatting` is a
    /// standing-open `agent_turn`, so before this guard existed a message
    /// to a cancelled task would be accepted and would resume a fresh
    /// subprocess from the persisted `adapter_session_id` — restarting the agent
    /// the operator had just stopped.
    #[tokio::test]
    async fn sending_a_message_to_a_cancelled_task_is_409() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;

        server
            .post(&format!("/tasks/{task_id}/cancel"), json!({}))
            .await;

        let response = server
            .post(
                &format!("/tasks/{task_id}/messages"),
                json!({ "text": "are you still there" }),
            )
            .await;
        assert_eq!(response.status(), 409);
    }

    /// `--status cancelled` needs no DB-layer change — `tasks::list`
    /// already filters on an arbitrary string — but nothing wrote that
    /// value before, so this pins the round trip.
    #[tokio::test]
    async fn cancelled_tasks_are_filterable_by_status() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;
        server
            .post(&format!("/tasks/{task_id}/cancel"), json!({}))
            .await;

        let listed: Value = server.get("/tasks?status=cancelled").await.json();
        let ids: Vec<&str> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![task_id.as_str()]);

        let open: Value = server.get("/tasks?status=open").await.json();
        assert!(open.as_array().unwrap().is_empty());
    }

    // ---- #164: summary rows, status lists, order, limit ----

    async fn make_task(server: &TestServer, project_id: &str, title: &str) -> String {
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "gate-only",
                    "title": title,
                    "prompt": "hello",
                }),
            )
            .await
            .json();
        task["id"].as_str().unwrap().to_string()
    }

    fn seed_gate_only(server: &TestServer) {
        server.write_workflow(
            "gate-only",
            r#"
name: gate-only
stages:
  gate:
    kind: human_gate
    on: { resumed: done }
  done:
    kind: terminal
"#,
        );
    }

    fn ids(listed: &Value) -> Vec<String> {
        listed
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// Sets a task's workflow payload (and loop counters) directly.
    async fn set_payload(server: &TestServer, id: &str, payload: Value) {
        sqlx::query("UPDATE workflow_state SET payload = ?, loop_counters = ? WHERE task_id = ?")
            .bind(payload.to_string())
            .bind(json!({"gate": {"count": 2}}).to_string())
            .bind(id)
            .execute(server.pool())
            .await
            .unwrap();
    }

    fn review_json(stage: &str, number: u64, url: &str, label: &str) -> Value {
        json!({"stage": stage, "number": number, "url": url, "label": label})
    }

    #[tokio::test]
    async fn list_rows_carry_workflow_facts_and_the_pointed_review() {
        let server = TestServer::start().await;
        seed_gate_only(&server);
        let project_id = create_project(&server).await;
        let published = make_task(&server, &project_id, "published").await;
        let without = make_task(&server, &project_id, "without").await;
        let old_shaped = make_task(&server, &project_id, "old shaped").await;
        let self_hosted = "https://git.example.internal/group/sub/proj/-/merge_requests/42";
        // `a_notes` sorts first and has a /pull/ URL of its own: only the
        // pointed stage is the review.
        set_payload(
            &server,
            &published,
            json!({REVIEW_STAGE_KEY: "publish", "stages": {
                "a_notes": {"number": 9, "url": "https://github.com/o/r/pull/9"},
                "plain": "text",
                "publish": {"number": 42, "url": self_hosted, "label": "!42", "extra": 1},
            }}),
        )
        .await;
        // The shape the old query read: a /pull/ URL and no pointer.
        set_payload(
            &server,
            &old_shaped,
            json!({"stages": {"open_pr": {"url": "https://github.com/o/r/pull/171"}}}),
        )
        .await;

        let listed: Value = server.get("/tasks").await.json();
        let rows = listed.as_array().unwrap();
        assert_eq!(rows.len(), 3);
        let row = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();

        let r = row(&published);
        assert_eq!(r["current_stage"], "gate");
        assert!(r["stage_entered_at"].is_string());
        assert_eq!(r["loop_counters"], json!({"gate": {"count": 2}}));
        let expected = json!([review_json("publish", 42, self_hosted, "!42")]);
        assert_eq!(r["reviews"], expected);
        assert_eq!(r["title"], "published");
        assert_eq!(row(&without)["reviews"], json!([]));
        assert_eq!(row(&old_shaped)["reviews"], json!([]));
        // The task API has `reviews` and no `pr` alias, in the list and the detail.
        assert!(r.get("pr").is_none());
        let detail: Value = server.get(&format!("/tasks/{published}")).await.json();
        assert_eq!(detail["reviews"], expected);
        assert!(detail.get("pr").is_none());
        let detail: Value = server.get(&format!("/tasks/{old_shaped}")).await.json();
        assert_eq!(detail["reviews"], json!([]));
    }

    /// Whatever shape a payload has, the list and the detail answer with no
    /// review rather than failing, and healthy rows beside them still show theirs.
    #[tokio::test]
    async fn an_unreadable_review_shape_is_no_review_and_never_breaks_the_list() {
        let server = TestServer::start().await;
        seed_gate_only(&server);
        let project_id = create_project(&server).await;
        let url = "https://github.com/o/r/pull/3";
        let capture = |c: Value| json!({REVIEW_STAGE_KEY: "publish", "stages": {"publish": c}});
        let bad: Vec<(&str, Value)> = vec![
            (
                "missing capture",
                json!({REVIEW_STAGE_KEY: "publish", "stages": {}}),
            ),
            ("numeric capture", capture(json!(5))),
            (
                "string of JSON",
                capture(json!(r#"{"number":3,"url":"https://h/x"}"#)),
            ),
            ("array capture", capture(json!([{"number": 3, "url": url}]))),
            ("null capture", capture(json!(null))),
            (
                "pointer null",
                json!({REVIEW_STAGE_KEY: null, "stages": {"publish": {"number": 3, "url": url}}}),
            ),
            (
                "pointer bool",
                json!({REVIEW_STAGE_KEY: true, "stages": {"publish": {"number": 3, "url": url}}}),
            ),
            (
                "pointer number",
                json!({REVIEW_STAGE_KEY: 5, "stages": {"publish": {"number": 3, "url": url}}}),
            ),
            (
                "pointer array",
                json!({REVIEW_STAGE_KEY: ["publish"], "stages": {"publish": {"number": 3, "url": url}}}),
            ),
            (
                "pointer object",
                json!({REVIEW_STAGE_KEY: {"publish": 1}, "stages": {"publish": {"number": 3, "url": url}}}),
            ),
            ("no stages", json!({REVIEW_STAGE_KEY: "publish"})),
            (
                "stages null",
                json!({REVIEW_STAGE_KEY: "publish", "stages": null}),
            ),
            (
                "stages array",
                json!({REVIEW_STAGE_KEY: "publish", "stages": [{"number": 3, "url": url}]}),
            ),
            (
                "stages text",
                json!({REVIEW_STAGE_KEY: "publish", "stages": "publish"}),
            ),
            ("no number", capture(json!({"url": url}))),
            ("null number", capture(json!({"number": null, "url": url}))),
            ("zero", capture(json!({"number": 0, "url": url}))),
            ("negative", capture(json!({"number": -1, "url": url}))),
            ("float", capture(json!({"number": 1.5, "url": url}))),
            ("string number", capture(json!({"number": "3", "url": url}))),
            ("no url", capture(json!({"number": 3}))),
            ("null url", capture(json!({"number": 3, "url": null}))),
            ("number url", capture(json!({"number": 3, "url": 5}))),
        ];
        let mut ids = Vec::new();
        for (name, payload) in &bad {
            let id = make_task(&server, &project_id, name).await;
            set_payload(&server, &id, payload.clone()).await;
            ids.push(id);
        }
        // No workflow_state at all.
        let stateless = make_task(&server, &project_id, "stateless").await;
        sqlx::query("DELETE FROM workflow_state WHERE task_id = ?")
            .bind(&stateless)
            .execute(server.pool())
            .await
            .unwrap();
        ids.push(stateless);
        // Healthy rows, with the label falling back or used literally.
        let mut healthy = Vec::new();
        for (label, want) in [
            (json!(null), "#3"),
            (json!(""), "#3"),
            (json!(5), "#3"),
            (json!("MR-3"), "MR-3"),
        ] {
            let id = make_task(&server, &project_id, &format!("healthy {want} {label}")).await;
            set_payload(
                &server,
                &id,
                capture(json!({"number": 3, "url": url, "label": label})),
            )
            .await;
            healthy.push((id, want));
        }

        let listed: Value = server.get("/tasks").await.json();
        let rows = listed.as_array().unwrap();
        assert_eq!(rows.len(), ids.len() + healthy.len());
        for id in &ids {
            let row = rows.iter().find(|r| r["id"] == *id).unwrap();
            assert_eq!(row["reviews"], json!([]), "{}", row["title"]);
            let detail: Value = server.get(&format!("/tasks/{id}")).await.json();
            assert_eq!(detail["reviews"], json!([]), "{}", row["title"]);
        }
        for (id, want) in &healthy {
            let expected = json!([review_json("publish", 3, url, want)]);
            let row = rows.iter().find(|r| r["id"] == *id).unwrap();
            assert_eq!(row["reviews"], expected);
            let detail: Value = server.get(&format!("/tasks/{id}")).await.json();
            assert_eq!(detail["reviews"], expected);
        }
    }

    #[tokio::test]
    async fn list_status_accepts_a_comma_separated_list() {
        let server = TestServer::start().await;
        seed_gate_only(&server);
        let project_id = create_project(&server).await;
        let open = make_task(&server, &project_id, "a").await;
        let stuck = make_task(&server, &project_id, "b").await;
        let cancelled = make_task(&server, &project_id, "c").await;
        crate::db::tasks::mark_stuck(server.pool(), &stuck, "x")
            .await
            .unwrap();
        server
            .post(&format!("/tasks/{cancelled}/cancel"), json!({}))
            .await;

        let both: Value = server.get("/tasks?status=open,%20stuck").await.json();
        let mut got = ids(&both);
        got.sort();
        let mut want = vec![open.clone(), stuck.clone()];
        want.sort();
        assert_eq!(got, want);

        let single: Value = server.get("/tasks?status=cancelled").await.json();
        assert_eq!(ids(&single), vec![cancelled]);

        assert_eq!(server.get("/tasks?status=open,").await.status(), 400);
    }

    #[tokio::test]
    async fn list_order_and_limit() {
        let server = TestServer::start().await;
        seed_gate_only(&server);
        let project_id = create_project(&server).await;
        let a = make_task(&server, &project_id, "a").await;
        let b = make_task(&server, &project_id, "b").await;
        let c = make_task(&server, &project_id, "c").await;
        for (id, ts) in [
            (&a, "2026-01-01T00:00:03+00:00"),
            (&b, "2026-01-01T00:00:01+00:00"),
            (&c, "2026-01-01T00:00:02+00:00"),
        ] {
            sqlx::query("UPDATE tasks SET updated_at = ? WHERE id = ?")
                .bind(ts)
                .bind(id)
                .execute(server.pool())
                .await
                .unwrap();
        }

        let listed: Value = server.get("/tasks?order=updated_desc&limit=2").await.json();
        assert_eq!(ids(&listed), vec![a.clone(), c.clone()]);

        let by_id: Value = server.get("/tasks?order=id").await.json();
        let mut sorted = vec![a, b, c];
        sorted.sort();
        assert_eq!(ids(&by_id), sorted);

        let zero: Value = server.get("/tasks?limit=0").await.json();
        assert_eq!(ids(&zero).len(), 1, "limit clamps up to 1");

        let bad = server.get("/tasks?order=bogus").await;
        assert_eq!(bad.status(), 400);
        assert!(bad.json().to_string().contains("updated_desc"));
    }

    // ---- X-4: stuck tasks and retry (#61) ----

    #[tokio::test]
    async fn retrying_an_unknown_task_is_404() {
        let server = TestServer::start().await;
        let response = server.post("/tasks/no-such-task/retry", json!({})).await;
        assert_eq!(response.status(), 404);
    }

    // ---- pause and resume (#295) ----

    async fn gate_task(server: &TestServer) -> String {
        seed_gate_only(server);
        let project_id = create_project(server).await;
        make_task(server, &project_id, "g").await
    }

    #[tokio::test]
    async fn pause_and_resume_answer_202_with_the_outcome_and_refuse_with_409() {
        let server = TestServer::start().await;
        let id = gate_task(&server).await;

        // The body is optional: none, `{}` and `{"now": false}` are graceful.
        let response = server.post_empty(&format!("/tasks/{id}/pause")).await;
        assert_eq!(response.status(), 202);
        let outcome = response.json();
        assert_eq!(outcome["status"], "paused");
        assert_eq!(outcome["mode"], "graceful");
        let detail: Value = server.get(&format!("/tasks/{id}")).await.json();
        assert_eq!(detail["status"], "paused");
        assert!(detail["paused_at"].is_string());
        let listed: Value = server.get("/tasks?status=pausing,paused").await.json();
        assert_eq!(ids(&listed), vec![id.clone()]);

        let again = server
            .post(&format!("/tasks/{id}/pause"), json!({ "now": true }))
            .await;
        assert_eq!(again.status(), 409);
        assert!(
            again.json()["error"]
                .as_str()
                .unwrap()
                .contains("already paused")
        );
        let retry = server.post(&format!("/tasks/{id}/retry"), json!({})).await;
        assert_eq!(retry.status(), 409);
        assert!(
            retry.json()["error"]
                .as_str()
                .unwrap()
                .contains(&format!("choco task resume {id}"))
        );

        let response = server.post_empty(&format!("/tasks/{id}/resume")).await;
        assert_eq!(response.status(), 202);
        let detail: Value = server.get(&format!("/tasks/{id}")).await.json();
        assert_eq!(detail["status"], "open");
        assert!(detail["paused_at"].is_null());
        let again = server.post_empty(&format!("/tasks/{id}/resume")).await;
        assert_eq!(again.status(), 409);
        assert!(
            again.json()["error"]
                .as_str()
                .unwrap()
                .contains("not paused")
        );
        for verb in ["pause", "resume"] {
            let missing = server.post_empty(&format!("/tasks/nope/{verb}")).await;
            assert_eq!(missing.status(), 404, "{verb}");
        }
    }

    #[tokio::test]
    async fn sending_to_a_paused_chat_only_records() {
        let server = TestServer::start().await;
        let id = chat_task(&server).await;
        let response = server.post_empty(&format!("/tasks/{id}/pause")).await;
        assert_eq!(response.status(), 202);
        let sent = server
            .post(&format!("/tasks/{id}/messages"), json!({ "text": "hi" }))
            .await;
        assert_eq!(sent.status(), 202);
        assert_eq!(sent.json()["action"], "recorded");
        let detail: Value = server.get(&format!("/tasks/{id}")).await.json();
        assert_eq!(detail["status"], "paused");
        server.post_empty(&format!("/tasks/{id}/resume")).await;
    }

    /// A client that goes away right after sending cannot cut a pause or a
    /// resume short: the handler runs the engine call on its own task.
    #[tokio::test]
    async fn an_abandoned_pause_or_resume_still_completes() {
        use axum::extract::{Path, State};
        use futures_util::FutureExt;
        let server = TestServer::start().await;
        let id = gate_task(&server).await;
        let state = server.state();
        // Poll the handler once, so it has started, then drop it.
        let dropped = super::pause(State(state.clone()), Path(id.clone()), None).now_or_never();
        assert!(
            dropped.is_none(),
            "the handler was still waiting when dropped"
        );
        crate::test_support::wait_until("the abandoned pause to finish", || async {
            let status = crate::db::tasks::get(server.pool(), &id)
                .await
                .unwrap()
                .unwrap()
                .status;
            if status == "paused" {
                Ok(())
            } else {
                Err(status)
            }
        })
        .await;
        let dropped = super::resume(State(state), Path(id.clone())).now_or_never();
        assert!(dropped.is_none());
        crate::test_support::wait_until("the abandoned resume to finish", || async {
            let task = crate::db::tasks::get(server.pool(), &id)
                .await
                .unwrap()
                .unwrap();
            if task.status == "open" && task.paused_at.is_none() {
                Ok(())
            } else {
                Err(task.status)
            }
        })
        .await;
    }

    #[tokio::test]
    async fn retrying_a_non_stuck_task_is_409() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;

        let response = server
            .post(&format!("/tasks/{task_id}/retry"), json!({}))
            .await;
        assert_eq!(response.status(), 409);
    }

    /// A stuck task whose stage is a `human_gate` rather than `chat_task`'s
    /// agent_turn: it opens no session, so `retry_task`'s defensive
    /// `RunStillActive` check can't trip on a session these tests never
    /// stopped — what they exercise is the HTTP layer, not the engine.
    async fn stuck_gate_task(server: &TestServer) -> String {
        server.write_workflow(
            "gate-only",
            r#"
name: gate-only
stages:
  gate:
    kind: human_gate
    on: { resumed: done }
  done:
    kind: terminal
"#,
        );
        let project_id = create_project(server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "gate-only",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await
            .json();
        let task_id = task["id"].as_str().unwrap().to_string();
        crate::db::tasks::mark_stuck(server.pool(), &task_id, "stage 'gate': it broke")
            .await
            .unwrap();
        task_id
    }

    #[tokio::test]
    async fn retrying_a_stuck_task_is_202() {
        let server = TestServer::start().await;
        let task_id = stuck_gate_task(&server).await;

        let response = server
            .post(&format!("/tasks/{task_id}/retry"), json!({}))
            .await;
        assert_eq!(response.status(), 202, "body: {}", response.json());
        // #92: the body says what the retry did. A `human_gate` has no
        // session, so this one started fresh.
        let outcome = response.json();
        assert_eq!(outcome["stage"], "gate");
        assert_eq!(outcome["resumed"], false);
        assert!(outcome["adapter_session_id"].is_null());

        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["status"], "open");
        assert!(detail["stuck_reason"].is_null());
    }

    /// #92: `"fresh"` on the wire reaches the engine as `RetryMode::Fresh`.
    /// Pinned here because every other test drives the Rust enum directly,
    /// so a rename of the serde spelling would otherwise only break the CLI.
    #[tokio::test]
    async fn an_explicit_fresh_mode_is_accepted() {
        let server = TestServer::start().await;
        let task_id = stuck_gate_task(&server).await;

        let response = server
            .post(
                &format!("/tasks/{task_id}/retry"),
                json!({ "mode": "fresh" }),
            )
            .await;
        assert_eq!(response.status(), 202, "body: {}", response.json());
        let outcome = response.json();
        assert_eq!(outcome["resumed"], false);
        assert_eq!(outcome["fresh_reason"], "a fresh start was asked for");
    }

    /// #92: `--resume` against a task whose stage has nothing resumable is
    /// refused, rather than quietly doing the other thing. The task stays
    /// stuck, so the operator can decide.
    #[tokio::test]
    async fn retrying_with_resume_when_nothing_can_be_resumed_is_409() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;
        crate::db::tasks::mark_stuck(server.pool(), &task_id, "stage 'chatting': it broke")
            .await
            .unwrap();

        let response = server
            .post(
                &format!("/tasks/{task_id}/retry"),
                json!({ "mode": "resume" }),
            )
            .await;
        assert_eq!(response.status(), 409, "body: {}", response.json());

        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["status"], "stuck");
    }

    /// A `mode` the daemon doesn't know is a bad request, not a silent
    /// fall back to `auto` — a misspelled `--resume` must not look like it
    /// worked. (The absent-`mode` default is covered by
    /// `retrying_a_stuck_task_is_202`, which posts `{}`.)
    #[tokio::test]
    async fn an_unknown_retry_mode_is_rejected_rather_than_treated_as_auto() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;
        crate::db::tasks::mark_stuck(server.pool(), &task_id, "stage 'chatting': it broke")
            .await
            .unwrap();

        let response = server
            .post(
                &format!("/tasks/{task_id}/retry"),
                json!({ "mode": "sideways" }),
            )
            .await;
        let status = response.status();
        assert!(
            (400..500).contains(&status),
            "a misspelled mode must not silently fall back: {status}"
        );
    }

    #[tokio::test]
    async fn get_task_includes_the_stuck_reason() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;
        crate::db::tasks::mark_stuck(server.pool(), &task_id, "stage 'chatting': it broke")
            .await
            .unwrap();

        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["status"], "stuck");
        assert_eq!(detail["stuck_reason"], "stage 'chatting': it broke");
    }

    /// Mirrors `cancelled_tasks_are_filterable_by_status`: `--status stuck`
    /// needs no DB-layer change either, but nothing pinned the round trip
    /// for it before now (#61).
    #[tokio::test]
    async fn stuck_tasks_are_filterable_by_status() {
        let server = TestServer::start().await;
        let task_id = stuck_gate_task(&server).await;

        let listed: Value = server.get("/tasks?status=stuck").await.json();
        let ids: Vec<&str> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![task_id.as_str()]);

        let open: Value = server.get("/tasks?status=open").await.json();
        assert!(open.as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sending_a_message_to_a_stuck_task_only_records() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;
        crate::db::tasks::mark_stuck(server.pool(), &task_id, "stage 'chatting': it broke")
            .await
            .unwrap();

        let response = server
            .post(
                &format!("/tasks/{task_id}/messages"),
                json!({ "text": "hello?" }),
            )
            .await;
        assert_eq!(response.status(), 202);
        assert_eq!(response.json()["action"], "recorded");
    }

    // ---- workflow_file_status (issue #88) ----

    /// `GET /tasks/{id}`'s `workflow_file_status` walks unchanged -> changed
    /// -> missing as the recorded workflow file is edited and then deleted
    /// on disk (issue #88), for a task running an explicit workflow file.
    #[tokio::test]
    async fn get_task_workflow_file_status_tracks_edits_and_deletion() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let file_dir = server.temp_dir();
        let workflow_path = file_dir.join("mine.yaml");
        std::fs::copy(server.builtin_workflow_path("chat"), &workflow_path).unwrap();
        let project_id = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_file": workflow_path.to_str().unwrap(),
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await
            .json();
        let task_id = task["id"].as_str().unwrap().to_string();

        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["workflow_file_status"], "unchanged");
        let workflow_path = detail["workflow_path"]
            .as_str()
            .expect("the task has a recorded workflow_path")
            .to_string();

        // Editing the file on disk (without touching the task's recorded
        // hash) must flip status to "changed", not silently stay
        // "unchanged" or fail the request.
        let original = std::fs::read_to_string(&workflow_path).unwrap();
        std::fs::write(&workflow_path, format!("{original}\n# edited\n")).unwrap();
        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["workflow_file_status"], "changed");

        // Deleting it must report "missing", not error the whole request
        // (any read error collapses to "missing" per the doc comment on
        // `workflow_file_status`).
        std::fs::remove_file(&workflow_path).unwrap();
        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["workflow_file_status"], "missing");
    }

    /// The same walk for a built-in task (#129): `workflow_path` is a
    /// `builtin:` record, and the status re-hashes the daemon's current copy.
    #[tokio::test]
    async fn get_builtin_task_workflow_file_status_tracks_the_builtin_copy() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;

        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        let recorded = detail["workflow_path"].as_str().unwrap();
        assert!(recorded.starts_with("builtin:chat@"), "{recorded}");
        assert_eq!(detail["workflow_file_status"], "unchanged");

        let file = server.builtin_workflow_path("chat");
        let original = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("{original}\n# edited\n")).unwrap();
        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["workflow_file_status"], "changed");

        std::fs::remove_file(&file).unwrap();
        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert_eq!(detail["workflow_file_status"], "missing");
    }

    /// A built-in that vanished from the daemon's copy is a conflict, not a
    /// server error, for both send and retry.
    #[tokio::test]
    async fn a_vanished_builtin_is_a_conflict_on_send_and_retry() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;
        std::fs::remove_file(server.builtin_workflow_path("chat")).unwrap();
        let send = server
            .post(
                &format!("/tasks/{task_id}/messages"),
                json!({ "text": "hi" }),
            )
            .await;
        assert_eq!(send.status(), 409, "{}", send.json());
        assert!(
            send.json()
                .to_string()
                .contains("is not part of this version"),
            "{}",
            send.json()
        );
        // Retry only reaches the workflow load for a stuck task.
        crate::db::tasks::mark_stuck(server.pool(), &task_id, "stage 'chatting': it broke")
            .await
            .unwrap();
        let retry = server
            .post(&format!("/tasks/{task_id}/retry"), json!({}))
            .await;
        assert_eq!(retry.status(), 409, "{}", retry.json());
        assert!(
            retry
                .json()
                .to_string()
                .contains("is not part of this version"),
            "{}",
            retry.json()
        );
    }

    /// `POST /tasks` with `workflow_file` (#129): an absolute path is
    /// recorded canonically; both or neither field, a relative path and a
    /// missing file are all refused.
    #[tokio::test]
    async fn create_task_with_a_workflow_file() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        let file = server.temp_dir().join("wf.yaml");
        std::fs::copy(server.builtin_workflow_path("chat"), &file).unwrap();
        let file_str = file.to_str().unwrap();

        let response = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_file": file_str,
                    "title": "t",
                    "prompt": "hi",
                }),
            )
            .await;
        assert_eq!(response.status(), 201, "{}", response.json());
        let task = response.json();
        assert_eq!(
            task["workflow_path"],
            std::fs::canonicalize(&file).unwrap().to_str().unwrap()
        );

        for body in [
            json!({"project_id": project_id, "workflow_def": "chat", "workflow_file": file_str,
                   "title": "t", "prompt": "hi"}),
            json!({"project_id": project_id, "title": "t", "prompt": "hi"}),
            json!({"project_id": project_id, "workflow_file": "rel/wf.yaml",
                   "title": "t", "prompt": "hi"}),
        ] {
            let response = server.post("/tasks", body).await;
            assert_eq!(response.status(), 400, "{}", response.json());
        }
        let both = server
            .post(
                "/tasks",
                json!({"project_id": project_id, "title": "t", "prompt": "hi"}),
            )
            .await;
        assert!(
            both.json()["error"]
                .as_str()
                .unwrap()
                .contains("pass exactly one of workflow_def and workflow_file")
        );

        let missing = server.temp_dir().join("nope.yaml");
        let response = server
            .post(
                "/tasks",
                json!({"project_id": project_id, "workflow_file": missing.to_str().unwrap(),
                       "title": "t", "prompt": "hi"}),
            )
            .await;
        assert_eq!(response.status(), 500);
        assert!(
            response.json()["error"]
                .as_str()
                .unwrap()
                .contains(missing.to_str().unwrap())
        );
    }

    /// A legacy task with no recorded `workflow_path` (predating issue #88)
    /// reports `workflow_file_status: null` rather than a bogus status.
    #[tokio::test]
    async fn get_task_workflow_file_status_is_null_without_a_recorded_path() {
        let server = TestServer::start().await;
        let task_id = chat_task(&server).await;

        // Simulate a legacy row: clear the columns issue #88 added.
        sqlx::query("UPDATE tasks SET workflow_path = NULL, workflow_sha256 = NULL WHERE id = ?")
            .bind(&task_id)
            .execute(server.pool())
            .await
            .unwrap();

        let detail: Value = server.get(&format!("/tasks/{task_id}")).await.json();
        assert!(detail["workflow_file_status"].is_null());
    }

    // ---- parallel groups (#257, PG1-7) ----

    const PANEL_YAML: &str = "name: panel-flow\nworktree: true\nroles:\n  reviewer:\n    cli: claude\n    model: opus\n    \
        read_only: true\n    disallowed_tools: [edit, write, notebook_edit]\nstages:\n  hold:\n    kind: human_gate\n    on: { resumed: panel }\n  panel:\n    \
        kind: parallel\n    branches:\n      two: { kind: agent_turn, role: reviewer }\n      \
        one: { kind: agent_turn, role: reviewer }\n    on: { done: finished }\n  finished:\n    kind: terminal\n";

    async fn panel_task(server: &TestServer, project_id: &str) -> String {
        let repo = server.temp_dir().join("repo");
        if !repo.exists() {
            repo_in(server);
        }
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "panel-flow",
                    "title": "panel",
                    "prompt": "hello",
                    "config": { "cwd": repo.to_string_lossy() },
                }),
            )
            .await
            .json();
        task["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{task}"))
            .to_string()
    }

    async fn set_state(
        server: &TestServer,
        task_id: &str,
        stage: &str,
        kind: Option<&str>,
        payload: Value,
    ) {
        sqlx::query(
            "UPDATE workflow_state SET current_stage = ?, stage_kind = ?, payload = ? WHERE task_id = ?",
        )
        .bind(stage)
        .bind(kind)
        .bind(payload.to_string())
        .bind(task_id)
        .execute(server.pool())
        .await
        .unwrap();
    }

    fn group_payload(stage: &str, branches: Value) -> Value {
        json!({"parallel": {"stage": stage, "entry": 2, "branches": branches}})
    }

    fn mixed_branches() -> Value {
        json!({
            "zzz_extra": {"state": "failed", "reason": "boom", "resumable": true,
                          "started_at": "garbage", "ended_at": "2026-10-09T12:03:00Z"},
            "one": {"state": "done", "result": "clean",
                    "started_at": "2026-10-09T12:00:00Z", "ended_at": "2026-10-09T12:02:00Z"},
            "two": {"state": "running", "started_at": "2026-10-09T12:00:00Z"},
            "bare": "just a string",
        })
    }

    async fn detail_branches(server: &TestServer, id: &str) -> Value {
        let response = server.get(&format!("/tasks/{id}")).await;
        assert_eq!(response.status(), 200);
        let detail: Value = response.json();
        detail["workflow_state"]["branches"].clone()
    }

    #[tokio::test]
    async fn get_task_lists_a_groups_branches_in_declaration_order() {
        let server = TestServer::start().await;
        server.write_workflow("panel-flow", PANEL_YAML);
        let project_id = create_project(&server).await;
        let id = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &id,
            "panel",
            Some("parallel"),
            group_payload("panel", mixed_branches()),
        )
        .await;

        let branches = detail_branches(&server, &id).await;
        let names: Vec<&str> = branches
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["two", "one", "bare", "zzz_extra"]);
        assert_eq!(
            branches[0],
            json!({"name": "two", "kind": "agent_turn", "state": "running", "result": null,
                   "reason": null, "entry": 2, "started_at": "2026-10-09T12:00:00Z",
                   "ended_at": null})
        );
        assert_eq!(
            branches[1],
            json!({"name": "one", "kind": "agent_turn", "state": "done", "result": "clean",
                   "reason": null, "entry": 2, "started_at": "2026-10-09T12:00:00Z",
                   "ended_at": "2026-10-09T12:02:00Z"})
        );
        // A non-object slot reads as unknown.
        assert_eq!(branches[2]["state"], "unknown");
        assert_eq!(branches[2]["kind"], Value::Null);
        // An undeclared name has no kind; an unparsable stamp is null.
        assert_eq!(
            branches[3],
            json!({"name": "zzz_extra", "kind": null, "state": "failed", "result": null,
                   "reason": "boom", "entry": 2, "started_at": null,
                   "ended_at": "2026-10-09T12:03:00Z"})
        );
    }

    #[tokio::test]
    async fn get_task_has_no_branches_outside_a_current_group() {
        let server = TestServer::start().await;
        server.write_workflow("panel-flow", PANEL_YAML);
        let project_id = create_project(&server).await;
        let one = json!({"two": {"state": "running"}});

        let no_block = panel_task(&server, &project_id).await;
        assert_eq!(detail_branches(&server, &no_block).await, json!([]));

        let stale = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &stale,
            "panel",
            Some("parallel"),
            group_payload("other", one.clone()),
        )
        .await;
        assert_eq!(detail_branches(&server, &stale).await, json!([]));

        let not_parallel = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &not_parallel,
            "panel",
            Some("agent_turn"),
            group_payload("panel", one.clone()),
        )
        .await;
        assert_eq!(detail_branches(&server, &not_parallel).await, json!([]));

        let null_kind = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &null_kind,
            "panel",
            None,
            group_payload("panel", one.clone()),
        )
        .await;
        assert_eq!(detail_branches(&server, &null_kind).await, json!([]));

        let not_object = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &not_object,
            "panel",
            Some("parallel"),
            group_payload("panel", json!([1])),
        )
        .await;
        assert_eq!(detail_branches(&server, &not_object).await, json!([]));

        let empty = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &empty,
            "panel",
            Some("parallel"),
            group_payload("panel", json!({})),
        )
        .await;
        assert_eq!(detail_branches(&server, &empty).await, json!([]));
    }

    #[tokio::test]
    async fn get_task_still_answers_when_the_workflow_cannot_be_loaded() {
        let server = TestServer::start().await;
        server.write_workflow("panel-flow", PANEL_YAML);
        let project_id = create_project(&server).await;
        let id = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &id,
            "panel",
            Some("parallel"),
            group_payload("panel", mixed_branches()),
        )
        .await;
        std::fs::remove_file(server.builtin_workflow_path("panel-flow")).unwrap();

        let branches = detail_branches(&server, &id).await;
        let names: Vec<&str> = branches
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["bare", "one", "two", "zzz_extra"]);
        assert!(
            branches
                .as_array()
                .unwrap()
                .iter()
                .all(|b| b["kind"].is_null())
        );
    }

    #[tokio::test]
    async fn list_reports_branch_progress_in_agreement_with_the_detail() {
        let server = TestServer::start().await;
        server.write_workflow("panel-flow", PANEL_YAML);
        let project_id = create_project(&server).await;
        let in_group = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &in_group,
            "panel",
            Some("parallel"),
            group_payload("panel", mixed_branches()),
        )
        .await;
        let no_block = panel_task(&server, &project_id).await;
        let stale = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &stale,
            "panel",
            Some("parallel"),
            group_payload("other", mixed_branches()),
        )
        .await;
        let empty = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &empty,
            "panel",
            Some("parallel"),
            group_payload("panel", json!({})),
        )
        .await;
        let not_parallel = panel_task(&server, &project_id).await;
        set_state(
            &server,
            &not_parallel,
            "panel",
            Some("agent_turn"),
            group_payload("panel", mixed_branches()),
        )
        .await;

        let listed: Value = server.get("/tasks").await.json();
        let progress = |id: &str| {
            listed
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == id)
                .unwrap()["branch_progress"]
                .clone()
        };
        // Four slots: running, done, failed and a non-object that counts as
        // settled, like the detail's `unknown`.
        assert_eq!(progress(&in_group), json!({"settled": 3, "total": 4}));
        let detail_branches = detail_branches(&server, &in_group).await;
        let settled = detail_branches
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["state"] != "running")
            .count();
        assert_eq!(detail_branches.as_array().unwrap().len(), 4);
        assert_eq!(settled, 3);
        for id in [&no_block, &stale, &empty, &not_parallel] {
            assert_eq!(progress(id), Value::Null, "{id}");
        }
    }

    // ---- #175: waiting_on_human and verdict markers ----

    #[tokio::test]
    async fn list_reports_waiting_on_human_only_for_an_open_task_at_a_gate() {
        let server = TestServer::start().await;
        seed_gate_only(&server);
        let project_id = create_project(&server).await;
        let at_gate = make_task(&server, &project_id, "gate").await;
        let at_poll = make_task(&server, &project_id, "poll").await;
        let stuck = make_task(&server, &project_id, "stuck").await;
        let unknown = make_task(&server, &project_id, "null kind").await;
        let no_row = make_task(&server, &project_id, "no row").await;

        let pool = server.pool().clone();
        sqlx::query("UPDATE workflow_state SET stage_kind = 'poll' WHERE task_id = ?")
            .bind(&at_poll)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE tasks SET status = 'stuck', stuck_reason = 'x' WHERE id = ?")
            .bind(&stuck)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE workflow_state SET stage_kind = NULL WHERE task_id = ?")
            .bind(&unknown)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM workflow_state WHERE task_id = ?")
            .bind(&no_row)
            .execute(&pool)
            .await
            .unwrap();

        let listed: Value = server.get("/tasks").await.json();
        let waiting = |id: &str| {
            listed
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == id)
                .unwrap()["waiting_on_human"]
                .clone()
        };
        assert_eq!(waiting(&at_gate), json!(true));
        assert_eq!(waiting(&at_poll), json!(false));
        assert_eq!(waiting(&stuck), json!(false));
        assert_eq!(waiting(&unknown), json!(false));
        assert_eq!(waiting(&no_row), json!(false));
    }

    /// Two gates with different markers, one without any, and a stage that
    /// is no gate. A task starts at `gate`.
    const MARKER_GATES: &str = r#"
name: marker-gate
stages:
  gate:
    kind: human_gate
    capture: text
    markers:
      - line: "choco: changes"
        then: changes_requested
      - line: "choco: accept"
        then: approved
    on: { approved: done, changes_requested: done }
  ship:
    kind: human_gate
    markers:
      - line: "choco: ship"
        then: shipped
    on: { shipped: note }
  note:
    kind: human_gate
    capture: text
    on: { resumed: done }
  done:
    kind: terminal
"#;

    fn seed_marker_gate(server: &TestServer) {
        server.write_workflow("marker-gate", MARKER_GATES);
    }

    #[tokio::test]
    async fn get_task_reports_the_current_gates_markers_or_null_when_it_cannot_tell() {
        let log = crate::test_support::LogBuf::default();
        let _capture = log.capture();
        let server = TestServer::start().await;
        let dir = server.temp_dir().join("flows");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("gates.yaml");
        std::fs::write(&file, MARKER_GATES).unwrap();
        let project_id = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id, "workflow_file": file.to_str().unwrap(),
                    "title": "t", "prompt": "hello",
                }),
            )
            .await
            .json();
        let id = task["id"].as_str().unwrap().to_string();
        let recorded = task["workflow_path"].as_str().unwrap().to_string();
        let markers = async || {
            let response = server.get(&format!("/tasks/{id}")).await;
            assert_eq!(response.status(), 200, "{}", response.json());
            let detail = response.json();
            let field = detail.as_object().unwrap().get("gate_markers");
            field.expect("gate_markers is always present").clone()
        };
        let move_to = async |stage: &str| {
            sqlx::query("UPDATE workflow_state SET current_stage = ? WHERE task_id = ?")
                .bind(stage)
                .bind(&id)
                .execute(server.pool())
                .await
                .unwrap();
        };

        assert_eq!(markers().await, json!(["choco: changes", "choco: accept"]));
        move_to("ship").await;
        assert_eq!(markers().await, json!(["choco: ship"]));
        move_to("done").await;
        assert_eq!(markers().await, Value::Null);
        let listed: Value = server.get("/tasks").await.json();
        assert!(!listed[0].as_object().unwrap().contains_key("gate_markers"));

        // A stage the definition doesn't have, then every way of losing the
        // definition under a gate that reads as having no markers.
        let unavailable = async |stage: &str, because: &str| {
            let before = log.text().len();
            assert_eq!(markers().await, Value::Null, "{because}");
            let text = log.text()[before..].to_string();
            let line = text
                .lines()
                .find(|l| l.contains("reporting gate_markers as null"))
                .unwrap_or_else(|| panic!("no diagnostic: {text}"));
            for want in [id.as_str(), stage, recorded.as_str(), because] {
                assert!(line.contains(want), "{want:?} not in {line}");
            }
        };
        move_to("gone").await;
        unavailable("gone", "no longer defines the task's current stage").await;
        move_to("note").await;
        assert_eq!(markers().await, json!([]));
        std::fs::write(&file, "name: marker-gate\nstages: [\n").unwrap();
        unavailable("note", "failed to parse").await;
        std::fs::remove_file(&file).unwrap();
        unavailable("note", "recorded workflow file is missing").await;
        std::fs::write(&file, MARKER_GATES).unwrap();
        assert_eq!(markers().await, json!([]));
        std::fs::remove_dir_all(&dir).unwrap();
        unavailable("note", "recorded workflow file is missing").await;

        sqlx::query("DELETE FROM workflow_state WHERE task_id = ?")
            .bind(&id)
            .execute(server.pool())
            .await
            .unwrap();
        assert_eq!(markers().await, Value::Null);
    }

    async fn make_marker_task(server: &TestServer, project_id: &str) -> String {
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "marker-gate",
                    "title": "t",
                    "prompt": "hello",
                }),
            )
            .await
            .json();
        task["id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn a_reply_with_a_marker_is_accepted_and_one_without_is_a_400() {
        let server = TestServer::start().await;
        seed_marker_gate(&server);
        let project_id = create_project(&server).await;
        let send = async |id: &str, text: &str| {
            let path = format!("/tasks/{id}/messages");
            server.post(&path, json!({ "text": text })).await
        };
        let events = async |id: &str| -> Vec<Value> {
            let page: Value = server.get(&format!("/tasks/{id}/events")).await.json();
            page["events"].as_array().unwrap().clone()
        };

        // Both edges lead to `done`: the recorded outcome tells them apart.
        for (marker, outcome) in [
            ("choco: accept", "approved"),
            ("choco: changes", "changes_requested"),
        ] {
            let id = make_marker_task(&server, &project_id).await;
            let reply = format!("Read the whole change.\n{marker}\nOne note: keep the name.");
            let response = send(&id, &reply).await;
            assert_eq!(response.status(), 202, "{}", response.json());
            let task: Value = server.get(&format!("/tasks/{id}")).await.json();
            let state = &task["workflow_state"];
            assert_eq!(state["current_stage"], "done");
            assert_eq!(
                state["payload"]["arrival"],
                json!({ "from": "gate", "outcome": outcome })
            );
            assert_eq!(
                state["payload"]["stages"]["gate"],
                "Read the whole change.\nOne note: keep the name."
            );
            let results: Vec<Value> = events(&id)
                .await
                .into_iter()
                .filter(|e| e["event_type"] == "stage_result")
                .collect();
            assert_eq!(results.len(), 1, "{results:?}");
            assert_eq!(results[0]["payload"]["outcome"], outcome);
        }

        let refused = make_marker_task(&server, &project_id).await;
        let before: Value = server.get(&format!("/tasks/{refused}")).await.json();
        let history = events(&refused).await;
        for (text, want) in [
            (
                "ok",
                "put choco: changes or choco: accept alone on its own line",
            ),
            (
                "choco: accept\nchoco: changes",
                "your reply has both choco: changes and choco: accept; keep one. Nothing was sent.",
            ),
        ] {
            let response = send(&refused, text).await;
            assert_eq!(response.status(), 400, "{text:?}: {}", response.json());
            let error = response.json()["error"].as_str().unwrap().to_string();
            assert!(error.contains(want), "{error}");
            assert!(error.contains("Nothing was sent."), "{error}");
            let after: Value = server.get(&format!("/tasks/{refused}")).await.json();
            assert_eq!(after["workflow_state"], before["workflow_state"]);
            assert_eq!(after["workflow_state"]["current_stage"], "gate");
            assert_eq!(events(&refused).await, history);
        }
    }

    // ---- #166: an unknown `cli:` is rejected ----

    #[tokio::test]
    async fn create_task_with_an_unknown_cli_in_its_config_is_400_and_creates_nothing() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        let response = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "chat",
                    "title": "t",
                    "prompt": "hi",
                    "config": { "cwd": ".", "roles": { "coder": { "cli": "nope" } } },
                }),
            )
            .await;
        assert_eq!(response.status(), 400, "{}", response.json());
        let error = response.json()["error"].as_str().unwrap().to_string();
        assert!(
            error.contains("'nope'") && error.contains("known CLIs: claude"),
            "{error}"
        );
        let listed = server.get(&format!("/tasks?project_id={project_id}")).await;
        assert_eq!(listed.json().as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn create_task_from_a_workflow_file_with_an_unknown_cli_is_400() {
        let server = TestServer::start().await;
        let project_id = create_project(&server).await;
        let file = server.temp_dir().join("bad.yaml");
        std::fs::write(&file, super::tests_support_bad_cli_yaml()).unwrap();
        let response = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_file": file.to_str().unwrap(),
                    "title": "t",
                    "prompt": "hi",
                }),
            )
            .await;
        assert_eq!(response.status(), 400, "{}", response.json());
        assert_eq!(
            response.json()["error"],
            "role 'chat' uses cli 'cluade', which this daemon doesn't know; known CLIs: claude"
        );
    }

    #[tokio::test]
    async fn patch_task_config_with_an_unknown_cli_is_400_and_leaves_the_config_alone() {
        let server = TestServer::start().await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        let task_id = create_two_role_task(&server, &project_id).await;
        let before = server.get(&format!("/tasks/{task_id}")).await.json()["config"].clone();

        let response = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": { "coder": { "cli": "nope" } } } }),
            )
            .await;
        assert_eq!(response.status(), 400, "{}", response.json());
        let error = response.json()["error"].as_str().unwrap().to_string();
        assert!(
            error.contains("'nope'") && error.contains("known CLIs: claude"),
            "{error}"
        );
        let after = server.get(&format!("/tasks/{task_id}")).await.json()["config"].clone();
        assert_eq!(before, after);

        // A non-string `cli` still falls through, as it always has.
        let response = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": { "coder": { "cli": 1 } } } }),
            )
            .await;
        assert_eq!(response.status(), 200, "{}", response.json());
        assert_eq!(response.json()["config"]["roles"]["coder"]["cli"], 1);
    }

    #[tokio::test]
    async fn patch_task_config_moves_a_memory_role_to_omp_and_back_to_claude() {
        let server = TestServer::start_with_omp().await;
        server.write_workflow(
            "memflow",
            "name: memflow\nroles:\n  coder:\n    cli: claude\n    model: sonnet\n    memory: true\nstages:\n  coding:\n    kind: agent_turn\n    role: coder\n    on: {}\n",
        );
        let project_id = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "memflow",
                    "title": "t",
                    "prompt": "hello",
                    "config": { "cwd": "." },
                }),
            )
            .await
            .json();
        let task_id = task["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{task}"))
            .to_string();

        // One workflow file with a memory role runs on either CLI (#222).
        let response = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": { "coder": { "cli": "omp" } } } }),
            )
            .await;
        assert_eq!(response.status(), 200, "{}", response.json());
        assert_eq!(response.json()["config"]["roles"]["coder"]["cli"], "omp");

        // Claude with memory, a role the workflow doesn't define, and a
        // body that sets no cli at all are all fine.
        for config in [
            json!({ "roles": { "coder": { "cli": "claude" } } }),
            json!({ "roles": { "nobody": { "cli": "omp" } } }),
            json!({ "roles": { "coder": { "model": "opus" } } }),
        ] {
            let response = server
                .patch(&format!("/tasks/{task_id}"), json!({ "config": config }))
                .await;
            assert_eq!(response.status(), 200, "{config}: {}", response.json());
        }

        // A task that doesn't exist is a 404, not a skipped check.
        let response = server
            .patch(
                "/tasks/no-such-task",
                json!({ "config": { "roles": { "coder": { "cli": "omp" } } } }),
            )
            .await;
        assert_eq!(response.status(), 404, "{}", response.json());
        assert_eq!(response.json()["error"], "no such task 'no-such-task'");

        // A workflow that no longer loads skips the check (the turn-start
        // one still fails closed), rather than blocking every config change.
        std::fs::remove_file(server.builtin_workflow_path("memflow")).unwrap();
        let response = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": { "coder": { "cli": "omp" } } } }),
            )
            .await;
        assert_eq!(response.status(), 200, "{}", response.json());
    }

    // ---- #336: a Claude role's level suffix is checked ----

    const LEVEL_FLOW: &str = "name: lvlflow\nroles:\n  coder:\n    cli: omp\n    model: \"p/m:minimal\"\n  reviewer:\n    cli: claude\n    model: sonnet\nstages:\n  coding:\n    kind: human_gate\n    on: { resumed: done }\n  done:\n    kind: terminal\n";

    async fn create_level_task(server: &TestServer, project_id: &str) -> String {
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "lvlflow",
                    "title": "t",
                    "prompt": "hello",
                    "config": { "cwd": "." },
                }),
            )
            .await
            .json();
        task["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{task}"))
            .to_string()
    }

    #[tokio::test]
    async fn create_with_an_omp_only_level_on_a_claude_role_is_400_and_creates_nothing() {
        let server = TestServer::start_with_omp().await;
        server.write_workflow("lvlflow", LEVEL_FLOW);
        let project_id = create_project(&server).await;
        let response = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "lvlflow",
                    "title": "t",
                    "prompt": "hello",
                    "config": { "cwd": ".", "roles": { "reviewer": { "model": "claude-opus-5-5:minimal" } } },
                }),
            )
            .await;
        assert_eq!(response.status(), 400, "{}", response.json());
        let error = response.json()["error"].as_str().unwrap().to_string();
        assert!(
            error.contains("`reviewer`") && error.contains(":minimal"),
            "{error}"
        );
        assert!(error.contains("low, medium, high, xhigh, max"), "{error}");
        assert!(!error.contains("coder"), "{error}");
        let listed = server.get(&format!("/tasks?project_id={project_id}")).await;
        assert_eq!(listed.json().as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn patch_task_config_checks_a_model_only_patch_and_the_merged_config() {
        let server = TestServer::start_with_omp().await;
        server.write_workflow("lvlflow", LEVEL_FLOW);
        let project_id = create_project(&server).await;
        let task_id = create_level_task(&server, &project_id).await;
        let config_of =
            || async { server.get(&format!("/tasks/{task_id}")).await.json()["config"].clone() };
        let before = config_of().await;

        // A model-only patch with a bad level.
        let response = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": { "reviewer": { "model": "claude-opus-5-5:hihg" } } } }),
            )
            .await;
        assert_eq!(response.status(), 400, "{}", response.json());
        let error = response.json()["error"].as_str().unwrap().to_string();
        assert!(
            error.contains("`reviewer`") && error.contains(":hihg"),
            "{error}"
        );
        assert_eq!(config_of().await, before);

        // Only `cli: claude` over the workflow's omp-only `p/m:minimal`.
        let response = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": { "coder": { "cli": "claude" } } } }),
            )
            .await;
        assert_eq!(response.status(), 400, "{}", response.json());
        assert!(
            response.json()["error"]
                .as_str()
                .unwrap()
                .contains("`coder`")
        );
        assert_eq!(config_of().await, before);

        // The model comes from the task's own stored config, the cli from the
        // patch: only the merged config shows the pair.
        let merged_task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "lvlflow",
                    "title": "t2",
                    "prompt": "hello",
                    "config": { "cwd": ".", "roles": { "reviewer": { "cli": "omp", "model": "p/m:minimal" } } },
                }),
            )
            .await
            .json();
        let merged_id = merged_task["id"].as_str().unwrap().to_string();
        let stored = server.get(&format!("/tasks/{merged_id}")).await.json()["config"].clone();
        let response = server
            .patch(
                &format!("/tasks/{merged_id}"),
                json!({ "config": { "roles": { "reviewer": { "cli": "claude" } } } }),
            )
            .await;
        assert_eq!(response.status(), 400, "{}", response.json());
        assert!(
            response.json()["error"]
                .as_str()
                .unwrap()
                .contains("`reviewer`")
        );
        assert_eq!(
            server.get(&format!("/tasks/{merged_id}")).await.json()["config"],
            stored
        );

        // A valid level, and a null-delete, are accepted.
        for config in [
            json!({ "roles": { "reviewer": { "model": "claude-opus-5-5:xhigh" } } }),
            json!({ "roles": { "reviewer": { "model": null } } }),
        ] {
            let response = server
                .patch(&format!("/tasks/{task_id}"), json!({ "config": config }))
                .await;
            assert_eq!(response.status(), 200, "{config}: {}", response.json());
        }

        // A role the patch doesn't touch is not checked, even holding a bad level.
        sqlx::query("UPDATE tasks SET config = ? WHERE id = ?")
            .bind(
                json!({"cwd": ".", "roles": {"coder": {"cli": "claude", "model": "x:auto"}}})
                    .to_string(),
            )
            .bind(&task_id)
            .execute(server.pool())
            .await
            .unwrap();
        let response = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": { "reviewer": { "model": "claude-opus-5-5:low" } } } }),
            )
            .await;
        assert_eq!(response.status(), 200, "{}", response.json());
    }

    /// Deleting a task-layer model can re-expose a bad pair from the workflow.
    #[tokio::test]
    async fn patch_task_config_checks_a_null_delete_of_a_role_model() {
        let server = TestServer::start_with_omp().await;
        server.write_workflow("lvlflow", LEVEL_FLOW);
        let project_id = create_project(&server).await;
        let task_id = create_level_task(&server, &project_id).await;
        sqlx::query("UPDATE tasks SET config = ? WHERE id = ?")
            .bind(
                json!({"cwd": ".", "roles": {"coder": {"cli": "claude", "model": "claude-opus-5-5"}}})
                    .to_string(),
            )
            .bind(&task_id)
            .execute(server.pool())
            .await
            .unwrap();
        let response = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": { "coder": { "model": null } } } }),
            )
            .await;
        assert_eq!(response.status(), 400, "{}", response.json());
        assert!(
            response.json()["error"]
                .as_str()
                .unwrap()
                .contains("`coder`")
        );
    }

    #[tokio::test]
    async fn patch_task_config_checks_every_patch_that_drops_a_role_override() {
        let dir = std::env::temp_dir().join(format!("choco-gc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.yaml");
        let server = TestServer::start_with_global_config(config_path.clone()).await;
        server.write_workflow(
            "dropflow",
            "name: dropflow\nroles:\n  coder:\n    cli: claude\n  reviewer:\n    cli: claude\n    model: sonnet\nstages:\n  coding:\n    kind: human_gate\n    on: { resumed: done }\n  done:\n    kind: terminal\n",
        );
        let project_id = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "dropflow",
                    "title": "t",
                    "prompt": "hello",
                    "config": { "cwd": ".", "roles": { "coder": { "model": "claude-opus-5-5" } } },
                }),
            )
            .await
            .json();
        let task_id = task["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{task}"))
            .to_string();
        // Edited after create: the fallback the override was hiding is bad.
        std::fs::write(
            &config_path,
            "roles:\n  coder:\n    model: claude-sonnet-5-5:auto\n",
        )
        .unwrap();
        let stored = crate::db::tasks::get(server.pool(), &task_id)
            .await
            .unwrap()
            .unwrap()
            .config;
        for patch in [
            json!({"roles": {"coder": null}}),
            json!({"roles": null}),
            json!({"roles": {"coder": {"model": 7}}}),
            json!({"roles": {"coder": "gone"}}),
        ] {
            let response = server
                .patch(&format!("/tasks/{task_id}"), json!({ "config": patch }))
                .await;
            assert_eq!(response.status(), 400, "{patch}: {}", response.json());
            assert!(
                response.json()["error"]
                    .as_str()
                    .unwrap()
                    .contains("`coder`"),
                "{patch}: {}",
                response.json()
            );
            let after = crate::db::tasks::get(server.pool(), &task_id)
                .await
                .unwrap()
                .unwrap()
                .config;
            assert_eq!(after, stored, "{patch}");
        }
        // A patch that leaves the override in place is still accepted.
        let response = server
            .patch(
                &format!("/tasks/{task_id}"),
                json!({ "config": { "roles": { "coder": { "model": "claude-opus-5-5:low" } } } }),
            )
            .await;
        assert_eq!(response.status(), 200, "{}", response.json());
    }

    #[tokio::test]
    async fn a_chat_message_for_a_session_on_an_unknown_adapter_is_409() {
        let server = TestServer::start_with_adapter_binary("fake_claude_oneshot.py").await;
        server.seed_chat_workflow();
        let project_id = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "chat",
                    "title": "t",
                    "prompt": "hello",
                    "config": { "cwd": "." },
                }),
            )
            .await
            .json();
        let task_id = task["id"].as_str().unwrap().to_string();
        sqlx::query("UPDATE sessions SET cli_adapter = 'ghost' WHERE task_id = ?")
            .bind(&task_id)
            .execute(server.pool())
            .await
            .unwrap();
        // The one-shot fixture exits on its own; once its slot is gone the
        // message takes the resume path and meets the unknown adapter.
        let body = crate::test_support::wait_until(
            &format!("a 409 for a message to task {task_id}"),
            || async {
                let response = server
                    .post(
                        &format!("/tasks/{task_id}/messages"),
                        json!({ "text": "hi" }),
                    )
                    .await;
                if response.status() == 409 {
                    Ok(response.json())
                } else {
                    Err(format!("{}: {}", response.status(), response.json()))
                }
            },
        )
        .await;
        assert_eq!(
            body["error"],
            "role 'chat' uses cli 'ghost', which this daemon doesn't know; known CLIs: claude"
        );
    }

    #[tokio::test]
    async fn a_cli_that_slips_in_after_startup_is_400_at_create_and_409_at_retry() {
        let dir = std::env::temp_dir().join(format!("choco-gc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.yaml");
        let server = TestServer::start_with_global_config(config_path.clone()).await;
        // No `cli:` on the role, so the global config's value is the one used.
        server.write_workflow(
            "nocli",
            "name: nocli\nroles:\n  chat:\n    model: sonnet\nstages:\n  chatting:\n    kind: agent_turn\n    role: chat\n    on: {}\n",
        );
        // Written after the engine was built, so no start-time check saw it.
        std::fs::write(&config_path, "roles:\n  chat:\n    cli: bogus\n").unwrap();
        let project_id = create_project(&server).await;
        let response = server
            .post(
                "/tasks",
                json!({
                    "project_id": project_id,
                    "workflow_def": "nocli",
                    "title": "t",
                    "prompt": "hello",
                    "config": { "cwd": "." },
                }),
            )
            .await;
        assert_eq!(response.status(), 400, "{}", response.json());
        let error = response.json()["error"].as_str().unwrap().to_string();
        assert!(error.contains("'bogus'"), "{error}");
        assert!(error.contains("known CLIs: claude"), "{error}");
        let list = server
            .get(&format!("/tasks?project_id={project_id}"))
            .await
            .json();
        let tasks = list.as_array().unwrap();
        assert_eq!(tasks.len(), 1, "{list}");
        assert_eq!(tasks[0]["status"], "stuck");
        let task_id = tasks[0]["id"].as_str().unwrap().to_string();

        let response = server
            .post(&format!("/tasks/{task_id}/retry"), json!({}))
            .await;
        assert_eq!(response.status(), 409, "{}", response.json());
        assert!(
            response.json()["error"]
                .as_str()
                .unwrap()
                .contains("known CLIs: claude"),
            "{}",
            response.json()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `choco task list --search` filters the full list client-side, so an
    /// absent `limit` must never be capped.
    #[tokio::test]
    async fn list_without_limit_returns_more_than_the_limit_ceiling() {
        let server = TestServer::start().await;
        let project_id = create_project(&server).await;
        for _ in 0..=super::MAX_LIST_LIMIT {
            crate::db::tasks::create(
                server.pool(),
                crate::db::tasks::NewTask {
                    project_id: &project_id,
                    workflow_def: "chat",
                    title: "t",
                    config: json!({}),
                    workflow_path: None,
                    workflow_sha256: None,
                    base_ref: None,
                    base_commit: None,
                    closes: &[],
                },
            )
            .await
            .unwrap();
        }
        let list: Value = server.get("/tasks").await.json();
        assert_eq!(list.as_array().unwrap().len(), super::MAX_LIST_LIMIT + 1);
    }

    const CONTEXT_FLOW: &str = r#"
name: ctxflow
stages:
  gate:
    kind: human_gate
    capture: text
    markers:
      - line: /again
        then: again
      - line: /approve
        then: approved
    on: { again: gate, approved: finished }
  finished:
    kind: terminal
"#;

    async fn context_get(server: &TestServer, id: &str, query: &str) -> (u16, Value) {
        let response = server.get(&format!("/tasks/{id}/context?{query}")).await;
        (response.status(), response.json())
    }

    fn without_created_at(mut body: Value) -> Value {
        if let Some(result) = body.get_mut("result").and_then(Value::as_object_mut) {
            assert!(result.remove("created_at").is_some_and(|t| t.is_string()));
        }
        body
    }

    /// The whole lookup through the production router, real HTTP and real
    /// storage: a gate answered twice, then every selector shape.
    #[tokio::test]
    async fn the_context_endpoint_serves_recorded_results_and_refuses_everything_else() {
        let server = TestServer::start().await;
        server.write_workflow("ctxflow", CONTEXT_FLOW);
        let project = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({ "project_id": project, "workflow_def": "ctxflow", "title": "Fix the thing",
                        "prompt": "Private brief for the task.", "closes": [369],
                        "config": { "cwd": "." } }),
            )
            .await
            .json();
        let id = task["id"].as_str().unwrap().to_string();
        let correction = "Make exactly these changes.\n\nChange nothing else.";
        for reply in [
            format!("{correction}\n/again"),
            "/approve\nShip it.".to_string(),
        ] {
            let response = server
                .post(&format!("/tasks/{id}/messages"), json!({ "text": reply }))
                .await;
            assert_eq!(response.status(), 202);
        }
        let results = crate::db::events::list_for_task(server.pool(), &id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.event_type == chocofactory_core::models::EventType::StageResult)
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 2);
        let (first, second) = (results[0].id.clone(), results[1].id.clone());
        let before = crate::test_support::dump_tables(server.pool()).await;

        // The task's own facts.
        let (status, body) = context_get(&server, &id, "source=task").await;
        assert_eq!(status, 200);
        assert_eq!(
            body,
            json!({"provenance": "task", "task_id": id, "anchor_id": null,
                   "task": {"title": "Fix the thing", "input_available": true,
                            "input": "Private brief for the task.", "closes": [369]}})
        );
        // The latest and an anchored lookup, as typed bodies.
        let (status, body) = context_get(&server, &id, "source=stage&stage=gate").await;
        assert_eq!(status, 200);
        assert_eq!(
            without_created_at(body),
            json!({"provenance": "stage_result", "task_id": id, "anchor_id": second,
                   "result": {"task_id": id, "result_id": second, "source_stage": "gate",
                              "source_kind": "human_gate", "outcome": "approved",
                              "destination_stage": "finished", "capture_present": true,
                              "capture": "Ship it.", "previous_result_id": first}})
        );
        let (status, body) = context_get(
            &server,
            &id,
            &format!("source=stage&stage=gate&anchor_id={first}"),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body["result"]["result_id"], json!(first));
        assert_eq!(body["result"]["capture"], json!(correction));
        assert_eq!(body["result"]["previous_result_id"], Value::Null);
        assert_eq!(body["anchor_id"], json!(first));
        let (_, body) = context_get(&server, &id, "source=stage&stage=gate&outcome=again").await;
        assert_eq!(body["result"]["result_id"], json!(first));
        // An exact ID, and the same ID bounded by an older anchor.
        let (status, body) =
            context_get(&server, &id, &format!("source=stage&result_id={second}")).await;
        assert_eq!(
            (status, body["result"]["capture"].clone()),
            (200, json!("Ship it."))
        );
        assert_eq!(body["anchor_id"], Value::Null);
        let (status, body) = context_get(
            &server,
            &id,
            &format!("source=stage&result_id={second}&anchor_id={first}"),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(
            body,
            json!({"provenance": "unavailable", "task_id": id, "anchor_id": first,
                   "reason": "not_at_or_before_anchor"})
        );
        // Literal `null` and `7` are ordinary names: nothing recorded under
        // them, not even an error.
        for name in ["null", "7", "nothing"] {
            let (status, body) =
                context_get(&server, &id, &format!("source=stage&stage={name}")).await;
            assert_eq!(status, 200, "{name}");
            assert_eq!(body["reason"], "not_found_in_recorded_history", "{name}");
        }

        // A second task with the same reply history from before results
        // existed: a snapshot, and no result IDs of the first one.
        let legacy = crate::db::tasks::create(
            server.pool(),
            crate::db::tasks::NewTask {
                project_id: &project,
                workflow_def: "ctxflow",
                title: "Old",
                config: json!({}),
                workflow_path: None,
                workflow_sha256: None,
                base_ref: None,
                base_commit: None,
                closes: &[],
            },
        )
        .await
        .unwrap()
        .id;
        crate::db::workflow_state::create(
            server.pool(), &legacy, "gate", "human_gate",
            json!({"task": {"input": "", "title": "Old"}, "stages": {"gate": {"outcome": "approved"}}}),
        )
        .await
        .unwrap();
        let (status, body) = context_get(&server, &legacy, "source=stage&stage=gate").await;
        assert_eq!(status, 200);
        assert_eq!(
            body,
            json!({"provenance": "snapshot", "task_id": legacy, "anchor_id": null,
                   "stage": "gate", "capture_present": true, "capture": {"outcome": "approved"}})
        );
        let (_, body) =
            context_get(&server, &legacy, "source=stage&stage=gate&outcome=approved").await;
        assert_eq!(body["reason"], "unverifiable_snapshot_outcome");
        // Even with no capture for the stage at all, an outcome filter
        // cannot be answered from a legacy task.
        let (status, body) = context_get(
            &server,
            &legacy,
            "source=stage&stage=never_captured&outcome=approved",
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body["provenance"], "unavailable");
        assert_eq!(body["reason"], "unverifiable_snapshot_outcome");
        let (_, body) = context_get(&server, &legacy, "source=task").await;
        assert_eq!(body["task"]["input"], json!(""));
        assert_eq!(body["task"]["input_available"], json!(true));

        // Another task's IDs, as the result or as the anchor, look exactly
        // like IDs that never existed.
        for (query, reason) in [
            ("source=stage&result_id={}", "missing_result"),
            ("source=stage&stage=gate&anchor_id={}", "missing_anchor"),
            ("source=stage&result_id={}&anchor_id={}", "missing_anchor"),
        ] {
            let foreign = query.replace("{}", &first);
            let nowhere = query.replace("{}", "no-such-id");
            let (foreign_status, foreign_body) = context_get(&server, &legacy, &foreign).await;
            let (nowhere_status, nowhere_body) = context_get(&server, &legacy, &nowhere).await;
            assert_eq!((foreign_status, nowhere_status), (404, 404), "{query}");
            assert_eq!(foreign_body["reason"], reason, "{query}");
            assert_eq!(foreign_body["provenance"], "unavailable");
            assert_eq!(
                foreign_body.to_string().replace(&first, "ID"),
                nowhere_body.to_string().replace("no-such-id", "ID"),
                "{query}"
            );
            assert!(!foreign_body.to_string().contains("Make exactly"));
        }

        // Unknown task, and a task that has since been deleted.
        let (status, body) = context_get(&server, "ghost", "source=task").await;
        assert_eq!(status, 404);
        assert!(body["error"].as_str().unwrap().contains("ghost"), "{body}");

        // Every shape of bad query is a 400 with the usual error body.
        for query in [
            "",
            "source=bogus",
            "source=null",
            "source=",
            "source=task&stage=a",
            "source=task&outcome=a",
            "source=task&result_id=r",
            "source=task&anchor_id=r",
            "source=stage",
            "source=stage&stage=a&result_id=r",
            "source=stage&result_id=r&outcome=x",
            "source=stage&outcome=x",
            "source=stage&anchor_id=r",
            "source=stage&stage=",
            "source=stage&stage=%20",
            "source=stage&stage=a&outcome=%20%09",
            "source=stage&stage=a&anchor_id=",
            "source=stage&result_id=%20",
            "source=stage&stage=a&stage=b",
            "source=task&source=task",
            "source=stage&stage[]=a",
            "source=stage&stage=a&bogus=1",
            "source=stage&stage=a&outcome=x&outcome=y",
            "source=stage&result_id=r&anchor_id=a&anchor_id=b",
        ] {
            let (status, body) = context_get(&server, &id, query).await;
            assert_eq!(status, 400, "{query:?}: {body}");
            assert!(body["error"].is_string(), "{query:?}: {body}");
            assert!(body.get("provenance").is_none(), "{query:?}");
        }

        // None of the requests above wrote anything.
        let after = crate::test_support::dump_tables(server.pool()).await;
        let changed: Vec<_> = before
            .iter()
            .zip(&after)
            .filter(|(a, b)| a != b)
            .map(|(a, _)| &a.0)
            .collect();
        assert_eq!(
            changed,
            ["tasks", "workflow_state"],
            "only the legacy task was seeded"
        );
        sqlx::query("DELETE FROM workflow_state WHERE task_id = ?")
            .bind(&legacy)
            .execute(server.pool())
            .await
            .unwrap();
        sqlx::query("DELETE FROM tasks WHERE id = ?")
            .bind(&legacy)
            .execute(server.pool())
            .await
            .unwrap();
        assert_eq!(context_get(&server, &legacy, "source=task").await.0, 404);
    }

    /// A lookup is not a report: while a single-shot turn that must report
    /// is held before it reports, reading the task's context writes nothing
    /// and completes nothing — and releasing the turn afterwards still
    /// completes it, so the hold was real.
    #[tokio::test]
    async fn a_context_read_leaves_a_held_report_turn_waiting_and_writes_nothing() {
        use chocofactory_core::models::{EventType, SessionStatus};
        struct Dir(std::path::PathBuf);
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!("choco-held-turn-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let _cleanup = Dir(dir.clone());
        let release = dir.join("release");
        let script = dir.join("hold.json");
        std::fs::write(
            &script,
            json!([
                {"op": "read_turn"},
                {"op": "wait_file", "path": release.display().to_string()},
                {"op": "report", "outcome": "done", "summary": "all done"},
                {"op": "result"},
            ])
            .to_string(),
        )
        .unwrap();
        let wrapper = dir.join("hold-claude");
        crate::test_support::write_executable(
            &wrapper,
            format!(
                "#!/bin/sh\nFAKE_CLAUDE_SCRIPT='{}' exec '{}' \"$@\"\n",
                script.display(),
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/fake_claude_script.py")
                    .display(),
            ),
        );
        let server = TestServer::start_with_adapter_binary(&wrapper.display().to_string()).await;
        server.write_workflow(
            "held",
            r#"
name: held
roles:
  coder:
    cli: claude
    model: sonnet
stages:
  coding:
    kind: agent_turn
    role: coder
    on: { done: finished }
  finished:
    kind: terminal
"#,
        );
        let project = create_project(&server).await;
        let task: Value = server
            .post(
                "/tasks",
                json!({ "project_id": project, "workflow_def": "held", "title": "t",
                        "prompt": "hello" }),
            )
            .await
            .json();
        let id = task["id"].as_str().unwrap().to_string();

        // Wait for the fixture to be initialized and holding: its session
        // exists, its init line was handled (which sets the adapter session
        // id, and only afterwards appends the session_meta event: the last
        // write initialization makes) and the prompt it reads was delivered.
        // The baseline below must include that last write.
        crate::test_support::wait_until("the held turn to be initialized", || async {
            let sessions = crate::db::sessions::list_for_task(server.pool(), &id)
                .await
                .unwrap();
            let events = crate::db::events::list_for_task(server.pool(), &id)
                .await
                .unwrap();
            let delivered = events
                .iter()
                .any(|e| e.event_type == EventType::HumanMessage);
            match sessions.first() {
                Some(s) => {
                    let described = events.iter().any(|e| {
                        e.event_type == EventType::SessionMeta
                            && e.session_id.as_deref() == Some(s.id.as_str())
                    });
                    if s.adapter_session_id.is_some() && delivered && described {
                        Ok(())
                    } else {
                        Err(format!(
                            "adapter id set={}, delivered={delivered}, session_meta={described}",
                            s.adapter_session_id.is_some()
                        ))
                    }
                }
                None => Err("no session yet".to_string()),
            }
        })
        .await;
        let before = crate::test_support::dump_tables(server.pool()).await;

        for query in [
            "source=task",
            "source=stage&stage=coding",
            "source=stage&stage=coding&outcome=done",
            "source=stage&result_id=x",
        ] {
            let (status, _) = context_get(&server, &id, query).await;
            assert!(status == 200 || status == 404, "{query}: {status}");
        }

        // Every table, events included, is exactly as it was: no completion,
        // report or usage evidence, no session or task change.
        assert_eq!(
            crate::test_support::dump_tables(server.pool()).await,
            before
        );
        let events = crate::db::events::list_for_task(server.pool(), &id)
            .await
            .unwrap();
        assert!(
            events
                .iter()
                .all(|e| e.event_type != EventType::TurnCompleted
                    && e.event_type != EventType::StageResult),
            "{events:?}"
        );
        let sessions = crate::db::sessions::list_for_task(server.pool(), &id)
            .await
            .unwrap();
        assert!(sessions.iter().all(|s| s.status == SessionStatus::Active));
        let state = crate::db::workflow_state::get(server.pool(), &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.current_stage, "coding");

        // Released, the turn reports and the stage departs: the hold above
        // was a real wait, and the report is what moved the task.
        std::fs::write(&release, "go").unwrap();
        crate::test_support::wait_until("the released turn to finish", || async {
            let state = crate::db::workflow_state::get(server.pool(), &id)
                .await
                .unwrap()
                .unwrap();
            if state.current_stage == "finished" {
                Ok(())
            } else {
                Err(state.current_stage)
            }
        })
        .await;
    }
}
