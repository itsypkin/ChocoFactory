//! The wire shapes of a plan: ordered steps for independent agents, each of
//! which may wait for other steps and then for a delay.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The ID of the planner's control conversation; never a step.
pub const PLANNER_ID: &str = "@planner";
/// The ID of the follower's control conversation; never a step.
pub const FOLLOWER_ID: &str = "@follower";

/// One step as written in a plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepSpec {
    pub id: String,
    pub role: String,
    /// `None`: the role's default.
    pub cli: Option<String>,
    pub brief: String,
    /// IDs of the steps this one waits for, all of them.
    #[serde(default)]
    pub needs: Vec<String>,
    /// The wait after the needed steps, such as `30s`, `5m` or `24h`, kept as
    /// written. `None`: no wait.
    pub delay: Option<String>,
    /// The step's ticket link, as the plan gave it or as its agent last
    /// reported it.
    pub ticket_url: Option<String>,
}

/// Where one agent of a plan stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Pending,
    Starting,
    Running,
    Blocked,
    Done,
}

/// Where a plan as a whole stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanState {
    Planning,
    Active,
    Paused,
    Done,
    Cancelled,
}

/// A request for a new plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreatePlan {
    pub project_id: String,
    pub space: String,
    pub title: String,
    pub prompt: String,
    pub ticket: Option<String>,
    pub role: Option<String>,
    pub cli: Option<String>,
}

/// A replacement for every step that has not started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplacePending {
    /// The plan revision the list was written against.
    pub revision: i64,
    /// The complete ordered list.
    pub pending: Vec<StepSpec>,
}

/// A session's report that its work is finished.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportDone {
    pub session: String,
    pub result: String,
}

/// A session's report that it cannot go on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportBlocked {
    pub session: String,
    pub reason: String,
}

/// A session's report on its step's ticket and pull request, which finishes
/// nothing. A field left out keeps the stored value, except that a `pr_url`
/// other than the stored one clears the ready mark unless `ready` is given.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportProgress {
    pub session: String,
    pub pr_url: Option<String>,
    /// Whether only the merge is left, as the agent says it.
    pub ready: Option<bool>,
    pub ticket_url: Option<String>,
}

/// What a report, a change of a plan's flags or a recovery recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanAction {
    Done,
    Blocked,
    Progress,
    Paused,
    Resumed,
    Cancelled,
    /// A tab was opened on the saved conversation.
    Reopened,
    /// A tab was opened with a new agent.
    Retried,
}

/// The answer to a report, a change of a plan's flags or a recovery: the action
/// that was committed. It says nothing about the plan's state since.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanAck {
    pub plan_id: String,
    /// The step reported on or recovered; absent for a change of the plan's
    /// flags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    pub recorded: PlanAction,
    /// The address of the tab a recovery opened; absent for every other action.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
}

/// A request to recover one agent of a plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoverStep {
    /// A step ID, [`PLANNER_ID`] or [`FOLLOWER_ID`].
    pub target: String,
}

/// A plan as listed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanSummary {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub state: PlanState,
    /// The stored flag, also where `state` is something else.
    pub paused: bool,
    /// How many workers are blocked; the controls aren't counted.
    pub blocked_workers: i64,
    pub revision: i64,
    pub created_at: DateTime<Utc>,
}

/// A plan in full.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanDetail {
    #[serde(flatten)]
    pub summary: PlanSummary,
    pub prompt: String,
    pub ticket: Option<String>,
    pub space_id: String,
    pub cwd: String,
    pub planner: PlanContact,
    pub follower: Option<PlanContact>,
    /// In plan order.
    pub steps: Vec<PlanStep>,
}

/// A control conversation of a plan: its planner or follower.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanContact {
    pub id: String,
    pub role: String,
    pub cli: String,
    pub state: StepState,
    pub session: Option<String>,
    pub terminal: Option<String>,
    pub reason: Option<String>,
    pub launch_error: Option<String>,
}

/// One step of a plan and how far it has got.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanStep {
    pub spec: StepSpec,
    pub state: StepState,
    pub session: Option<String>,
    pub terminal: Option<String>,
    pub result: Option<String>,
    pub reason: Option<String>,
    pub launch_error: Option<String>,
    pub finished_at: Option<DateTime<Utc>>,
    /// The pull request the step's agent reported.
    pub pr_url: Option<String>,
    /// Whether the agent says only the merge is left. It is the agent's own
    /// word; nothing checks it.
    pub ready: bool,
    /// Whether a pending step can start, or why not. `None` for any other step.
    pub readiness: Option<StepReadiness>,
}

