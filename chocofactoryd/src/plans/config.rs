//! Loads a project's plan configuration: the roles a plan may use, their prompts
//! and the commands that start their agents (#427).
//!
//! The file is `.chocofactory/plans/config.yaml` under the project's registered
//! directory. Project files are trusted: a plan picks a declared role and
//! harness, and never supplies an executable or an argument. A missing or broken
//! file is an error, never a fallback to a default.
//!
//! A command whose program is exactly `claude` or `omp` is not run as written:
//! its program is replaced by this computer's start command for that CLI
//! ([`SelectedRole::started_with`]).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use chocofactory_core::plan_launchers::{Harness, StartCommands};
use chocofactory_core::plans::{PlanRole, PlanRoles};
use serde::de::{self, Deserialize, Deserializer};

use crate::fileref::{FileRefError, resolve_relative};

/// Why the configuration could not be loaded or a role selected from it.
#[derive(Debug)]
pub struct ConfigError {
    message: String,
}

impl ConfigError {
    /// A problem with the configuration file at `path`.
    fn in_file(path: &Path, problem: impl fmt::Display) -> Self {
        ConfigError {
            message: format!("{}: {problem}", path.display()),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

/// A value that must be written as a string. `String` would also accept
/// `true`, `5` and `~` as text.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Text(String);

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Strings;

        impl de::Visitor<'_> for Strings {
            type Value = Text;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Text, E> {
                Ok(Text(value.to_string()))
            }
        }

        deserializer.deserialize_any(Strings)
    }
}

/// For a key that may be left out but, once written, must be a string: a plain
/// `Option<Text>` would also take `null`.
fn written<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Text>, D::Error> {
    Text::deserialize(deserializer).map(Some)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    planner_role: Text,
    follower_role: Text,
    project_prompt_file: Option<Text>,
    on_attention: Option<Vec<Text>>,
    #[serde(default, deserialize_with = "written")]
    follower_pane: Option<Text>,
    roles: BTreeMap<Text, FileRole>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRole {
    prompt_file: Text,
    cli: Text,
    commands: BTreeMap<Text, Vec<Text>>,
}

/// A referenced prompt file: the path as the config writes it, and where that is.
#[derive(Debug)]
struct Prompt {
    written: String,
    path: PathBuf,
}

#[derive(Debug)]
struct Role {
    prompt: Prompt,
    cli: String,
    /// Keyed by harness.
    commands: BTreeMap<String, Vec<String>>,
}

/// A checked configuration. Prompt files are read by [`PlanConfig::select`].
#[derive(Debug)]
pub struct PlanConfig {
    cwd: String,
    /// The configuration file, for error messages.
    path: PathBuf,
    planner_role: String,
    follower_role: String,
    project_prompt: Option<Prompt>,
    on_attention: Option<Vec<String>>,
    follower_pane: Option<String>,
    roles: BTreeMap<String, Role>,
}

/// What it takes to start one role's agent.
#[derive(Debug)]
pub struct SelectedRole<'a> {
    /// The harness: `claude` or `omp`.
    pub cli: &'a str,
    /// The program and its arguments: as configured, until
    /// [`SelectedRole::started_with`] replaces the program.
    pub argv: Cow<'a, [String]>,
    pub role_prompt: String,
    pub project_prompt: Option<String>,
}

impl SelectedRole<'_> {
    /// The role as it is started on this computer: a program that is exactly
    /// `claude` or `omp` becomes that CLI's start command.
    pub fn started_with(mut self, commands: &StartCommands) -> Self {
        if let Some(argv) = commands.replaced(&self.argv) {
            self.argv = argv.into();
        }
        self
    }
}

