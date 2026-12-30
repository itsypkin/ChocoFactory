//! Finds, opens and observes the herdr terminal tabs that plan steps run in,
//! through the `hc` and `herdr-app` command line tools (#428), and opens a mod
//! in a pane beside one (#453).
//!
//! The program in front counts as the agent if it is named after the CLI, or
//! if one of its arguments is exactly the session ID, which choco puts on every
//! agent's command line. So a wrapper that stays in front and passes the ID on
//! is recognised (#452). One that drops or rewrites it, and is not named after
//! the CLI, reads as `Unknown` ("can't tell").
//!
//! Accepted costs: a wrapper that hangs before it starts the CLI counts as a
//! running agent, and so does any other program that is given the session ID
//! as an argument in the session's own labelled tab.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;

use crate::shell::{ShellError, ShellOutcome, run_command};

/// The tab label that says which session a tab belongs to.
pub(crate) const SESSION_LABEL: &str = "choco.session";

/// hc's documented exit code for `not_found`.
const NOT_FOUND: i32 = 3;

/// The time between two looks for a new terminal's pane.
const ADOPTION_POLL: Duration = Duration::from_millis(100);

/// Shell names. One of these as the basename of the reported `argv[0]`, with
/// only trailing strings starting with `-` and a `null` status, reads as
/// [`Presence::NoAgent`].
const SHELLS: [&str; 5] = ["bash", "zsh", "sh", "fish", "dash"];

/// The `key=value` operand that labels a session's tab and finds it again.
fn session_label(session: &str) -> String {
    format!("{SESSION_LABEL}={session}")
}

/// The tools the launcher runs and how long it waits for them.
#[derive(Debug, Clone)]
pub struct Launcher {
    hc: PathBuf,
    herdr_app: PathBuf,
    open_timeout: Duration,
    query_timeout: Duration,
    /// For all of the looking for a new terminal's pane, not for one look.
    adoption_timeout: Duration,
    /// Shared by every copy, so that a test can wait for the detached work that
    /// holds one.
    #[cfg(test)]
    copies: std::sync::Arc<()>,
}

impl Default for Launcher {
    /// `hc` and `herdr-app` as found on `PATH`.
    fn default() -> Self {
        Launcher {
            hc: PathBuf::from("hc"),
            herdr_app: PathBuf::from("herdr-app"),
            open_timeout: Duration::from_secs(90),
            query_timeout: Duration::from_secs(10),
            adoption_timeout: Duration::from_secs(5),
            #[cfg(test)]
            copies: Default::default(),
        }
    }
}

/// A tab to open.
#[derive(Debug, Clone, Copy)]
pub struct OpenRequest<'a> {
    pub space_id: &'a str,
    /// cwd must be absolute.
    pub cwd: &'a Path,
    /// The `choco.session` label value.
    pub session: &'a str,
    /// The program and its arguments, passed as they are.
    pub argv: &'a [String],
}

/// Why no space was picked. Each variant carries its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpaceError {
    Unknown(String),
    Ambiguous(String),
    Remote(String),
    /// The spaces could not be listed, so nothing is known about this one.
    Query(String),
}

impl fmt::Display for SpaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpaceError::Unknown(message)
            | SpaceError::Ambiguous(message)
            | SpaceError::Remote(message)
            | SpaceError::Query(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SpaceError {}

/// An open that did not succeed. It does not say that no tab exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenError {
    pub reason: String,
    /// The nonblank `address` of the receipt parsed from `hc`'s stdout, if
    /// there is one.
    pub address: Option<String>,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for OpenError {}

/// What a tab holds now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence {
    /// The basename of the `argv[0]` hc reports for the program in front is
    /// the harness's name, or a later `argv` entry is exactly the session ID.
    Running,
    /// hc reports the tab finished, or finds nothing at the address.
    Gone,
    /// hc reports a live tab with a `null` status and, in front, an `argv`
    /// whose `argv[0]` has a shell's basename and whose trailing strings all
    /// start with `-`.
    NoAgent,
    /// Couldn't tell, and why. Never to be read as `Gone` or `NoAgent`.
    Unknown(String),
}

/// What a search by session label found. A snapshot, not a reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// hc listed no live tab with the label.
    Absent,
    One {
        address: String,
        presence: Presence,
    },
    /// Couldn't say which tab is the session's, or whether there is one.
    Unresolved(String),
}

