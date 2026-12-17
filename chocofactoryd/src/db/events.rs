use chocofactory_core::mcp::qualified_report_outcome_tool_name;
use chocofactory_core::models::{Event, EventType};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::types::Json;
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

// A macro rather than a const so `concat!` can build each query as the
// `&'static str` that sqlx 0.9 accepts without `AssertSqlSafe`.
macro_rules! columns {
    () => {
        "id, task_id, session_id, event_type, payload, created_at"
    };
}

#[derive(FromRow)]
struct EventRow {
    id: String,
    task_id: String,
    session_id: Option<String>,
    event_type: String,
    payload: Json<Value>,
    created_at: DateTime<Utc>,
}

impl From<EventRow> for Event {
    fn from(row: EventRow) -> Self {
        Event {
            id: row.id,
            task_id: row.task_id,
            session_id: row.session_id,
            event_type: row
                .event_type
                .parse()
                .expect("events.event_type holds a value written by this module"),
            payload: row.payload.0,
            created_at: row.created_at,
        }
    }
}

/// Appends an event produced by an agent session (§4.2). The log is
/// append-only: there is no update.
///
/// `task_id` is denormalized onto every row so the task timeline needs no
/// join (X-3), and is read here from the session itself rather than taken as a
/// parameter — callers only ever hold a `session_id`, and deriving it
/// inside the INSERT keeps the two consistent by construction. A
/// `session_id` that doesn't exist therefore selects no row and surfaces
/// as `RowNotFound` rather than as a foreign-key violation.
pub async fn append(
    pool: &SqlitePool,
    session_id: &str,
    event_type: EventType,
    payload: Value,
) -> Result<Event, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    append_on(&mut conn, session_id, event_type, payload).await
}

/// [`append`] on a caller-supplied connection, so a caller can make the
/// event part of a larger transaction (`db::usage::append_turn_completed`).
pub(crate) async fn append_on(
    conn: &mut sqlx::SqliteConnection,
    session_id: &str,
    event_type: EventType,
    payload: Value,
) -> Result<Event, sqlx::Error> {
    let id = Uuid::new_v4().to_string();
    let now = Utc::now();
    let row = sqlx::query_as::<_, EventRow>(concat!(
        "INSERT INTO events (id, task_id, session_id, event_type, payload, created_at)
         SELECT ?, s.task_id, s.id, ?, ?, ?
         FROM sessions s WHERE s.id = ?
         RETURNING ",
        columns!()
    ))
    .bind(id)
    .bind(event_type.to_string())
    .bind(Json(payload))
    .bind(now)
    .bind(session_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row.into())
}

/// Appends an entry that belongs to the *task* rather than to any agent
/// session, so `session_id` is NULL (X-3): stage transitions happen in
/// stages that never open a session (`human_gate`, `terminal`) and before
/// one exists (a task's entry stage), and a `shell` stage (P2-1) has no
/// `session` at all. Unlike [`append`] there is no session to derive `task_id`
/// from, so the caller supplies it directly — an unknown `task_id` is a
/// foreign-key violation rather than `RowNotFound`.
pub async fn append_for_task(
    pool: &SqlitePool,
    task_id: &str,
    event_type: EventType,
    payload: Value,
) -> Result<Event, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    append_for_task_on(&mut conn, task_id, event_type, payload).await
}

/// [`append_for_task`] on a caller-supplied connection, so several entries
/// can commit together in the caller's transaction (pass `&mut *tx`).
pub async fn append_for_task_on(
    conn: &mut sqlx::SqliteConnection,
    task_id: &str,
    event_type: EventType,
    payload: Value,
) -> Result<Event, sqlx::Error> {
    let id = Uuid::new_v4().to_string();
    let now = Utc::now();
    let row = sqlx::query_as::<_, EventRow>(concat!(
        "INSERT INTO events (id, task_id, session_id, event_type, payload, created_at)
         VALUES (?, ?, NULL, ?, ?, ?)
         RETURNING ",
        columns!()
    ))
    .bind(id)
    .bind(task_id)
    .bind(event_type.to_string())
    .bind(Json(payload))
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row.into())
}

/// Appends a stage-transition entry to a task's timeline (X-3).
///
/// `entered_via` is the transition outcome that selected this stage —
/// `None` for the entry stage — and is stored under the payload key
/// `outcome`.
pub async fn append_stage_transition(
    pool: &SqlitePool,
    task_id: &str,
    stage: &str,
    entered_via: Option<&str>,
    kind: &str,
) -> Result<Event, sqlx::Error> {
    append_for_task(
        pool,
        task_id,
        EventType::StageEntered,
        json!({ "stage": stage, "outcome": entered_via, "kind": kind }),
    )
    .await
}

/// Appends a `branch_started` entry: a parallel group started `branch`
/// under its `entry`-th entry. `via` is `None` for a start on entering the
/// group, or `"retry"` / `"retry_resume"`; the key is always written (null
/// for `None`). Task-scoped. Errors go back to the caller.
pub async fn append_branch_started(
    pool: &SqlitePool,
    task_id: &str,
    group: &str,
    branch: &str,
    kind: &str,
    entry: i64,
    via: Option<&str>,
) -> Result<Event, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    append_branch_started_on(&mut conn, task_id, group, branch, kind, entry, via).await
}

/// [`append_branch_started`] on a caller-supplied connection or transaction.
pub async fn append_branch_started_on(
    conn: &mut sqlx::SqliteConnection,
    task_id: &str,
    group: &str,
    branch: &str,
    kind: &str,
    entry: i64,
    via: Option<&str>,
) -> Result<Event, sqlx::Error> {
    append_for_task_on(
        conn,
        task_id,
        EventType::BranchStarted,
        json!({ "group": group, "branch": branch, "kind": kind, "entry": entry, "via": via }),
    )
    .await
}

/// Whether `branch` has a `branch_started` event for group entry `entry`
/// that is not a retry's (`via` null or anything but `retry`/`retry_resume`).
/// Read-only.
pub async fn branch_start_exists(
    pool: &SqlitePool,
    task_id: &str,
    branch: &str,
    entry: i64,
) -> Result<bool, sqlx::Error> {
    let found: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM events
         WHERE task_id = ? AND event_type = 'branch_started'
           AND json_extract(payload, '$.branch') = ?
           AND json_extract(payload, '$.entry') = ?
           AND COALESCE(json_extract(payload, '$.via'), '') NOT IN ('retry', 'retry_resume', 'resume', 'resume_resume')
         LIMIT 1",
    )
    .bind(task_id)
    .bind(branch)
    .bind(entry)
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

/// How a branch ended: exactly one of a reported `result` or a failure
/// `reason`, so a payload can never carry both.
#[derive(Debug, Clone, Copy)]
pub enum BranchEnd<'a> {
    Done { result: &'a str },
    Failed { reason: &'a str },
}

/// Appends a `branch_finished` entry. `Done` writes `state: "done"` and
/// `result`; `Failed` writes `state: "failed"` and `reason`. Task-scoped.
/// Errors go back to the caller.
pub async fn append_branch_finished(
    pool: &SqlitePool,
    task_id: &str,
    group: &str,
    branch: &str,
    entry: i64,
    end: BranchEnd<'_>,
) -> Result<Event, sqlx::Error> {
    let payload = match end {
        BranchEnd::Done { result } => json!({
            "group": group, "branch": branch, "entry": entry,
            "state": "done", "result": result,
        }),
        BranchEnd::Failed { reason } => json!({
            "group": group, "branch": branch, "entry": entry,
            "state": "failed", "reason": reason,
        }),
    };
    append_for_task(pool, task_id, EventType::BranchFinished, payload).await
}

pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<Event>, sqlx::Error> {
    let row =
        sqlx::query_as::<_, EventRow>(concat!("SELECT ", columns!(), " FROM events WHERE id = ?"))
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(Into::into))
}