/// Loads and checks the configuration of the project registered at
/// `repo_path`. `pinned_cwd` is the directory a plan already stored, if any:
/// it must be the same string as `repo_path`.
pub fn load(repo_path: Option<&str>, pinned_cwd: Option<&str>) -> Result<PlanConfig, ConfigError> {
    let Some(cwd) = repo_path else {
        return Err(ConfigError {
            message: "the project has no registered repository path, so there is no plan \
                      configuration to load"
                .to_string(),
        });
    };
    let dir = Path::new(cwd).join(".chocofactory/plans");
    let path = dir.join("config.yaml");
    let fail = |problem: String| ConfigError::in_file(&path, problem);

    if let Some(pinned) = pinned_cwd
        && pinned != cwd
    {
        return Err(fail(format!(
            "the plan was pinned to the directory {pinned:?}, but the project is now registered \
             at {cwd:?}"
        )));
    }
    let yaml = std::fs::read_to_string(&path)
        .map_err(|err| fail(format!("cannot read the file: {err}")))?;
    let file: FileConfig = serde_yaml::from_str(&yaml).map_err(|err| fail(err.to_string()))?;

    let prompt = |owner: &str, Text(written): Text| match resolve_relative(&dir, &written) {
        Ok(path) => Ok(Prompt { written, path }),
        Err(err) => {
            let problem = match err {
                FileRefError::Escapes => "must not be absolute or contain \"..\"",
                FileRefError::Missing(_) => {
                    "is missing or cannot be read, or could not be confirmed as a regular file"
                }
            };
            Err(fail(format!("{owner}: prompt path {written:?} {problem}")))
        }
    };
    let command = |owner: &str, words: Vec<Text>| {
        let argv: Vec<String> = words.into_iter().map(|Text(word)| word).collect();
        let Some(program) = argv.first() else {
            return Err(fail(format!("{owner} is an empty command")));
        };
        if program.trim().is_empty() {
            return Err(fail(format!("{owner} has a blank program")));
        }
        Ok(argv)
    };

    let mut roles = BTreeMap::new();
    for (Text(name), role) in file.roles {
        let owner = format!("role {name:?}");
        let mut commands = BTreeMap::new();
        for (Text(cli), words) in role.commands {
            let Some(harness) = Harness::from_name(&cli) else {
                return Err(fail(format!(
                    "{owner}: commands has the key {cli:?}, which is not claude or omp"
                )));
            };
            let owner = format!("{owner} commands.{cli}");
            let argv = command(&owner, words)?;
            if let Some(arg) = harness.refused_argument(&argv[1..]) {
                return Err(fail(format!(
                    "{owner}: the argument {arg:?} is not allowed in a role command"
                )));
            }
            commands.insert(cli, argv);
        }
        // Every key is a supported harness, so this also refuses any other `cli`.
        let Text(cli) = role.cli;
        if !commands.contains_key(&cli) {
            return Err(fail(format!(
                "{owner}: cli {cli:?} has no command in commands"
            )));
        }
        let prompt = prompt(&owner, role.prompt_file)?;
        roles.insert(
            name,
            Role {
                prompt,
                cli,
                commands,
            },
        );
    }

    let declared = |field: &str, Text(name): Text| {
        if !roles.contains_key(&name) {
            return Err(fail(format!(
                "{field} names the role {name:?}, which is not in roles"
            )));
        }
        Ok(name)
    };
    let planner_role = declared("planner_role", file.planner_role)?;
    let follower_role = declared("follower_role", file.follower_role)?;
    let project_prompt = file
        .project_prompt_file
        .map(|written| prompt("project_prompt_file", written))
        .transpose()?;
    let on_attention = file
        .on_attention
        .map(|words| command("on_attention", words))
        .transpose()?;

    Ok(PlanConfig {
        cwd: cwd.to_string(),
        path,
        planner_role,
        follower_role,
        project_prompt,
        on_attention,
        follower_pane: file.follower_pane.map(|Text(name)| name),
        roles,
    })
}

impl PlanConfig {
    /// The project's registered directory, as it was given to [`load`].
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn planner_role(&self) -> &str {
        &self.planner_role
    }

    pub fn follower_role(&self) -> &str {
        &self.follower_role
    }

    /// The command configured to get a person's attention, if there is one.
    pub fn on_attention(&self) -> Option<&[String]> {
        self.on_attention.as_deref()
    }

    /// The mod to open in a pane beside the follower, if one is configured.
    pub fn follower_pane(&self) -> Option<&str> {
        self.follower_pane.as_deref()
    }

    /// Every configured role, in alphabetical order.
    pub fn role_names(&self) -> impl Iterator<Item = &str> {
        self.roles.keys().map(String::as_str)
    }

