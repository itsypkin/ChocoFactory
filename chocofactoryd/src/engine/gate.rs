//! `human_gate` stages: entering one (with or without a watcher) and
//! answering one with a reply through choco (#59, #175).

use super::operator;
use super::stage_capture::derive_capture;
use super::*;
use crate::workflow_def::ReplyMarker;

/// The outcome a reply chose, and what is left of the reply once the marker
/// lines are taken out.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReplyVerdict<'a> {
    pub outcome: &'a str,
    pub review: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplyMarkerError {
    /// No line of the reply is a marker.
    NoMarker,
    /// Markers for different outcomes. `found` lists the distinct marker
    /// lines present, in the order the gate declares them.
    Conflict { found: Vec<String> },
}

/// A reply line as markers are compared: trailing spaces, tabs and `\r`
/// removed, leading whitespace kept.
fn strip_reply_line(line: &str) -> String {
    line.trim_end_matches([' ', '\t', '\r']).to_string()
}

/// The distinct lines of `text` that are non-blank, in first-seen order, when
/// every non-blank line is one of `marker_lines`; `None` otherwise (including
/// for a blank text).
fn only_marker_lines(text: &str, marker_lines: &[String]) -> Option<Vec<String>> {
    let mut found: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let stripped = strip_reply_line(line);
        if stripped.is_empty() {
            continue;
        }
        if !marker_lines.contains(&stripped) {
            return None;
        }
        if !found.contains(&stripped) {
            found.push(stripped);
        }
    }
    if found.is_empty() { None } else { Some(found) }
}

/// Reads a reply's verdict from its marker lines.
///
/// This is the same line rule as the `VERDICT` and `REVIEW_VERDICT` filters
/// in `workflows/scripts/await-review.sh`, which apply it to comment bodies
/// and review bodies. (On GitHub a review's `APPROVED` or
/// `CHANGES_REQUESTED` state also votes; a reply has no such state.) A line counts when, with trailing
/// spaces, tabs and `\r` removed, it equals a marker exactly (case-sensitive,
/// leading whitespace is not ignored). The case table
/// `chocofactoryd/tests/fixtures/review-markers.json` defines it, and both
/// implementations are tested against that table.
///
/// Where they differ: a comment with two markers resolves to
/// `REQUEST_CHANGES` on GitHub, which cannot refuse a posted comment, while a
/// reply is refused (`Conflict`). The same marker twice is one outcome.
///
/// `review` is the reply with every marker line removed and the other lines
/// kept exactly as typed, minus leading and trailing blank lines.
pub(crate) fn reply_verdict<'a>(
    text: &str,
    markers: &'a [ReplyMarker],
) -> Result<ReplyVerdict<'a>, ReplyMarkerError> {
    let mut found: Vec<&'a ReplyMarker> = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        let stripped = strip_reply_line(line);
        match markers.iter().find(|m| m.line == stripped) {
            Some(marker) => {
                if !found.iter().any(|f| f.line == marker.line) {
                    found.push(marker);
                }
            }
            None => kept.push(line),
        }
    }

    let mut outcomes: Vec<&'a str> = Vec::new();
    for marker in &found {
        if !outcomes.contains(&marker.then.as_str()) {
            outcomes.push(marker.then.as_str());
        }
    }
    let outcome = match outcomes.as_slice() {
        [] => return Err(ReplyMarkerError::NoMarker),
        [one] => *one,
        _ => {
            let found = markers
                .iter()
                .filter(|m| found.iter().any(|f| f.line == m.line))
                .map(|m| m.line.clone())
                .collect();
            return Err(ReplyMarkerError::Conflict { found });
        }
    };

    let is_blank = |line: &&str| strip_reply_line(line).is_empty();
    let start = kept.iter().position(|l| !is_blank(l)).unwrap_or(kept.len());
    let end = kept
        .iter()
        .rposition(|l| !is_blank(l))
        .map_or(start, |i| i + 1);
    Ok(ReplyVerdict {
        outcome,
        review: kept[start..end].join("\n"),
    })
}

impl WorkflowEngine {
    /// Enters a `human_gate`: pauses the task for a person, and when the
    /// gate declares a `watch:` starts that watcher too.
    pub(super) async fn enter_gate(
        self: &Arc<Self>,
        entry: &StageEntry<'_>,
    ) -> Result<(), EngineError> {
        let StageKind::HumanGate { capture, .. } = &entry.stage_def.kind else {
            unreachable!("enter_gate is only called for HumanGate stages")
        };
        match entry.stage_def.watch() {
            Some(watch) => self.start_watch(entry, watch, *capture).await,
            None => Ok(()),
        }
    }