/// Reads one stage-result event of `task_id` on a caller-supplied connection.
/// The one place a stage-result ID is turned into a row: it only matches a
/// task-scoped (`session_id` NULL) `stage_result` event of *this* task, so a
/// supplied or linked ID can never reach another task's rows, a session's
/// events or an event of another type. `None` covers all of those alike.
pub async fn get_stage_result_in(
    conn: &mut sqlx::SqliteConnection,
    task_id: &str,
    id: &str,
) -> Result<Option<Event>, sqlx::Error> {
    let row = sqlx::query_as::<_, EventRow>(concat!(
        "SELECT ",
        columns!(),
        " FROM events
         WHERE id = ? AND task_id = ? AND event_type = 'stage_result' AND session_id IS NULL"
    ))
    .bind(id)
    .bind(task_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(Into::into))
}

pub async fn list_for_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Vec<Event>, sqlx::Error> {
    let rows = sqlx::query_as::<_, EventRow>(concat!(
        "SELECT ",
        columns!(),
        " FROM events WHERE session_id = ? ORDER BY created_at, id"
    ))
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// The agent's **final message** in a session — the text an `agent_turn`'s
/// `capture:` is taken from (#45).
///
/// The engine keeps no copy of a turn's reply: `drain_session` appends each
/// `AssistantMessage` here and drops it, and the completion watcher only ever
/// sees `sessions` rows. So the reply is read back from the timeline.
///
/// **Why the final message rather than everything the agent said.** A turn is
/// not one message. An agent that uses a tool produces
/// `assistant(text) → tool_call → tool_result → assistant(text)`, and
/// `normalize_assistant` flattens every text block of every one of those into
/// its own row. Concatenating them all would prepend the agent's narration
/// ("I'll read the diff first.") to its answer, so a `capture: json` turn
/// would never parse — and would then fall back to `done` and route the graph
/// down the wrong edge. What a verdict means is the *last* thing the agent
/// said, after it finished working.
///
/// So this scans back from the end and keeps `assistant_message` rows until
/// it hits something that ends a message: a `tool_call`, a `tool_result`, or
/// a `human_message`. Text blocks within that final message are concatenated
/// with no separator, since a JSON document split across blocks has to
/// survive being put back together — a newline inserted inside a string
/// literal would make it unparseable.
///
/// Every *other* event type is transparent here rather than a boundary, and
/// that distinction is load-bearing. `run_stderr_reader` turns each non-empty
/// stderr line into an `error` event on this same session, so a CLI that prints a
/// deprecation warning or an update banner *after* its final message would,
/// under a "anything that isn't assistant_message ends it" rule, leave
/// nothing to capture at all — and a `capture: json` stage would then fall
/// back to `done` and route on a verdict the agent never gave. `session_meta`
/// is the same shape of hazard, and `turn_outcome` (which the engine appends
/// to this very session after reading) would make a second read poison itself.
/// `thinking` is skipped rather than treated as a boundary too: the API puts
/// thinking blocks first today, but if one were ever interleaved between two
/// text blocks, a boundary there would silently drop the earlier half.
///
/// Only `assistant_message` payloads are transferred; a `tool_result` can be
/// far larger than the reply and is only needed here as a boundary marker, so
/// the query selects its type and discards its payload in SQL.
///
/// `background_jobs` session notes are skipped too (#271): the CLI's job list
/// can change between the final reply and its `result`, and that must not cut
/// the reply off. So are `execution_started` notes: the main agent starting
/// another execution after its final text must not erase that text. Other
/// session notes still end a message, `job_wait` and `job_wait_final` (the
/// final job-wait message is a new prompt, like a nudge) included.
///
/// Two kinds of row on the session are skipped outright rather than scanned
/// (#90): a sub-agent's own events (`parent_tool_use_id` set), which are not
/// the main agent speaking even though the CLI streams them on the same
/// stdout, and anything flagged `after_completion`, which arrived after the
/// turn had already reported and ended and so can't be part of its answer.
///
/// Scoped to one session, which on this path is one turn: a stage that captures
/// has a non-empty `on:` map, and a send is only relayed at a stage whose
/// `on:` is empty, so no second turn can be added to this session. A future
/// change that lets a capturing stage take more than one turn would still be
/// correct here — "the last thing said" is per-turn by construction.
///
/// Decoding through `Json<Value>` rather than parsing the column by hand
/// makes a payload that isn't valid JSON a `sqlx` decode error the caller has
/// to handle, instead of a block quietly dropped from the middle of a reply —
/// which would hand the capture a truncated document that might still parse.
///
/// Reading this after the session reports `idle` is safe by construction:
/// `drain_session` appends every event before it touches the session's status, so
/// a completed session's reply is whole here. The one gap is that those appends
/// are best-effort — a transient DB failure there is logged and dropped, and
/// the block it lost is simply not part of the text this returns. That
/// predates capture; it matters more now that a `capture: json` turn parses
/// the result, where the worst case is a truncated document that still
/// parses into the wrong verdict.
pub async fn final_assistant_text_for_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<String, sqlx::Error> {
    let assistant = EventType::AssistantMessage.to_string();
    let rows: Vec<(String, Option<Json<Value>>)> = sqlx::query_as(
        "SELECT event_type,
                CASE WHEN event_type = ? THEN payload END AS text_payload
         FROM events
         WHERE session_id = ?
           AND json_extract(payload, '$.parent_tool_use_id') IS NULL
           AND json_extract(payload, '$.after_completion') IS NULL
           AND NOT (event_type = ? AND json_extract(payload, '$.kind')
                IN ('background_jobs', 'leftovers_killed', 'leftovers_unchecked', ?))
         ORDER BY created_at, id",
    )
    .bind(&assistant)
    .bind(session_id)
    .bind(EventType::SessionNote.to_string())
    .bind(crate::adapter::EXECUTION_STARTED_NOTE_KIND)
    .fetch_all(pool)
    .await?;

    let mut blocks: Vec<&str> = Vec::new();
    for (event_type, payload) in rows.iter().rev() {
        if ends_a_message(event_type) {
            break;
        }
        if *event_type != assistant {
            continue;
        }
        // `CASE WHEN` selects the payload on exactly the `assistant_message`
        // rows, which is what this arm has just established.
        let Some(payload) = payload else {
            tracing::error!(
                session_id,
                "an assistant_message event came back with no payload; \
                 it is missing from the text of this session's reply"
            );
            continue;
        };
        match payload.0.get("text").and_then(Value::as_str) {
            Some(text) => blocks.push(text),
            // Every `assistant_message` this daemon writes carries a `text`
            // string (`AgentEvent::payload`), so this is an invariant
            // violation rather than a shape to tolerate. It can't be a hard
            // error without a richer error type than `sqlx::Error`, but it is
            // loud rather than silent — a dropped block would otherwise
            // silently corrupt the capture.
            None => tracing::error!(
                session_id,
                "an assistant_message event has no 'text' field; \
                 it is missing from the text of this session's reply"
            ),
        }
    }
    blocks.reverse();
    Ok(blocks.concat())
}

/// The agent's **last call** to `report_outcome` (issue #73) in a session — the
/// verdict it stated explicitly through a tool, preferred over parsing its
/// final reply's text (`final_assistant_text_for_session`) when both exist,
/// since a tool call is unambiguous where a reply is guesswork.
///
/// No adapter change was needed to capture this: `normalize_assistant`
/// already turns *any* `tool_use` content block into a `ToolCall` event
/// generically, and an MCP tool call from the model's point of view is an
/// ordinary tool call — this only has to recognise it back off the timeline
/// by name.
///
/// Filtered by tool name, and to the one newest match, in SQL via
/// `json_extract` (review, #75) — this runs on *every* agent turn's
/// completion, including an ordinary coding turn with dozens of `Read`/
/// `Write`/`Bash` calls before it ever reports anything, so fetching and
/// decoding every `tool_call` row just to keep one is real, avoidable cost
/// on the common case rather than the rare one.
///
/// Only calls that count are considered (#90), the same ones
/// `session::drain_session` accepts as the turn reporting it's done: made by
/// the main agent rather than a sub-agent (no `parent_tool_use_id`), made
/// before the turn completed (no `after_completion`), and not rejected by the
/// tool (no `tool_result` for that call with `is_error: true`). Without the
/// last condition, an agent that reported a valid outcome and then retried
/// with an invalid one would complete on the first and route on the second.
///
/// Scoped to one session, for the same reason `final_assistant_text_for_session` is:
/// each stage entry opens a fresh `session` (`enter_agent_turn`), so a session
/// is exactly one turn's worth of tool calls.
pub async fn last_report_outcome_for_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<Value>, sqlx::Error> {
    let tool_call = EventType::ToolCall.to_string();
    let tool_result = EventType::ToolResult.to_string();
    let tool_name = qualified_report_outcome_tool_name();
    let payload: Option<Json<Value>> = sqlx::query_scalar(
        "SELECT call.payload FROM events AS call
         WHERE call.session_id = ? AND call.event_type = ?
           AND json_extract(call.payload, '$.tool') = ?
           AND json_extract(call.payload, '$.parent_tool_use_id') IS NULL
           AND json_extract(call.payload, '$.after_completion') IS NULL
           AND NOT EXISTS (
             SELECT 1 FROM events AS result
             WHERE result.session_id = call.session_id
               AND result.event_type = ?
               AND json_extract(result.payload, '$.tool_use_id')
                   = json_extract(call.payload, '$.tool_use_id')
               AND json_extract(result.payload, '$.is_error') = 1
           )
         ORDER BY call.created_at DESC, call.id DESC
         LIMIT 1",
    )
    .bind(session_id)
    .bind(&tool_call)
    .bind(&tool_name)
    .bind(&tool_result)
    .fetch_optional(pool)
    .await?;

    Ok(payload.and_then(|payload| payload.0.get("input").cloned()))
}

/// The payload of the latest `worktree_baseline` event for a session (#172),
/// latest by `created_at, id`; `None` when the session has none.
pub async fn worktree_baseline_for_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<Value>, sqlx::Error> {
    let payload: Option<Json<Value>> = sqlx::query_scalar(
        "SELECT payload FROM events
         WHERE session_id = ? AND event_type = ?
         ORDER BY created_at DESC, id DESC
         LIMIT 1",
    )
    .bind(session_id)
    .bind(EventType::WorktreeBaseline.to_string())
    .fetch_optional(pool)
    .await?;
    Ok(payload.map(|p| p.0))
}

/// Whether an event marks the end of the message before it — i.e. whether
/// scanning back for an agent's final message should stop here.
///
/// Deliberately a small allow-list of things that genuinely close a message,
/// not "everything that isn't an `assistant_message`". See
/// [`final_assistant_text_for_session`] for why the difference matters.
///
/// Written as an exhaustive `match` rather than a `matches!` so that adding
/// an `EventType` fails to compile until someone classifies it. A type nobody
/// classified is precisely what made a stderr banner erase a reply.
fn ends_a_message(event_type: &str) -> bool {
    let Ok(event_type) = event_type.parse() else {
        // Written by a newer version, or by hand. Treated as transparent for
        // the same reason the default direction is fail-open: including too
        // much of a reply is recoverable, erasing it is not.
        return false;
    };
    match event_type {
        // A tool round-trip ends the message that asked for it.
        EventType::ToolCall | EventType::ToolResult => true,
        // A new prompt ends the previous turn's answer.
        EventType::HumanMessage => true,
        // What we're collecting.
        EventType::AssistantMessage => false,
        // Interleaved within a message, not a break in it.
        EventType::Thinking => false,
        // Out-of-band: stderr lines, session metadata, the CLI's own
        // end-of-turn marker, and the engine's own bookkeeping all land on
        // the session without interrupting what was said. `TurnCompleted`
        // always arrives after the turn's reply (#70), so treating it as a
        // boundary would erase the very reply it follows.
        EventType::Error
        | EventType::SessionMeta
        | EventType::TurnCompleted
        | EventType::TurnOutcome
        | EventType::WorktreeBaseline
        | EventType::WorktreeChanged => false,
        // The daemon's own intervention (#90). A nudge is a new prompt to
        // the agent, exactly like `HumanMessage`, so whatever it answered
        // before the nudge isn't part of the answer that follows it. The same
        // goes for `job_wait_final`, the daemon's final job-wait message
        // (#414): it is a new prompt, so it must never join the skip list in
        // `final_assistant_text_for_session`. The other kinds (a no-report
        // give-up, a lingering kill) park the session, so no capture ever
        // reads past them.
        EventType::SessionNote => true,
        // Task-scoped (`session_id` is NULL), so unreachable from this
        // session-scoped query — classified anyway so the match stays total.
        // `StageResult` is bookkeeping: whatever its capture says, it is
        // never an assistant message boundary.
        EventType::StageResult
        | EventType::StageEntered
        | EventType::ShellOutput
        | EventType::TemplateUnresolved
        | EventType::EnvTruncated
        | EventType::BranchCleanup
        | EventType::BranchStarted
        | EventType::BranchFinished
        | EventType::TurnQueued
        | EventType::TurnDequeued
        | EventType::TurnWithdrawn
        | EventType::TaskPausing
        | EventType::TaskPaused
        | EventType::TaskResumed
        | EventType::StageHeld => false,
    }
}

/// A task's whole timeline, oldest first (P1-9) — every session's events
/// interleaved with the task's own `stage_entered` entries.
///
/// Filters `events.task_id` directly. This used to join through
/// `sessions.task_id`, which is no longer merely slower but *wrong*: a
/// stage transition has no `session_id` (X-3) and would be dropped by the
/// join. Ordering is `created_at, id` — the same "chrono column plus a
/// deterministic tie-break" shape already used by
/// `sessions::get_current_for_stage`'s `ORDER BY started_at DESC, id DESC`.
pub async fn list_for_task(pool: &SqlitePool, task_id: &str) -> Result<Vec<Event>, sqlx::Error> {
    let rows = sqlx::query_as::<_, EventRow>(concat!(
        "SELECT ",
        columns!(),
        " FROM events
         WHERE task_id = ?
         ORDER BY created_at, id"
    ))
    .bind(task_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// The last `n` events of a task, oldest first — the tail of
/// [`list_for_task`], in the same total order.
pub async fn list_last_for_task(
    pool: &SqlitePool,
    task_id: &str,
    n: i64,
) -> Result<Vec<Event>, sqlx::Error> {
    let rows = sqlx::query_as::<_, EventRow>(concat!(
        "SELECT ",
        columns!(),
        " FROM events
         WHERE task_id = ?
         ORDER BY created_at DESC, id DESC
         LIMIT ?"
    ))
    .bind(task_id)
    .bind(n)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().rev().map(Into::into).collect())
}

/// Just the `stage_entered` slice of [`list_for_task`], same order — the
/// task's stage trail.
///
/// This is what `workflow_state.stage_history` used to hold before X-3, and
/// it exists as its own query so `GET /tasks/:id` can keep serving the trail
/// in one round trip. Filtering the paginated events endpoint client-side
/// would not do: on a task with a real coding transcript the tool events
/// dominate, so the stage entries fall past the first page and the trail
/// would silently render truncated.
///
/// Served by `idx_events_task_id_created_at`; unbounded in principle, but
/// `stage_history` grew the same way and this version is at least aged out
/// by retention.
pub async fn list_stage_trail(pool: &SqlitePool, task_id: &str) -> Result<Vec<Event>, sqlx::Error> {
    let rows = sqlx::query_as::<_, EventRow>(concat!(
        "SELECT ",
        columns!(),
        " FROM events
         WHERE task_id = ? AND event_type = ?
         ORDER BY created_at, id"
    ))
    .bind(task_id)
    .bind(EventType::StageEntered.to_string())
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Same total order as [`list_for_task`], but only events strictly after
/// `cursor` — the `(created_at, id)` of the last event a caller has already
/// seen (P1-9, live WS streaming). `None` means "from the beginning."
pub async fn list_for_task_after(
    pool: &SqlitePool,
    task_id: &str,
    cursor: Option<&(DateTime<Utc>, String)>,
) -> Result<Vec<Event>, sqlx::Error> {
    let mut query = sqlx::QueryBuilder::new(concat!(
        "SELECT ",
        columns!(),
        " FROM events WHERE task_id = "
    ));
    query.push_bind(task_id);
    if let Some((created_at, id)) = cursor {
        query.push(" AND (created_at > ");
        query.push_bind(*created_at);
        query.push(" OR (created_at = ");
        query.push_bind(*created_at);
        query.push(" AND id > ");
        query.push_bind(id.clone());
        query.push("))");
    }
    query.push(" ORDER BY created_at, id");

    let rows = query.build_query_as::<EventRow>().fetch_all(pool).await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Same shape as [`list_for_task_after`], but capped to at most `limit`
/// rows (P1-9: paginated `GET /tasks/:id/events`) — unlike the live-WS
/// caller of `list_for_task_after`, a REST page must never load a task's
/// entire history in one response.
pub async fn list_for_task_page(
    pool: &SqlitePool,
    task_id: &str,
    cursor: Option<&(DateTime<Utc>, String)>,
    limit: i64,
) -> Result<Vec<Event>, sqlx::Error> {
    let mut query = sqlx::QueryBuilder::new(concat!(
        "SELECT ",
        columns!(),
        " FROM events WHERE task_id = "
    ));
    query.push_bind(task_id);
    if let Some((created_at, id)) = cursor {
        query.push(" AND (created_at > ");
        query.push_bind(*created_at);
        query.push(" OR (created_at = ");
        query.push_bind(*created_at);
        query.push(" AND id > ");
        query.push_bind(id.clone());
        query.push("))");
    }
    query.push(" ORDER BY created_at, id LIMIT ");
    query.push_bind(limit);

    let rows = query.build_query_as::<EventRow>().fetch_all(pool).await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Prunes events older than `cutoff`, returning the number of rows removed.
/// Backs the 1-year retention job (§4.4); leaves `tasks`/`sessions` alone.
pub async fn delete_older_than(
    pool: &SqlitePool,
    cutoff: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM events WHERE created_at < ?")
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{connect_in_memory, projects, sessions, tasks};
    use chrono::Duration;
    use serde_json::json;

    async fn seed_session(pool: &SqlitePool) -> String {
        let project_id = projects::create(pool, "demo", None).await.unwrap().id;
        let task_id = tasks::create(
            pool,
            tasks::NewTask {
                project_id: &project_id,
                workflow_def: "chat",
                title: "T",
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
        sessions::create(
            pool,
            sessions::NewSession {
                task_id: &task_id,
                stage: "chatting",
                role: "chat",
                cli_adapter: "claude",
                model: "sonnet",
                cleanup: None,
            },
        )
        .await
        .unwrap()
        .id
    }

    #[tokio::test]
    async fn branch_start_exists_ignores_retries_and_other_entries_and_branches() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        let task_id = sessions::get(&pool, &session_id)
            .await
            .unwrap()
            .unwrap()
            .task_id;
        let exists = |branch: &'static str, entry: i64| {
            let pool = pool.clone();
            let task_id = task_id.clone();
            async move {
                branch_start_exists(&pool, &task_id, branch, entry)
                    .await
                    .unwrap()
            }
        };
        assert!(!exists("one", 1).await);
        for via in [Some("retry"), Some("retry_resume")] {
            append_branch_started(&pool, &task_id, "g", "one", "agent_turn", 1, via)
                .await
                .unwrap();
        }
        assert!(!exists("one", 1).await, "retries do not count");
        append_branch_started(&pool, &task_id, "g", "one", "agent_turn", 2, None)
            .await
            .unwrap();
        assert!(!exists("one", 1).await, "another entry does not count");
        assert!(!exists("two", 2).await, "another branch does not count");
        assert!(exists("one", 2).await);
        append_branch_started(&pool, &task_id, "g", "two", "agent_turn", 1, None)
            .await
            .unwrap();
        assert!(exists("two", 1).await);
        // A different task's start does not count.
        let other = seed_session(&pool).await;
        let other_task = sessions::get(&pool, &other).await.unwrap().unwrap().task_id;
        assert!(
            !branch_start_exists(&pool, &other_task, "one", 2)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn append_derives_the_owning_task_from_the_run() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        let owning_task = sessions::get(&pool, &session_id)
            .await
            .unwrap()
            .unwrap()
            .task_id;

        let e1 = append(
            &pool,
            &session_id,
            EventType::AssistantMessage,
            json!({"text": "hi"}),
        )
        .await
        .unwrap();

        assert!(!e1.id.is_empty());
        assert_eq!(e1.session_id.as_deref(), Some(session_id.as_str()));
        // Callers only pass a session; the task is resolved inside the INSERT.
        assert_eq!(e1.task_id, owning_task);

        let fetched = get(&pool, &e1.id).await.unwrap().unwrap();
        assert_eq!(fetched, e1);
        assert_eq!(fetched.event_type, EventType::AssistantMessage);
    }

    #[tokio::test]
    async fn append_against_an_unknown_run_is_an_error_not_an_orphan_row() {
        let pool = connect_in_memory().await.unwrap();

        // The task_id is derived by selecting the session, so a missing session
        // selects nothing and inserts nothing (rather than writing a row
        // with a dangling reference).
        let err = append(&pool, "no-such-session", EventType::Error, json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, sqlx::Error::RowNotFound), "got {err:?}");
    }

    #[tokio::test]
    async fn stage_transitions_are_task_scoped_and_carry_stage_and_outcome() {
        let pool = connect_in_memory().await.unwrap();
        let project_id = projects::create(&pool, "demo", None).await.unwrap().id;
        let task_id = tasks::create(
            &pool,
            tasks::NewTask {
                project_id: &project_id,
                workflow_def: "chat",
                title: "T",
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

        // An entry stage: nothing transitioned into it, so no outcome.
        let entry = append_stage_transition(&pool, &task_id, "coding", None, "agent_turn")
            .await
            .unwrap();
        assert_eq!(entry.event_type, EventType::StageEntered);
        assert_eq!(entry.task_id, task_id);
        // The point of the change: no session is involved, and none needed
        // to exist for this to be recorded.
        assert_eq!(entry.session_id, None);
        assert_eq!(entry.payload["stage"], "coding");
        assert_eq!(entry.payload["outcome"], Value::Null);

        let next =
            append_stage_transition(&pool, &task_id, "review", Some("approved"), "agent_turn")
                .await
                .unwrap();
        assert_eq!(next.payload["stage"], "review");
        assert_eq!(next.payload["outcome"], "approved");

        // Reachable from the task timeline without any session existing.
        let timeline = list_for_task(&pool, &task_id).await.unwrap();
        assert_eq!(
            timeline.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![entry.id, next.id]
        );
    }

    #[tokio::test]
    async fn stage_transitions_interleave_with_session_events_in_one_timeline() {
        let pool = connect_in_memory().await.unwrap();
        let project_id = projects::create(&pool, "demo", None).await.unwrap().id;
        let task_id = tasks::create(
            &pool,
            tasks::NewTask {
                project_id: &project_id,
                workflow_def: "chat",
                title: "T",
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

        let entered = append_stage_transition(&pool, &task_id, "chatting", None, "agent_turn")
            .await
            .unwrap();
        // Not a wait: makes the next row's timestamp distinguishable.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let session = seed_session_for_task(&pool, &task_id, "chatting").await;
        let said = append(
            &pool,
            &session,
            EventType::AssistantMessage,
            json!({"n": 1}),
        )
        .await
        .unwrap();
        // Not a wait: makes the next row's timestamp distinguishable.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let advanced =
            append_stage_transition(&pool, &task_id, "done", Some("finished"), "terminal")
                .await
                .unwrap();

        // Both kinds sort into one `(created_at, id)` order, and the
        // session-scoped row still resolves to the same task.
        let timeline = list_for_task(&pool, &task_id).await.unwrap();
        assert_eq!(
            timeline.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![entered.id.clone(), said.id.clone(), advanced.id.clone()]
        );
        assert_eq!(said.task_id, task_id);

        // The cursor-based readers behave identically for both kinds.
        let cursor = (entered.created_at, entered.id.clone());
        let after = list_for_task_after(&pool, &task_id, Some(&cursor))
            .await
            .unwrap();
        assert_eq!(
            after.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![said.id, advanced.id.clone()]
        );

        // A session's own slice excludes the task-level entries.
        let session_only = list_for_session(&pool, &session).await.unwrap();
        assert_eq!(session_only.len(), 1);
        assert_eq!(session_only[0].event_type, EventType::AssistantMessage);

        // ...and the trail is the mirror image: the stage entries only, in
        // the same order, with the conversation filtered out. This is what
        // `GET /tasks/:id` serves as `stage_trail`, so a conversation event
        // leaking in would show up as a phantom hop in `choco task status`.
        let trail = list_stage_trail(&pool, &task_id).await.unwrap();
        assert_eq!(
            trail
                .iter()
                .map(|e| (e.id.clone(), e.payload["stage"].clone()))
                .collect::<Vec<_>>(),
            vec![
                (entered.id.clone(), json!("chatting")),
                (advanced.id.clone(), json!("done")),
            ]
        );
    }

    /// The trail is scoped to one task. A second task's transitions sharing
    /// the same `events` table must not bleed into it — that would render
    /// as another task's stages in this one's `choco task status`.
    #[tokio::test]
    async fn the_stage_trail_of_one_task_excludes_another_tasks_transitions() {
        let pool = connect_in_memory().await.unwrap();
        let project_id = projects::create(&pool, "demo", None).await.unwrap().id;
        let new_task = |title: &'static str| tasks::NewTask {
            project_id: &project_id,
            workflow_def: "chat",
            title,
            config: json!({}),
            workflow_path: None,
            workflow_sha256: None,
            base_ref: None,
            base_commit: None,
            closes: &[],
        };
        let first = tasks::create(&pool, new_task("A")).await.unwrap().id;
        let second = tasks::create(&pool, new_task("B")).await.unwrap().id;

        append_stage_transition(&pool, &first, "coding", None, "agent_turn")
            .await
            .unwrap();
        append_stage_transition(&pool, &second, "triage", None, "agent_turn")
            .await
            .unwrap();
        append_stage_transition(&pool, &first, "review", Some("approved"), "agent_turn")
            .await
            .unwrap();

        let trail = list_stage_trail(&pool, &first).await.unwrap();
        assert_eq!(
            trail
                .iter()
                .map(|e| e.payload["stage"].clone())
                .collect::<Vec<_>>(),
            vec![json!("coding"), json!("review")]
        );
        assert!(trail.iter().all(|e| e.task_id == first));
    }

    /// A task with no transitions recorded — every task that ran before X-3
    /// — gets an empty trail rather than an error or someone else's rows.
    #[tokio::test]
    async fn the_stage_trail_of_a_task_with_no_transitions_is_empty() {
        let pool = connect_in_memory().await.unwrap();
        let project_id = projects::create(&pool, "demo", None).await.unwrap().id;
        let task_id = tasks::create(
            &pool,
            tasks::NewTask {
                project_id: &project_id,
                workflow_def: "chat",
                title: "T",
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

        // A session event exists, so "empty" is the filter working, not the
        // task simply having no events at all.
        let session = seed_session_for_task(&pool, &task_id, "chatting").await;
        append(
            &pool,
            &session,
            EventType::AssistantMessage,
            json!({"n": 1}),
        )
        .await
        .unwrap();

        assert!(list_stage_trail(&pool, &task_id).await.unwrap().is_empty());
    }

    async fn seed_session_for_task(pool: &SqlitePool, task_id: &str, stage: &str) -> String {
        sessions::create(
            pool,
            sessions::NewSession {
                task_id,
                stage,
                role: "chat",
                cli_adapter: "claude",
                model: "sonnet",
                cleanup: None,
            },
        )
        .await
        .unwrap()
        .id
    }

    #[tokio::test]
    async fn list_for_task_orders_events_across_multiple_sessions() {
        let pool = connect_in_memory().await.unwrap();
        let project_id = projects::create(&pool, "demo", None).await.unwrap().id;
        let task_id = tasks::create(
            &pool,
            tasks::NewTask {
                project_id: &project_id,
                workflow_def: "chat",
                title: "T",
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

        // Two sessions under the same task (an idle/resume cycle, §4.1),
        // with a third event going back to the *first* session — so a reader
        // that walked sessions in order would emit these out of sequence.
        // Only one `task_id`-scoped `(created_at, id)` order gets it right.
        let session_a = seed_session_for_task(&pool, &task_id, "chatting").await;
        let e1 = append(
            &pool,
            &session_a,
            EventType::AssistantMessage,
            json!({"n": 1}),
        )
        .await
        .unwrap();
        // Not a wait: makes the next row's timestamp distinguishable.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let session_b = seed_session_for_task(&pool, &task_id, "chatting").await;
        let e2 = append(
            &pool,
            &session_b,
            EventType::AssistantMessage,
            json!({"n": 2}),
        )
        .await
        .unwrap();
        // Not a wait: makes the next row's timestamp distinguishable.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let e3 = append(
            &pool,
            &session_a,
            EventType::AssistantMessage,
            json!({"n": 3}),
        )
        .await
        .unwrap();

        let all = list_for_task(&pool, &task_id).await.unwrap();
        assert_eq!(
            all.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![e1.id.clone(), e2.id.clone(), e3.id.clone()]
        );

        let cursor = (e1.created_at, e1.id.clone());
        let after = list_for_task_after(&pool, &task_id, Some(&cursor))
            .await
            .unwrap();
        assert_eq!(
            after.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![e2.id, e3.id]
        );

        let none_yet = list_for_task_after(&pool, &task_id, None).await.unwrap();
        assert_eq!(none_yet.len(), 3);
    }

    #[tokio::test]
    async fn list_for_task_page_caps_results_and_pages_via_the_cursor() {
        let pool = connect_in_memory().await.unwrap();
        let project_id = projects::create(&pool, "demo", None).await.unwrap().id;
        let task_id = tasks::create(
            &pool,
            tasks::NewTask {
                project_id: &project_id,
                workflow_def: "chat",
                title: "T",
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
        let session = seed_session_for_task(&pool, &task_id, "chatting").await;

        let mut events = Vec::new();
        for n in 0..5 {
            events.push(
                append(
                    &pool,
                    &session,
                    EventType::AssistantMessage,
                    json!({ "n": n }),
                )
                .await
                .unwrap(),
            );
            // Not a wait: makes the next row's timestamp distinguishable.
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }

        let page1 = list_for_task_page(&pool, &task_id, None, 2).await.unwrap();
        assert_eq!(
            page1.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![events[0].id.clone(), events[1].id.clone()]
        );

        let cursor = (page1[1].created_at, page1[1].id.clone());
        let page2 = list_for_task_page(&pool, &task_id, Some(&cursor), 2)
            .await
            .unwrap();
        assert_eq!(
            page2.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![events[2].id.clone(), events[3].id.clone()]
        );

        let cursor = (page2[1].created_at, page2[1].id.clone());
        let page3 = list_for_task_page(&pool, &task_id, Some(&cursor), 2)
            .await
            .unwrap();
        assert_eq!(
            page3.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![events[4].id.clone()]
        );
    }

    #[tokio::test]
    async fn delete_older_than_prunes_only_stale_events() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        append(&pool, &session_id, EventType::Error, json!({}))
            .await
            .unwrap();

        let cutoff_in_future = Utc::now() + Duration::seconds(1);
        let removed = delete_older_than(&pool, cutoff_in_future).await.unwrap();
        assert_eq!(removed, 1);
        assert!(
            list_for_session(&pool, &session_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    async fn append_all(pool: &SqlitePool, session_id: &str, events: &[(EventType, Value)]) {
        for (event_type, payload) in events {
            append(pool, session_id, *event_type, payload.clone())
                .await
                .unwrap();
        }
    }

    /// The shape a real tool-using turn produces. Only the *last* message is
    /// the answer — concatenating the narration in front of it would make a
    /// `capture: json` reply unparseable and route the graph on a verdict the
    /// agent never gave (#45).
    #[tokio::test]
    async fn the_final_message_excludes_narration_before_a_tool_call() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (EventType::HumanMessage, json!({ "text": "review this" })),
                (
                    EventType::AssistantMessage,
                    json!({ "text": "I'll read the diff first." }),
                ),
                (
                    EventType::ToolCall,
                    json!({ "tool": "Read", "input": {"path": "a.rs"} }),
                ),
                (
                    EventType::ToolResult,
                    json!({ "tool": "Read", "output": "a huge file" }),
                ),
                (
                    EventType::AssistantMessage,
                    json!({ "text": r#"{"outcome": "approved"}"# }),
                ),
            ],
        )
        .await;

        let text = final_assistant_text_for_session(&pool, &session_id)
            .await
            .unwrap();
        assert_eq!(text, r#"{"outcome": "approved"}"#);
        assert!(
            serde_json::from_str::<Value>(&text).is_ok(),
            "the captured reply has to parse"
        );
    }

    /// Text blocks of one message are concatenated with no separator: a JSON
    /// document split mid-string must survive reassembly, and a newline
    /// inserted inside a string literal would not be valid JSON.
    #[tokio::test]
    async fn the_final_messages_blocks_are_concatenated_in_order() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": r#"{"comments": "he"# }),
                ),
                (EventType::AssistantMessage, json!({ "text": r#"llo"}"# })),
            ],
        )
        .await;

        let text = final_assistant_text_for_session(&pool, &session_id)
            .await
            .unwrap();
        assert_eq!(text, r#"{"comments": "hello"}"#);
        assert!(serde_json::from_str::<Value>(&text).is_ok());
    }

    /// `run_stderr_reader` turns every non-empty stderr line into an `error`
    /// event on this session, and a Node CLI prints deprecation and update
    /// banners there — often *after* its final message. Treating any
    /// non-`assistant_message` row as a message boundary would leave nothing
    /// to capture, and a `capture: json` stage would fall back to `done` and
    /// route on a verdict the agent never gave.
    #[tokio::test]
    async fn stderr_chatter_after_the_reply_does_not_erase_it() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": r#"{"outcome": "approved"}"# }),
                ),
                (
                    EventType::Error,
                    json!({ "message": "(node:123) DeprecationWarning: ..." }),
                ),
            ],
        )
        .await;

        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            r#"{"outcome": "approved"}"#
        );
    }

    /// `session_meta`, and the engine's own `turn_outcome` entry against this
    /// same session, are likewise not message boundaries — the latter would make
    /// a second read of the same session return nothing.
    #[tokio::test]
    async fn session_and_engine_events_are_not_message_boundaries() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::SessionMeta,
                    json!({ "adapter_session_id": "s-1" }),
                ),
                (EventType::AssistantMessage, json!({ "text": "approved" })),
                (
                    EventType::TurnOutcome,
                    json!({ "stage": "review", "outcome": "approved" }),
                ),
            ],
        )
        .await;

        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            "approved"
        );
    }

    /// A single-shot turn's `result` line lands *after* its reply (#70) —
    /// were it classified as a boundary, `finish_turn` would read back an
    /// empty string right when a `capture:` stage needs the verdict.
    #[tokio::test]
    async fn a_trailing_turn_completed_is_not_a_message_boundary() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": r#"{"outcome": "approved"}"# }),
                ),
                (EventType::TurnCompleted, json!({ "is_error": false })),
            ],
        )
        .await;

        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            r#"{"outcome": "approved"}"#
        );
    }

    /// A `thinking` block precedes the text of the same message; it is not
    /// something the agent said to us and must not reach the capture.
    #[tokio::test]
    async fn the_final_message_excludes_thinking() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::Thinking,
                    json!({ "text": "hmm, is this approved?" }),
                ),
                (EventType::AssistantMessage, json!({ "text": "approved" })),
            ],
        )
        .await;

        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            "approved"
        );
    }

    /// A turn that ended mid-tool-call never gave a final answer, and
    /// inventing one out of its earlier narration would be worse than none.
    #[tokio::test]
    async fn a_turn_that_ended_on_a_tool_call_has_no_final_message() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": "let me look" }),
                ),
                (EventType::ToolCall, json!({ "tool": "Read" })),
            ],
        )
        .await;

        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            ""
        );
    }

    #[tokio::test]
    async fn a_run_that_said_nothing_has_no_final_message() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            ""
        );
    }

    /// One session is one turn on the capture path, but a chat session accumulates
    /// several — and "the last thing said" stays correct for those too.
    #[tokio::test]
    async fn the_final_message_is_the_latest_turns_answer() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (EventType::HumanMessage, json!({ "text": "first" })),
                (EventType::AssistantMessage, json!({ "text": "answer one" })),
                (EventType::HumanMessage, json!({ "text": "second" })),
                (EventType::AssistantMessage, json!({ "text": "answer two" })),
            ],
        )
        .await;

        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            "answer two"
        );
    }

    fn report_outcome_call(outcome: &str) -> (EventType, Value) {
        let tool = qualified_report_outcome_tool_name();
        (
            EventType::ToolCall,
            json!({
                "tool_use_id": "toolu_1",
                "tool": tool,
                "input": { "outcome": outcome, "summary": "" },
            }),
        )
    }

    #[tokio::test]
    async fn last_report_outcome_for_run_reads_the_tool_calls_input() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": "reviewing now" }),
                ),
                report_outcome_call("approved"),
            ],
        )
        .await;

        let report = last_report_outcome_for_session(&pool, &session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report["outcome"], "approved");
    }

    /// The *last* call wins, same as `final_assistant_text_for_session`'s "last
    /// thing said" rule — a model that calls the tool twice (a correction,
    /// or a retry after a validation error) should have its final word taken
    /// as the verdict, not its first.
    #[tokio::test]
    async fn last_report_outcome_for_run_prefers_the_most_recent_call() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                report_outcome_call("changes_requested"),
                report_outcome_call("approved"),
            ],
        )
        .await;

        let report = last_report_outcome_for_session(&pool, &session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report["outcome"], "approved");
    }

    /// A stage result is task-scoped bookkeeping. Whatever its capture says —
    /// here deliberately shaped like a reply, a report call and a completion —
    /// it is on the task's timeline but is no part of any session's reply,
    /// report or stage trail.
    #[tokio::test]
    async fn a_stage_result_is_on_the_timeline_but_never_a_reply_report_or_trail_entry() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        let task_id = sessions::get(&pool, &session_id)
            .await
            .unwrap()
            .unwrap()
            .task_id;
        append_all(
            &pool,
            &session_id,
            &[
                report_outcome_call("approved"),
                (
                    EventType::AssistantMessage,
                    json!({ "text": "the real reply" }),
                ),
            ],
        )
        .await;
        let result = append_for_task(
            &pool,
            &task_id,
            EventType::StageResult,
            json!({
                "source_stage": "chatting", "source_kind": "agent_turn",
                "outcome": "done", "destination_stage": "next",
                "capture_present": true,
                "capture": {
                    "text": "A FORGED REPLY",
                    "tool": report_outcome_call("rejected").1,
                    "is_error": false,
                },
                "previous_result_id": null,
            }),
        )
        .await
        .unwrap();
        append_all(
            &pool,
            &session_id,
            &[(EventType::TurnCompleted, json!({ "is_error": false }))],
        )
        .await;

        // On the task's timeline, normally.
        assert!(
            list_for_task(&pool, &task_id)
                .await
                .unwrap()
                .iter()
                .any(|e| e.id == result.id && e.event_type == EventType::StageResult)
        );
        // Not in the session's events, not the stage trail, and neither the
        // final reply nor the report changed.
        assert!(
            list_for_session(&pool, &session_id)
                .await
                .unwrap()
                .iter()
                .all(|e| e.id != result.id)
        );
        assert!(list_stage_trail(&pool, &task_id).await.unwrap().is_empty());
        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            "the real reply"
        );
        let report = last_report_outcome_for_session(&pool, &session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report["outcome"], "approved");
    }

    /// Directly: a stage result never closes an assistant message, whatever
    /// session query would reach it.
    #[test]
    fn a_stage_result_is_transparent_to_message_boundaries() {
        assert!(!ends_a_message("stage_result"));
        // The neighbours that do close one are unchanged.
        assert!(ends_a_message("tool_call"));
        assert!(ends_a_message("human_message"));
        assert!(!ends_a_message("stage_entered"));
    }

    /// A tool call to something else entirely (a coder reading a file, say)
    /// must not be mistaken for a verdict.
    #[tokio::test]
    async fn last_report_outcome_for_run_ignores_other_tool_calls() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[(
                EventType::ToolCall,
                json!({
                    "tool_use_id": "toolu_1",
                    "tool": "Read",
                    "input": { "path": "a.rs" },
                }),
            )],
        )
        .await;

        assert_eq!(
            last_report_outcome_for_session(&pool, &session_id)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn last_report_outcome_for_run_is_none_when_the_tool_was_never_called() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[(EventType::AssistantMessage, json!({ "text": "approved" }))],
        )
        .await;

        assert_eq!(
            last_report_outcome_for_session(&pool, &session_id)
                .await
                .unwrap(),
            None
        );
    }

    /// #90: a sub-agent's report is not the stage's verdict. The CLI streams
    /// sub-agent tool calls on the same stdout, marked with the id of the
    /// `Agent` call that spawned them, and a delegated helper calling
    /// `report_outcome` must not end or route the main agent's stage.
    #[tokio::test]
    async fn last_report_outcome_for_run_ignores_a_sub_agents_report() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        let tool = qualified_report_outcome_tool_name();

        append_all(
            &pool,
            &session_id,
            &[
                report_outcome_call("changes_requested"),
                (
                    EventType::ToolCall,
                    json!({
                        "tool_use_id": "toolu_sub",
                        "tool": tool,
                        "input": { "outcome": "approved", "summary": "" },
                        "parent_tool_use_id": "toolu_agent",
                    }),
                ),
            ],
        )
        .await;

        let report = last_report_outcome_for_session(&pool, &session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report["outcome"], "changes_requested");
    }

    /// #90: a call the tool rejected (an outcome not on the stage's list)
    /// doesn't count, so an agent that reported a valid outcome and then
    /// retried with a bad one still routes on the one that was accepted.
    #[tokio::test]
    async fn last_report_outcome_for_run_ignores_a_rejected_call() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        let tool = qualified_report_outcome_tool_name();

        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::ToolCall,
                    json!({
                        "tool_use_id": "toolu_ok",
                        "tool": tool,
                        "input": { "outcome": "approved", "summary": "" },
                    }),
                ),
                (
                    EventType::ToolResult,
                    json!({ "tool_use_id": "toolu_ok", "tool": tool, "output": "ok", "is_error": false }),
                ),
                (
                    EventType::ToolCall,
                    json!({
                        "tool_use_id": "toolu_bad",
                        "tool": tool,
                        "input": { "outcome": "lgtm", "summary": "" },
                    }),
                ),
                (
                    EventType::ToolResult,
                    json!({ "tool_use_id": "toolu_bad", "tool": tool, "output": "not allowed", "is_error": true }),
                ),
            ],
        )
        .await;

        let report = last_report_outcome_for_session(&pool, &session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report["outcome"], "approved");
    }

    /// #90: a report that arrives after the turn already completed can't
    /// change the verdict the completion was decided on.
    #[tokio::test]
    async fn last_report_outcome_for_run_ignores_a_call_after_completion() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        let tool = qualified_report_outcome_tool_name();

        append_all(
            &pool,
            &session_id,
            &[
                report_outcome_call("approved"),
                (
                    EventType::ToolCall,
                    json!({
                        "tool_use_id": "toolu_late",
                        "tool": tool,
                        "input": { "outcome": "changes_requested", "summary": "" },
                        "after_completion": true,
                    }),
                ),
            ],
        )
        .await;

        let report = last_report_outcome_for_session(&pool, &session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report["outcome"], "approved");
    }

    /// #90: in the #88 incident a background sub-agent's narration landed as
    /// ordinary assistant messages on the coder's session. Those, and anything
    /// said after the turn completed, are not the main agent's answer.
    #[tokio::test]
    async fn the_final_message_skips_sub_agent_and_post_completion_text() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": "the verdict" }),
                ),
                (
                    EventType::AssistantMessage,
                    json!({ "text": "Now the CLI side.", "parent_tool_use_id": "toolu_agent" }),
                ),
                (EventType::TurnCompleted, json!({ "is_error": false })),
                (
                    EventType::AssistantMessage,
                    json!({ "text": "one more thing", "after_completion": true }),
                ),
            ],
        )
        .await;

        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            "the verdict"
        );
    }

    /// #90: a daemon nudge is a new prompt, so the answer before it isn't
    /// part of the answer after it.
    #[tokio::test]
    async fn a_nudge_ends_the_previous_answer() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;

        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": "still waiting" }),
                ),
                (EventType::TurnCompleted, json!({ "is_error": false })),
                (
                    EventType::SessionNote,
                    json!({ "kind": "nudge", "message": "asked the agent to report" }),
                ),
                (EventType::AssistantMessage, json!({ "text": "all done" })),
            ],
        )
        .await;

        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            "all done"
        );
    }

    /// #271: the CLI's job list can change between the final reply and its
    /// `result`; that must not erase the reply. A nudge still ends a message.
    #[tokio::test]
    async fn a_background_jobs_note_does_not_end_the_final_answer() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": "final answer" }),
                ),
                (
                    EventType::SessionNote,
                    json!({ "kind": "background_jobs", "message": "no background jobs running" }),
                ),
                (EventType::TurnCompleted, json!({ "is_error": false })),
            ],
        )
        .await;
        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            "final answer"
        );

        let other = seed_session(&pool).await;
        append_all(
            &pool,
            &other,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": "final answer" }),
                ),
                (
                    EventType::SessionNote,
                    json!({ "kind": "nudge", "message": "asked the agent to report" }),
                ),
                (EventType::TurnCompleted, json!({ "is_error": false })),
            ],
        )
        .await;
        assert_eq!(
            final_assistant_text_for_session(&pool, &other)
                .await
                .unwrap(),
            ""
        );
    }

    /// The main agent starting another execution after its final text (omp's
    /// `agent_start`) is only an activity note: it must not erase the reply.
    /// Built from the production event so the payload and the query agree.
    #[tokio::test]
    async fn execution_start_notes_preserve_the_final_answer() {
        use crate::adapter::{AgentEvent, BackgroundJob};
        let started = AgentEvent::ExecutionStarted;
        assert_eq!(started.event_type(), EventType::SessionNote);
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        let pending_clear = AgentEvent::BackgroundJobs {
            running: Vec::<BackgroundJob>::new(),
            pending: false,
        };
        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": "the exact final answer" }),
                ),
                (started.event_type(), started.payload()),
                (EventType::TurnCompleted, json!({ "is_error": false })),
                (pending_clear.event_type(), pending_clear.payload()),
            ],
        )
        .await;
        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            "the exact final answer"
        );

        // A nudge between the old answer and the start still ends it, so the
        // transparent note is the only thing that changed.
        let other = seed_session(&pool).await;
        append_all(
            &pool,
            &other,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": "the old answer" }),
                ),
                (
                    EventType::SessionNote,
                    json!({ "kind": "nudge", "message": "asked the agent to report" }),
                ),
                (started.event_type(), started.payload()),
                (EventType::TurnCompleted, json!({ "is_error": false })),
            ],
        )
        .await;
        assert_eq!(
            final_assistant_text_for_session(&pool, &other)
                .await
                .unwrap(),
            ""
        );

        // A start inside a helper's output stays helper output, and a start
        // after completion is not part of the answer either.
        let helper = seed_session(&pool).await;
        let mut after = started.payload();
        after["after_completion"] = json!(true);
        append_all(
            &pool,
            &helper,
            &[
                (EventType::AssistantMessage, json!({ "text": "reply" })),
                (EventType::TurnCompleted, json!({ "is_error": false })),
                (started.event_type(), after),
                (
                    EventType::AssistantMessage,
                    json!({ "text": "late", "after_completion": true }),
                ),
            ],
        )
        .await;
        assert_eq!(
            final_assistant_text_for_session(&pool, &helper)
                .await
                .unwrap(),
            "reply"
        );
    }

    /// #414: the final job-wait message is a new prompt, so the answer before
    /// it isn't part of the answer after it; a transparent note after the
    /// later text (`background_jobs`) does not cut that text off.
    #[tokio::test]
    async fn a_job_wait_final_note_ends_the_previous_answer() {
        let pool = connect_in_memory().await.unwrap();
        let session_id = seed_session(&pool).await;
        let note = |kind: &str| {
            (
                EventType::SessionNote,
                json!({ "kind": kind, "message": "note" }),
            )
        };
        append_all(
            &pool,
            &session_id,
            &[
                (
                    EventType::AssistantMessage,
                    json!({ "text": "earlier: still waiting on the gate" }),
                ),
                (EventType::TurnCompleted, json!({ "is_error": false })),
                note("job_wait_final"),
                (
                    EventType::AssistantMessage,
                    json!({ "text": "later: stopped the gate, nothing finished" }),
                ),
                note("background_jobs"),
            ],
        )
        .await;

        assert_eq!(
            final_assistant_text_for_session(&pool, &session_id)
                .await
                .unwrap(),
            "later: stopped the gate, nothing finished"
        );
    }

    /// The notes written when a turn ends leave its captured answer intact.
    #[tokio::test]
    async fn the_leftover_notes_do_not_end_the_final_answer() {
        for kind in ["leftovers_killed", "leftovers_unchecked"] {
            let pool = connect_in_memory().await.unwrap();
            let session_id = seed_session(&pool).await;
            append_all(
                &pool,
                &session_id,
                &[
                    (
                        EventType::AssistantMessage,
                        json!({ "text": "final answer" }),
                    ),
                    (EventType::TurnCompleted, json!({ "is_error": false })),
                    (
                        EventType::SessionNote,
                        json!({ "kind": kind, "message": "note" }),
                    ),
                ],
            )
            .await;
            assert_eq!(
                final_assistant_text_for_session(&pool, &session_id)
                    .await
                    .unwrap(),
                "final answer",
                "{kind}"
            );
        }
    }

    #[tokio::test]
    async fn branch_helpers_write_exact_task_scoped_payloads() {
        let pool = connect_in_memory().await.unwrap();
        let session = seed_session(&pool).await;
        let task_id = sessions::get(&pool, &session)
            .await
            .unwrap()
            .unwrap()
            .task_id;
        append_branch_started(&pool, &task_id, "panel", "sec", "agent_turn", 1, None)
            .await
            .unwrap();
        append_branch_finished(
            &pool,
            &task_id,
            "panel",
            "sec",
            1,
            BranchEnd::Done { result: "clean" },
        )
        .await
        .unwrap();
        append_branch_finished(
            &pool,
            &task_id,
            "panel",
            "perf",
            1,
            BranchEnd::Failed { reason: "boom" },
        )
        .await
        .unwrap();
        append_branch_started(
            &pool,
            &task_id,
            "panel",
            "sec",
            "agent_turn",
            1,
            Some("retry"),
        )
        .await
        .unwrap();
        let got: Vec<_> = list_for_task(&pool, &task_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.session_id.is_none() && e.event_type != EventType::StageEntered)
            .collect();
        assert_eq!(got.len(), 4);
        assert!(got.iter().all(|e| e.session_id.is_none()));
        assert_eq!(got[0].event_type, EventType::BranchStarted);
        assert_eq!(
            got[0].payload,
            json!({"group":"panel","branch":"sec","kind":"agent_turn","entry":1,"via":null})
        );
        assert_eq!(got[1].event_type, EventType::BranchFinished);
        assert_eq!(
            got[1].payload,
            json!({"group":"panel","branch":"sec","entry":1,"state":"done","result":"clean"})
        );
        assert_eq!(
            got[2].payload,
            json!({"group":"panel","branch":"perf","entry":1,"state":"failed","reason":"boom"})
        );
        assert_eq!(got[3].payload["via"], "retry");
    }
}