/// Whether a step that hasn't started can do so, or the first thing it waits
/// for, in the order of these cases.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepReadiness {
    Ready,
    /// The plan is cancelled.
    Cancelled,
    /// The plan is paused.
    Paused,
    /// The plan contact `id`, its follower or else its planner, has never been
    /// launched successfully.
    Contact {
        id: String,
    },
    /// The needed steps that aren't done, in the order `needs` lists them.
    Needs {
        ids: Vec<String>,
    },
    /// The needed steps are done, and the delay ends at `due_at`.
    Delay {
        due_at: DateTime<Utc>,
    },
    /// The needed steps are done, but there is no instant for the delay to end.
    UnusableDueTime,
}

/// The wording of a readiness, for people.
impl fmt::Display for StepReadiness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StepReadiness::Ready => f.write_str("ready"),
            StepReadiness::Cancelled => f.write_str("the plan is cancelled"),
            StepReadiness::Paused => f.write_str("the plan is paused"),
            StepReadiness::Contact { id } => {
                write!(f, "waiting for the first successful launch of {id}")
            }
            StepReadiness::Needs { ids } => write!(f, "waiting for steps: {}", ids.join(", ")),
            StepReadiness::Delay { due_at } => {
                write!(f, "the step is delayed until {}", due_at.to_rfc3339())
            }
            StepReadiness::UnusableDueTime => {
                f.write_str("the step's due time could not be determined")
            }
        }
    }
}

