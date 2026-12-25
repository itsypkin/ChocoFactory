//! Finds, opens and observes the herdr terminal tabs that plan steps run in,
//! through the `hc` and `herdr-app` command line tools (#428).
//!
//! Accepted cost: a wrapper script or a `node …`-style install that is what herdr reports in front reads as `Unknown` ("can't tell"), not as running.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use tokio::sync::watch;

use crate::shell::{ShellError, ShellOutcome, run_cancellable};

/// Why a helper that was cancelled gave no answer.
const CANCELLED: &str = "stopped because the daemon is shutting down";

/// The tab label that says which session a tab belongs to.
pub(crate) const SESSION_LABEL: &str = "choco.session";

/// hc's documented exit code for `not_found`.
const NOT_FOUND: i32 = 3;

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
    /// See [`Launcher::cancelled_by`].
    cancel: Option<watch::Receiver<bool>>,
}

impl Default for Launcher {
    /// `hc` and `herdr-app` as found on `PATH`.
    fn default() -> Self {
        Launcher {
            hc: PathBuf::from("hc"),
            herdr_app: PathBuf::from("herdr-app"),
            open_timeout: Duration::from_secs(90),
            query_timeout: Duration::from_secs(10),
            cancel: None,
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
    /// the harness's name.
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
    /// The launcher was cancelled before there was an answer.
    Cancelled,
}

impl Launcher {
    /// A launcher whose helpers are killed, and not started again, once
    /// `cancel` holds `true` or its sender is gone.
    pub fn cancelled_by(mut self, cancel: watch::Receiver<bool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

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
    /// Never retries or removes a tab. A timeout or a cancellation kills the
    /// `hc` client's process group, not the tab; [`Launcher::find`] can locate
    /// a tab left behind by its label, if hc lists it.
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
        let cancel = self.cancel.clone();
        let outcome = run_cancellable(cmd, request.cwd, self.open_timeout, cancel)
            .await
            .map_err(|err| failed(err.to_string(), None))?
            .ok_or_else(|| failed(format!("{CANCELLED}; the tab may exist"), None))?;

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
        let answer = self.answer_of(address, session, harness).await;
        answer.unwrap_or_else(|| Presence::Unknown(CANCELLED.to_string()))
    }

    /// [`Launcher::inspect`], or `None` if the query was cancelled.
    async fn answer_of(&self, address: &str, session: &str, harness: &str) -> Option<Presence> {
        let run = self
            .query(&self.hc, &["get", "--json", "--", address])
            .await;
        if matches!(run, Ok(None)) {
            return None;
        }
        if matches!(&run, Ok(Some(outcome)) if outcome.exit_code == Some(NOT_FOUND)) {
            return Some(Presence::Gone);
        }
        Some(match read_json("hc get", run) {
            Ok(tab) => presence_of(&tab, session, harness),
            Err(reason) => Presence::Unknown(reason),
        })
    }

    /// The live tab labelled with `session`, if exactly one is visible.
    pub async fn find(&self, session: &str, harness: &str) -> Lookup {
        let label = session_label(session);
        let run = self
            .query(&self.hc, &["ls", "--json", "--label", &label])
            .await;
        if matches!(run, Ok(None)) {
            return Lookup::Cancelled;
        }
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
            [Some(address)] => match self.answer_of(address, session, harness).await {
                Some(presence) => Lookup::One {
                    address: address.to_string(),
                    presence,
                },
                None => Lookup::Cancelled,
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

    /// Runs a read-only tool from `/` under the query deadline. `None`: it
    /// was cancelled.
    async fn query(
        &self,
        program: &Path,
        args: &[&str],
    ) -> Result<Option<ShellOutcome>, ShellError> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        let cancel = self.cancel.clone();
        run_cancellable(cmd, Path::new("/"), self.query_timeout, cancel).await
    }
}

/// The nonblank `address` string of a receipt or listed tab.
fn address_of(entry: &Value) -> Option<&str> {
    entry["address"]
        .as_str()
        .filter(|address| !address.trim().is_empty())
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

/// `problem`, followed by whatever the tool said on stderr.
fn with_stderr(problem: String, stderr: &str) -> String {
    match stderr.trim() {
        "" => problem,
        text => format!("{problem}; stderr: {text}"),
    }
}

/// The JSON a query printed, or why there is none to trust.
fn read_json(tool: &str, run: Result<Option<ShellOutcome>, ShellError>) -> Result<Value, String> {
    let outcome = run
        .map_err(|err| format!("{tool}: {err}"))?
        .ok_or_else(|| format!("{tool}: {CANCELLED}"))?;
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
    if program == OsStr::new(harness) {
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
    use crate::test_support::{LOAD_ALLOWANCE, LogBuf, wait_until, write_executable};

    const OURS: &str = "s-1";

    /// Stands in for `hc` and `herdr-app`; its own comment says how.
    const RECORDER: &str = include_str!("../../tests/fixtures/fake_herdr.sh");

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
                write_executable(&dir.join(name), RECORDER);
                // The first exec of a fresh file pays a one-time check on
                // macOS; pay it outside any timeout under test.
                let warm = std::process::Command::new(dir.join(name))
                    .arg("--choco-warm-up")
                    .status()
                    .unwrap();
                assert!(warm.success());
            }
            let launcher = Launcher {
                hc: dir.join("hc"),
                herdr_app: dir.join("herdr-app"),
                open_timeout: LOAD_ALLOWANCE,
                query_timeout: LOAD_ALLOWANCE,
                cancel: None,
            };
            Fixture { dir, launcher }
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

        pub(crate) fn set(&self, file: &str, contents: impl AsRef<str>) {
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

        /// Makes the launcher one that this sender cancels.
        pub(crate) fn cancellable(&mut self) -> watch::Sender<bool> {
            let (cancel, cancelled) = watch::channel(false);
            self.launcher = self.launcher.clone().cancelled_by(cancelled);
            cancel
        }

        /// The process ID a fake has written to `file`, once it has.
        pub(crate) async fn published(&self, file: &str) -> i32 {
            let path = self.dir.join(file);
            wait_until(&format!("a pid in {file}"), || async {
                let text = std::fs::read_to_string(&path).map_err(|err| err.to_string())?;
                text.trim()
                    .parse()
                    .map_err(|_| format!("{file} holds {text:?}"))
            })
            .await
        }

        /// Kills the process an `.escape` fake left behind, if there is one.
        fn kill_escaped(&self) -> bool {
            let file = self.dir.join("escaped");
            let Ok(text) = std::fs::read_to_string(&file) else {
                return false;
            };
            let pid: i32 = text.trim().parse().unwrap();
            // SAFETY: only signals the process this test's script started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            std::fs::remove_file(file).unwrap();
            true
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
            // A test that failed midway leaves nothing running.
            self.kill_escaped();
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

        // A helper that left the group and still holds the output open holds
        // up neither a timeout nor a cancellation for good.
        std::fs::remove_file(fixture.dir.join("hc.run.hang")).unwrap();
        fixture.set("hc.run.escape", "");
        let log = LogBuf::default();
        let capture = log.capture();
        let bounded = tokio::time::timeout(LOAD_ALLOWANCE, fixture.open(&["claude"]));
        let error = bounded.await.expect("a held pipe held up the timeout");
        let error = error.unwrap_err();
        drop(capture);
        assert!(error.reason.contains("timed out"), "{error}");
        assert_eq!(error.address.as_deref(), Some("t49"));
        assert!(log.text().contains("gave up waiting"), "{}", log.text());
        assert!(fixture.kill_escaped());

        // Cancelled while a timed-out helper's output is still being read.
        let cancel = fixture.cancellable();
        let (error, ()) = tokio::join!(fixture.open(&["claude"]), async {
            fixture.published("escaped").await;
            tokio::time::sleep(fixture.launcher.open_timeout + Duration::from_secs(1)).await;
            cancel.send_replace(true);
        });
        let error = error.unwrap_err();
        assert!(error.reason.contains(CANCELLED), "{error}");
        assert!(fixture.kill_escaped());

        fixture.launcher.open_timeout = LOAD_ALLOWANCE;
        let cancel = fixture.cancellable();
        let (error, ()) = tokio::join!(fixture.open(&["claude"]), async {
            fixture.published("escaped").await;
            cancel.send_replace(true);
        });
        let error = error.unwrap_err();
        assert!(error.reason.contains(CANCELLED), "{error}");
        assert!(fixture.kill_escaped());

        cancels_its_helpers().await;
    }

    /// A cancelled launcher returns only once its helper's group is gone, and
    /// starts no other helper.
    async fn cancels_its_helpers() {
        let mut fixture = Fixture::new();
        fixture.set("hc.run.hang", "");
        let cancel = fixture.cancellable();
        let (error, ()) = tokio::join!(fixture.open(&["claude"]), async {
            fixture.published("pid").await;
            cancel.send_replace(true);
        });
        // Looked at once, with no wait: it was gone before `open` returned.
        let table = crate::proc_table::read(None).expect("reading the process table");
        for file in ["self.pid", "pid"] {
            let pid = fixture.published(file).await;
            let live = table.iter().any(|entry| entry.pid == pid && !entry.zombie);
            assert!(!live, "{file} {pid} outlived the cancellation");
        }
        let error = error.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("hc run: {CANCELLED}; the tab may exist")
        );

        let calls = fixture.calls().len();
        assert!(fixture.open(&["claude"]).await.is_err());
        let lookup = fixture.launcher.find(OURS, "claude").await;
        assert_eq!(lookup, Lookup::Cancelled);
        let presence = fixture.launcher.inspect("t45", OURS, "claude").await;
        assert_eq!(presence, Presence::Unknown(CANCELLED.to_string()));
        let space = fixture.launcher.resolve_space("x").await.unwrap_err();
        assert_eq!(
            space,
            SpaceError::Query(format!("herdr-app ls: {CANCELLED}"))
        );
        assert_eq!(fixture.calls().len(), calls, "a helper was started");
        // Not even attempted: a missing tool would fail to start.
        fixture.launcher.hc = fixture.dir.join("no-hc");
        let error = fixture.open(&["claude"]).await.unwrap_err();
        assert!(error.reason.contains(CANCELLED), "{error}");

        // Cancelled between finding the tab and looking into it.
        let mut fixture = Fixture::new();
        fixture.answer("hc.ls", "0", r#"{"terminals":[{"address":"t77"}]}"#);
        fixture.set("hc.get.hang", "");
        let cancel = fixture.cancellable();
        let (lookup, ()) = tokio::join!(fixture.launcher.find(OURS, "claude"), async {
            fixture.published("pid").await;
            cancel.send_replace(true);
        });
        assert_eq!(lookup, Lookup::Cancelled);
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