impl Launcher {
    /// The id of the local space with this id or, failing that, this name.
    pub async fn resolve_space(&self, space: &str) -> Result<String, SpaceError> {
        let run = self.query(&self.herdr_app, &["ls"]).await;
        let listing = read_json("herdr-app ls", run).map_err(SpaceError::Query)?;
        let Some(spaces) = listing["spaces"].as_array() else {
            return Err(SpaceError::Query(
                "herdr-app ls printed no `spaces` array".to_string(),
            ));
        };
        let found = match spaces.iter().find(|entry| entry["id"] == space) {
            Some(found) => found,
            None => {
                let mut named = spaces.iter().filter(|entry| entry["name"] == space);
                match (named.next(), named.next()) {
                    (Some(found), None) => found,
                    (None, _) => {
                        return Err(SpaceError::Unknown(format!(
                            "there is no space \"{space}\""
                        )));
                    }
                    (Some(_), Some(_)) => {
                        return Err(SpaceError::Ambiguous(format!(
                            "more than one space is named \"{space}\""
                        )));
                    }
                }
            }
        };
        // Only an explicit `null` says local; a missing key does not.
        if found.get("machine") != Some(&Value::Null) {
            return Err(SpaceError::Remote(format!(
                "space \"{space}\" is not known to be on this computer"
            )));
        }
        found["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| SpaceError::Query(format!("herdr-app ls gave space \"{space}\" no id")))
    }

    /// Asks hc for a tab running `request.argv` and returns the address it
    /// acknowledged. That does not say the program is running, or is the one
    /// asked for.
    ///
    /// Never retries or removes a tab. A timeout attempts to signal the `hc`
    /// client's process group, not the tab; [`Launcher::find`] can locate a
    /// tab left behind by its label, if hc lists it.
    pub async fn open(&self, request: &OpenRequest<'_>) -> Result<String, OpenError> {
        let failed = |problem: String, address| OpenError {
            reason: format!("hc run: {problem}"),
            address,
        };
        // With no program `hc run` would open a shell.
        if request.argv.is_empty() {
            return Err(failed("no program to run".to_string(), None));
        }
        let mut cmd = Command::new(&self.hc);
        cmd.args(["run", "--json", "--bg", "--no-parent", "--cwd"])
            .arg(request.cwd)
            .arg("--label")
            .arg(format!("herdr.space={}", request.space_id))
            .arg("--label")
            .arg(session_label(request.session))
            .arg("--")
            .args(request.argv);
        let outcome = run_command(cmd, request.cwd, Some(self.open_timeout))
            .await
            .map_err(|err| failed(err.to_string(), None))?;

        let receipt = serde_json::from_str::<Value>(&outcome.stdout);
        let address = receipt
            .as_ref()
            .ok()
            .and_then(address_of)
            .map(str::to_string);
        let problem = match exit_problem(&outcome) {
            Some(problem) if outcome.timed_out => Some(format!("{problem}; the tab may exist")),
            Some(problem) => Some(problem),
            None => match &receipt {
                Ok(receipt) => receipt_problem(receipt).map(str::to_string),
                Err(err) => Some(format!("printed an unreadable receipt: {err}")),
            },
        };
        match (problem, address) {
            (None, Some(address)) => Ok(address),
            (problem, address) => {
                let problem = problem.unwrap_or_else(|| "printed no address".to_string());
                Err(failed(with_stderr(problem, &outcome.stderr), address))
            }
        }
    }

    /// What the tab at `address` holds, for the session and harness
    /// (`claude` or `omp`) that should be in it.
    pub async fn inspect(&self, address: &str, session: &str, harness: &str) -> Presence {
        let run = self
            .query(&self.hc, &["get", "--json", "--", address])
            .await;
        if matches!(&run, Ok(outcome) if outcome.exit_code == Some(NOT_FOUND)) {
            return Presence::Gone;
        }
        match read_json("hc get", run) {
            Ok(tab) => presence_of(&tab, session, harness),
            Err(reason) => Presence::Unknown(reason),
        }
    }

    /// The live tab labelled with `session`, if exactly one is visible.
    pub async fn find(&self, session: &str, harness: &str) -> Lookup {
        let label = session_label(session);
        let run = self
            .query(&self.hc, &["ls", "--json", "--label", &label])
            .await;
        let listing = match read_json("hc ls", run) {
            Ok(listing) => listing,
            Err(reason) => return Lookup::Unresolved(reason),
        };
        let Some(terminals) = listing["terminals"].as_array() else {
            return Lookup::Unresolved("hc ls printed no `terminals` array".to_string());
        };
        let addresses: Vec<Option<&str>> = terminals.iter().map(address_of).collect();
        match addresses.as_slice() {
            [] => Lookup::Absent,
            [Some(address)] => Lookup::One {
                address: address.to_string(),
                presence: self.inspect(address, session, harness).await,
            },
            [None] => Lookup::Unresolved("hc ls listed a tab without an address".to_string()),
            several => {
                let names: Vec<&str> = several
                    .iter()
                    .map(|address| address.unwrap_or("<missing address>"))
                    .collect();
                Lookup::Unresolved(format!(
                    "more than one tab is labelled {label}: {}",
                    names.join(", ")
                ))
            }
        }
    }

    /// Opens the mod `name` in a pane to the right of the terminal at
    /// `address`, if `hc` reports that terminal live with `session`'s label and
    /// herdr-app shows its pane on this computer. Waits for herdr-app to show
    /// it for the adoption deadline at most, and asks for the split once.
    ///
    /// The error says why no pane is confirmed. After a split was asked for,
    /// it does not say that there is none.
    pub async fn split_beside(
        &self,
        address: &str,
        session: &str,
        name: &str,
        plan_id: &str,
    ) -> Result<(), String> {
        let run = self
            .query(&self.hc, &["get", "--json", "--", address])
            .await;
        let tab = read_json("hc get", run)
            .map_err(|why| format!("could not verify the terminal: {why}"))?;
        if tab["state"] != "live" || tab["labels"][SESSION_LABEL].as_str() != Some(session) {
            return Err(
                "could not verify the terminal: hc get did not report it live \
                        with this session's label"
                    .to_string(),
            );
        }
        // The deadline drops a look in flight, and with it `run_command` kills
        // the helper's process group.
        let (tab_id, pane) = tokio::time::timeout(self.adoption_timeout, self.shown(address))
            .await
            .map_err(|_| {
                let allowed = self.adoption_timeout;
                format!("target lookup: herdr-app ls showed no usable target within {allowed:?}")
            })?
            .map_err(|why| format!("target lookup failed: {why}"))?;
        let request = json!({
            "pane": pane,
            "direction": "right",
            "mod": name,
            "props": { "plan_id": plan_id, "tab_id": tab_id },
        })
        .to_string();
        let split = "herdr-app do pane.split";
        let outcome = self
            .query(&self.herdr_app, &["do", "pane.split", &request])
            .await
            .map_err(|err| format!("{split}: {err}"))?;
        match exit_problem(&outcome) {
            None => Ok(()),
            // herdr-app prints why it refused a command on stdout.
            Some(problem) => {
                let problem = format!("{split}: {problem}");
                let problem = with_output(problem, "stdout", &outcome.stdout);
                Err(with_stderr(problem, &outcome.stderr))
            }
        }
    }

    /// The tab and pane IDs herdr-app gives the terminal at `address`, once it
    /// shows that terminal on this computer with both. Has no deadline of its
    /// own.
    async fn shown(&self, address: &str) -> Result<(String, String), String> {
        loop {
            let run = self.query(&self.herdr_app, &["ls"]).await;
            let listing = read_json("herdr-app ls", run)?;
            let Some(spaces) = listing["spaces"].as_array() else {
                return Err("herdr-app ls printed no `spaces` array".to_string());
            };
            if let Some(found) = tab_and_pane(spaces, address) {
                return Ok(found);
            }
            tokio::time::sleep(ADOPTION_POLL).await;
        }
    }

    /// Runs a tool from `/` under the query deadline.
    async fn query(&self, program: &Path, args: &[&str]) -> Result<ShellOutcome, ShellError> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        run_command(cmd, Path::new("/"), Some(self.query_timeout)).await
    }
}

