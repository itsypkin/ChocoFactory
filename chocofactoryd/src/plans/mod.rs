//! Checks a replacement list of pending plan steps against the graph of the
//! retained ones.
//!
//! The [`launcher`] submodule is the internal launcher for the terminal tabs
//! that plan steps run in, and [`launch`] starts a claimed step with it and
//! settles the rows an interrupted start left `starting`. [`dispatch`] is the
//! daemon's loop over stored plans, [`recover`] brings back a lost agent when
//! asked to, from inside that loop, and [`prompt`] writes what each new agent
//! is told first.

pub mod config;
pub mod dispatch;
pub mod launch;
pub mod launcher;
pub mod prompt;
pub mod recover;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::time::Duration;

use chocofactory_core::duration::parse_duration;
use chocofactory_core::plans::StepSpec;
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::SqlitePool;
use tokio::process::Command;

use crate::db::plans::{self, StoreError};
use crate::shell::run_command;

const ATTENTION_TIMEOUT: Duration = Duration::from_secs(10);

/// How many characters of a failed attention command's stderr are logged.
const LOGGED_STDERR: usize = 400;

/// The last `max` characters of `text`, or all of it if it has no more.
fn tail(text: &str, max: usize) -> &str {
    let start = text.char_indices().rev().take(max).last();
    start.map_or("", |(at, _)| &text[at..])
}

pub(crate) async fn notify_attention(
    pool: &SqlitePool,
    plan_id: &str,
    step_id: &str,
    reason: &str,
) {
    let config = match attention_config(pool, plan_id).await {
        Ok(config) => config,
        Err(error) => {
            tracing::error!(plan_id, step_id, %error, "could not load plan attention command");
            return;
        }
    };
    let words = config.on_attention().and_then(<[String]>::split_first);
    let Some((program, args)) = words else {
        return;
    };
    let mut command = Command::new(program);
    command.args(args).args([plan_id, step_id, reason]);
    let cwd = Path::new(config.cwd());
    match run_command(command, cwd, Some(ATTENTION_TIMEOUT)).await {
        Ok(outcome) if outcome.succeeded() => {}
        Ok(outcome) => tracing::error!(
            plan_id,
            step_id,
            exit_code = ?outcome.exit_code,
            timed_out = outcome.timed_out,
            stderr = ?tail(&outcome.stderr, LOGGED_STDERR),
            "plan attention command failed"
        ),
        Err(error) => {
            tracing::error!(plan_id, step_id, %error, "plan attention command failed");
        }
    }
}

async fn attention_config(
    pool: &SqlitePool,
    plan_id: &str,
) -> Result<config::PlanConfig, StoreError> {
    let (cwd, repo_path) = plans::registration(pool, plan_id).await?;
    config::load(repo_path.as_deref(), Some(&cwd)).map_err(StoreError::Config)
}