    /// A reply through choco to the gate the task is waiting at. `task` and
    /// `state` were read under the task lock, which the caller still holds, so
    /// the verdict, the transition and the commit all see one task.
    ///
    /// Without `markers:` the reply is the resume signal itself: outcome
    /// `resumed`, the text captured verbatim (#59). With them, the reply must
    /// carry a marker line, which picks the outcome, and the capture is the
    /// reply without its marker lines. A refused reply returns before
    /// anything is recorded or written, and leaves the watcher running.
    ///
    /// An accepted one commits its `human_message`, its entry in the operator
    /// list (the text as typed, markers included), the stage result and the
    /// move in one transaction.
    pub(super) async fn reply_to_gate_locked(
        self: &Arc<Self>,
        task: &Task,
        definition: &Arc<WorkflowDefinition>,
        state: &WorkflowState,
        text: &str,
    ) -> Result<SendOutcome, SendMessageOrResumeError> {
        let task_id = task.id.as_str();
        let gate = state.current_stage.as_str();
        let (capture, markers) = match definition.stages.get(gate).map(|stage| &stage.kind) {
            Some(StageKind::HumanGate {
                capture, markers, ..
            }) => (capture, markers),
            _ => unreachable!("reply_to_gate_locked is only called at a human_gate stage"),
        };

        let (outcome, captured, note) = if markers.is_empty() {
            // A reply that is only other gates' verdict markers would be
            // taken as a note and start a paid lap (#179): refuse it before
            // anything is recorded.
            let mut marker_lines: Vec<String> = Vec::new();
            for stage in definition.stages.values() {
                if let StageKind::HumanGate { markers, .. } = &stage.kind {
                    for marker in markers {
                        if !marker_lines.contains(&marker.line) {
                            marker_lines.push(marker.line.clone());
                        }
                    }
                }
            }
            if let Some(found) = only_marker_lines(text, &marker_lines) {
                let resumes_to = definition.stages[gate].on.get("resumed").cloned();
                let rewatch = timed_out_watch(definition, gate, &state.payload).is_some();
                return Err(SendMessageOrResumeError::ReplyIsOnlyMarkers {
                    task_id: task_id.to_string(),
                    stage: gate.to_string(),
                    found,
                    resumes_to,
                    rewatch,
                });
            }
            let (captured, note) =
                derive_capture(*capture, text, task_id, gate, "the human's message");
            ("resumed", captured, note)
        } else {
            let verdict = match reply_verdict(text, markers) {
                Ok(verdict) => verdict,
                Err(ReplyMarkerError::NoMarker) => {
                    return Err(SendMessageOrResumeError::ReplyNeedsMarker {
                        stage: gate.to_string(),
                        markers: markers.iter().map(|m| m.line.clone()).collect(),
                    });
                }
                Err(ReplyMarkerError::Conflict { found }) => {
                    return Err(SendMessageOrResumeError::ReplyHasConflictingMarkers {
                        stage: gate.to_string(),
                        found,
                    });
                }
            };
            let (captured, note) = derive_capture(
                *capture,
                &verdict.review,
                task_id,
                gate,
                "the human's message",
            );
            (verdict.outcome, captured, note)
        };

        // No `session` exists for a `human_gate`, so the event is task-scoped.
        // It records what the reply asked for, in the text as typed.
        let reply = operator::Message {
            text,
            session_id: None,
            outcome: Some(outcome),
            note: note.as_deref(),
        };
        let advanced = self
            .advance_locked(
                task_id,
                definition,
                outcome,
                Some(gate),
                captured,
                Some(&reply),
            )
            .await;
        let departed = match advanced {
            Ok(departed) => departed,
            // Nothing committed, so nothing was recorded.
            // The benign races: the transition was refused before it was
            // written (no `on:` edge for the outcome, say), so there's
            // nothing to rescue and the watcher keeps running.
            // `is_benign_resume_race` is also what `api/error.rs`'s
            // `SendMessageOrResumeError` → `ApiError` mapping calls,
            // which maps these same variants to 409.
            Err(err) if err.is_benign_resume_race() => {
                return Err(SendMessageOrResumeError::Advance(err));
            }
            // Anything else — a failed write or commit — leaves the task at
            // the gate, and it is marked `stuck` there. "Stuck" must mean
            // nothing is running for the gate, so its watcher is stopped,
            // still under the task lock: one that outlived the mark could
            // advance a stuck task, and a retry would start a second one.
            Err(err) => {
                self.abort_detached_runners(task_id).await;
                let reason = format!("stage '{gate}': resumed but the transition failed: {err}");
                return Err(self.rescue_gate_reply(task_id, &reason, err).await);
            }
        };
        let Some(message) = departed.message else {
            unreachable!("a departure given a reply commits its message")
        };
        let terminal = definition
            .stages
            .get(&departed.next_stage)
            .is_some_and(|stage| matches!(stage.kind, StageKind::Terminal));
        let mut sent = SendOutcome {
            action: SendAction::GateAnswer,
            message_id: message.id,
            recorded_at: message.recorded_at,
            // A paused task's departure is recorded and its next stage held.
            held: is_pause_status(&task.status) && !terminal,
        };
        let Err(err) = departed.entered else {
            return Ok(sent);
        };
        // The answer is committed and stays: the task is already past the
        // gate, so it is marked `stuck` where it now is, and `retry` re-enters
        // that stage without asking for the answer again. Mirrors the
        // catch-alls in `finish_detached`/`finish_turn` (#61).
        let next = &departed.next_stage;
        let reason = if next == gate {
            format!("stage '{gate}': resumed but the transition failed: {err}")
        } else {
            format!("stage '{next}': could not be entered after '{gate}' was resumed: {err}")
        };
        sent.held = false;
        Err(SendMessageOrResumeError::AfterCommit {
            recorded: Box::new(sent),
            source: Box::new(self.rescue_gate_reply(task_id, &reason, err).await),
        })
    }