/// A project's plan roles, as `GET /projects/{id}/plan-roles` answers. It
/// holds no command and no prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRoles {
    pub planner_role: String,
    /// By name.
    pub roles: Vec<PlanRole>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRole {
    pub name: String,
    /// The role's default CLI.
    pub cli: String,
    /// Every CLI the role has a command for, sorted.
    pub clis: Vec<String>,
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    use super::*;

    fn decode<T: DeserializeOwned>(value: &Value) -> Result<T, serde_json::Error> {
        serde_json::from_str(&value.to_string())
    }

    #[track_caller]
    fn rejects<T: DeserializeOwned + Debug>(value: &Value) {
        let err = decode::<T>(value).expect_err(&format!("accepted {value}"));
        assert!(err.is_data(), "{value}: {err}");
    }

    /// `wire` is the canonical form of `typed`, and each `required` field
    /// refuses to be missing, `null` or of another type.
    #[track_caller]
    fn shape<T>(typed: &T, wire: &Value, required: &[&str])
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        assert_eq!(&decode::<T>(wire).unwrap(), typed);
        assert_eq!(&serde_json::to_value(typed).unwrap(), wire);
        rejects::<T>(&Value::Null);
        for &field in required {
            let mut missing = wire.clone();
            missing.as_object_mut().unwrap().remove(field);
            rejects::<T>(&missing);
            let wrong = if wire[field].is_array() {
                json!({})
            } else {
                json!(true)
            };
            for bad in [Value::Null, wrong] {
                let mut value = wire.clone();
                value[field] = bad;
                rejects::<T>(&value);
            }
        }
    }

    /// Omitted and `null` optional fields both read as `none`, which writes
    /// them as `null`.
    #[track_caller]
    fn optional<T>(wire: &Value, none: &T, fields: &[&str])
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let (mut nulls, mut omitted) = (wire.clone(), wire.clone());
        for &field in fields {
            nulls[field] = Value::Null;
            omitted.as_object_mut().unwrap().remove(field);
        }
        assert_eq!(&decode::<T>(&omitted).unwrap(), none);
        assert_eq!(&decode::<T>(&nulls).unwrap(), none);
        assert_eq!(serde_json::to_value(none).unwrap(), nulls);
    }

    #[test]
    fn step_and_plan_states() {
        #[track_caller]
        fn check<T>(all: &[(T, &str)])
        where
            T: Serialize + DeserializeOwned + PartialEq + Debug,
        {
            for (state, name) in all {
                let literal = format!("\"{name}\"");
                assert_eq!(serde_json::to_string(state).unwrap(), literal);
                assert_eq!(&serde_json::from_str::<T>(&literal).unwrap(), state);
            }
            rejects::<T>(&json!("not_a_state"));
        }
        check(&[
            (StepState::Pending, "pending"),
            (StepState::Starting, "starting"),
            (StepState::Running, "running"),
            (StepState::Blocked, "blocked"),
            (StepState::Done, "done"),
        ]);
        check(&[
            (PlanState::Planning, "planning"),
            (PlanState::Active, "active"),
            (PlanState::Paused, "paused"),
            (PlanState::Done, "done"),
            (PlanState::Cancelled, "cancelled"),
        ]);
    }

    #[test]
    fn malformed_plan_inputs() {
        let step = StepSpec {
            id: "build".into(),
            role: "writer".into(),
            cli: Some("claude".into()),
            brief: "Build it".into(),
            needs: vec!["design".into()],
            delay: Some("5m".into()),
            ticket_url: Some("https://t.example/1".into()),
        };
        let step_wire = json!({"id": "build", "role": "writer", "cli": "claude",
            "brief": "Build it", "needs": ["design"], "delay": "5m",
            "ticket_url": "https://t.example/1"});
        shape(&step, &step_wire, &["id", "role", "brief"]);
        let bare = StepSpec {
            cli: None,
            delay: None,
            ticket_url: None,
            ..step.clone()
        };
        optional(&step_wire, &bare, &["cli", "delay", "ticket_url"]);
        let mut value = step_wire.clone();
        value.as_object_mut().unwrap().remove("needs");
        assert_eq!(decode::<StepSpec>(&value).unwrap().needs, [""; 0]);
        value["need"] = json!(["design"]);
        rejects::<StepSpec>(&value);
        for bad in [Value::Null, json!("design"), json!([1])] {
            let mut value = step_wire.clone();
            value["needs"] = bad;
            rejects::<StepSpec>(&value);
        }

        let create = CreatePlan {
            project_id: "p1".into(),
            space: "s1".into(),
            title: "Title".into(),
            prompt: "Prompt".into(),
            ticket: Some("T-1".into()),
            role: Some("lead".into()),
            cli: Some("omp".into()),
        };
        let wire = json!({"project_id": "p1", "space": "s1", "title": "Title",
            "prompt": "Prompt", "ticket": "T-1", "role": "lead", "cli": "omp"});
        shape(&create, &wire, &["project_id", "space", "title", "prompt"]);
        let bare = CreatePlan {
            ticket: None,
            role: None,
            cli: None,
            ..create.clone()
        };
        optional(&wire, &bare, &["ticket", "role", "cli"]);

        let second = StepSpec {
            id: "ship".into(),
            ..step.clone()
        };
        let mut second_wire = step_wire.clone();
        second_wire["id"] = json!("ship");
        let replace = ReplacePending {
            revision: 7,
            pending: vec![step, second],
        };
        let wire = json!({"revision": 7, "pending": [step_wire, second_wire]});
        shape(&replace, &wire, &["revision", "pending"]);
        let mut missing = wire.clone();
        missing["pending"][1]
            .as_object_mut()
            .unwrap()
            .remove("brief");
        let mut null_brief = wire.clone();
        null_brief["pending"][1]["brief"] = Value::Null;
        let mut null_step = wire.clone();
        null_step["pending"][1] = Value::Null;
        for bad in [missing, null_brief, null_step] {
            rejects::<ReplacePending>(&bad);
        }

        let done = ReportDone {
            session: "sess-1".into(),
            result: "Shipped".into(),
        };
        let wire = json!({"session": "sess-1", "result": "Shipped"});
        shape(&done, &wire, &["session", "result"]);
        let blocked = ReportBlocked {
            session: "sess-2".into(),
            reason: "No access".into(),
        };
        let wire = json!({"session": "sess-2", "reason": "No access"});
        shape(&blocked, &wire, &["session", "reason"]);
        let recover = RecoverStep {
            target: "build".into(),
        };
        shape(&recover, &json!({"target": "build"}), &["target"]);
    }

    #[test]
    fn contact_readiness_wire() {
        let held = StepReadiness::Contact {
            id: FOLLOWER_ID.into(),
        };
        let wire = json!({"kind": "contact", "id": "@follower"});
        assert_eq!(serde_json::to_value(&held).unwrap(), wire);
        assert_eq!(decode::<StepReadiness>(&wire).unwrap(), held);
    }

    #[test]
    fn plan_detail_shape() {
        let mut detail = PlanDetail {
            summary: PlanSummary {
                id: "plan-1".into(),
                project_id: "proj-1".into(),
                title: "Title".into(),
                state: PlanState::Active,
                paused: true,
                blocked_workers: 2,
                revision: 3,
                created_at: "2026-01-02T03:04:05Z".parse().unwrap(),
            },
            prompt: "Prompt".into(),
            ticket: None,
            space_id: "space-1".into(),
            cwd: "/Users/me/repo".into(),
            planner: PlanContact {
                id: PLANNER_ID.into(),
                role: "planner-role".into(),
                cli: "claude".into(),
                state: StepState::Running,
                session: Some("sess-p".into()),
                terminal: Some("term-p".into()),
                reason: Some("reason-p".into()),
                launch_error: Some("error-p".into()),
            },
            follower: Some(PlanContact {
                id: FOLLOWER_ID.into(),
                role: "follower-role".into(),
                cli: "omp".into(),
                state: StepState::Starting,
                session: None,
                terminal: None,
                reason: None,
                launch_error: None,
            }),
            steps: vec![
                PlanStep {
                    spec: StepSpec {
                        id: "one".into(),
                        role: "writer".into(),
                        cli: None,
                        brief: "First".into(),
                        needs: vec![],
                        delay: None,
                        ticket_url: Some("https://t.example/1".into()),
                    },
                    state: StepState::Done,
                    session: Some("sess-1".into()),
                    terminal: Some("term-1".into()),
                    result: Some("result-1".into()),
                    reason: Some("reason-1".into()),
                    launch_error: Some("error-1".into()),
                    finished_at: Some("2026-02-03T04:05:06Z".parse().unwrap()),
                    pr_url: Some("https://p.example/1".into()),
                    ready: true,
                    readiness: None,
                },
                PlanStep {
                    spec: StepSpec {
                        id: "two".into(),
                        role: "reviewer".into(),
                        cli: Some("omp".into()),
                        brief: "Second".into(),
                        needs: vec!["one".into()],
                        delay: Some("24h".into()),
                        ticket_url: None,
                    },
                    state: StepState::Pending,
                    session: None,
                    terminal: None,
                    result: None,
                    reason: None,
                    launch_error: None,
                    finished_at: None,
                    pr_url: None,
                    ready: false,
                    readiness: Some(StepReadiness::Delay {
                        due_at: "2026-02-04T04:05:06Z".parse().unwrap(),
                    }),
                },
            ],
        };
        let mut wire = json!({
            "id": "plan-1", "project_id": "proj-1", "title": "Title", "state": "active",
            "paused": true, "blocked_workers": 2, "revision": 3, "created_at": "2026-01-02T03:04:05Z",
            "prompt": "Prompt", "ticket": null, "space_id": "space-1", "cwd": "/Users/me/repo",
            "planner": {"id": "@planner", "role": "planner-role", "cli": "claude",
                "state": "running", "session": "sess-p", "terminal": "term-p",
                "reason": "reason-p", "launch_error": "error-p"},
            "follower": {"id": "@follower", "role": "follower-role", "cli": "omp",
                "state": "starting", "session": null, "terminal": null,
                "reason": null, "launch_error": null},
            "steps": [
                {"spec": {"id": "one", "role": "writer", "cli": null, "brief": "First",
                        "needs": [], "delay": null, "ticket_url": "https://t.example/1"},
                    "state": "done", "session": "sess-1", "terminal": "term-1",
                    "result": "result-1", "reason": "reason-1", "launch_error": "error-1",
                    "finished_at": "2026-02-03T04:05:06Z", "pr_url": "https://p.example/1",
                    "ready": true, "readiness": null},
                {"spec": {"id": "two", "role": "reviewer", "cli": "omp", "brief": "Second",
                        "needs": ["one"], "delay": "24h", "ticket_url": null},
                    "state": "pending", "session": null, "terminal": null,
                    "result": null, "reason": null, "launch_error": null,
                    "finished_at": null, "pr_url": null, "ready": false,
                    "readiness": {"kind": "delay", "due_at": "2026-02-04T04:05:06Z"}}
            ]
        });
        assert_eq!(serde_json::to_value(&detail).unwrap(), wire);
        assert_eq!(decode::<PlanDetail>(&wire).unwrap(), detail);

        detail.follower = None;
        wire["follower"] = Value::Null;
        assert_eq!(serde_json::to_value(&detail).unwrap(), wire);
        assert_eq!(decode::<PlanDetail>(&wire).unwrap(), detail);
    }
}