/// The first problem that makes a list of steps unusable.
#[derive(Debug, PartialEq, Eq)]
pub enum PlanError {
    Empty,
    InvalidId {
        id: String,
    },
    RetainedId {
        id: String,
    },
    DuplicateId {
        id: String,
    },
    BlankBrief {
        step: String,
    },
    UnknownRole {
        step: String,
        role: String,
    },
    UnknownCli {
        step: String,
        role: String,
        cli: String,
    },
    InvalidTicketUrl {
        step: String,
    },
    DelayWithoutNeeds {
        step: String,
    },
    InvalidDelay {
        step: String,
        delay: String,
    },
    UnknownNeed {
        step: String,
        need: String,
    },
    RepeatedNeed {
        step: String,
        need: String,
    },
    /// The steps the graph walk couldn't take, in list order: those in a cycle,
    /// those needing a step that doesn't exist, and those waiting on either.
    /// Retained steps can be among them.
    Cycle {
        steps: Vec<String>,
    },
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanError::Empty => f.write_str("the plan has no steps"),
            PlanError::InvalidId { id } => write!(
                f,
                "step id {id:?} is not valid: use only ASCII letters, digits, \"_\" and \"-\", and do \
                 not start with \"-\""
            ),
            PlanError::RetainedId { id } => write!(
                f,
                "step {id:?} has already started and can't be changed: leave it out of the list"
            ),
            PlanError::DuplicateId { id } => write!(f, "step {id:?} is listed twice"),
            PlanError::BlankBrief { step } => write!(f, "step {step:?} has a blank brief"),
            PlanError::UnknownRole { step, role } => {
                write!(f, "step {step:?} has an unknown role {role:?}")
            }
            PlanError::UnknownCli { step, role, cli } => {
                write!(
                    f,
                    "step {step:?}: role {role:?} has no command for cli {cli:?}"
                )
            }
            PlanError::InvalidTicketUrl { step } => {
                write!(f, "step {step:?}: ticket_url needs an https URL")
            }
            PlanError::DelayWithoutNeeds { step } => {
                write!(f, "step {step:?} has a delay but waits for no step")
            }
            PlanError::InvalidDelay { step, delay } => write!(
                f,
                "step {step:?} has an invalid delay {delay:?}: use a positive whole number that is \
                 not too large, then s, m or h, such as 24h"
            ),
            PlanError::UnknownNeed { step, need } => {
                write!(f, "step {step:?} needs {need:?}, which is not in the plan")
            }
            PlanError::RepeatedNeed { step, need } => {
                write!(f, "step {step:?} lists {need:?} twice in needs")
            }
            PlanError::Cycle { steps } => {
                let steps: Vec<String> = steps.iter().map(|id| format!("{id:?}")).collect();
                write!(
                    f,
                    "the needs of these steps can never all be met: {}",
                    steps.join(", ")
                )
            }
        }
    }
}

impl std::error::Error for PlanError {}

/// Whether `url` can be stored as a ticket or pull request link: `https://`,
/// something after it, and no whitespace or control character. Nothing else of
/// it is read.
pub fn is_https_url(url: &str) -> bool {
    url.strip_prefix("https://").is_some_and(|rest| {
        !rest.is_empty() && !url.chars().any(|c| c.is_whitespace() || c.is_control())
    })
}

/// Checks the complete pending list against the steps that already started.
/// `role_clis` returns the CLIs a role has a command for, or `None` for an unknown role.
pub fn validate_pending(
    retained: &[StepSpec],
    pending: &[StepSpec],
    role_clis: impl Fn(&str) -> Option<Vec<String>>,
) -> Result<(), PlanError> {
    if retained.is_empty() && pending.is_empty() {
        return Err(PlanError::Empty);
    }
    let steps: Vec<&StepSpec> = retained.iter().chain(pending).collect();
    // Each ID's first position in `steps`, so retained steps win over pending.
    let mut index = HashMap::new();
    for (i, step) in steps.iter().enumerate() {
        index.entry(step.id.as_str()).or_insert(i);
    }

    for (i, step) in steps.iter().enumerate().skip(retained.len()) {
        let id = || step.id.clone();
        let id_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        // A leading hyphen would read as a flag on a command line.
        if step.id.is_empty() || step.id.starts_with('-') || !step.id.chars().all(id_char) {
            return Err(PlanError::InvalidId { id: id() });
        }
        let first = index[step.id.as_str()];
        if first < retained.len() {
            return Err(PlanError::RetainedId { id: id() });
        }
        if first < i {
            return Err(PlanError::DuplicateId { id: id() });
        }
        if step.brief.trim().is_empty() {
            return Err(PlanError::BlankBrief { step: id() });
        }
        let Some(clis) = role_clis(&step.role) else {
            return Err(PlanError::UnknownRole {
                step: id(),
                role: step.role.clone(),
            });
        };
        if let Some(cli) = &step.cli
            && !clis.contains(cli)
        {
            return Err(PlanError::UnknownCli {
                step: id(),
                role: step.role.clone(),
                cli: cli.clone(),
            });
        }
        if let Some(url) = &step.ticket_url
            && !is_https_url(url)
        {
            return Err(PlanError::InvalidTicketUrl { step: id() });
        }
        if let Some(delay) = &step.delay {
            if step.needs.is_empty() {
                return Err(PlanError::DelayWithoutNeeds { step: id() });
            }
            if !is_usable_delay(delay) {
                return Err(PlanError::InvalidDelay {
                    step: id(),
                    delay: delay.clone(),
                });
            }
        }
        let mut seen = HashSet::new();
        for need in &step.needs {
            if !index.contains_key(need.as_str()) {
                return Err(PlanError::UnknownNeed {
                    step: id(),
                    need: need.clone(),
                });
            }
            if !seen.insert(need) {
                return Err(PlanError::RepeatedNeed {
                    step: id(),
                    need: need.clone(),
                });
            }
        }
    }

    check_order(&steps, &index)
}