/// The nonblank `address` string of a receipt or listed tab.
fn address_of(entry: &Value) -> Option<&str> {
    entry["address"]
        .as_str()
        .filter(|address| !address.trim().is_empty())
}

/// The tab and pane IDs of the terminal at `address` in `herdr-app ls`'s
/// spaces, if a space said to be on this computer lists it with both.
fn tab_and_pane(spaces: &[Value], address: &str) -> Option<(String, String)> {
    let id = |value: &Value| {
        let id = value.as_str().filter(|id| !id.trim().is_empty());
        id.map(str::to_string)
    };
    spaces
        .iter()
        // Only an explicit `null` says local; a missing key does not.
        .filter(|space| space.get("machine") == Some(&Value::Null))
        .flat_map(|space| space["tabs"].as_array().into_iter().flatten())
        .find_map(|tab| {
            let terminals = tab["terminals"].as_array()?;
            let terminal = terminals
                .iter()
                .find(|entry| entry["terminal"] == address)?;
            Some((id(&tab["id"])?, id(&terminal["pane"])?))
        })
}

/// `None` for a run that exited 0 in time; otherwise what went wrong.
fn exit_problem(outcome: &ShellOutcome) -> Option<String> {
    if outcome.timed_out {
        return Some("timed out".to_string());
    }
    match outcome.exit_code {
        Some(0) => None,
        Some(code) => Some(format!("exited with status {code}")),
        None => Some("was killed by a signal".to_string()),
    }
}

/// `problem`, followed by whatever the tool said on `channel`.
fn with_output(problem: String, channel: &str, said: &str) -> String {
    match said.trim() {
        "" => problem,
        text => format!("{problem}; {channel}: {text}"),
    }
}

/// `problem`, followed by whatever the tool said on stderr.
fn with_stderr(problem: String, stderr: &str) -> String {
    with_output(problem, "stderr", stderr)
}

/// The JSON a query printed, or why there is none to trust.
fn read_json(tool: &str, run: Result<ShellOutcome, ShellError>) -> Result<Value, String> {
    let outcome = run.map_err(|err| format!("{tool}: {err}"))?;
    let problem = match exit_problem(&outcome) {
        Some(problem) => problem,
        None => match serde_json::from_str(&outcome.stdout) {
            Ok(value) => return Ok(value),
            Err(err) => format!("printed unreadable output: {err}"),
        },
    };
    Err(with_stderr(format!("{tool}: {problem}"), &outcome.stderr))
}

/// What stops a completed `hc run` receipt from meaning the tab was opened,
/// apart from its address.
fn receipt_problem(receipt: &Value) -> Option<&'static str> {
    if receipt["state"] != "live" {
        Some("the receipt's state is not \"live\"")
    } else if receipt["reason"] == "spawn_pending" {
        Some("spawn_pending, so the program may still be starting")
    } else if receipt["first_message"]["sent"] == false {
        Some("the first message was not sent")
    } else {
        None
    }
}