    /// The harnesses `role` has a command for, in alphabetical order, or `None`
    /// for an unknown role.
    pub fn role_clis(&self, role: &str) -> Option<Vec<String>> {
        let role = self.roles.get(role)?;
        Some(role.commands.keys().cloned().collect())
    }

    /// The roles with their CLIs, without commands or prompts.
    pub fn plan_roles(&self) -> PlanRoles {
        let roles = self.roles.iter().map(|(name, role)| PlanRole {
            name: name.clone(),
            cli: role.cli.clone(),
            clis: role.commands.keys().cloned().collect(),
        });
        PlanRoles {
            planner_role: self.planner_role.clone(),
            roles: roles.collect(),
        }
    }

    /// The command and prompts for `role`, with `cli` or else the role's default
    /// harness. The prompt files are read now.
    pub fn select(&self, role: &str, cli: Option<&str>) -> Result<SelectedRole<'_>, ConfigError> {
        let Some(entry) = self.roles.get(role) else {
            return Err(ConfigError::in_file(
                &self.path,
                format!("unknown role {role:?}"),
            ));
        };
        let wanted = cli.unwrap_or(&entry.cli);
        let Some((cli, argv)) = entry.commands.get_key_value(wanted) else {
            return Err(ConfigError::in_file(
                &self.path,
                format!("role {role:?} has no command for cli {wanted:?}"),
            ));
        };
        let role_prompt = self.read(&format!("role {role:?}"), &entry.prompt)?;
        let project_prompt = self
            .project_prompt
            .as_ref()
            .map(|prompt| self.read("project_prompt_file", prompt))
            .transpose()?;
        Ok(SelectedRole {
            cli,
            argv: argv.into(),
            role_prompt,
            project_prompt,
        })
    }

    fn read(&self, owner: &str, prompt: &Prompt) -> Result<String, ConfigError> {
        std::fs::read_to_string(&prompt.path).map_err(|err| {
            let written = &prompt.written;
            ConfigError::in_file(
                &self.path,
                format!("{owner}: cannot read the prompt file {written:?}: {err}"),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project directory that is not a git repository, removed on drop.
    struct Project {
        root: PathBuf,
    }

    impl Project {
        fn new(config: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "chocofactoryd plan config {}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(root.join(".chocofactory/plans")).unwrap();
            let project = Project { root };
            project.write("config.yaml", config);
            for name in ["planner", "follower", "lead", "solo", "project"] {
                project.write(&format!("{name}.md"), &format!("{name} text\n"));
            }
            project
        }

        /// Writes `name` in the folder that holds `config.yaml`.
        fn write(&self, name: &str, contents: &str) {
            std::fs::write(self.file(name), contents).unwrap();
        }

        fn file(&self, name: &str) -> PathBuf {
            self.root.join(".chocofactory/plans").join(name)
        }

        fn path(&self) -> &str {
            self.root.to_str().unwrap()
        }

        fn config_path(&self) -> String {
            self.file("config.yaml").display().to_string()
        }

        fn load(&self) -> Result<PlanConfig, ConfigError> {
            load(Some(self.path()), None)
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn assert_names(err: &ConfigError, needles: &[&str]) {
        let message = err.to_string();
        for needle in needles {
            assert!(message.contains(needle), "no {needle:?} in: {message}");
        }
    }

    const ONE_HARNESS: &str = "\
planner_role: planner
follower_role: follower
project_prompt_file: project.md
roles:
  planner:
    prompt_file: planner.md
    cli: claude
    commands:
      claude: [claude, --model, opus]
  follower:
    prompt_file: follower.md
    cli: claude
    commands:
      claude: [claude, --model, opus]
";

    /// One role, valid as it stands, for the tests to break.
    const ONE_ROLE: &str = "\
planner_role: lead
follower_role: lead
roles:
  lead:
    prompt_file: lead.md
    cli: claude
    commands:
      claude: [claude, --model, opus]
";

    #[test]
    fn loads_a_one_harness_project() {
        let project = Project::new(ONE_HARNESS);
        let config = project.load().unwrap();
        assert_eq!(config.cwd(), project.path());
        assert_eq!(config.planner_role(), "planner");
        assert_eq!(config.follower_role(), "follower");
        assert_eq!(config.on_attention(), None);
        assert_eq!(config.role_clis("planner").unwrap(), ["claude"]);
        let selected = config.select("planner", None).unwrap();
        assert_eq!(selected.cli, "claude");
        assert_eq!(*selected.argv, ["claude", "--model", "opus"]);
        assert_eq!(selected.role_prompt, "planner text\n");
        assert_eq!(selected.project_prompt.as_deref(), Some("project text\n"));

        project.write("planner.md", "new planner text\n");
        project.write("config.yaml", &ONE_HARNESS.replace("opus", "sonnet"));
        let selected = config.select("planner", None).unwrap();
        assert_eq!(selected.role_prompt, "new planner text\n");
        let reloaded = project.load().unwrap();
        let selected = reloaded.select("planner", None).unwrap();
        assert_eq!(*selected.argv, ["claude", "--model", "sonnet"]);
    }

    #[test]
    fn an_override_picks_only_a_declared_command() {
        let project = Project::new(
            "\
planner_role: lead
follower_role: solo
on_attention: [notify-me, --urgent]
roles:
  lead:
    prompt_file: lead.md
    cli: claude
    commands:
      claude: [claude, --model, opus]
      omp: [omp, --model, other]
  solo:
    prompt_file: solo.md
    cli: claude
    commands:
      claude: [claude]
",
        );
        let config = project.load().unwrap();
        assert_eq!(config.on_attention().unwrap(), ["notify-me", "--urgent"]);
        assert_eq!(config.role_clis("lead").unwrap(), ["claude", "omp"]);

        let selected = config.select("lead", None).unwrap();
        assert_eq!(selected.cli, "claude");
        assert_eq!(*selected.argv, ["claude", "--model", "opus"]);
        assert_eq!(selected.project_prompt, None);
        let selected = config.select("lead", Some("omp")).unwrap();
        assert_eq!(selected.cli, "omp");
        assert_eq!(*selected.argv, ["omp", "--model", "other"]);

        let path = project.config_path();
        let err = config.select("solo", Some("omp")).unwrap_err();
        assert_names(&err, &[&path, "role \"solo\"", "cli \"omp\""]);
        let err = config.select("nobody", None).unwrap_err();
        assert_names(&err, &[&path, "unknown role \"nobody\""]);
        assert_eq!(config.role_clis("nobody"), None);
    }

    #[test]
    fn bad_config_is_refused() {
        let with = |from: &str, to: &str| ONE_ROLE.replace(from, to);
        let plus = |line: &str| format!("{ONE_ROLE}{line}\n");
        let rows: &[(String, &[&str])] = &[
            (
                with("--model, opus", "5"),
                &[
                    "roles.lead.commands.claude[1]",
                    "invalid type",
                    "at line 8 column 24",
                ],
            ),
            (
                with("planner_role: lead\n", ""),
                &["missing field `planner_role`"],
            ),
            (
                with("planner_role: lead", "planner_role: null"),
                &["planner_role: invalid type"],
            ),
            (
                with("planner_role: lead", "planner_role: true"),
                &["planner_role: invalid type"],
            ),
            (plus("max_workers: 2"), &["unknown field `max_workers`"]),
            (
                with("    cli:", "    model: opus\n    cli:"),
                &["roles.lead", "unknown field `model`"],
            ),
            (
                with("    commands:\n      claude: [claude, --model, opus]\n", ""),
                &["missing field `commands`"],
            ),
            (plus("      codex: [codex]"), &["\"codex\""]),
            (
                with("cli: claude", "cli: omp"),
                &["role \"lead\"", "cli \"omp\" has no command"],
            ),
            (
                with("planner_role: lead", "planner_role: boss"),
                &["planner_role names the role \"boss\""],
            ),
            (
                with("follower_role: lead", "follower_role: boss"),
                &["follower_role names the role \"boss\""],
            ),
            (
                with("[claude, ", "[\"  \", "),
                &["role \"lead\" commands.claude has a blank program"],
            ),
            (
                plus("on_attention: []"),
                &["on_attention is an empty command"],
            ),
            (
                plus("on_attention: notify"),
                &["on_attention: invalid type"],
            ),
            // Before the missing prompts: this target exists.
            (
                with("lead.md", "../shared.md"),
                &["role \"lead\"", "\"../shared.md\" must not be absolute"],
            ),
            (
                plus("project_prompt_file: gone.md"),
                &[
                    "project_prompt_file",
                    "\"gone.md\" is missing or cannot be read, or could not be confirmed as a regular file",
                ],
            ),
            (
                with("lead.md", "absent.md"),
                &[
                    "role \"lead\"",
                    "\"absent.md\" is missing or cannot be read, or could not be confirmed as a regular file",
                ],
            ),
        ];
        let project = Project::new(ONE_ROLE);
        project.write("../shared.md", "shared\n");
        for (yaml, needles) in rows {
            project.write("config.yaml", yaml);
            let Err(err) = project.load() else {
                panic!("loaded, but should name {needles:?}:\n{yaml}");
            };
            assert_names(&err, &[&project.config_path()]);
            assert_names(&err, needles);
        }
    }

    #[test]
    fn flags_that_take_over_the_session_are_refused() {
        let base = "\
planner_role: lead
follower_role: lead
roles:
  lead:
    prompt_file: lead.md
    cli: claude
    commands:
      claude: [claude, --model, opus, --tools, \"\"]
      omp: [omp, --model, opus]
";
        let project = Project::new(base);
        project.load().unwrap();

        let claude = "[claude, --model, opus, --tools, \"\"]";
        let omp = "[omp, --model, opus]";
        for (from, to, harness, token) in [
            (claude, "[claude, --model, opus, -p]", "claude", "-p"),
            (omp, "[omp, --no-session]", "omp", "--no-session"),
            (claude, "[claude, --resume=abc]", "claude", "--resume=abc"),
        ] {
            project.write("config.yaml", &base.replace(from, to));
            let Err(err) = project.load() else {
                panic!("{token} was not refused");
            };
            let owner = format!("role \"lead\" commands.{harness}");
            let token = format!("argument {token:?}");
            assert_names(&err, &[&project.config_path(), &owner, &token]);
        }
    }

    #[test]
    fn follower_pane_config_is_strict() {
        let project = Project::new(ONE_ROLE);
        assert_eq!(project.load().unwrap().follower_pane(), None);
        let with = |value| format!("{ONE_ROLE}follower_pane: {value}\n");
        project.write("config.yaml", &with("\"board: demo\""));
        assert_eq!(project.load().unwrap().follower_pane(), Some("board: demo"));
        for value in ["null", "true", "[choco]", "{ mod: choco }"] {
            project.write("config.yaml", &with(value));
            let Err(err) = project.load() else {
                panic!("follower_pane: {value} was accepted");
            };
            assert_names(
                &err,
                &[&project.config_path(), "follower_pane: invalid type"],
            );
        }
    }

    #[test]
    fn a_missing_or_moved_project_is_refused() {
        let err = load(None, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the project has no registered repository path, so there is no plan configuration \
             to load"
        );

        let first = Project::new(ONE_HARNESS);
        let second = Project::new(ONE_HARNESS);
        let config = load(Some(first.path()), Some(first.path())).unwrap();
        second.load().unwrap();
        let Err(err) = load(Some(second.path()), Some(first.path())) else {
            panic!("a moved project was not refused");
        };
        let pinned = format!("pinned to the directory {:?}", first.path());
        let registered = format!("registered at {:?}", second.path());
        assert_names(&err, &[&second.config_path(), &pinned, &registered]);

        std::fs::remove_dir_all(&second.root).unwrap();
        let err = second.load().unwrap_err();
        let unread = "cannot read the file: No such file or directory";
        assert_names(&err, &[&second.config_path(), unread]);

        std::fs::remove_file(first.file("planner.md")).unwrap();
        let err = config.select("planner", None).unwrap_err();
        let problem = "cannot read the prompt file \"planner.md\": No such file or directory";
        assert_names(&err, &[&first.config_path(), "role \"planner\"", problem]);

        std::fs::remove_file(first.file("config.yaml")).unwrap();
        let err = first.load().unwrap_err();
        assert_names(&err, &[&first.config_path(), unread]);
    }
}
