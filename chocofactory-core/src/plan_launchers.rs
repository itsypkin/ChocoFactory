//! How Claude Code and omp are started on this computer for a plan's agents,
//! and the arguments that a start command or a role command may not carry
//! (#452). `choco plan launchers` reads and writes the file; the daemon only
//! reads it.
//!
//! The file is `plan-launchers.json` in the config folder, a JSON object whose
//! keys are `claude` and `omp`. Each value is the command as it was typed. It
//! is split into words the way a POSIX shell quotes them, and no shell ever
//! runs it. A missing file, a missing key or `""` means the bare CLI name.
//! Anything else that can't be read as that is an error, never a fallback.

use std::fmt;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

/// The file's name in the config folder.
pub const FILE_NAME: &str = "plan-launchers.json";

/// Arguments that take over the session or make Claude Code non-interactive.
/// `--` would turn choco's own `--session-id` into prompt text.
const CLAUDE_REFUSED: &[&str] = &[
    "--session-id",
    "-r",
    "--resume",
    "-c",
    "--continue",
    "-p",
    "--print",
    "--",
];

/// The same for omp.
const OMP_REFUSED: &[&str] = &[
    "--session-id",
    "-r",
    "--resume",
    "--session",
    "--restore",
    "--fork",
    "-c",
    "--continue",
    "--no-session",
    "-p",
    "--print",
    "--mode",
    "--",
];

/// A CLI that a plan's agent can run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    Claude,
    Omp,
}

impl Harness {
    pub fn name(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Omp => "omp",
        }
    }

    /// The harness `name` spells exactly. A path or another spelling is none.
    pub fn from_name(name: &str) -> Option<Harness> {
        [Harness::Claude, Harness::Omp]
            .into_iter()
            .find(|harness| harness.name() == name)
    }

    /// The first of `args`, the words after the program, that a command of
    /// this CLI may not carry: one of its refused words, or a refused long
    /// flag with a value attached by `=`.
    pub fn refused_argument(self, args: &[String]) -> Option<&str> {
        let refused = match self {
            Harness::Claude => CLAUDE_REFUSED,
            Harness::Omp => OMP_REFUSED,
        };
        let is_refused = |arg: &str| {
            refused.iter().any(|&flag| {
                let with_value = flag != "--"
                    && flag.starts_with("--")
                    && arg
                        .strip_prefix(flag)
                        .is_some_and(|rest| rest.starts_with('='));
                arg == flag || with_value
            })
        };
        args.iter().map(String::as_str).find(|arg| is_refused(arg))
    }
}

/// Why the start commands could not be read, checked or written. The message
/// names the file or the flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchersError {
    message: String,
}

impl LaunchersError {
    fn new(source: impl fmt::Display, reason: impl fmt::Display) -> Self {
        LaunchersError {
            message: format!("{source}: {reason}"),
        }
    }
}

impl fmt::Display for LaunchersError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LaunchersError {}

/// The start command of one CLI, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartCommand {
    harness: Harness,
    /// As typed, or `None` where nothing was.
    typed: Option<String>,
    words: Vec<String>,
}

impl StartCommand {
    /// Checks `typed`. The error is the reason alone.
    fn parse(harness: Harness, typed: Option<String>) -> Result<Self, String> {
        let words = match typed.as_deref() {
            None | Some("") => vec![harness.name().to_string()],
            Some(text) => {
                let words = shlex::split(text).ok_or("unbalanced quote or trailing backslash")?;
                let Some((program, args)) = words.split_first() else {
                    return Err("no program is named".to_string());
                };
                if program.trim().is_empty() {
                    return Err("the program is blank".to_string());
                }
                if let Some(arg) = harness.refused_argument(args) {
                    return Err(format!(
                        "the argument {arg:?} is not allowed in a start command"
                    ));
                }
                words
            }
        };
        Ok(StartCommand {
            harness,
            typed,
            words,
        })
    }

    /// Checks a value given on the command line; the error names its flag.
    pub fn from_flag(harness: Harness, typed: String) -> Result<Self, LaunchersError> {
        let flag = format!("--{}", harness.name());
        Self::parse(harness, Some(typed)).map_err(|reason| LaunchersError::new(flag, reason))
    }

    /// The command as typed, or the bare CLI name where nothing or `""` was.
    pub fn effective(&self) -> &str {
        match self.typed.as_deref() {
            None | Some("") => self.harness.name(),
            Some(typed) => typed,
        }
    }