/// Whether `delay` parses as a duration that can be added to the Unix epoch.
/// That is a fixed sanity bound, not a check against any other date: a delay
/// too large for the epoch may fit an earlier date, and an accepted one may not
/// fit a later date, so adding it to a real time must use checked addition.
fn is_usable_delay(delay: &str) -> bool {
    parse_duration(delay)
        .ok()
        .and_then(|delay| TimeDelta::from_std(delay).ok())
        .and_then(|delay| DateTime::<Utc>::UNIX_EPOCH.checked_add_signed(delay))
        .is_some()
}

/// Takes each step once all of its needs have been taken, and refuses the list
/// if any step is left over. A need that names no step is never met.
fn check_order(steps: &[&StepSpec], index: &HashMap<&str, usize>) -> Result<(), PlanError> {
    let mut unmet: Vec<usize> = steps.iter().map(|step| step.needs.len()).collect();
    let mut dependents = vec![Vec::new(); steps.len()];
    for (i, step) in steps.iter().enumerate() {
        for need in &step.needs {
            if let Some(&needed) = index.get(need.as_str()) {
                dependents[needed].push(i);
            }
        }
    }
    let mut taken: Vec<usize> = (0..steps.len()).filter(|&i| unmet[i] == 0).collect();
    let mut next = 0;
    while let Some(&i) = taken.get(next) {
        next += 1;
        for &dependent in &dependents[i] {
            unmet[dependent] -= 1;
            if unmet[dependent] == 0 {
                taken.push(dependent);
            }
        }
    }
    if taken.len() < steps.len() {
        return Err(PlanError::Cycle {
            steps: steps
                .iter()
                .zip(unmet)
                .filter(|(_, unmet)| *unmet > 0)
                .map(|(step, _)| step.id.clone())
                .collect(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::Duration;

    use super::*;

    fn role_clis(role: &str) -> Option<Vec<String>> {
        match role {
            "writer" => Some(vec!["claude".into()]),
            "reviewer" => Some(vec!["claude".into(), "omp".into()]),
            _ => None,
        }
    }

    fn step(id: &str, needs: &[&str]) -> StepSpec {
        StepSpec {
            id: id.into(),
            role: "writer".into(),
            cli: None,
            brief: "Do the work".into(),
            needs: needs.iter().map(|&need| need.into()).collect(),
            delay: None,
            ticket_url: None,
        }
    }

    fn yaml(list: &str) -> Vec<StepSpec> {
        serde_yaml::from_str(list).unwrap()
    }

    /// Validates the list, then checks it survives a trip through JSON.
    #[track_caller]
    fn accepted(retained: &[StepSpec], list: &str) -> Vec<StepSpec> {
        let pending = yaml(list);
        assert_eq!(
            validate_pending(retained, &pending, role_clis),
            Ok(()),
            "{list}"
        );
        let json = serde_json::to_string(&pending).unwrap();
        let back: Vec<StepSpec> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, pending);
        back
    }

    fn ids(steps: &[StepSpec]) -> Vec<&str> {
        steps.iter().map(|step| step.id.as_str()).collect()
    }

    #[test]
    fn accepted_plans() {
        let steps = accepted(&[], "- id: docs\n  role: writer\n  brief: Write the docs\n");
        assert_eq!(ids(&steps), ["docs"]);
        assert_eq!(steps[0].needs, [""; 0]);

        let steps = accepted(&[], "- id: 1\n  role: writer\n  brief: b\n  needs:\n");
        assert_eq!(ids(&steps), ["1"]);
        assert_eq!(steps[0].needs, [""; 0]);

        let steps = accepted(
            &[],
            "- {id: a, role: writer, brief: x, needs: [b]}\n- {id: b, role: writer, brief: y}\n",
        );
        assert_eq!(ids(&steps), ["a", "b"]);
        assert_eq!(steps[0].needs, ["b"]);

        let steps = accepted(
            &[],
            r#"
- {id: Root_1, role: writer, brief: Design it}
- {id: z-docs, role: writer, brief: Write the docs, needs: [Root_1], delay: 90m}
- {id: A2, role: reviewer, cli: omp, brief: Review it, needs: [Root_1]}
- {id: join, role: writer, brief: Merge both, needs: [z-docs, A2], delay: 24h}
"#,
        );
        assert_eq!(ids(&steps), ["Root_1", "z-docs", "A2", "join"]);
        assert_eq!(steps[3].needs, ["z-docs", "A2"]);
        assert_eq!(steps[1].delay.as_deref(), Some("90m"));
        assert_eq!(steps[3].delay.as_deref(), Some("24h"));
        assert_eq!(steps[2].cli.as_deref(), Some("omp"));

        let ticket = "https://linear.app/o/issue/T-1";
        let list = format!("- {{id: a, role: writer, brief: x, ticket_url: '{ticket}'}}\n");
        let steps = accepted(&[], &list);
        assert_eq!(steps[0].ticket_url.as_deref(), Some(ticket));

        // Started steps are only checked as part of the graph.
        let retained = yaml(
            r#"
- {id: old-role, role: retired, brief: x}
- {id: old-meta, role: writer, cli: omp, brief: "  ", needs: [old-role], delay: 1d}
"#,
        );
        let steps = accepted(
            &retained,
            "- {id: next, role: writer, brief: y, needs: [old-meta, old-role]}\n",
        );
        assert_eq!(steps[0].needs, ["old-meta", "old-role"]);
        assert_eq!(accepted(&retained, "[]"), []);

        // A pending step releases a retained one, which releases the next.
        accepted(
            &[step("old", &["seed"])],
            "- {id: seed, role: writer, brief: x}\n- {id: next, role: writer, brief: y, needs: [old]}\n",
        );
        // A repeated retained need is met as often as it is counted.
        accepted(&[step("root", &[]), step("old", &["root", "root"])], "[]");

        // One lookup for each pending step, in order, and none for a retained
        // one. A known role with no CLIs is still known.
        let calls = RefCell::new(Vec::new());
        let lookup = |role: &str| {
            calls.borrow_mut().push(role.to_string());
            match role {
                "idle" => Some(vec![]),
                _ => role_clis(role),
            }
        };
        let with_role = |role: &str, id: &str| StepSpec {
            role: role.into(),
            ..step(id, &[])
        };
        let retained = [with_role("retired", "old")];
        let pending = [
            step("a", &["old"]),
            StepSpec {
                cli: Some("omp".into()),
                ..with_role("reviewer", "b")
            },
            with_role("idle", "c"),
            step("d", &[]),
        ];
        assert_eq!(validate_pending(&retained, &pending, lookup), Ok(()));
        assert_eq!(*calls.borrow(), ["writer", "reviewer", "idle", "writer"]);
    }

    #[test]
    fn refused_plans() {
        // The probes behind the three kinds of unusable delay.
        assert!(parse_duration("18446744073709551615h").is_err());
        let most = parse_duration("18446744073709551615s").unwrap();
        assert_eq!(most, Duration::from_secs(u64::MAX));
        assert!(TimeDelta::from_std(most).is_err());
        let far = parse_duration("99999999999h").unwrap();
        assert_eq!(far.as_secs(), 359_999_999_996_400);
        let far = TimeDelta::from_std(far).unwrap();
        assert_eq!(DateTime::<Utc>::UNIX_EPOCH.checked_add_signed(far), None);
        let day = TimeDelta::from_std(parse_duration("24h").unwrap()).unwrap();
        assert!(
            DateTime::<Utc>::UNIX_EPOCH
                .checked_add_signed(day)
                .is_some()
        );

        // A good step beside each bad one: it must not excuse it.
        let root = || StepSpec {
            role: "reviewer".into(),
            ..step("root", &[])
        };
        let with = |bad: StepSpec| vec![root(), bad];
        let a = || step("a", &["root"]);
        let delayed = |delay: &str| StepSpec {
            delay: Some(delay.into()),
            ..a()
        };
        let cycle = |steps: &[&str]| PlanError::Cycle {
            steps: steps.iter().map(|&id| id.into()).collect(),
        };
        let blank = |id: &str| StepSpec {
            brief: " \n ".into(),
            ..step(id, &[])
        };
        let cli = |cli: &str| StepSpec {
            cli: Some(cli.into()),
            ..a()
        };
        let unknown_cli = |cli: &str| PlanError::UnknownCli {
            step: "a".into(),
            role: "writer".into(),
            cli: cli.into(),
        };
        let unknown_need = || PlanError::UnknownNeed {
            step: "a".into(),
            need: "ghost".into(),
        };

        let mut rows = vec![
            (vec![], vec![], PlanError::Empty),
            (
                vec![],
                vec![root(), step("a", &[]), step("a", &[])],
                PlanError::DuplicateId { id: "a".into() },
            ),
            (
                vec![step("r", &[])],
                with(step("r", &[])),
                PlanError::RetainedId { id: "r".into() },
            ),
            (
                vec![],
                with(blank("a")),
                PlanError::BlankBrief { step: "a".into() },
            ),
            (
                vec![],
                with(StepSpec {
                    role: "ghost".into(),
                    ..a()
                }),
                PlanError::UnknownRole {
                    step: "a".into(),
                    role: "ghost".into(),
                },
            ),
            (vec![], with(cli("nope")), unknown_cli("nope")),
            (vec![], with(cli("omp")), unknown_cli("omp")),
            (vec![], with(step("a", &["root", "ghost"])), unknown_need()),
            (
                vec![],
                with(step("a", &["root", "root"])),
                PlanError::RepeatedNeed {
                    step: "a".into(),
                    need: "root".into(),
                },
            ),
            (
                vec![],
                with(StepSpec {
                    needs: vec![],
                    ..delayed("24h")
                }),
                PlanError::DelayWithoutNeeds { step: "a".into() },
            ),
            (
                vec![],
                vec![root(), step("a", &["root", "b"]), step("b", &["a"])],
                cycle(&["a", "b"]),
            ),
            (vec![], with(step("a", &["a"])), cycle(&["a"])),
            (
                vec![step("r", &["p"])],
                with(step("p", &["r"])),
                cycle(&["r", "p"]),
            ),
            (
                vec![],
                vec![
                    root(),
                    step("w", &["y"]),
                    step("y", &["x"]),
                    step("x", &["y"]),
                ],
                cycle(&["w", "y", "x"]),
            ),
            (vec![step("r", &["ghost"])], vec![root()], cycle(&["r"])),
        ];
        for id in ["", "-x", "a b", "é", "@planner", "@follower", "a\"b\n"] {
            let error = PlanError::InvalidId { id: id.into() };
            rows.push((vec![], with(step(id, &[])), error));
        }
        for delay in [
            "0s",
            "1d",
            "18446744073709551615h",
            "18446744073709551615s",
            "99999999999h",
        ] {
            let error = PlanError::InvalidDelay {
                step: "a".into(),
                delay: delay.into(),
            };
            rows.push((vec![], with(delayed(delay)), error));
        }
        for url in ["http://t.example/1", "https://t.example/T 1"] {
            let bad = StepSpec {
                ticket_url: Some(url.into()),
                ..a()
            };
            let error = PlanError::InvalidTicketUrl { step: "a".into() };
            rows.push((vec![], with(bad), error));
        }
        for (retained, pending, error) in rows {
            let got = validate_pending(&retained, &pending, role_clis);
            assert_eq!(got, Err(error), "{retained:?} {pending:?}");
        }

        // Only the first problem is reported: by step, then by check, then by
        // need. Each row has two problems.
        let ghost_role = || StepSpec {
            role: "ghost".into(),
            ..a()
        };
        let unknown_role = || PlanError::UnknownRole {
            step: "a".into(),
            role: "ghost".into(),
        };
        let z = |needs: &[&str]| with(step("z", needs));
        let first = [
            (
                vec![],
                vec![step("a", &["ghost"]), blank("b")],
                unknown_need(),
            ),
            (
                vec![step("a b", &[])],
                with(step("a b", &[])),
                PlanError::InvalidId { id: "a b".into() },
            ),
            (
                vec![step("r", &[])],
                with(blank("r")),
                PlanError::RetainedId { id: "r".into() },
            ),
            (
                vec![],
                vec![step("a", &[]), blank("a")],
                PlanError::DuplicateId { id: "a".into() },
            ),
            (
                vec![],
                with(StepSpec {
                    role: "ghost".into(),
                    ..blank("a")
                }),
                PlanError::BlankBrief { step: "a".into() },
            ),
            (
                vec![],
                with(StepSpec {
                    needs: vec!["ghost".into()],
                    ..blank("a")
                }),
                PlanError::BlankBrief { step: "a".into() },
            ),
            (
                vec![],
                with(StepSpec {
                    needs: vec![],
                    delay: Some("24h".into()),
                    ..ghost_role()
                }),
                unknown_role(),
            ),
            (
                vec![],
                with(StepSpec {
                    needs: vec![],
                    delay: Some("24h".into()),
                    ..cli("nope")
                }),
                unknown_cli("nope"),
            ),
            (
                vec![],
                with(StepSpec {
                    needs: vec![],
                    ..delayed("0s")
                }),
                PlanError::DelayWithoutNeeds { step: "a".into() },
            ),
            (
                vec![],
                with(StepSpec {
                    needs: vec!["ghost".into()],
                    ..delayed("0s")
                }),
                PlanError::InvalidDelay {
                    step: "a".into(),
                    delay: "0s".into(),
                },
            ),
            (
                vec![],
                z(&["root", "root", "ghost"]),
                PlanError::RepeatedNeed {
                    step: "z".into(),
                    need: "root".into(),
                },
            ),
            (
                vec![],
                z(&["ghost", "root", "root"]),
                PlanError::UnknownNeed {
                    step: "z".into(),
                    need: "ghost".into(),
                },
            ),
        ];
        for (retained, pending, error) in first {
            let got = validate_pending(&retained, &pending, role_clis);
            assert_eq!(got, Err(error), "{retained:?} {pending:?}");
        }

        // A value is quoted and escaped; a cycle lists its steps in order.
        let error = PlanError::InvalidId {
            id: "a\"b\n".into(),
        };
        assert_eq!(
            error.to_string(),
            r#"step id "a\"b\n" is not valid: use only ASCII letters, digits, "_" and "-", and do not start with "-""#
        );
        assert_eq!(
            cycle(&["r", "p"]).to_string(),
            r#"the needs of these steps can never all be met: "r", "p""#
        );
    }
}
