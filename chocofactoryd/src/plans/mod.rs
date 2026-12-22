//! Checks the steps of a plan before any of them starts.

use std::collections::{HashMap, HashSet};
use std::fmt;

use chocofactory_core::duration::parse_duration;
use chocofactory_core::plans::StepSpec;
use chrono::{DateTime, TimeDelta, Utc};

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
    /// Every step that can never start: those in a cycle, and those waiting
    /// on a cycle or on a step that doesn't exist.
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
                "step id {id:?} is not valid: use only ASCII letters, digits, \"_\" and \"-\""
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
        if step.id.is_empty() || !step.id.chars().all(id_char) {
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

/// Whether `delay` reads as a duration that a date can be moved by. The
/// epoch is a fixed bound: adding the delay to a real time can still fail.
fn is_usable_delay(delay: &str) -> bool {
    parse_duration(delay)
        .ok()
        .and_then(|delay| TimeDelta::from_std(delay).ok())
        .and_then(|delay| DateTime::<Utc>::UNIX_EPOCH.checked_add_signed(delay))
        .is_some()
}

/// Refuses steps that can never start, by repeatedly taking every step whose
/// needs have all been taken. A need that names no step is never met.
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
        for id in ["", "a b", "é", "@planner", "@follower", "a\"b\n"] {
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
        for (retained, pending, error) in rows {
            let got = validate_pending(&retained, &pending, role_clis);
            assert_eq!(got, Err(error), "{retained:?} {pending:?}");
        }

        // Only the first problem is reported: by step, then by check.
        let pending = [step("a", &["ghost"]), blank("b")];
        let got = validate_pending(&[], &pending, role_clis);
        assert_eq!(got, Err(unknown_need()));
        let pending = [StepSpec {
            needs: vec!["ghost".into()],
            ..blank("a")
        }];
        let got = validate_pending(&[], &pending, role_clis);
        assert_eq!(got, Err(PlanError::BlankBrief { step: "a".into() }));

        // Every message, with a quote in each value to show it is escaped.
        let (s, r, c) = (
            || "s\"".to_string(),
            || "r\"".to_string(),
            || "c\"".to_string(),
        );
        let messages = [
            (PlanError::Empty, "the plan has no steps"),
            (
                PlanError::InvalidId {
                    id: "a\"b\n".into(),
                },
                r#"step id "a\"b\n" is not valid: use only ASCII letters, digits, "_" and "-""#,
            ),
            (
                PlanError::RetainedId { id: s() },
                r#"step "s\"" has already started and can't be changed: leave it out of the list"#,
            ),
            (
                PlanError::DuplicateId { id: s() },
                r#"step "s\"" is listed twice"#,
            ),
            (
                PlanError::BlankBrief { step: s() },
                r#"step "s\"" has a blank brief"#,
            ),
            (
                PlanError::UnknownRole {
                    step: s(),
                    role: r(),
                },
                r#"step "s\"" has an unknown role "r\"""#,
            ),
            (
                PlanError::UnknownCli {
                    step: s(),
                    role: r(),
                    cli: c(),
                },
                r#"step "s\"": role "r\"" has no command for cli "c\"""#,
            ),
            (
                PlanError::DelayWithoutNeeds { step: s() },
                r#"step "s\"" has a delay but waits for no step"#,
            ),
            (
                PlanError::InvalidDelay {
                    step: s(),
                    delay: c(),
                },
                r#"step "s\"" has an invalid delay "c\"": use a positive whole number that is not too large, then s, m or h, such as 24h"#,
            ),
            (
                PlanError::UnknownNeed {
                    step: s(),
                    need: r(),
                },
                r#"step "s\"" needs "r\"", which is not in the plan"#,
            ),
            (
                PlanError::RepeatedNeed {
                    step: s(),
                    need: r(),
                },
                r#"step "s\"" lists "r\"" twice in needs"#,
            ),
            (
                cycle(&["r", "p"]),
                r#"the needs of these steps can never all be met: "r", "p""#,
            ),
        ];
        for (error, message) in messages {
            assert_eq!(error.to_string(), message);
        }
    }
}
