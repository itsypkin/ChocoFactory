//! The example plan roles and the guide's step lists, as the daemon reads them.

use std::path::{Path, PathBuf};

use chocofactory_core::plans::StepSpec;
use chocofactoryd::plans::config::{self, PlanConfig};
use chocofactoryd::plans::validate_pending;

const EXAMPLE: &str = "workflows/experimental/plans";

fn checkout(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(path)
}

/// A scratch project holding a copy of the shipped example, removed on drop.
struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        let name = format!("choco plan example {}", uuid::Uuid::new_v4());
        let project = Project(std::env::temp_dir().join(name));
        std::fs::create_dir_all(project.roles()).unwrap();
        for entry in std::fs::read_dir(checkout(EXAMPLE)).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), project.roles().join(entry.file_name())).unwrap();
        }
        project
    }

    fn roles(&self) -> PathBuf {
        self.0.join(".chocofactory/plans")
    }

    fn load(&self) -> PlanConfig {
        config::load(Some(self.0.to_str().unwrap()), None).unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn shipped_example_loads_and_selects_every_role() {
    let project = Project::new();
    let config = project.load();
    assert_eq!(config.planner_role(), "planner");
    assert_eq!(config.follower_role(), "follower");

    let prompt =
        |role: &str| std::fs::read_to_string(checkout(EXAMPLE).join(format!("{role}.md"))).unwrap();
    for (role, cli) in [
        ("planner", "claude"),
        ("follower", "claude"),
        ("researcher", "omp"),
        ("driver", "claude"),
    ] {
        let chosen = config.select(role, None).unwrap();
        assert_eq!(chosen.cli, cli, "{role}");
        assert_eq!(chosen.argv[0], cli, "{role}");
        assert_eq!(chosen.role_prompt, prompt(role), "{role}");

        // Every role runs on either CLI.
        for harness in ["claude", "omp"] {
            let chosen = config
                .select(role, Some(harness))
                .unwrap_or_else(|err| panic!("{role} on {harness}: {err}"));
            assert_eq!(chosen.cli, harness, "{role}");
            assert_eq!(chosen.argv[0], harness, "{role}");
            assert_eq!(chosen.role_prompt, prompt(role), "{role}");
            if harness == "omp" {
                let model = ["omp", "--model", "openai-codex/gpt-6.2-sol"];
                assert_eq!(*chosen.argv, model, "{role}");
            }
        }
    }

    // Without omp, the researcher runs on Claude.
    let claude = config
        .select("researcher", Some("claude"))
        .expect("the researcher on Claude alone");
    assert_eq!(claude.cli, "claude");
    assert_eq!(claude.argv[0], "claude");
    assert_eq!(claude.role_prompt, prompt("researcher"));

    let file = project.roles().join("config.yaml");
    let yaml = std::fs::read_to_string(&file).unwrap();
    assert_eq!(yaml.matches("cli: omp").count(), 1);
    std::fs::write(&file, yaml.replace("cli: omp", "cli: claude")).unwrap();
    let changed = project.load();
    let chosen = changed.select("researcher", None).unwrap();
    assert_eq!(chosen.cli, "claude");
    assert_eq!(chosen.argv, claude.argv);
    assert_eq!(chosen.role_prompt, claude.role_prompt);
}

#[test]
fn guide_step_lists_are_valid() {
    let project = Project::new();
    let config = project.load();
    let guide = std::fs::read_to_string(checkout("docs/plans.md")).unwrap();

    let mut lines = guide.lines();
    let mut fences = 0;
    while let Some(line) = lines.next() {
        if line.trim() != "```yaml" {
            continue;
        }
        fences += 1;
        let mut list = String::new();
        loop {
            let line = lines.next().expect("a yaml fence is not closed");
            if line.trim() == "```" {
                break;
            }
            list.push_str(line);
            list.push('\n');
        }
        let steps: Vec<StepSpec> = serde_yaml::from_str(&list)
            .unwrap_or_else(|err| panic!("yaml fence {fences}: {err}\n{list}"));
        let checked = validate_pending(&[], &steps, |role| config.role_clis(role));
        assert_eq!(checked, Ok(()), "yaml fence {fences}:\n{list}");
    }
    assert!(fences > 0, "the guide has no yaml step list");
}