    /// Marks a task `stuck` after a gate reply failed, and returns that
    /// failure — saying so as well when the mark could not be written.
    async fn rescue_gate_reply(
        &self,
        task_id: &str,
        reason: &str,
        err: EngineError,
    ) -> SendMessageOrResumeError {
        tracing::error!(task_id, reason, "task wedged: {reason}");
        // `enter_stage` already appends its own `Error` event for a template
        // failure — see `mark_stuck`'s doc comment.
        let mark = self
            .mark_stuck(task_id, reason, matches!(err, EngineError::Template { .. }))
            .await;
        let failure = SendMessageOrResumeError::Advance(err);
        if mark == StuckMark::WriteFailed {
            SendMessageOrResumeError::RescueFailed(Box::new(failure))
        } else {
            failure
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markers() -> Vec<ReplyMarker> {
        vec![
            ReplyMarker {
                line: "/request-changes".into(),
                then: "changes_requested".into(),
            },
            ReplyMarker {
                line: "/approve".into(),
                then: "approved".into(),
            },
        ]
    }

    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        body: String,
        choco: String,
    }

    fn cases() -> Vec<Case> {
        serde_json::from_str(include_str!("../../tests/fixtures/review-markers.json")).unwrap()
    }

    #[test]
    fn reply_verdict_matches_the_shared_case_table() {
        let markers = markers();
        let cases = cases();
        assert!(cases.len() >= 16);
        for case in cases {
            let got = crate::engine::reply_verdict(&case.body, &markers);
            let label = match &got {
                Ok(v) => v.outcome.to_string(),
                Err(ReplyMarkerError::NoMarker) => "refused_no_marker".to_string(),
                Err(ReplyMarkerError::Conflict { .. }) => "refused_conflict".to_string(),
            };
            assert_eq!(label, case.choco, "case '{}'", case.name);
            if let Ok(v) = got {
                for line in v.review.split('\n') {
                    let stripped = line.trim_end_matches([' ', '\t', '\r']);
                    assert!(
                        !markers.iter().any(|m| m.line == stripped),
                        "case '{}': review still has a marker line {line:?}",
                        case.name
                    );
                }
            }
        }
    }

    #[test]
    fn review_text_drops_markers_and_edge_blank_lines() {
        let markers = markers();
        let by_name = |name: &str| {
            cases()
                .into_iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("no case '{name}'"))
        };
        let v = crate::engine::reply_verdict(&by_name("prose then marker").body, &markers).unwrap();
        assert_eq!(v.review, "Two things.");
        let v = crate::engine::reply_verdict(&by_name("bare approve").body, &markers).unwrap();
        assert_eq!(v.review, "");
    }

    #[test]
    fn review_keeps_other_lines_exactly_as_typed() {
        let markers = markers();
        let v = crate::engine::reply_verdict("\n  a \r\n\n/approve\n b\t\n\n", &markers).unwrap();
        assert_eq!(v.review, "  a \r\n\n b\t");
    }

    #[test]
    fn conflict_lists_the_found_lines_in_marker_order() {
        let markers = markers();
        let by = cases()
            .into_iter()
            .find(|c| c.name == "both markers")
            .unwrap();
        assert_eq!(
            crate::engine::reply_verdict(&by.body, &markers),
            Err(ReplyMarkerError::Conflict {
                found: vec!["/request-changes".into(), "/approve".into()]
            })
        );
    }

    #[test]
    fn two_lines_for_one_outcome_are_not_a_conflict() {
        let markers = vec![
            ReplyMarker {
                line: "/ok".into(),
                then: "approved".into(),
            },
            ReplyMarker {
                line: "/approve".into(),
                then: "approved".into(),
            },
        ];
        let v = crate::engine::reply_verdict("/ok\n/approve", &markers).unwrap();
        assert_eq!(v.outcome, "approved");
    }
}