/// Reads `hc get`'s description of a tab. The order matters: a tab that is
/// not this session's says nothing about it, not even that it ended.
fn presence_of(tab: &Value, session: &str, harness: &str) -> Presence {
    if tab["labels"][SESSION_LABEL].as_str() != Some(session) {
        // A reply that describes no tab ends up here too, so claim no more.
        return Presence::Unknown("hc get did not report this session's label".to_string());
    }
    if tab["state"] == "finished" {
        return Presence::Gone;
    }
    if tab["state"] != "live" {
        return Presence::Unknown(format!("the tab's state is {}", tab["state"]));
    }
    // The file name of `argv[0]`, never `foreground.name`: a live Claude
    // Code can name itself after its version.
    let front = tab["foreground"]["argv"].as_array().and_then(|argv| {
        let (program, args) = argv.split_first()?;
        let program = Path::new(program.as_str()?).file_name()?;
        Some((program, args))
    });
    let Some((program, args)) = front else {
        return Presence::Unknown("hc reports no program in front".to_string());
    };
    // A wrapper that stays in front keeps the session ID in its own `argv`.
    // `args` leaves out `argv[0]`.
    let carries_session = args.iter().any(|arg| arg.as_str() == Some(session));
    if program == OsStr::new(harness) || carries_session {
        return Presence::Running;
    }
    // A script or command after the shell may be running anything.
    let only_a_shell = tab.get("status") == Some(&Value::Null)
        && SHELLS.iter().any(|shell| program == OsStr::new(shell))
        && args
            .iter()
            .all(|arg| arg.as_str().is_some_and(|arg| arg.starts_with('-')));
    if only_a_shell {
        Presence::NoAgent
    } else {
        Presence::Unknown(format!("the program in front is {program:?}"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{KillPidFileOnDrop, LOAD_ALLOWANCE, wait_until, write_executable};

    const OURS: &str = "s-1";

    /// Stands in for `hc` and `herdr-app`; its own comment says how.
    const RECORDER: &str = include_str!("../../tests/fixtures/fake_herdr.sh");

    /// How many copies of `launcher` are alive.
    pub(crate) fn copies(launcher: &Launcher) -> usize {
        std::sync::Arc::strong_count(&launcher.copies)
    }

    /// Waits until only `before` copies are left, so that what detached work
    /// did, or did not do, can be asserted on.
    pub(crate) async fn settled(launcher: &Launcher, before: usize) {
        wait_until("the detached work to end", || async {
            match copies(launcher) {
                alive if alive <= before => Ok(()),
                alive => Err(format!("{alive} copies alive, {before} before")),
            }
        })
        .await
    }

    /// The two recorders in a directory of their own, and a launcher that
    /// runs them.
    pub(crate) struct Fixture {
        pub(crate) dir: PathBuf,
        pub(crate) launcher: Launcher,
    }

    impl Fixture {
        pub(crate) fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("choco launcher {}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            for name in ["hc", "herdr-app"] {
                Fixture::install(&dir, name);
            }
            let launcher = Launcher {
                hc: dir.join("hc"),
                herdr_app: dir.join("herdr-app"),
                open_timeout: LOAD_ALLOWANCE,
                query_timeout: LOAD_ALLOWANCE,
                adoption_timeout: LOAD_ALLOWANCE,
                copies: Default::default(),
            };
            Fixture { dir, launcher }
        }

        pub(crate) fn install(dir: &Path, name: &str) -> PathBuf {
            let path = dir.join(name);
            write_executable(&path, RECORDER);
            // The first exec of a fresh file pays a one-time check on
            // macOS; pay it outside any timeout under test.
            let warm = std::process::Command::new(&path)
                .arg("--choco-warm-up")
                .status()
                .unwrap();
            assert!(warm.success());
            path
        }

        /// Each call so far, in order: the program's name and its arguments.
        pub(crate) fn calls(&self) -> Vec<Vec<String>> {
            (1..)
                .map_while(|n| std::fs::read_to_string(self.dir.join(format!("call.{n}"))).ok())
                .map(|call| {
                    let mut args: Vec<String> = call.split('\0').map(str::to_string).collect();
                    assert_eq!(args.pop().as_deref(), Some(""));
                    args
                })
                .collect()
        }

        fn set(&self, file: &str, contents: impl AsRef<str>) {
            std::fs::write(self.dir.join(file), contents.as_ref()).unwrap();
        }

        /// What `call` (say `hc.get`) prints and exits with.
        pub(crate) fn answer(&self, call: &str, code: &str, stdout: impl AsRef<str>) {
            self.set(&format!("{call}.code"), code);
            self.set(&format!("{call}.reply"), stdout);
        }

        /// Every argument `name` has been given, over all its calls.
        pub(crate) fn log(&self, name: &str) -> Vec<String> {
            let log = match std::fs::read_to_string(self.dir.join(format!("{name}.log"))) {
                Ok(log) => log,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
                Err(err) => panic!("reading the log: {err}"),
            };
            let mut args: Vec<String> = log.split('\0').map(str::to_string).collect();
            assert_eq!(args.pop().as_deref(), Some(""));
            args
        }

        /// Inspects a tab `hc get` describes as `tab`, as our claude session.
        async fn inspect(&self, tab: &Value) -> Presence {
            self.answer("hc.get", "0", tab.to_string());
            self.launcher.inspect("t45", OURS, "claude").await
        }

        async fn open(&self, argv: &[&str]) -> Result<String, OpenError> {
            let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
            self.launcher
                .open(&OpenRequest {
                    space_id: "sp1",
                    cwd: &self.dir,
                    session: OURS,
                    argv: &argv,
                })
                .await
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// An `hc get` reply. `foreground.name` is the version string a live
    /// Claude Code reports, so nothing can lean on it.
    fn tab(label: &str, state: &str, argv: &[&str], status: Value) -> Value {
        json!({
            "address": "t45",
            "state": state,
            "labels": { "choco.session": label },
            "status": status,
            "foreground": { "argv": argv, "name": "2.1.336" },
        })
    }

    fn live(argv: &[&str]) -> Value {
        tab(OURS, "live", argv, Value::Null)
    }

    fn working() -> Value {
        json!({ "app": "claude-code", "state": "working" })
    }

    fn assert_unknown(presence: Presence, case: &str) {
        assert!(
            matches!(presence, Presence::Unknown(_)),
            "{case}: {presence:?}"
        );
    }

    #[tokio::test]
    async fn a_restored_shell_is_not_a_live_agent() {
        let fixture = Fixture::new();
        for argv in [
            &["/bin/zsh", "-l"][..],
            &["zsh"],
            &["bash", "--login", "-i"],
            &["/bin/sh"],
            &["fish"],
            &["/bin/dash"],
        ] {
            let presence = fixture.inspect(&live(argv)).await;
            assert_eq!(presence, Presence::NoAgent, "{argv:?}");
        }
    }

    #[tokio::test]
    async fn a_shell_running_a_script_or_command_is_unknown() {
        let fixture = Fixture::new();
        for argv in [
            &["/bin/sh", "/path/wrapper"][..],
            &["sh", "-c", "claude --resume x"],
        ] {
            let presence = fixture.inspect(&live(argv)).await;
            assert_unknown(presence, &format!("{argv:?}"));
        }
    }

    #[tokio::test]
    async fn the_agent_is_recognised_by_the_file_name_of_argv0() {
        let fixture = Fixture::new();
        for (program, status) in [
            ("claude", working()),
            ("/Users/someone/.local/bin/claude", working()),
            ("claude", Value::Null),
        ] {
            let presence = fixture
                .inspect(&tab(OURS, "live", &[program, "--model", "x"], status))
                .await;
            assert_eq!(presence, Presence::Running, "{program}");
        }
        fixture.answer("hc.get", "0", live(&["omp"]).to_string());
        let presence = fixture.launcher.inspect("t45", OURS, "omp").await;
        assert_eq!(presence, Presence::Running, "omp");
    }

    #[tokio::test]
    async fn another_harness_in_front_is_unknown() {
        let presence = Fixture::new().inspect(&live(&["omp"])).await;
        assert_unknown(presence, "omp under claude");
    }

    #[test]
    fn a_wrapper_that_carries_the_session_id_is_the_agent() {
        const OUR: &str = "8c1f4a52-6d0e-4a2b-9f3e-1b7a5c9d2e10";
        const OTHER: &str = "0a9e7c31-54b2-4d8f-8a6c-2f1e9b4d7c55";
        let within = format!("--note=resume:{OUR}");
        let running = Some(Presence::Running);
        // `None`: can't tell.
        for (case, label, state, argv, expected) in [
            (
                "a wrapper",
                OUR,
                "live",
                &["/x/aig", "omp", "--session-id", OUR][..],
                running.clone(),
            ),
            (
                "a sh wrapper, reopened",
                OUR,
                "live",
                &["/bin/sh", "/x/aig", "omp", "--resume", OUR],
                running.clone(),
            ),
            (
                "a zsh wrapper",
                OUR,
                "live",
                &["zsh", "/x/wrapper", "--session-id", OUR],
                running,
            ),
            (
                "another session's ID",
                OUR,
                "live",
                &["/x/aig", "omp", "--session-id", OTHER],
                None,
            ),
            (
                "the ID inside a longer argument",
                OUR,
                "live",
                &["/x/aig", "omp", &within],
                None,
            ),
            ("the ID as argv[0] only", OUR, "live", &[OUR, "omp"], None),
            (
                "a bare shell",
                OUR,
                "live",
                &["zsh"],
                Some(Presence::NoAgent),
            ),
            (
                "under another session's label",
                OTHER,
                "live",
                &["/x/aig", "omp", "--session-id", OUR],
                None,
            ),
            (
                "finished",
                OUR,
                "finished",
                &["/x/aig", "omp", "--session-id", OUR],
                Some(Presence::Gone),
            ),
        ] {
            let tab = tab(label, state, argv, Value::Null);
            let read = presence_of(&tab, OUR, "omp");
            match expected {
                Some(expected) => assert_eq!(read, expected, "{case}"),
                None => assert_unknown(read, case),
            }
        }
    }

    #[tokio::test]
    async fn the_session_label_is_the_identity() {
        let fixture = Fixture::new();
        for state in ["live", "finished"] {
            let presence = fixture
                .inspect(&tab("s-2", state, &["claude"], working()))
                .await;
            assert_unknown(presence, &format!("another session's {state} tab"));
        }
    }

    #[tokio::test]
    async fn a_reply_without_the_label_is_not_called_someone_elses() {
        let fixture = Fixture::new();
        for reply in [Value::Null, json!({ "state": "live" })] {
            assert_eq!(
                fixture.inspect(&reply).await,
                Presence::Unknown("hc get did not report this session's label".to_string()),
                "{reply}"
            );
        }
    }

    #[tokio::test]
    async fn what_cannot_be_told_is_unknown_never_gone() {
        let fixture = Fixture::new();
        let claude = live(&["claude"]).to_string();

        fixture.answer("hc.get", "1", &claude);
        let presence = fixture.launcher.inspect("t45", OURS, "claude").await;
        assert_unknown(presence, "exit 1");

        fixture.answer("hc.get", "0", "not json");
        let presence = fixture.launcher.inspect("t45", OURS, "claude").await;
        assert_unknown(presence, "not JSON");

        let mut bare = live(&["claude"]);
        bare.as_object_mut().unwrap().remove("foreground");
        assert_unknown(fixture.inspect(&bare).await, "no foreground");

        let paused = tab(OURS, "paused", &["claude"], working());
        assert_unknown(fixture.inspect(&paused).await, "unrecognised state");
    }

    #[tokio::test]
    async fn an_unrelated_program_is_not_no_agent() {
        let presence = Fixture::new().inspect(&live(&["vim"])).await;
        assert_unknown(presence, "vim");
    }

    #[tokio::test]
    async fn a_shell_without_a_null_status_is_unknown() {
        let fixture = Fixture::new();
        let reporting = tab(OURS, "live", &["sh"], working());
        assert_unknown(fixture.inspect(&reporting).await, "a status object");

        let mut silent = live(&["sh"]);
        silent.as_object_mut().unwrap().remove("status");
        assert_unknown(fixture.inspect(&silent).await, "no status key");
    }

    #[tokio::test]
    async fn a_removed_or_finished_tab_is_gone() {
        let fixture = Fixture::new();
        fixture.answer("hc.get", "3", "");
        fixture.set(
            "hc.get.err",
            r#"{"error":{"kind":"not_found","message":"no terminal \"t45\""}}"#,
        );
        let presence = fixture.launcher.inspect("t45", OURS, "claude").await;
        assert_eq!(presence, Presence::Gone, "exit 3");

        let mut finished = tab(OURS, "finished", &[], Value::Null);
        finished.as_object_mut().unwrap().remove("foreground");
        let presence = fixture.inspect(&finished).await;
        assert_eq!(presence, Presence::Gone, "finished");
    }

    #[tokio::test]
    async fn open_succeeds_only_on_a_complete_receipt() {
        let receipt = |key: &str, value: Value| {
            let mut receipt = json!({
                "address": "t49", "agent": "sh", "cwd": "/tmp", "state": "live", "turn": 0,
            });
            receipt[key] = value;
            receipt.to_string()
        };
        let complete = receipt("turn", json!(0));
        let fixture = Fixture::new();

        fixture.answer("hc.run", "0", &complete);
        assert_eq!(fixture.open(&["sh"]).await.as_deref(), Ok("t49"));

        for (code, stdout, reason, address) in [
            (
                "0",
                receipt("state", json!("finished")),
                "hc run: the receipt's state is not \"live\"",
                Some("t49"),
            ),
            (
                "0",
                receipt("reason", json!("spawn_pending")),
                "spawn_pending",
                Some("t49"),
            ),
            (
                "0",
                receipt("first_message", json!({ "sent": false })),
                "first message was not sent",
                Some("t49"),
            ),
            ("1", complete.clone(), "exited with status 1", Some("t49")),
            (
                "signal",
                complete.clone(),
                "killed by a signal",
                Some("t49"),
            ),
            ("0", receipt("address", json!(" ")), "no address", None),
            ("0", "not json".to_string(), "unreadable receipt", None),
        ] {
            fixture.answer("hc.run", code, &stdout);
            let error = fixture.open(&["sh"]).await.expect_err(reason);
            assert!(error.reason.contains(reason), "{reason}: {error}");
            assert_eq!(error.address.as_deref(), address, "{reason}");
            // Nothing was said on stderr, so none is reported.
            assert!(!error.reason.contains("stderr"), "{error}");
        }

        // What hc said on stderr is part of the reason.
        let stderr = r#"{"error":{"kind":"spawn_failed","message":"cannot start x"}}"#;
        fixture.set("hc.run.err", format!("{stderr}\n"));
        fixture.answer("hc.run", "1", "");
        let error = fixture.open(&["x"]).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("hc run: exited with status 1; stderr: {stderr}")
        );

        // No program: refused without a call, which would have opened a shell.
        let calls = fixture.log("hc").len();
        let error = fixture.open(&[]).await.unwrap_err();
        assert_eq!(error.address, None);
        assert_eq!(fixture.log("hc").len(), calls, "{error}");
    }

    #[tokio::test]
    async fn open_passes_its_arguments_unchanged() {
        let fixture = Fixture::new();
        fixture.answer("hc.run", "0", r#"{"address":"t49","state":"live"}"#);
        let cwd = fixture.dir.join("work tree");
        std::fs::create_dir(&cwd).unwrap();
        let argv = ["claude", "--append", "say \"hi\" to 'them'\nthen $(stop)"]
            .map(str::to_string)
            .to_vec();
        let request = OpenRequest {
            space_id: "sp1",
            cwd: &cwd,
            session: OURS,
            argv: &argv,
        };
        fixture.launcher.open(&request).await.unwrap();

        let cwd_arg = cwd.to_str().unwrap();
        let mut expected = vec![
            "run",
            "--json",
            "--bg",
            "--no-parent",
            "--cwd",
            cwd_arg,
            "--label",
            "herdr.space=sp1",
            "--label",
            "choco.session=s-1",
            "--",
        ];
        expected.extend(argv.iter().map(String::as_str));
        assert_eq!(fixture.log("hc"), expected);

        let ran_in = std::fs::read_to_string(fixture.dir.join("hc.run.pwd")).unwrap();
        let physical = std::fs::canonicalize(&cwd).unwrap();
        assert_eq!(Path::new(ran_in.trim_end()), physical);
    }

    /// Whether `pid` leaves the live processes within the load allowance.
    async fn dies(pid: i32) -> bool {
        let deadline = tokio::time::Instant::now() + LOAD_ALLOWANCE;
        loop {
            let table = crate::proc_table::read(None).expect("reading the process table");
            if !table.iter().any(|entry| entry.pid == pid && !entry.zombie) {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_timed_out_open_kills_the_helpers_whole_group() {
        let mut fixture = Fixture::new();
        // Long enough for the script to publish its child's pid under load.
        fixture.launcher.open_timeout = Duration::from_secs(5);
        fixture.answer("hc.run", "0", r#"{"address":"t49","state":"live"}"#);
        fixture.set("hc.run.hang", "");

        let result = fixture.open(&["claude"]).await;

        let pid: i32 = std::fs::read_to_string(fixture.dir.join("pid"))
            .expect("the fake hc published its child's pid")
            .trim()
            .parse()
            .unwrap();
        let died = dies(pid).await;
        if !died {
            // SAFETY: only signals the sleep this test's script started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(died, "the helper's child {pid} outlived the timeout");

        let error = result.unwrap_err();
        assert!(error.reason.contains("timed out"), "{error}");
        assert!(error.reason.contains("the tab may exist"), "{error}");
        assert_eq!(error.address.as_deref(), Some("t49"));
    }

    #[tokio::test]
    async fn a_missing_tool_is_an_error_not_an_answer() {
        let mut fixture = Fixture::new();
        fixture.launcher.hc = fixture.dir.join("no-hc");
        fixture.launcher.herdr_app = fixture.dir.join("no-herdr-app");

        let presence = fixture.launcher.inspect("t45", OURS, "claude").await;
        assert_unknown(presence, "inspect");
        let lookup = fixture.launcher.find(OURS, "claude").await;
        assert!(matches!(lookup, Lookup::Unresolved(_)), "{lookup:?}");
        let error = fixture.open(&["claude"]).await.unwrap_err();
        assert!(error.reason.contains("failed to start"), "{error}");
        assert_eq!(error.address, None);
        let error = fixture.launcher.resolve_space("x").await.unwrap_err();
        assert!(matches!(error, SpaceError::Query(_)), "{error:?}");
    }

    /// `hc get`'s reply for a live tab of the session `label`, with nothing
    /// said of the program in front.
    fn labelled(label: &str, state: &str) -> String {
        json!({ "state": state, "labels": { "choco.session": label } }).to_string()
    }

    /// `herdr-app ls` with one local tab that shows `t49`.
    fn showing_t49() -> String {
        json!({ "spaces": [{ "machine": null, "tabs": [
            { "id": "adopt:tb:t49", "terminals": [{ "terminal": "t49", "pane": "adopt:p:t49" }] },
        ] }] })
        .to_string()
    }

    fn splits(fixture: &Fixture) -> Vec<Vec<String>> {
        let mut calls = fixture.calls();
        calls.retain(|call| call[0] == "herdr-app" && call[1] == "do");
        calls
    }

    #[tokio::test]
    async fn follower_pane_targets_verified_tab() {
        let fixture = Fixture::new();
        fixture.answer("hc.get", "0", labelled(OURS, "live"));
        let tab = |id: Value, terminal: &str, pane: Value| {
            let terminals = json!([{ "terminal": terminal, "pane": pane }]);
            json!({ "id": id, "active": true, "terminals": terminals })
        };
        // None of these is the pane: another terminal's, one on another
        // machine, one not said to be local, and two without both IDs.
        let mut spaces = vec![
            json!({ "machine": null, "active": true,
                "tabs": [tab("tb-other".into(), "t4", "p-other".into())] }),
            json!({ "machine": "box", "tabs": [tab("tb-far".into(), "t49", "p-far".into())] }),
            json!({ "tabs": [tab("tb-unsaid".into(), "t49", "p-unsaid".into())] }),
            json!({ "machine": null, "tabs": [
                tab(Value::Null, "t49", "p-no-tab".into()),
                tab("tb-no-pane".into(), "t49", "".into()),
            ] }),
        ];
        let not_yet = json!({ "spaces": spaces }).to_string();
        fixture.answer("herdr-app.ls.1", "0", not_yet);
        let ours = tab("adopt:tb:t49".into(), "t49", "adopt:p:t49".into());
        spaces.push(json!({ "machine": null, "tabs": [ours] }));
        fixture.answer("herdr-app.ls", "0", json!({ "spaces": spaces }).to_string());

        let launcher = &fixture.launcher;
        let opened = launcher.split_beside("t49", OURS, "board: demo", "plan-7");
        assert_eq!(opened.await, Ok(()));

        assert_eq!(fixture.log("hc"), ["get", "--json", "--", "t49"]);
        let [split] = &splits(&fixture)[..] else {
            panic!("not one split: {:?}", fixture.calls());
        };
        assert_eq!(split[..3], ["herdr-app", "do", "pane.split"]);
        assert_eq!(split.len(), 4, "{split:?}");
        assert_eq!(
            serde_json::from_str::<Value>(&split[3]).unwrap(),
            json!({ "pane": "adopt:p:t49", "direction": "right", "mod": "board: demo",
                "props": { "plan_id": "plan-7", "tab_id": "adopt:tb:t49" } })
        );
    }

    #[tokio::test]
    async fn follower_pane_needs_a_verified_terminal_and_a_readable_listing() {
        let fixture = Fixture::new();
        fixture.answer("herdr-app.ls", "0", showing_t49());
        let open = || {
            fixture
                .launcher
                .split_beside("t49", OURS, "choco", "plan-7")
        };
        let ours = labelled(OURS, "live");
        let another = labelled("s-other", "live");
        let finished = labelled(OURS, "finished");
        for (code, reply, why) in [
            (
                "0",
                &another,
                "did not report it live with this session's label",
            ),
            (
                "0",
                &finished,
                "did not report it live with this session's label",
            ),
            ("1", &ours, "hc get: exited with status 1"),
        ] {
            fixture.answer("hc.get", code, reply);
            let opened = open().await;
            assert_eq!(fixture.log("herdr-app"), [""; 0], "{why}: {opened:?}");
            let error = opened.expect_err(why);
            assert!(
                error.starts_with("could not verify the terminal"),
                "{error}"
            );
            assert!(error.contains(why), "{error}");
        }

        fixture.answer("hc.get", "0", ours);
        let listings = [
            ("1", showing_t49(), "herdr-app ls: exited with status 1"),
            ("0", "{}".to_string(), "printed no `spaces` array"),
        ];
        for (looks, (code, reply, why)) in (1..).zip(listings) {
            fixture.answer("herdr-app.ls", code, reply);
            let error = open().await.expect_err(why);
            assert!(error.starts_with("target lookup failed"), "{error}");
            assert!(error.contains(why), "{error}");
            // One more look, and no split.
            assert_eq!(fixture.log("herdr-app"), vec!["ls"; looks], "{why}");
        }

        // herdr-app goes away once it has listed the tab, so the split cannot
        // be started.
        fixture.answer("herdr-app.ls", "0", showing_t49());
        fixture.set("herdr-app.ls.hold", "");
        let gone = async {
            wait_until("the next look", || async {
                (fixture.log("herdr-app").len() == 3)
                    .then_some(())
                    .ok_or_else(String::new)
            })
            .await;
            std::fs::remove_file(fixture.dir.join("herdr-app")).unwrap();
            std::fs::remove_file(fixture.dir.join("herdr-app.ls.hold")).unwrap();
        };
        let (opened, ()) = tokio::join!(open(), gone);
        let error = opened.expect_err("split without herdr-app");
        let unstarted = "herdr-app do pane.split: failed to start command";
        assert!(error.starts_with(unstarted), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn follower_pane_lookup_has_one_deadline() {
        let mut fixture = Fixture::new();
        fixture.launcher.adoption_timeout = Launcher::default().adoption_timeout;
        let _script = KillPidFileOnDrop(fixture.dir.join("self.pid"));
        let _child = KillPidFileOnDrop(fixture.dir.join("pid"));
        fixture.answer("hc.get", "0", labelled(OURS, "live"));
        // A first look that misses after three seconds, then one that hangs.
        fixture.answer("herdr-app.ls", "0", r#"{"spaces":[]}"#);
        fixture.answer("herdr-app.ls.2", "0", "");
        fixture.set("herdr-app.ls.2.hang", "");
        fixture.set("herdr-app.ls.1.hold", "");
        let looked = fixture.dir.join("herdr-app.ls.n");

        let opened = fixture
            .launcher
            .split_beside("t49", OURS, "choco", "plan-7");
        let watched = async {
            wait_until("the first look", || async {
                looked.exists().then_some(()).ok_or_else(String::new)
            })
            .await;
            let watchdog = tokio::time::Instant::now() + Duration::from_secs(7);
            tokio::time::sleep(Duration::from_secs(3)).await;
            std::fs::remove_file(fixture.dir.join("herdr-app.ls.1.hold")).unwrap();
            watchdog
        };
        tokio::pin!(opened);
        let watchdog = tokio::select! {
            early = &mut opened => panic!("ended early: {early:?}"),
            watchdog = watched => watchdog,
        };
        let error = tokio::time::timeout_at(watchdog, opened)
            .await
            .expect("the lookup outlived its one deadline")
            .unwrap_err();

        assert_eq!(
            error,
            "target lookup: herdr-app ls showed no usable target within 5s"
        );
        assert_eq!(splits(&fixture), Vec::<Vec<String>>::new());
        for file in ["self.pid", "pid"] {
            let pid = std::fs::read_to_string(fixture.dir.join(file));
            let pid = pid.expect("the second look was held");
            let pid: i32 = pid.trim().parse().unwrap();
            assert!(dies(pid).await, "{file} {pid} outlived the deadline");
        }
    }

    #[tokio::test]
    async fn a_space_resolves_only_when_unique_and_local() {
        let fixture = Fixture::new();
        fixture.answer(
            "herdr-app.ls",
            "0",
            json!({ "spaces": [
                // Named like another space's id: the id wins.
                { "id": "sp9", "name": "sp1", "machine": null },
                { "id": "sp1", "name": "ChocoFactory", "machine": null },
                { "id": "sp2", "name": "Twin", "machine": null },
                { "id": "sp3", "name": "Twin", "machine": "box" },
                { "id": "sp4", "name": "Far", "machine": "box" },
                { "id": "sp5", "name": "Unsaid" },
            ] })
            .to_string(),
        );
        let resolve = |space: &'static str| fixture.launcher.resolve_space(space);

        assert_eq!(resolve("sp1").await.as_deref(), Ok("sp1"));
        assert_eq!(resolve("ChocoFactory").await.as_deref(), Ok("sp1"));
        let unknown = resolve("chocofactory").await;
        assert!(
            matches!(unknown, Err(SpaceError::Unknown(_))),
            "{unknown:?}"
        );
        let twin = resolve("Twin").await;
        assert!(matches!(twin, Err(SpaceError::Ambiguous(_))), "{twin:?}");
        for space in ["Far", "Unsaid"] {
            let error = resolve(space).await.expect_err(space);
            assert!(matches!(error, SpaceError::Remote(_)), "{error:?}");
            assert_eq!(
                error.to_string(),
                format!("space \"{space}\" is not known to be on this computer")
            );
        }
        assert_eq!(fixture.log("herdr-app")[0], "ls");

        fixture.answer("herdr-app.ls", "0", "{}");
        let unreadable = resolve("sp1").await;
        assert!(
            matches!(unreadable, Err(SpaceError::Query(_))),
            "{unreadable:?}"
        );
    }

    #[tokio::test]
    async fn an_empty_answer_differs_from_a_failed_one() {
        let fixture = Fixture::new();
        let empty = r#"{"hidden_finished":0,"terminals":[]}"#;
        fixture.answer("hc.ls", "0", empty);
        let lookup = fixture.launcher.find(OURS, "claude").await;
        assert_eq!(lookup, Lookup::Absent);

        for (code, stdout) in [("1", empty), ("0", "{}"), ("0", r#"{"terminals":[{}]}"#)] {
            fixture.answer("hc.ls", code, stdout);
            let lookup = fixture.launcher.find(OURS, "claude").await;
            assert!(
                matches!(lookup, Lookup::Unresolved(_)),
                "exit {code}, {stdout}: {lookup:?}"
            );
        }
    }

    #[tokio::test]
    async fn several_matches_are_unresolved() {
        let fixture = Fixture::new();
        fixture.answer(
            "hc.ls",
            "0",
            r#"{"terminals":[{"address":"t1"},{"address":"t2"},{}]}"#,
        );
        let lookup = fixture.launcher.find(OURS, "claude").await;
        let Lookup::Unresolved(reason) = &lookup else {
            panic!("expected Unresolved, got {lookup:?}");
        };
        assert!(reason.ends_with(": t1, t2, <missing address>"), "{reason}");
    }

    #[tokio::test]
    async fn find_inspects_the_address_it_got() {
        let fixture = Fixture::new();
        fixture.answer("hc.ls", "0", r#"{"terminals":[{"address":"t77"}]}"#);
        fixture.answer("hc.get", "0", live(&["/bin/zsh", "-l"]).to_string());
        let lookup = fixture.launcher.find(OURS, "claude").await;
        assert_eq!(
            lookup,
            Lookup::One {
                address: "t77".to_string(),
                presence: Presence::NoAgent,
            }
        );
        assert_eq!(
            fixture.log("hc"),
            [
                "ls",
                "--json",
                "--label",
                "choco.session=s-1",
                "get",
                "--json",
                "--",
                "t77"
            ]
        );
    }

    #[test]
    fn the_production_launcher_uses_the_tools_on_path() {
        let launcher = Launcher::default();
        assert_eq!(launcher.hc, Path::new("hc"));
        assert_eq!(launcher.herdr_app, Path::new("herdr-app"));
        assert_eq!(launcher.open_timeout, Duration::from_secs(90));
        assert_eq!(launcher.query_timeout, Duration::from_secs(10));
    }
}