    /// The program and its arguments.
    pub fn words(&self) -> &[String] {
        &self.words
    }
}

/// The two effective commands, as `choco` prints them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectiveCommands {
    pub claude: String,
    pub omp: String,
}

/// The start commands of both CLIs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartCommands {
    pub claude: StartCommand,
    pub omp: StartCommand,
}

/// The file in the config folder `config_root`.
pub fn file_path(config_root: &Path) -> PathBuf {
    config_root.join(FILE_NAME)
}

impl StartCommands {
    /// Reads and checks the file in `config_root`.
    pub fn load(config_root: &Path) -> Result<Self, LaunchersError> {
        let path = file_path(config_root);
        let fail = |reason: String| LaunchersError::new(path.display(), reason);
        let entries = match std::fs::read(&path) {
            Ok(contents) => {
                let value = serde_json::from_slice(&contents)
                    .map_err(|err| fail(format!("not valid JSON: {err}")))?;
                let Value::Object(entries) = value else {
                    return Err(fail("the file must hold a JSON object".to_string()));
                };
                entries
            }
            // A link whose target is gone is not found either, but it is there.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
                Default::default()
            }
            Err(err) => return Err(fail(format!("cannot read the file: {err}"))),
        };
        let (mut claude, mut omp) = (None, None);
        for (key, value) in entries {
            let slot = match Harness::from_name(&key) {
                Some(Harness::Claude) => &mut claude,
                Some(Harness::Omp) => &mut omp,
                None => {
                    return Err(fail(format!(
                        "unknown key {key:?}; only \"claude\" and \"omp\" are allowed"
                    )));
                }
            };
            let Value::String(typed) = value else {
                return Err(fail(format!("{key:?} must be a string, not {value}")));
            };
            *slot = Some(typed);
        }
        let command = |harness: Harness, typed| {
            StartCommand::parse(harness, typed)
                .map_err(|reason| fail(format!("{:?}: {reason}", harness.name())))
        };
        Ok(StartCommands {
            claude: command(Harness::Claude, claude)?,
            omp: command(Harness::Omp, omp)?,
        })
    }

    /// Writes both commands to the file in `config_root`, creating the folder
    /// if it is missing. The file is replaced whole by a rename, so a failure
    /// leaves the old one as it was. A process killed in between can leave the
    /// temporary file behind.
    pub fn save(&self, config_root: &Path) -> Result<(), LaunchersError> {
        let path = file_path(config_root);
        let fail = |reason: String| LaunchersError::new(path.display(), reason);
        let typed = |command: &StartCommand| {
            let typed = command.typed.as_deref();
            typed.unwrap_or(command.harness.name()).to_string()
        };
        let contents = json!({ "claude": typed(&self.claude), "omp": typed(&self.omp) });
        let contents = format!("{contents}\n");

        std::fs::create_dir_all(config_root)
            .map_err(|err| fail(format!("cannot create the folder: {err}")))?;
        let temp = config_root.join(format!(".{FILE_NAME}.{}.tmp", uuid::Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            // The command may carry private options.
            .mode(0o600)
            .open(&temp)
            .map_err(|err| fail(format!("cannot create a temporary file beside it: {err}")))?;
        let written = file.write_all(contents.as_bytes());
        drop(file);
        written
            .and_then(|()| std::fs::rename(&temp, &path))
            .map_err(|err| fail(discard(&temp, format!("cannot write the file: {err}"))))
    }

    pub fn get(&self, harness: Harness) -> &StartCommand {
        match harness {
            Harness::Claude => &self.claude,
            Harness::Omp => &self.omp,
        }
    }

    /// `argv` with its program replaced by that CLI's start command, or `None`
    /// where the program is not exactly `claude` or `omp`.
    pub fn replaced(&self, argv: &[String]) -> Option<Vec<String>> {
        let (program, args) = argv.split_first()?;
        let mut replaced = self.get(Harness::from_name(program)?).words.clone();
        replaced.extend_from_slice(args);
        Some(replaced)
    }

    pub fn effective(&self) -> EffectiveCommands {
        EffectiveCommands {
            claude: self.claude.effective().to_string(),
            omp: self.omp.effective().to_string(),
        }
    }
}

/// Removes the temporary file of a failed write. Returns `reason`, with what
/// stopped the removal added to it if it failed too.
fn discard(temp: &Path, reason: String) -> String {
    match std::fs::remove_file(temp) {
        Ok(()) => reason,
        Err(err) => format!(
            "{reason}; the temporary file {} was left behind: {err}",
            temp.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    /// A scratch directory, removed on drop. The config folder under it does
    /// not exist until something makes it.
    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            let name = format!("choco start commands {}", uuid::Uuid::new_v4());
            let root = Root(std::env::temp_dir().join(name));
            std::fs::create_dir_all(&root.0).unwrap();
            root
        }

        fn config(&self) -> PathBuf {
            self.0.join(".config/chocofactory")
        }

        /// Writes `contents` as the file.
        fn holding(contents: &str) -> Self {
            let root = Root::new();
            std::fs::create_dir_all(root.config()).unwrap();
            std::fs::write(file_path(&root.config()), contents).unwrap();
            root
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn words(command: &str) -> Vec<String> {
        command.split(' ').map(String::from).collect()
    }

    fn names(path: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(path).unwrap();
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_missing_file_key_or_value_means_the_bare_name() {
        let missing = Root::new();
        for root in [
            missing,
            Root::holding(r#"{}"#),
            Root::holding(r#"{"omp": ""}"#),
            Root::holding(r#"{"claude": "", "omp": ""}"#),
        ] {
            let commands = StartCommands::load(&root.config()).unwrap();
            let expected = EffectiveCommands {
                claude: "claude".into(),
                omp: "omp".into(),
            };
            assert_eq!(commands.effective(), expected);
            assert_eq!(commands.claude.words(), ["claude"]);
            assert_eq!(commands.omp.words(), ["omp"]);
        }
    }

    #[test]
    fn a_saved_command_keeps_its_text_and_splits_by_quotes() {
        let root = Root::new();
        let typed = r#"  '/a b/aig'   omp --note "$HOME; `id` *" --x=a\ b  "#;
        let commands = StartCommands {
            claude: StartCommand::from_flag(Harness::Claude, String::new()).unwrap(),
            omp: StartCommand::from_flag(Harness::Omp, typed.into()).unwrap(),
        };
        commands.save(&root.config()).unwrap();

        let file = std::fs::read_to_string(file_path(&root.config())).unwrap();
        let stored: Value = serde_json::from_str(&file).unwrap();
        assert_eq!(stored, json!({ "claude": "", "omp": typed }));
        assert_eq!(names(&root.config()), [FILE_NAME], "no temporary file");
        let saved = std::fs::metadata(file_path(&root.config())).unwrap();
        assert_eq!(saved.permissions().mode() & 0o077, 0, "for its owner only");

        let read = StartCommands::load(&root.config()).unwrap();
        assert_eq!(read, commands);
        assert_eq!(read.omp.effective(), typed);
        assert_eq!(read.claude.effective(), "claude");
        assert_eq!(
            read.omp.words(),
            ["/a b/aig", "omp", "--note", "$HOME; `id` *", "--x=a b"]
        );
    }

    #[test]
    fn a_key_the_file_lacked_is_saved_as_the_bare_name() {
        let root = Root::holding(r#"{"omp": "aig omp"}"#);
        let commands = StartCommands::load(&root.config()).unwrap();
        commands.save(&root.config()).unwrap();
        let file = std::fs::read_to_string(file_path(&root.config())).unwrap();
        let stored: Value = serde_json::from_str(&file).unwrap();
        assert_eq!(stored, json!({ "claude": "claude", "omp": "aig omp" }));
    }

    #[test]
    fn an_invalid_file_is_an_error_not_the_default() {
        let unreadable = Root::new();
        std::fs::create_dir_all(file_path(&unreadable.config())).unwrap();
        let dangling = Root::new();
        std::fs::create_dir_all(dangling.config()).unwrap();
        symlink("gone", file_path(&dangling.config())).unwrap();
        let holding = Root::holding;
        for (root, reason) in [
            (unreadable, "cannot read the file: Is a directory"),
            (dangling, "cannot read the file: No such file"),
            (holding(r#"{"omp": "aig omp""#), "not valid JSON: EOF"),
            (holding(""), "not valid JSON: EOF"),
            (
                holding(r#"["aig omp"]"#),
                "the file must hold a JSON object",
            ),
            (holding("null"), "the file must hold a JSON object"),
            (
                holding(r#"{"omp": "aig omp", "codex": "x"}"#),
                "unknown key \"codex\"",
            ),
            (
                holding(r#"{"omp": null}"#),
                "\"omp\" must be a string, not null",
            ),
            (
                holding(r#"{"claude": "claude", "omp": 5}"#),
                "\"omp\" must be a string, not 5",
            ),
            (
                holding(r#"{"omp": "aig 'omp"}"#),
                "\"omp\": unbalanced quote or trailing backslash",
            ),
            (
                holding(r#"{"claude": "  "}"#),
                "\"claude\": no program is named",
            ),
            (
                holding(r#"{"claude": "'  ' --x"}"#),
                "\"claude\": the program is blank",
            ),
            (
                holding(r#"{"claude": "claude --print"}"#),
                "\"claude\": the argument \"--print\" is not allowed",
            ),
        ] {
            let Err(error) = StartCommands::load(&root.config()) else {
                panic!("loaded, but should say {reason:?}");
            };
            let error = error.to_string();
            let path = file_path(&root.config()).display().to_string();
            assert!(error.starts_with(&format!("{path}: ")), "{error}");
            assert!(error.contains(reason), "no {reason:?} in: {error}");
        }
    }

    #[test]
    fn refused_arguments_are_named_with_their_flag() {
        // Every row that was not refused as it should be, so that one failure
        // names them all.
        let missed: Vec<&str> = [
            (
                Harness::Claude,
                "claude --print",
                "--claude: ",
                "\"--print\"",
            ),
            (
                Harness::Omp,
                "aig omp --mode=rpc",
                "--omp: ",
                "\"--mode=rpc\"",
            ),
        ]
        .into_iter()
        .filter(|&(harness, typed, flag, named)| {
            let error = StartCommand::from_flag(harness, typed.into()).err();
            let error = error.map(|error| error.to_string()).unwrap_or_default();
            !(error.starts_with(flag) && error.contains(named))
        })
        .map(|(_, typed, ..)| typed)
        .collect();
        assert_eq!(missed, [""; 0], "not refused");
        let typed = "aig omp --model X".to_string();
        let allowed = StartCommand::from_flag(Harness::Omp, typed).unwrap();
        assert_eq!(allowed.words(), ["aig", "omp", "--model", "X"]);
    }

    #[test]
    fn only_the_exact_bare_names_are_replaced() {
        let root = Root::holding(r#"{"claude": "wrap --on cc", "omp": "aig omp"}"#);
        let commands = StartCommands::load(&root.config()).unwrap();
        for (argv, expected) in [
            ("omp --model m", Some("aig omp --model m")),
            ("claude --model c", Some("wrap --on cc --model c")),
            ("/opt/omp --model p", None),
            ("other omp claude", None),
            ("Claude --model c", None),
        ] {
            let replaced = commands.replaced(&words(argv));
            assert_eq!(replaced, expected.map(words), "{argv}");
        }
    }

    #[test]
    fn a_failed_save_leaves_the_folder_as_it_was() {
        let commands = StartCommands::load(&Root::new().config()).unwrap();

        // The rename onto a directory fails after the temporary file is made.
        let root = Root::new();
        std::fs::create_dir_all(file_path(&root.config())).unwrap();
        let error = commands.save(&root.config()).unwrap_err().to_string();
        assert!(error.contains("cannot write the file: "), "{error}");
        assert!(!error.contains("left behind"), "{error}");
        assert_eq!(names(&root.config()), [FILE_NAME], "temporary file removed");

        // A folder that takes no new file.
        let root = Root::holding("old");
        let folder = root.config();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        let saved = commands.save(&folder);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        let error = saved.unwrap_err().to_string();
        assert!(error.contains("cannot create a temporary file"), "{error}");
        assert_eq!(std::fs::read_to_string(file_path(&folder)).unwrap(), "old");

        // A file where the folder would be.
        let root = Root::new();
        std::fs::write(root.0.join(".config"), "").unwrap();
        let error = commands.save(&root.config()).unwrap_err().to_string();
        assert!(error.contains("cannot create the folder: "), "{error}");
    }

    #[test]
    fn a_temporary_file_that_cannot_be_removed_is_reported() {
        let root = Root::new();
        let said = discard(&root.0, "cannot write".into());
        assert!(
            said.starts_with("cannot write; the temporary file "),
            "{said}"
        );
        assert!(said.contains("was left behind: "), "{said}");
    }
}
