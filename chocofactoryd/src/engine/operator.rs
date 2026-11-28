//! Operator messages: what an operator sent with `task send`, kept as
//! standing context for every later agent launch.
//!
//! The ordered list lives in `workflow_state.payload.operator_messages`. It
//! is engine-owned and append-only, and array order is the only order that
//! counts. Every entry is written by [`write_message`], in the same
//! transaction as its `human_message` event, under the task lock. No template
//! can read it: [`with_context`] appends it, as literal text, after a prompt
//! has been rendered.

use chocofactory_core::models::{Event, EventType};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::EngineError;
use crate::db::events;

pub(crate) const OPERATOR_MESSAGES_KEY: &str = "operator_messages";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OperatorMessage {
    /// The `human_message` event's id.
    pub(crate) id: String,
    /// That event's time. Diagnostic only.
    pub(crate) recorded_at: DateTime<Utc>,
    /// Exactly what was submitted.
    pub(crate) text: String,
}

/// The messages kept in `payload`, oldest first. A payload without the list
/// is a task nothing was sent to. A list that is present but unreadable is an
/// error: reading it as empty would silently drop standing instructions.
pub(crate) fn history(payload: &Value) -> Result<Vec<OperatorMessage>, EngineError> {
    let Some(object) = payload.as_object() else {
        return Err(EngineError::OperatorHistory(
            "the workflow payload is not a JSON object".to_string(),
        ));
    };
    match object.get(OPERATOR_MESSAGES_KEY) {
        None => Ok(Vec::new()),
        Some(list) => serde_json::from_value(list.clone())
            .map_err(|err| EngineError::OperatorHistory(err.to_string())),
    }
}

/// What the `human_message` event of one send records beside its `text`.
pub(super) struct Message<'a> {
    pub(super) text: &'a str,
    /// The session a chat handoff relays into; `None` records the event on
    /// the task alone.
    pub(super) session_id: Option<&'a str>,
    /// A gate answer's chosen outcome, and its capture note.
    pub(super) outcome: Option<&'a str>,
    pub(super) note: Option<&'a str>,
}

/// Writes `message`'s `human_message` event on the caller's transaction and
/// appends the matching entry to `payload`, which the caller must write in
/// that same transaction. The entry's id and time are the event's own.
pub(super) async fn write_message(
    conn: &mut sqlx::SqliteConnection,
    task_id: &str,
    message: &Message<'_>,
    payload: &mut Value,
) -> Result<OperatorMessage, EngineError> {
    // Refuses an unreadable list before anything is written.
    history(payload)?;
    let mut audit = json!({ "text": message.text });
    if let Some(outcome) = message.outcome {
        audit["outcome"] = json!(outcome);
    }
    if let Some(note) = message.note {
        audit["note"] = json!(note);
    }
    let event: Event = match message.session_id {
        Some(session_id) => {
            events::append_on(conn, session_id, EventType::HumanMessage, audit).await?
        }
        None => events::append_for_task_on(conn, task_id, EventType::HumanMessage, audit).await?,
    };
    let entry = OperatorMessage {
        id: event.id,
        recorded_at: event.created_at,
        text: message.text.to_string(),
    };
    // `history` above proved the payload is an object whose list, if any, is
    // an array, so neither fallback below can replace earlier messages.
    let mut list = match payload.get(OPERATOR_MESSAGES_KEY) {
        Some(Value::Array(list)) => list.clone(),
        _ => Vec::new(),
    };
    list.push(json!(entry));
    payload[OPERATOR_MESSAGES_KEY] = Value::Array(list);
    Ok(entry)
}

/// The rules every launched agent is given with the messages. This is prompt
/// policy: the engine delivers the text, it does not enforce what a model
/// does with it.
const AUTHORITY: &str = "## Operator messages (standing authority)

The operator running this task sent the messages below with `choco task send`. Each is quoted \
exactly as sent, oldest first.

- They amend any conflicting requirement in the task spec, a planner's report or a review.
- Where two of them conflict, the later one wins, and only on the point where they conflict. Every \
earlier instruction, requirement and accepted cost that nothing later conflicts with still stands.
- A verdict marker line in a message (for example `/approve`) answered only the gate it was sent \
to then. It asks for no action at any later gate or stage.
- A message that clarifies the task does not turn a first review of the whole branch into a narrow \
review of a correction. A later message that rules explicitly on a review's scope still applies, \
under your usual rules for a bounded review.";

/// `prompt` followed by the operator section, or `prompt` unchanged when
/// nothing was ever sent. The messages are literal text: nothing in them is
/// rendered as a template.
pub(crate) fn with_context(prompt: &str, messages: &[OperatorMessage]) -> String {
    if messages.is_empty() {
        return prompt.to_string();
    }
    let total = messages.len();
    let mut out = format!("{prompt}\n\n{AUTHORITY}\n");
    for (index, message) in messages.iter().enumerate() {
        let number = index + 1;
        let id = &message.id;
        let at = message
            .recorded_at
            .to_rfc3339_opts(SecondsFormat::Micros, true);
        out.push_str(&format!(
            "\n--- operator message {number} of {total} (id {id}, recorded {at}) ---\n{}\n\
             --- end of operator message {number} of {total} (id {id}) ---\n",
            message.text
        ));
    }
    out
}
