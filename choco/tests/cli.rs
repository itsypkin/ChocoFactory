//! Integration tests for the `choco` binary (P1-10, design §6.2). Spawns
//! the *real* `chocofactoryd` binary as a subprocess — the same pattern
//! `chocofactoryd/tests/e2e_smoke.rs` established for issue #42 —
//! with `CHOCOFACTORY_CLAUDE_BINARY` pointed at the real `mock-claude`
//! fixture binary so no real, billable `claude` CLI is ever spawned, and
//! the real `choco` binary against it, asserting on stdout/stderr/exit
//! code. `choco`'s whole job is being an HTTP client for that daemon, so
//! this is the most realistic test available, and needs zero changes to
//! `chocofactoryd` itself.
//!
//! The `workspace_binary`/`free_port`/`TempHome`/`wait_until_ready` helpers
//! below are deliberately duplicated from `e2e_smoke.rs` rather than
//! shared — there's no existing shared test-support crate in this
//! workspace, and introducing one just for ~40 lines would be more
//! machinery than it'd save.

mod support;

use std::net::TcpListener as StdTcpListener;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chocofactory_test_support::{LOAD_ALLOWANCE, wait_until};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

struct TempHome(PathBuf);

static UNIQUE: AtomicU64 = AtomicU64::new(0);

impl TempHome {
    fn new() -> Self {
        let suffix = UNIQUE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("choco-cli-test-{}-{suffix}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempHome(path)
    }

    /// Writes a workflow definition to `<home>/test-workflows/<name>.yaml`
    /// and returns its path, to pass as `--workflow <path>` (#129: the
    /// daemon no longer reads a global workflows folder).
    fn write_workflow(&self, name: &str, yaml: &str) -> PathBuf {
        let dir = self.0.join("test-workflows");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.yaml"));
        std::fs::write(&path, yaml).unwrap();
        path
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Locates a sibling workspace binary next to this test binary
/// (`target/<profile>/deps/<test-exe>` -> `target/<profile>/<name>`).
/// Relies on the workspace's bin targets having already been built (this
/// repo's verification gate always runs `cargo build --workspace
/// --all-targets` before `cargo test --workspace`; plain `cargo test
/// --workspace` also builds every member's own bin target regardless).
fn workspace_binary(name: &str) -> PathBuf {
    let mut path = std::env::current_exe().expect("test binary has no path");
    path.pop();
    if path.ends_with("deps") {
        path.pop();
    }
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    path.join(exe_name)
}

/// Binds an ephemeral port and immediately releases it, so a subprocess
/// started moments later can bind it instead.
fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .expect("failed to bind an ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

/// Drives the real `chocofactoryd` binary as a subprocess.
struct Daemon {
    child: Child,
    base_url: String,
    _home: TempHome,
}

/// Bounds the `free_port`-race retry (see `Daemon::spawn`) so a run that
/// keeps losing doesn't loop forever.
const MAX_SPAWN_ATTEMPTS: u32 = 5;

impl Daemon {
    async fn spawn(home: TempHome) -> Self {
        Self::spawn_with(home, &[]).await
    }

    /// [`Daemon::spawn`] with more variables in the daemon's environment.
    async fn spawn_with(home: TempHome, env: &[(&str, String)]) -> Self {
        let daemon_bin = workspace_binary("chocofactoryd");
        let mock_claude_bin = workspace_binary("mock-claude");
        assert!(
            daemon_bin.exists(),
            "chocofactoryd binary not found at {daemon_bin:?} \
             (run `cargo build --workspace --all-targets` first)"
        );
        assert!(
            mock_claude_bin.exists(),
            "mock-claude binary not found at {mock_claude_bin:?} \
             (run `cargo build --workspace --all-targets` first)"
        );

        let client = reqwest::Client::new();

        // `free_port` can only *suggest* a port: it releases the port before
        // the daemon binds it, so between those two moments another test in
        // this suite (they run in parallel), another worktree's `cargo test`,
        // or a developer's own daemon can take it, and this one exits on the
        // failed bind. That's retried on a fresh port rather than propagated,
        // because a lost race says nothing about the code under test — a bare
        // `expect` here makes the whole suite flaky under load, which on this
        // repo means a spurious failure on a push that also triggers a paid
        // review run.
        //
        // Only a confirmed bind failure is retried, though: a blanket retry
        // on any startup exit would silently paper over a real crash (e.g. a
        // broken migration), so the child's stderr is piped and checked for
        // the daemon's own bind-failure message before looping.
        let mut last_failure = None;
        for _ in 0..MAX_SPAWN_ATTEMPTS {
            let port = free_port();
            let mut child = Command::new(&daemon_bin)
                .env("HOME", &home.0)
                .env("CHOCOFACTORY_CLAUDE_BINARY", &mock_claude_bin)
                .env("CHOCOFACTORY_PORT", port.to_string())
                .env("RUST_LOG", "error")
                .envs(env.iter().map(|(key, value)| (key, value)))
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("failed to spawn chocofactoryd");

            let base_url = format!("http://127.0.0.1:{port}");
            match wait_until_ready(&client, &base_url, &mut child).await {
                Ready::Yes => {
                    // Stderr was piped (not inherited) so a failed startup
                    // could be inspected for the bind-failure message above;
                    // now that startup succeeded, drain it for the rest of
                    // the daemon's life so its output still reaches the test
                    // log (as it would if inherited) and so an undrained
                    // pipe can never fill and deadlock the daemon.
                    spawn_stderr_forwarder(&mut child);
                    return Daemon {
                        child,
                        base_url,
                        _home: home,
                    };
                }
                // Only an early exit is retried, and only when it's actually
                // a lost port race. A daemon that started but never answered
                // is a real failure, and `wait_until_ready` panics on it
                // rather than returning.
                Ready::ExitedDuringStartup(status) => {
                    let stderr = read_stderr_to_string(&mut child).await;
                    if !stderr_says_bind_failed(&stderr) {
                        panic!("chocofactoryd exited during startup with {status:?}: {stderr}");
                    }
                    last_failure = Some((status, stderr));
                }
            }
        }
        let (status, stderr) = last_failure.expect("loop above runs at least once");
        panic!(
            "chocofactoryd lost the free_port race {MAX_SPAWN_ATTEMPTS} times in a row; \
             last exit {status:?}: {stderr}"
        );
    }
}

/// Outcome of waiting for the daemon's first successful response.
enum Ready {
    Yes,
    ExitedDuringStartup(std::process::ExitStatus),
}

/// Forwards a live daemon's stderr, line by line, to the test process's own
/// stderr (`cargo test` captures and prints that per-test on failure), and
/// keeps the pipe drained so the daemon can never block on a full pipe
/// buffer. Only called once the daemon is confirmed up, so `child.stderr`
/// is still `Some` here.
fn spawn_stderr_forwarder(child: &mut Child) {
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => eprintln!("[chocofactoryd] {line}"),
                    Ok(None) => break,
                    // Said out loud rather than treated as EOF: breaking
                    // closes the read end, so the daemon's further stderr
                    // writes fail and its output from here on is lost.
                    Err(err) => {
                        eprintln!("[chocofactoryd] stopped forwarding stderr: read failed: {err}");
                        break;
                    }
                }
            }
        });
    }
}

/// Reads an exited (or just-killed) child's piped stderr to EOF. Bounded,
/// since anything else still holding the pipe's write end would otherwise
/// keep it open indefinitely; whatever was read before the deadline is
/// still returned, and a read error or timeout is noted in the output
/// rather than dropped.
async fn read_stderr_to_string(child: &mut Child) -> String {
    let Some(mut stderr) = child.stderr.take() else {
        return String::new();
    };
    let mut buf = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(2), stderr.read_to_end(&mut buf)).await;
    let mut out = String::from_utf8_lossy(&buf).into_owned();
    match read {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => out.push_str(&format!("\n[failed to read chocofactoryd stderr: {err}]")),
        Err(_) => {
            out.push_str("\n[chocofactoryd stderr still open after 2s; output may be truncated]")
        }
    }
    out
}

/// Distinguishes a lost `free_port` race (safe to retry on a fresh port)
/// from any other startup failure (a real bug that must surface, not be
/// retried into silence). Matches the daemon's own `.expect` message at
/// `chocofactoryd/src/main.rs`'s `TcpListener::bind` call.
fn stderr_says_bind_failed(stderr: &str) -> bool {
    stderr.contains("chocofactoryd: failed to bind 127.0.0.1")
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

async fn wait_until_ready(client: &reqwest::Client, base_url: &str, child: &mut Child) -> Ready {
    // A wall-clock deadline plus a per-probe timeout, so a daemon that
    // accepts the connection but never answers (e.g. blocked writing to a
    // full stderr pipe) still reaches the kill-and-report path below
    // instead of hanging the test.
    let deadline = tokio::time::Instant::now() + LOAD_ALLOWANCE;
    while tokio::time::Instant::now() < deadline {
        if let Ok(resp) = client
            .get(format!("{base_url}/projects"))
            .timeout(Duration::from_secs(1))
            .send()
            .await
            && resp.status().is_success()
        {
            return Ready::Yes;
        }
        // Reported back so the caller can retry on a fresh port (a lost
        // `free_port` race looks exactly like this) instead of failing the
        // test outright.
        if let Ok(Some(status)) = child.try_wait() {
            return Ready::ExitedDuringStartup(status);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Checked once more so an exit during the final sleep is still
    // reported as one (and retried if it was a lost race), not as a hang.
    if let Ok(Some(status)) = child.try_wait() {
        return Ready::ExitedDuringStartup(status);
    }
    // Not retried: a hang is a genuine bug, not a lost port race. Killed
    // first so its stderr pipe reaches EOF and the panic carries whatever the
    // daemon said — including when it hung because that undrained pipe filled.
    if let Err(err) = child.start_kill() {
        eprintln!("failed to kill unresponsive chocofactoryd: {err}");
    }
    let stderr = read_stderr_to_string(child).await;
    panic!("chocofactoryd did not become ready within {LOAD_ALLOWANCE:?}: {stderr}");
}

struct ChocoOutput {
    stdout: String,
    stderr: String,
    code: Option<i32>,
}

impl ChocoOutput {
    fn json(&self) -> Value {
        serde_json::from_str(self.stdout.trim())
            .unwrap_or_else(|err| panic!("choco stdout wasn't JSON ({err}): {:?}", self.stdout))
    }
}

/// Spawns the real `choco` binary with `--base-url <base_url>` plus
/// `args`, and waits for it to exit. Output is the default human-readable
/// rendering — use [`run_choco_json`] for the machine-facing form.
async fn run_choco(base_url: &str, args: &[&str]) -> ChocoOutput {
    // Bounded, so a `choco` that ignores its own `--timeout` (or a daemon
    // that stops a stage advancing) fails the test instead of hanging
    // `cargo test`. Twice `LOAD_ALLOWANCE`: `watch_choco` hands the process
    // a `--timeout` of one `LOAD_ALLOWANCE`, and this must outlast it so the
    // CLI's own exit 5 is what a healthy run sees. `kill_on_drop` reaps the
    // process when the timeout drops the future.
    let output = tokio::time::timeout(
        LOAD_ALLOWANCE * 2,
        Command::new(env!("CARGO_BIN_EXE_choco"))
            .arg("--base-url")
            .arg(base_url)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "`choco {args:?}` was still running after {:?}",
            LOAD_ALLOWANCE * 2
        )
    })
    .expect("failed to spawn choco");
    ChocoOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        code: output.status.code(),
    }
}

/// Same, with `--json` — the form an agent or script consumes.
async fn run_choco_json(base_url: &str, args: &[&str]) -> ChocoOutput {
    let mut with_json = vec!["--json"];
    with_json.extend_from_slice(args);
    run_choco(base_url, &with_json).await
}

const ECHO_WORKFLOW_YAML: &str = r#"
name: echo-workflow
roles:
  chat:
    cli: claude
    model: sonnet
stages:
  chatting:
    kind: agent_turn
    role: chat
    on: {}
"#;

#[tokio::test]
async fn project_create_and_list_round_trip() {
    let daemon = Daemon::spawn(TempHome::new()).await;

    let created = run_choco_json(&daemon.base_url, &["project", "create", "demo"]).await;
    assert_eq!(created.code, Some(0), "stderr: {}", created.stderr);
    let project = created.json();
    assert_eq!(project["name"], "demo");
    let project_id = project["id"].as_str().unwrap().to_string();

    let listed = run_choco_json(&daemon.base_url, &["project", "list"]).await;
    assert_eq!(listed.code, Some(0), "stderr: {}", listed.stderr);
    let projects = listed.json();
    assert!(
        projects
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == project_id),
        "created project not present in `project list`: {projects:?}"
    );
}

/// `--max-agents` end to end: set on create and update, shown by `project
/// list`, removed by `0`.
#[tokio::test]
async fn project_max_agents_is_set_listed_and_removed() {
    let daemon = Daemon::spawn(TempHome::new()).await;

    let created = run_choco_json(
        &daemon.base_url,
        &["project", "create", "capped", "--max-agents", "2"],
    )
    .await;
    assert_eq!(created.code, Some(0), "stderr: {}", created.stderr);
    assert_eq!(created.json()["max_agents"], 2);
    run_choco(&daemon.base_url, &["project", "create", "plain"]).await;

    let listed = run_choco(&daemon.base_url, &["project", "list"]).await;
    let header = listed.stdout.lines().next().unwrap();
    assert!(header.contains("MAX AGENTS"), "{}", listed.stdout);
    let capped_row = listed
        .stdout
        .lines()
        .find(|l| l.starts_with("capped"))
        .unwrap();
    assert!(
        capped_row.split_whitespace().any(|c| c == "2"),
        "{capped_row}"
    );

    let raised = run_choco_json(
        &daemon.base_url,
        &["project", "update", "capped", "--max-agents", "5"],
    )
    .await;
    assert_eq!(raised.code, Some(0), "stderr: {}", raised.stderr);
    assert_eq!(raised.json()["max_agents"], 5);
    let removed = run_choco_json(
        &daemon.base_url,
        &["project", "update", "capped", "--max-agents", "0"],
    )
    .await;
    assert!(removed.json()["max_agents"].is_null(), "{}", removed.stdout);

    // A cap that is not a number is refused before any request.
    let bad = run_choco(
        &daemon.base_url,
        &["project", "update", "capped", "--max-agents", "two"],
    )
    .await;
    assert_ne!(bad.code, Some(0));
    // Nothing to change is still an error.
    let nothing = run_choco(&daemon.base_url, &["project", "update", "capped"]).await;
    assert_eq!(nothing.code, Some(1));
    assert!(
        nothing.stderr.contains("--max-agents"),
        "{}",
        nothing.stderr
    );
}

/// Proves the `--workflow` correction (design §6.2 vs. §2.2): a custom,
/// non-builtin workflow name is accepted and started, not rejected by a
/// `chat|coding_task` enum.
#[tokio::test]
async fn task_create_accepts_a_custom_workflow_name() {
    let home = TempHome::new();
    let wf_path = home.write_workflow("echo-workflow", ECHO_WORKFLOW_YAML);
    let daemon = Daemon::spawn(home).await;

    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();

    let created = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            wf_path.to_str().unwrap(),
            "--title",
            "custom",
            "--prompt",
            "hello",
        ],
    )
    .await;
    assert_eq!(created.code, Some(0), "stderr: {}", created.stderr);
    let task = created.json();
    assert_eq!(task["workflow_def"], "echo-workflow");
    let task_id = task["id"].as_str().unwrap().to_string();

    let status = run_choco_json(&daemon.base_url, &["task", "status", &task_id]).await;
    assert_eq!(status.code, Some(0), "stderr: {}", status.stderr);
    let detail = status.json();
    assert_eq!(detail["workflow_state"]["current_stage"], "chatting");
}

#[tokio::test]
async fn task_send_confirms_in_human_mode() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();
    let task = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            "chat",
            "--title",
            "t",
            "--prompt",
            "hello",
        ],
    )
    .await
    .json();
    let task_id = task["id"].as_str().unwrap().to_string();

    let send = run_choco(
        &daemon.base_url,
        &["task", "send", &task_id, "--text", "again"],
    )
    .await;
    assert_eq!(send.code, Some(0), "stderr: {}", send.stderr);
    assert!(
        send.stdout.contains("handed to the chat session"),
        "human mode should confirm the send landed: {:?}",
        send.stdout
    );
}

#[tokio::test]
async fn task_send_to_a_gate_with_markers_needs_a_marker_line() {
    let home = TempHome::new();
    let wf_path = home.write_workflow(
        "marked",
        r#"
name: marked
stages:
  gate:
    kind: human_gate
    markers:
      - line: /request-changes
        then: changes_requested
      - line: /approve
        then: approved
    on: { approved: done, changes_requested: done }
  done:
    kind: terminal
"#,
    );
    let daemon = Daemon::spawn(home).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let task = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            project["id"].as_str().unwrap(),
            "--workflow",
            wf_path.to_str().unwrap(),
            "--title",
            "marked task",
            "--prompt",
            "start",
        ],
    )
    .await
    .json();
    let task_id = task["id"].as_str().unwrap().to_string();

    let refused = run_choco(
        &daemon.base_url,
        &["task", "send", &task_id, "--text", "ok"],
    )
    .await;
    assert_ne!(refused.code, Some(0), "stdout: {}", refused.stdout);
    assert!(
        refused.stderr.contains("/request-changes") && refused.stderr.contains("/approve"),
        "stderr: {}",
        refused.stderr
    );

    let accepted = run_choco(
        &daemon.base_url,
        &["task", "send", &task_id, "--text", "/approve"],
    )
    .await;
    assert_eq!(accepted.code, Some(0), "stderr: {}", accepted.stderr);
    let status = wait_until("the task status to show done", || async {
        let status = run_choco(&daemon.base_url, &["task", "status", &task_id]).await;
        if status.stdout.contains("done") {
            Ok(status)
        } else {
            Err(format!("status output: {:?}", status.stdout))
        }
    })
    .await;
    assert!(
        status.stdout.contains("done"),
        "the task should have moved on: {}",
        status.stdout
    );
}

#[tokio::test]
async fn task_list_filters_by_project_id() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let project_a = run_choco_json(&daemon.base_url, &["project", "create", "a"])
        .await
        .json();
    let project_a_id = project_a["id"].as_str().unwrap().to_string();
    let project_b = run_choco_json(&daemon.base_url, &["project", "create", "b"])
        .await
        .json();
    let project_b_id = project_b["id"].as_str().unwrap().to_string();

    for (project_id, title) in [(&project_a_id, "ta"), (&project_b_id, "tb")] {
        let out = run_choco(
            &daemon.base_url,
            &[
                "task",
                "create",
                "--project",
                project_id,
                "--workflow",
                "chat",
                "--title",
                title,
                "--prompt",
                "hi",
            ],
        )
        .await;
        assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    }

    let listed = run_choco_json(
        &daemon.base_url,
        &["task", "list", "--project", &project_a_id],
    )
    .await;
    assert_eq!(listed.code, Some(0), "stderr: {}", listed.stderr);
    let tasks = listed.json();
    let tasks = tasks.as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["project_id"], project_a_id);
}

/// Proves the `--status` correction: it's a plain string, not an
/// `open|closed` enum. An enum would reject this value at parse time
/// (clap usage error, exit 2) before a request is ever sent; instead it
/// reaches the daemon and simply matches nothing.
#[tokio::test]
async fn task_list_accepts_an_arbitrary_status_value() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let out = run_choco_json(
        &daemon.base_url,
        &["task", "list", "--status", "definitely-not-a-real-status"],
    )
    .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.json().as_array().unwrap().len(), 0);
}

/// Proves the `--workflow` correction from the other direction: an
/// unrecognized workflow name is accepted by the CLI (not validated
/// client-side against a fixed set) and surfaces as the daemon's own 404.
#[tokio::test]
async fn task_create_with_an_unknown_workflow_surfaces_the_daemons_404() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();

    let out = run_choco(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            "ghost",
            "--title",
            "t",
            "--prompt",
            "hi",
        ],
    )
    .await;
    assert_eq!(out.code, Some(1));
    assert_eq!(out.stdout, "");
    assert!(out.stderr.starts_with("error: "), "stderr: {}", out.stderr);
}

#[tokio::test]
async fn task_status_of_an_unknown_task_id_is_reported_as_an_error() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let out = run_choco(&daemon.base_url, &["task", "status", "does-not-exist"]).await;
    assert_eq!(out.code, Some(1));
    assert_eq!(out.stdout, "");
    assert!(out.stderr.starts_with("error: "), "stderr: {}", out.stderr);
}

#[tokio::test]
async fn reports_a_clear_error_when_the_daemon_is_unreachable() {
    // Bound then released — nothing listens here, and no daemon is spawned.
    let port = free_port();
    let base_url = format!("http://127.0.0.1:{port}");

    let out = run_choco(&base_url, &["project", "list"]).await;
    assert_eq!(out.code, Some(1));
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr.starts_with(&format!(
            "error: failed to connect to chocofactoryd at {base_url} (is it running?): "
        )),
        "stderr: {}",
        out.stderr
    );
}

/// Default output is a human-readable summary, not raw JSON — and the
/// same call under `--json` is machine-parseable. Both halves matter:
/// `choco` is human-scriptable *and* agent-callable (design Q12).
#[tokio::test]
async fn default_output_is_human_readable_and_json_is_opt_in() {
    let daemon = Daemon::spawn(TempHome::new()).await;

    let human = run_choco(&daemon.base_url, &["project", "create", "demo"]).await;
    assert_eq!(human.code, Some(0), "stderr: {}", human.stderr);
    assert!(
        human.stdout.contains("Name") && human.stdout.contains("demo"),
        "expected a labelled summary: {:?}",
        human.stdout
    );
    assert!(
        serde_json::from_str::<Value>(human.stdout.trim()).is_err(),
        "default output should not be raw JSON: {:?}",
        human.stdout
    );

    let json = run_choco_json(&daemon.base_url, &["project", "list"]).await;
    assert_eq!(json.code, Some(0), "stderr: {}", json.stderr);
    assert_eq!(json.json().as_array().unwrap().len(), 1);
}

/// `--project` takes a name, not just an id — the id path still works, so
/// existing scripted callers are unaffected.
#[tokio::test]
async fn task_create_accepts_a_project_name_as_well_as_an_id() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "my-project"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();

    let by_name = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            "my-project",
            "--workflow",
            "chat",
            "--title",
            "named",
            "--prompt",
            "hi",
        ],
    )
    .await;
    assert_eq!(by_name.code, Some(0), "stderr: {}", by_name.stderr);
    assert_eq!(by_name.json()["project_id"], project_id);

    let by_id = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            "chat",
            "--title",
            "by-id",
            "--prompt",
            "hi",
        ],
    )
    .await;
    assert_eq!(by_id.code, Some(0), "stderr: {}", by_id.stderr);
    assert_eq!(by_id.json()["project_id"], project_id);

    // Filtering by name works too, not just at task-creation time.
    let listed = run_choco_json(
        &daemon.base_url,
        &["task", "list", "--project", "my-project"],
    )
    .await;
    assert_eq!(listed.json().as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn an_unknown_project_name_is_a_clear_error() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let out = run_choco(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            "nope",
            "--workflow",
            "chat",
            "--title",
            "t",
            "--prompt",
            "hi",
        ],
    )
    .await;
    assert_eq!(out.code, Some(1));
    assert!(
        out.stderr.contains("no project named 'nope'"),
        "stderr: {}",
        out.stderr
    );
}

/// `projects.name` has no unique constraint, so a duplicated name must
/// report the candidates rather than silently picking one.
#[tokio::test]
async fn an_ambiguous_project_name_is_rejected_with_the_candidate_ids() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let first = run_choco_json(&daemon.base_url, &["project", "create", "dupe"])
        .await
        .json();
    let second = run_choco_json(&daemon.base_url, &["project", "create", "dupe"])
        .await
        .json();
    let (first_id, second_id) = (
        first["id"].as_str().unwrap().to_string(),
        second["id"].as_str().unwrap().to_string(),
    );

    let out = run_choco(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            "dupe",
            "--workflow",
            "chat",
            "--title",
            "t",
            "--prompt",
            "hi",
        ],
    )
    .await;
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("matches 2 projects"), "{}", out.stderr);
    assert!(out.stderr.contains(&first_id), "{}", out.stderr);
    assert!(out.stderr.contains(&second_id), "{}", out.stderr);

    // ...and passing the id resolves the ambiguity.
    let ok = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &first_id,
            "--workflow",
            "chat",
            "--title",
            "t",
            "--prompt",
            "hi",
        ],
    )
    .await;
    assert_eq!(ok.code, Some(0), "stderr: {}", ok.stderr);
}

#[tokio::test]
async fn task_events_shows_the_conversation() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let task = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            project["id"].as_str().unwrap(),
            "--workflow",
            "chat",
            "--title",
            "t",
            "--prompt",
            "hello there",
        ],
    )
    .await
    .json();
    let task_id = task["id"].as_str().unwrap().to_string();

    // mock-claude echoes `echo:{text}`; wait for that reply to land so the
    // assertion covers a real round trip, not just the human_message.
    let human = wait_until("the transcript to show the echoed prompt", || async {
        let human = run_choco(&daemon.base_url, &["task", "events", &task_id]).await;
        if human.stdout.contains("echo:hello there") {
            Ok(human)
        } else {
            Err(format!("events output: {:?}", human.stdout))
        }
    })
    .await;
    assert_eq!(human.code, Some(0), "stderr: {}", human.stderr);
    assert!(
        human.stdout.contains("human_message") && human.stdout.contains("hello there"),
        "expected the prompt in the transcript: {:?}",
        human.stdout
    );
    assert!(
        human.stdout.contains("echo:hello there"),
        "expected the agent's reply in the transcript: {:?}",
        human.stdout
    );

    let json = run_choco_json(&daemon.base_url, &["task", "events", &task_id]).await;
    let page = json.json();
    assert!(!page["events"].as_array().unwrap().is_empty());

    // `--limit` is passed through to the daemon's own pagination, which
    // hands back a token to continue from.
    let limited = run_choco_json(
        &daemon.base_url,
        &["task", "events", &task_id, "--limit", "1"],
    )
    .await
    .json();
    assert_eq!(limited["events"].as_array().unwrap().len(), 1);
    let token = limited["next_token"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a continuation token: {limited:?}"));

    // Feeding the token back is the exact move the human view tells users
    // to make ("continue with `--after <token>`"), so it gets exercised
    // end to end rather than only being printed.
    let next = run_choco_json(
        &daemon.base_url,
        &["task", "events", &task_id, "--limit", "1", "--after", token],
    )
    .await
    .json();
    let first_id = limited["events"][0]["id"].as_str().unwrap();
    let next_id = next["events"][0]["id"].as_str().unwrap();
    assert_ne!(
        first_id, next_id,
        "--after should advance past the first page, got the same event twice"
    );
}

#[tokio::test]
async fn task_events_for_an_unknown_task_is_an_error() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let out = run_choco(&daemon.base_url, &["task", "events", "does-not-exist"]).await;
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.starts_with("error: "), "stderr: {}", out.stderr);
}

/// Whether some line's whitespace-split tokens contain `tokens` consecutively
/// (the progress table pads its columns, so exact spacing isn't asserted).
fn has_row(out: &str, tokens: &[&str]) -> bool {
    out.lines().any(|l| {
        let t: Vec<&str> = l.split_whitespace().collect();
        t.windows(tokens.len()).any(|w| w == tokens)
    })
}

/// The headline fix for `task status`: the stage trail carries the outcome
/// that caused each hop and when it happened, and the human view renders
/// it as a timeline rather than a bare list of names.
#[tokio::test]
async fn task_status_shows_stage_progress_with_outcomes_and_timestamps() {
    let home = TempHome::new();
    let wf_path = home.write_workflow(
        "gated",
        r#"
name: gated
stages:
  gate:
    kind: human_gate
    on: { resumed: review }
  review:
    kind: human_gate
    on:
      approved: done
      changes_requested: gate
  done:
    kind: terminal
"#,
    );
    let daemon = Daemon::spawn(home).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let task = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            project["id"].as_str().unwrap(),
            "--workflow",
            wf_path.to_str().unwrap(),
            "--title",
            "gated task",
            "--prompt",
            "start",
        ],
    )
    .await
    .json();
    let task_id = task["id"].as_str().unwrap().to_string();

    // Before any transition the trail already has the stage the task
    // started in — `stage_history` never recorded that, because it only
    // appended on the way *out* of a stage (X-3).
    let fresh = wait_until("the entry stage in the trail", || async {
        let fresh = run_choco(&daemon.base_url, &["task", "status", &task_id]).await;
        if has_row(&fresh.stdout, &["1", "start", "gate"]) {
            Ok(fresh)
        } else {
            Err(format!("status output: {:?}", fresh.stdout))
        }
    })
    .await;
    assert!(
        has_row(&fresh.stdout, &["1", "start", "gate"]),
        "expected the entry stage in the trail: {:?}",
        fresh.stdout
    );

    // Sending into a human_gate resumes it, moving gate -> review.
    let sent = run_choco(
        &daemon.base_url,
        &["task", "send", &task_id, "--text", "go"],
    )
    .await;
    assert_eq!(sent.code, Some(0), "stderr: {}", sent.stderr);

    // `task send` is accepted with a 202 and the transition runs behind it,
    // so poll for the hop rather than assuming it has already landed.
    //
    // The break condition is deliberately *identical* to the assertion
    // below, not a weaker proxy for it: `GET /tasks/:id` reads
    // `workflow_state` before `stage_trail`, so a response can pair
    // `current_stage == "gate"` with a trail already ending at `review`
    // (the skew documented at `api/tasks.rs`). That renders the hop line
    // without `◀ current` — enough to satisfy a break keyed on the hop
    // alone, and then fail the assertion. Polling for exactly what's
    // asserted costs one extra poll instead.
    let settled = |out: &str| {
        out.lines().any(|l| {
            let t: Vec<&str> = l.split_whitespace().collect();
            t.windows(3).any(|w| w == ["gate", "resumed", "review"]) && l.ends_with("◀ current")
        })
    };
    let status = wait_until("the gate hop, marked current", || async {
        let status = run_choco(&daemon.base_url, &["task", "status", &task_id]).await;
        if settled(&status.stdout) {
            Ok(status)
        } else {
            Err(format!("status output: {:?}", status.stdout))
        }
    })
    .await;
    assert_eq!(status.code, Some(0), "stderr: {}", status.stderr);
    // The stage the task entered is the last trail entry, so it's marked in
    // place instead of repeated on a trailing `→` line. Asserted against
    // the whole line, not a bare "◀ current": the duplicate-line regression
    // this guards against would still contain that substring.
    assert!(
        settled(&status.stdout),
        "expected the hop with its outcome, marked current on the same line: {:?}",
        status.stdout
    );
    assert!(
        !status
            .stdout
            .lines()
            .any(|l| l.trim_start().starts_with('→')),
        "the current stage should not also get a trailing arrow line: {:?}",
        status.stdout
    );

    // The same data is present structurally under --json, with a real
    // timestamp — the CLI renders it, the daemon records it. It arrives as
    // `stage_trail` alongside `workflow_state`, one `stage_entered` event
    // per stage entered, rather than as the departed-stage edges the old
    // `workflow_state.stage_history` held.
    let detail = run_choco_json(&daemon.base_url, &["task", "status", &task_id])
        .await
        .json();
    assert!(
        detail["workflow_state"]["stage_history"].is_null(),
        "stage_history should be gone: {detail}"
    );
    let trail = detail["stage_trail"].as_array().unwrap();
    assert_eq!(trail.len(), 2, "{trail:?}");
    assert_eq!(trail[0]["payload"]["stage"], "gate");
    assert_eq!(trail[0]["payload"]["outcome"], serde_json::Value::Null);
    assert_eq!(trail[1]["payload"]["stage"], "review");
    assert_eq!(trail[1]["payload"]["outcome"], "resumed");
    // Task-scoped, not session-scoped: `gate` is a human_gate and opens no
    // agent session at all, which the pre-X-3 schema could not represent.
    for entry in trail {
        assert_eq!(entry["event_type"], "stage_entered");
        assert_eq!(entry["task_id"], task_id.as_str());
        assert!(entry["created_at"].is_string(), "{entry}");
    }
    assert_eq!(trail[0]["session_id"], serde_json::Value::Null);
}

// ---- P2-6 per-role config overrides (#17) ----

/// A two-role workflow. `coding` is a `human_gate` so the task parks
/// immediately: this test is about the config flags, and parking keeps it
/// from depending on an agent subprocess completing.
const TWO_ROLE_WORKFLOW_YAML: &str = r#"
name: two-role
roles:
  coder:
    cli: claude
    model: sonnet
  reviewer:
    cli: claude
    model: sonnet
stages:
  coding:
    kind: human_gate
    on: { resumed: internal_review }
  internal_review:
    kind: agent_turn
    role: reviewer
    on: {}
"#;

/// The end-to-end shape of #17's CLI half: several roles configured
/// independently in a single `task create`, then changed after the fact by
/// `task reconfigure` without disturbing the rest of the config.
#[tokio::test]
async fn task_create_and_reconfigure_set_overrides_for_more_than_one_role() {
    let home = TempHome::new();
    let wf_path = home.write_workflow("two-role", TWO_ROLE_WORKFLOW_YAML);
    let daemon = Daemon::spawn(home).await;

    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();

    let created = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            wf_path.to_str().unwrap(),
            "--title",
            "t",
            "--prompt",
            "hello",
            "--repo",
            ".",
            "--role-model",
            "coder=opus",
            "--role-model",
            "reviewer=haiku",
            "--role-cli",
            "reviewer=claude",
        ],
    )
    .await;
    assert_eq!(created.code, Some(0), "stderr: {}", created.stderr);
    let task = created.json();
    let task_id = task["id"].as_str().unwrap().to_string();

    // Both roles landed, each under its own key, alongside the task-wide cwd.
    assert_eq!(task["config"]["roles"]["coder"]["model"], "opus");
    assert_eq!(task["config"]["roles"]["reviewer"]["model"], "haiku");
    assert_eq!(task["config"]["roles"]["reviewer"]["cli"], "claude");
    assert_eq!(task["config"]["cwd"], ".");

    // Reconfigure one field of one role; everything else must survive.
    let patched = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "reconfigure",
            &task_id,
            "--role-model",
            "coder=sonnet",
        ],
    )
    .await;
    assert_eq!(patched.code, Some(0), "stderr: {}", patched.stderr);
    let patched = patched.json();
    assert_eq!(patched["config"]["roles"]["coder"]["model"], "sonnet");
    assert_eq!(patched["config"]["roles"]["reviewer"]["model"], "haiku");
    assert_eq!(patched["config"]["roles"]["reviewer"]["cli"], "claude");
    assert_eq!(patched["config"]["cwd"], ".");
}

/// Human (non-`--json`) output has to name every configured role, or an
/// override is invisible unless the caller re-reads the raw JSON.
#[tokio::test]
async fn task_create_human_output_names_each_configured_role() {
    let home = TempHome::new();
    let wf_path = home.write_workflow("two-role", TWO_ROLE_WORKFLOW_YAML);
    let daemon = Daemon::spawn(home).await;

    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();

    let created = run_choco(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            wf_path.to_str().unwrap(),
            "--title",
            "t",
            "--prompt",
            "hello",
            "--role-model",
            "coder=opus",
            "--role-model",
            "reviewer=haiku",
        ],
    )
    .await;
    assert_eq!(created.code, Some(0), "stderr: {}", created.stderr);
    assert!(
        created.stdout.contains("coder: model=opus"),
        "stdout: {}",
        created.stdout
    );
    assert!(
        created.stdout.contains("reviewer: model=haiku"),
        "stdout: {}",
        created.stdout
    );
}

/// A malformed flag fails before anything is created, with a message naming
/// the offending flag — not a silently-ignored override.
#[tokio::test]
async fn task_create_rejects_a_malformed_role_flag_without_creating_a_task() {
    let home = TempHome::new();
    let wf_path = home.write_workflow("two-role", TWO_ROLE_WORKFLOW_YAML);
    let daemon = Daemon::spawn(home).await;

    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();

    let failed = run_choco(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            wf_path.to_str().unwrap(),
            "--title",
            "t",
            "--prompt",
            "hello",
            // No `=`, so there's no way to tell which role was meant.
            "--role-model",
            "opus",
        ],
    )
    .await;
    assert_eq!(failed.code, Some(1), "stdout: {}", failed.stdout);
    assert!(
        failed.stderr.contains("--role-model"),
        "stderr: {}",
        failed.stderr
    );

    // Nothing was created — the flags are validated before the request.
    let listed = run_choco_json(&daemon.base_url, &["task", "list"])
        .await
        .json();
    assert_eq!(listed.as_array().unwrap().len(), 0, "{listed}");
}

/// `reconfigure` with no overrides is a mistake worth reporting, not a
/// silent no-op request.
#[tokio::test]
async fn task_reconfigure_without_any_overrides_is_an_error() {
    let daemon = Daemon::spawn(TempHome::new()).await;

    let failed = run_choco(&daemon.base_url, &["task", "reconfigure", FAKE_WATCH_ID]).await;
    assert_eq!(failed.code, Some(1), "stdout: {}", failed.stdout);
    assert!(
        failed.stderr.contains("nothing to change"),
        "stderr: {}",
        failed.stderr
    );
}

/// `task cancel` end to end through the real binaries (#69).
#[tokio::test]
async fn task_cancel_confirms_in_human_mode_and_stays_silent_under_json() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();

    let make_task = || async {
        run_choco_json(
            &daemon.base_url,
            &[
                "task",
                "create",
                "--project",
                &project_id,
                "--workflow",
                "chat",
                "--title",
                "t",
                "--prompt",
                "hello",
            ],
        )
        .await
        .json()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let task_id = make_task().await;
    let cancelled = run_choco(&daemon.base_url, &["task", "cancel", &task_id]).await;
    assert_eq!(cancelled.code, Some(0), "stderr: {}", cancelled.stderr);
    assert!(
        cancelled.stdout.contains("cancelled"),
        "human mode should confirm the cancel landed: {:?}",
        cancelled.stdout
    );

    let status = run_choco_json(&daemon.base_url, &["task", "status", &task_id])
        .await
        .json();
    assert_eq!(status["status"], "cancelled");

    // 202 with no body, so `--json` emits nothing rather than a courtesy
    // message that would break `| jq` — same contract as `task send`.
    let other = make_task().await;
    let cancelled = run_choco_json(&daemon.base_url, &["task", "cancel", &other]).await;
    assert_eq!(cancelled.code, Some(0), "stderr: {}", cancelled.stderr);
    assert_eq!(cancelled.stdout, "");
}

/// `task cancel --keep` (#102) sends the flag; `task status` then names the
/// nothing (a chat task has no worktree or branch, so none is claimed) and
/// `--json` carries the flag. The kept path/branch lines are covered in
/// `render.rs` and the daemon's API tests.
#[tokio::test]
async fn task_cancel_keep_sends_the_flag_and_status_shows_what_was_kept() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();
    let make_task = || async {
        run_choco_json(
            &daemon.base_url,
            &[
                "task",
                "create",
                "--project",
                &project_id,
                "--workflow",
                "chat",
                "--title",
                "t",
                "--prompt",
                "hello",
            ],
        )
        .await
        .json()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let kept = make_task().await;
    let out = run_choco(&daemon.base_url, &["task", "cancel", &kept, "--keep"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("Nothing to keep"), "{:?}", out.stdout);
    assert!(!out.stdout.contains("task/"), "{:?}", out.stdout);
    let human = run_choco(&daemon.base_url, &["task", "status", &kept]).await;
    assert!(!human.stdout.contains("Kept"), "{}", human.stdout);
    let json = run_choco_json(&daemon.base_url, &["task", "status", &kept])
        .await
        .json();
    assert_eq!(json["kept_work"], true);

    // Without --keep the flag stays off and no kept lines appear.
    let plain = make_task().await;
    run_choco(&daemon.base_url, &["task", "cancel", &plain]).await;
    let json = run_choco_json(&daemon.base_url, &["task", "status", &plain])
        .await
        .json();
    assert_eq!(json["kept_work"], false);
    let human = run_choco(&daemon.base_url, &["task", "status", &plain]).await;
    assert!(!human.stdout.contains("Kept"), "{}", human.stdout);
}

/// A cancelled task is a dead end, and the CLI should say so rather than
/// appearing to accept a message the daemon dropped.
#[tokio::test]
async fn sending_to_a_cancelled_task_fails_with_a_clear_message() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();
    let task_id = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            "chat",
            "--title",
            "t",
            "--prompt",
            "hello",
        ],
    )
    .await
    .json()["id"]
        .as_str()
        .unwrap()
        .to_string();

    run_choco(&daemon.base_url, &["task", "cancel", &task_id]).await;

    let failed = run_choco(
        &daemon.base_url,
        &["task", "send", &task_id, "--text", "hello?"],
    )
    .await;
    assert_eq!(failed.code, Some(1), "stdout: {}", failed.stdout);
    assert!(
        failed.stderr.contains("cancelled"),
        "stderr should explain the task was cancelled: {}",
        failed.stderr
    );
}

/// `task retry` end to end through the real binaries (X-4, issue #61): a
/// shell stage with no `error` edge gets stuck on a missing marker file,
/// retrying after creating it re-runs the same command and lets it finish.
#[tokio::test]
async fn task_retry_reruns_a_stuck_tasks_current_stage() {
    let home = TempHome::new();
    let marker = home.0.join("marker");
    let wf_path = home.write_workflow(
        "retry-flow",
        &format!(
            r#"
name: retry-flow
stages:
  run:
    kind: shell
    command: "test -f {}"
    on: {{ done: finished }}
  finished:
    kind: terminal
"#,
            marker.display()
        ),
    );
    let daemon = Daemon::spawn(home).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();
    let task_id = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            wf_path.to_str().unwrap(),
            "--title",
            "t",
            "--prompt",
            "hello",
        ],
    )
    .await
    .json()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let status = wait_until("the task to be stuck", || async {
        let status = run_choco_json(&daemon.base_url, &["task", "status", &task_id])
            .await
            .json();
        if status["status"] == "stuck" {
            Ok(status)
        } else {
            Err(format!("status: {status:?}"))
        }
    })
    .await;
    assert_eq!(
        status["status"], "stuck",
        "task never got stuck: {status:?}"
    );
    assert!(
        status["stuck_reason"]
            .as_str()
            .is_some_and(|r| r.contains("run")),
        "{status:?}"
    );

    std::fs::write(&marker, "").unwrap();
    let retried = run_choco(&daemon.base_url, &["task", "retry", &task_id]).await;
    assert_eq!(retried.code, Some(0), "stderr: {}", retried.stderr);
    // #92: a shell stage has no session, so this says it started over and
    // why — the same line would name the resumed session if one had been.
    // Pinned in full rather than by keyword: this exact sentence is quoted
    // in the README, and a keyword match would let the two drift apart.
    assert_eq!(
        retried.stdout.trim(),
        format!(
            "Retrying stage 'run' from scratch, in a fresh session: it is not an agent turn, \
             so it has no session. See `choco task status {task_id}`."
        ),
        "retry should say what it did, and why"
    );

    let status = wait_until("the task to be closed", || async {
        let status = run_choco_json(&daemon.base_url, &["task", "status", &task_id])
            .await
            .json();
        if status["status"] == "closed" {
            Ok(status)
        } else {
            Err(format!("status: {status:?}"))
        }
    })
    .await;
    assert_eq!(status["status"], "closed", "task never closed: {status:?}");
    assert!(status["stuck_reason"].is_null());
}

/// `task retry` against a task that isn't stuck surfaces the daemon's 409
/// as a clear message rather than a bare exit code.
#[tokio::test]
async fn task_retry_on_a_non_stuck_task_surfaces_a_clear_409() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();
    let task_id = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            "chat",
            "--title",
            "t",
            "--prompt",
            "hello",
        ],
    )
    .await
    .json()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let failed = run_choco(&daemon.base_url, &["task", "retry", &task_id]).await;
    assert_eq!(failed.code, Some(1), "stdout: {}", failed.stdout);
    assert!(
        failed.stderr.contains("stuck"),
        "stderr should explain the task isn't stuck: {}",
        failed.stderr
    );
}

// ---- Project workflows / repo path (issue #88) ----

/// A real, absolute, existing directory to use as a project's `repo_path`
/// — separate from `TempHome`, which is bound to the daemon's `$HOME`
/// rather than any project's repo.
struct TempRepoDir(PathBuf);

impl TempRepoDir {
    fn new() -> Self {
        let suffix = UNIQUE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("choco-cli-repo-{}-{suffix}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempRepoDir(path)
    }
}

impl Drop for TempRepoDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `project create --folder .` must resolve `.` client-side (`choco`'s own
/// cwd, not the daemon's) before it ever reaches the API — the whole point
/// of `canonicalize_folder` living in `choco/src/main.rs` rather than being
/// left to the daemon. The old `--repo` spelling does the same. Neither
/// folder is a Git repository.
#[tokio::test]
async fn project_create_with_repo_dot_sends_an_absolute_path() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let (dot, other) = (TempRepoDir::new(), TempRepoDir::new());
    std::fs::create_dir(other.0.join("inner")).unwrap();

    for (flag, cwd, given) in [("--folder", &dot, "."), ("--repo", &other, "inner")] {
        let created = run_choco_in(
            Some(daemon._home.0.as_os_str()),
            &cwd.0,
            &daemon.base_url,
            &["--json", "project", "create", "demo", flag, given],
        )
        .await;
        assert_eq!(
            created.code,
            Some(0),
            "create with {flag}: {}",
            created.stderr
        );
        let expected = std::fs::canonicalize(cwd.0.join(given)).unwrap();
        assert_eq!(
            created.json()["repo_path"].as_str(),
            expected.to_str(),
            "create with {flag}"
        );
    }

    // A path that is refused is named by the public spelling.
    std::fs::write(dot.0.join("file"), "").unwrap();
    for (given, said) in [
        ("missing", "--folder 'missing' could not be resolved"),
        ("file", "--folder 'file' is not a directory"),
    ] {
        let args = ["project", "create", "demo", "--folder", given];
        let home = Some(daemon._home.0.as_os_str());
        let refused = run_choco_in(home, &dot.0, &daemon.base_url, &args).await;
        assert_eq!(refused.code, Some(1), "{}", refused.stdout);
        assert!(refused.stderr.contains(said), "{}", refused.stderr);
    }
}

/// `project update --folder` sets the folder and `--no-folder` sends an
/// explicit `repo_path: null` through clap and `client.rs`'s absent-vs-null
/// `PATCH` body; the old `--repo`/`--no-repo` spellings do the same.
#[tokio::test]
async fn project_update_no_repo_clears_the_repo_path() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let dirs = [TempRepoDir::new(), TempRepoDir::new(), TempRepoDir::new()];
    let [old, new, other] = dirs.each_ref().map(|dir| {
        let path = std::fs::canonicalize(&dir.0).unwrap();
        path.to_str().unwrap().to_string()
    });

    for (flags, expected) in [
        (vec!["--folder", new.as_str()], json!(new)),
        (vec!["--repo", other.as_str()], json!(other)),
        (vec!["--no-folder"], Value::Null),
        (vec!["--no-repo"], Value::Null),
    ] {
        // Seeded through the API, not through a spelling under test.
        let seeded = api_post(
            &daemon.base_url,
            "/projects",
            Some(json!({ "name": "demo", "repo_path": old })),
        )
        .await;
        assert_eq!(seeded["repo_path"], old.as_str(), "{seeded}");
        let id = seeded["id"].as_str().unwrap();

        let mut args = vec!["project", "update", id];
        args.extend(&flags);
        let updated = run_choco_json(&daemon.base_url, &args).await;
        assert_eq!(
            updated.code,
            Some(0),
            "update with {flags:?}: {}",
            updated.stderr
        );
        assert_eq!(
            updated.json().get("repo_path"),
            Some(&expected),
            "response of {flags:?}"
        );

        let listed = run_choco_json(&daemon.base_url, &["project", "list"])
            .await
            .json();
        let found = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .expect("project missing from list");
        assert_eq!(
            found.get("repo_path"),
            Some(&expected),
            "list after {flags:?}"
        );
    }

    let unchanged = run_choco(&daemon.base_url, &["project", "update", "demo"]).await;
    assert_eq!(unchanged.code, Some(1), "{}", unchanged.stdout);
    assert!(
        unchanged
            .stderr
            .contains("--name/--folder/--no-folder/--max-agents"),
        "{}",
        unchanged.stderr
    );
}

/// git's wording decides whether `--repo` is suggested, so discovery has to
/// ask for it untranslated. The stand-in plays a localized git: it answers
/// in German unless `LC_ALL` is `C`.
#[tokio::test]
async fn a_translated_git_still_gets_the_repo_advice() {
    let tools = TempRepoDir::new();
    chocofactory_test_support::write_executable(
        &tools.0.join("git"),
        "#!/bin/sh\n\
         if [ \"$LC_ALL\" = C ]; then\n\
         echo 'fatal: not a git repository (or any of the parent directories): .git' >&2\n\
         else echo 'Schwerwiegend: Kein Git-Repository' >&2; fi\n\
         exit 128\n",
    );
    let path = std::env::var("PATH").unwrap();
    let env = [
        ("PATH", format!("{}:{path}", tools.0.display())),
        ("LC_ALL", "de_DE.UTF-8".to_string()),
    ];
    let daemon = Daemon::spawn_with(TempHome::new(), &env).await;
    let folder = TempRepoDir::new();
    let workflow = folder.0.join("wt.yaml");
    std::fs::write(
        &workflow,
        "name: wt\nworktree: true\nstages:\n  hold:\n    kind: human_gate\n    \
         on: { resumed: done }\n  done:\n    kind: terminal\n",
    )
    .unwrap();
    api_post(
        &daemon.base_url,
        "/projects",
        Some(json!({ "name": "demo", "repo_path": folder.0 })),
    )
    .await;

    let args = [
        "task",
        "create",
        "--project",
        "demo",
        "--workflow",
        workflow.to_str().unwrap(),
        "--title",
        "t",
        "--prompt",
        "p",
    ];
    let refused = run_choco(&daemon.base_url, &args).await;
    assert_eq!(refused.code, Some(1), "{}", refused.stdout);
    assert!(
        refused
            .stderr
            .contains("pass --repo with the Git repository"),
        "{}",
        refused.stderr
    );
}

/// `project init-workflows` seeds the built-in workflows and prompts into
/// the project's repo, and its human-readable output must actually name
/// what it created — the whole point of the command over silently
/// succeeding, since a user is meant to `git add` exactly what it lists.
#[tokio::test]
async fn project_init_workflows_prints_the_created_files() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let repo = TempRepoDir::new();

    let project = run_choco_json(
        &daemon.base_url,
        &[
            "project",
            "create",
            "demo",
            "--repo",
            repo.0.to_str().unwrap(),
        ],
    )
    .await
    .json();
    let project_id = project["id"].as_str().unwrap().to_string();

    let seeded = run_choco(
        &daemon.base_url,
        &["project", "init-workflows", &project_id],
    )
    .await;
    assert_eq!(seeded.code, Some(0), "stderr: {}", seeded.stderr);
    assert!(
        seeded
            .stdout
            .contains("If the project folder is a Git repository, commit")
            && seeded
                .stdout
                .contains("From the project folder, run: git add .chocofactory/ && git commit"),
        "stdout: {}",
        seeded.stdout
    );
    assert!(
        seeded.stdout.contains("created"),
        "stdout: {}",
        seeded.stdout
    );
    assert!(
        seeded.stdout.contains("coding-task.yaml"),
        "stdout: {}",
        seeded.stdout
    );
    assert!(
        seeded.stdout.contains("chat.yaml"),
        "stdout: {}",
        seeded.stdout
    );

    // The files actually landed on disk under the repo, not just in the
    // printed report.
    let workflows_dir = repo.0.join(".chocofactory").join("workflows");
    assert!(workflows_dir.join("coding-task.yaml").is_file());
    assert!(workflows_dir.join("chat.yaml").is_file());

    // Running it again reports every file as already present, and the
    // printed report reflects that rather than "created" a second time.
    let seeded_again = run_choco(
        &daemon.base_url,
        &["project", "init-workflows", &project_id],
    )
    .await;
    assert_eq!(
        seeded_again.code,
        Some(0),
        "stderr: {}",
        seeded_again.stderr
    );
    assert!(
        seeded_again.stdout.contains("existing"),
        "stdout: {}",
        seeded_again.stdout
    );
    assert!(
        !seeded_again.stdout.contains("created   "),
        "second run should not report any file as newly created: {}",
        seeded_again.stdout
    );
}

// ---- `task status --live` / `--until` (#84 part 4) ----

const CLOSING_WF: &str = r#"
name: closing
stages:
  run:
    kind: shell
    command: "sleep 2"
    on: { done: finished }
  finished:
    kind: terminal
"#;

const STUCK_WF: &str = r#"
name: stuckwf
stages:
  run:
    kind: shell
    command: "sleep 1; false"
    on: { done: finished }
  finished:
    kind: terminal
"#;

const GATE_WF: &str = r#"
name: gatewf
stages:
  wait:
    kind: human_gate
    on: { resumed: finished }
  finished:
    kind: terminal
"#;

// The first stage is a gate so the test controls when `fast` is reached:
// it resumes the gate only after the watcher's first poll has printed, so
// that poll comes before `fast` by construction rather than by a sleep (#130).
const FAST_WF: &str = r#"
name: fastwf
stages:
  start:
    kind: human_gate
    on: { resumed: fast }
  fast:
    kind: shell
    command: "true"
    on: { done: wait }
  wait:
    kind: human_gate
    on: { resumed: finished }
  finished:
    kind: terminal
"#;

/// Starts a daemon with one workflow and creates a task on it.
async fn watch_setup(name: &str, yaml: &str) -> (Daemon, String) {
    let home = TempHome::new();
    let wf_path = home.write_workflow(name, yaml);
    let daemon = Daemon::spawn(home).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();
    let task = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            wf_path.to_str().unwrap(),
            "--title",
            "t",
            "--prompt",
            "p",
        ],
    )
    .await
    .json();
    (daemon, task["id"].as_str().unwrap().to_string())
}

async fn watch_choco(daemon: &Daemon, id: &str, extra: &[&str]) -> ChocoOutput {
    let limit = timeout_arg();
    let mut args = vec!["task", "status", id];
    args.extend_from_slice(extra);
    // A watch with no time limit hangs `cargo test` if a stage stops
    // advancing, instead of failing it (#130). Callers that pass their own
    // `--timeout` keep it; the flag is never given twice.
    if !extra
        .iter()
        .any(|a| *a == "--timeout" || a.starts_with("--timeout="))
    {
        args.extend_from_slice(&["--timeout", &limit]);
    }
    run_choco(&daemon.base_url, &args).await
}

/// `--timeout` value equal to `LOAD_ALLOWANCE`.
fn timeout_arg() -> String {
    format!("{}s", LOAD_ALLOWANCE.as_secs())
}

/// Spawns a watcher as a child so the test can act while it runs.
fn spawn_watcher(base_url: &str, id: &str, extra: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_choco"))
        .arg("--base-url")
        .arg(base_url)
        .args(["task", "status", id])
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn choco")
}

async fn wait_for_first_line(child: &mut Child) {
    let stdout = child.stdout.as_mut().expect("piped stdout");
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).await.unwrap();
    assert!(line.contains("watching task"), "first line: {line:?}");
}

async fn finish_watcher(mut child: Child) -> (Option<i32>, String) {
    let mut stderr = String::new();
    let mut pipe = child.stderr.take();
    // The read and the wait share one deadline: a hung watcher keeps stderr
    // open, so reading first would hang the test instead of failing it.
    let status = tokio::time::timeout(LOAD_ALLOWANCE, async {
        if let Some(e) = pipe.as_mut() {
            e.read_to_string(&mut stderr).await.unwrap();
        }
        child.wait().await
    })
    .await
    .expect("watcher did not exit within LOAD_ALLOWANCE")
    .unwrap();
    (status.code(), stderr)
}

#[tokio::test]
async fn watch_until_closed_exits_0_with_plain_lines() {
    let (d, id) = watch_setup("closing", CLOSING_WF).await;
    let out = watch_choco(&d, &id, &["--until", "closed", "--interval", "1s"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("watching task"), "{}", out.stdout);
    assert!(
        out.stdout.contains("run --[done]--> finished"),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains('\x1b'));
}

#[tokio::test]
async fn watch_until_closed_on_a_stuck_task_exits_3() {
    let (d, id) = watch_setup("stuckwf", STUCK_WF).await;
    let out = watch_choco(&d, &id, &["--until", "closed", "--interval", "1s"]).await;
    assert_eq!(out.code, Some(3), "stderr: {}", out.stderr);
    assert!(out.stderr.contains(&id), "{}", out.stderr);
    assert!(out.stderr.contains("stuck"), "{}", out.stderr);
    assert!(out.stderr.contains("run"), "{}", out.stderr);
    let task = run_choco_json(&d.base_url, &["task", "status", &id])
        .await
        .json();
    let reason = task["stuck_reason"].as_str().expect("stuck_reason");
    assert!(
        out.stderr.contains(&reason.replace('\n', " ")),
        "stderr lacks reason {reason:?}: {}",
        out.stderr
    );
    assert!(!out.stderr.contains("error: "), "{}", out.stderr);
}

#[tokio::test]
async fn watch_exits_4_when_the_task_is_cancelled() {
    let (d, id) = watch_setup("gatewf", GATE_WF).await;
    let mut child = spawn_watcher(&d.base_url, &id, &["--until", "closed", "--interval", "1s"]);
    wait_for_first_line(&mut child).await;
    let cancel = run_choco(&d.base_url, &["task", "cancel", &id]).await;
    assert_eq!(cancel.code, Some(0), "{}", cancel.stderr);
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(4), "stderr: {stderr}");
    assert!(stderr.contains("cancelled"), "{stderr}");
}

#[tokio::test]
async fn watch_live_alone_exits_4_when_cancelled_from_outside() {
    let (d, id) = watch_setup("gatewf", GATE_WF).await;
    let mut child = spawn_watcher(&d.base_url, &id, &["--live", "--interval", "1s"]);
    wait_for_first_line(&mut child).await;
    run_choco(&d.base_url, &["task", "cancel", &id]).await;
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(4), "stderr: {stderr}");
}

#[tokio::test]
async fn watch_timeout_exits_5_naming_the_last_state() {
    let (d, id) = watch_setup("gatewf", GATE_WF).await;
    let started = std::time::Instant::now();
    let out = watch_choco(
        &d,
        &id,
        &["--until", "closed", "--interval", "1s", "--timeout", "2s"],
    )
    .await;
    assert_eq!(out.code, Some(5), "stderr: {}", out.stderr);
    // An upper bound on the behaviour under test (a 2 s timeout must not
    // run to the 30 s default), not a wait, so it is not LOAD_ALLOWANCE.
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(out.stderr.contains("timed out after 2s"), "{}", out.stderr);
    assert!(out.stderr.contains(&id), "{}", out.stderr);
    assert!(out.stderr.contains("open"), "{}", out.stderr);
    assert!(out.stderr.contains("wait"), "{}", out.stderr);
}

#[tokio::test]
async fn watch_exits_6_when_the_task_closes_without_the_target() {
    let (d, id) = watch_setup("closing", CLOSING_WF).await;
    let out = watch_choco(&d, &id, &["--until", "stage:nope", "--interval", "1s"]).await;
    assert_eq!(out.code, Some(6), "stderr: {}", out.stderr);
    assert!(out.stderr.contains("closed"), "{}", out.stderr);

    let (d, id) = watch_setup("closing", CLOSING_WF).await;
    let out = watch_choco(&d, &id, &["--until", "stuck", "--interval", "1s"]).await;
    assert_eq!(out.code, Some(6), "stderr: {}", out.stderr);
}

#[tokio::test]
async fn watch_until_stuck_and_until_a_fast_stage_exit_0() {
    let (d, id) = watch_setup("stuckwf", STUCK_WF).await;
    let out = watch_choco(
        &d,
        &id,
        &["--until", "stuck", "--interval", "1s", "--timeout", "20s"],
    )
    .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);

    // `fast` is entered and left between polls (the task then waits at a
    // gate, so the current stage is not `fast`): only the trail clause can
    // match. The task waits at its first gate until the watcher has made
    // its first poll (it prints "watching task" after it), so `fast` is
    // reached strictly after that poll however slow it is.
    let (d, id) = watch_setup("fastwf", FAST_WF).await;
    let mut watcher = spawn_watcher(
        &d.base_url,
        &id,
        &[
            "--until",
            "stage:fast",
            "--interval",
            "5s",
            "--timeout",
            "20s",
        ],
    );
    wait_for_first_line(&mut watcher).await;
    let sent = run_choco(&d.base_url, &["task", "send", &id, "--text", "go"]).await;
    assert_eq!(sent.code, Some(0), "stderr: {}", sent.stderr);
    let (code, stderr) = finish_watcher(watcher).await;
    assert_eq!(code, Some(0), "stderr: {stderr}");
}

#[tokio::test]
async fn watch_on_an_already_closed_task_prints_only_the_first_line() {
    let (d, id) = watch_setup("closing", CLOSING_WF).await;
    let ok = watch_choco(&d, &id, &["--until", "closed", "--interval", "1s"]).await;
    assert_eq!(ok.code, Some(0));
    // A 1h interval: only an immediate check on the first poll can exit.
    let mut child = spawn_watcher(&d.base_url, &id, &["--until", "closed", "--interval", "1h"]);
    let mut stdout = child.stdout.take().expect("piped stdout");
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(0), "stderr: {stderr}");
    let mut out = String::new();
    stdout.read_to_string(&mut out).await.unwrap();
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(out.contains("watching task"));
}

/// A workflow whose `run` stage waits (at most ~60 s) for `sentinel` to
/// exist, then moves to a `human_gate` stage named `gate`. The test decides
/// when the gate is reached by creating the file, so a watcher's first poll
/// provably comes first without any sleep-based ordering.
fn sentinel_gate_wf(gate: &str, sentinel: &std::path::Path) -> String {
    format!(
        r#"
name: sentinelwf
stages:
  run:
    kind: shell
    command: "n=0; until [ -e '{}' ] || [ $n -ge 600 ]; do sleep 0.1; n=$((n+1)); done"
    on: {{ done: {gate} }}
  {gate}:
    kind: human_gate
    on: {{ resumed: finished }}
  finished:
    kind: terminal
"#,
        sentinel.display()
    )
}

/// Reads one stdout line from a spawned watcher.
async fn first_stdout_line(child: &mut Child) -> String {
    let stdout = child.stdout.as_mut().expect("piped stdout");
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).await.unwrap();
    line
}

/// Runs `--until attention` against a task that reaches `gate` only after
/// the first line is read. Returns exit code, stdout rest, stderr, first line.
async fn attention_at_gate(
    gate: &str,
    extra: &[&str],
) -> (Option<i32>, String, String, String, String) {
    let sentinel_dir = TempHome::new();
    let sentinel = sentinel_dir.0.join("go");
    let (d, id) = watch_setup("sentinelwf", &sentinel_gate_wf(gate, &sentinel)).await;
    let timeout = timeout_arg();
    let mut args = vec![
        "--until",
        "attention",
        "--interval",
        "1s",
        "--timeout",
        &timeout,
    ];
    args.extend_from_slice(extra);
    let mut child = spawn_watcher(&d.base_url, &id, &args);
    let first = first_stdout_line(&mut child).await;
    assert!(first.contains("run"), "first line: {first:?}");
    std::fs::write(&sentinel, "").unwrap();
    let mut stdout = child.stdout.take().expect("piped stdout");
    let (code, stderr) = finish_watcher(child).await;
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).await.unwrap();
    (code, rest, stderr, first, id)
}

#[tokio::test]
async fn watch_until_attention_returns_at_every_kind_of_gate() {
    for gate in [
        "spec_questions",
        "awaiting_human_review",
        "escalate_to_human",
        "ask_the_boss",
    ] {
        let (code, _rest, stderr, first, id) = attention_at_gate(gate, &[]).await;
        assert!(first.contains("watching task"), "{gate}: {first:?}");
        assert!(first.contains("stage run"), "{gate}: {first:?}");
        assert_eq!(code, Some(0), "{gate} stderr: {stderr}");
        assert!(
            stderr.contains(&format!("task {id} is waiting for you in stage '{gate}'")),
            "{gate}: {stderr}"
        );
    }
}

#[tokio::test]
async fn watch_until_attention_keeps_waiting_while_running() {
    let sentinel_dir = TempHome::new();
    let sentinel = sentinel_dir.0.join("never");
    let (d, id) = watch_setup("sentinelwf", &sentinel_gate_wf("g", &sentinel)).await;
    let started = std::time::Instant::now();
    let out = watch_choco(
        &d,
        &id,
        &[
            "--until",
            "attention",
            "--interval",
            "1s",
            "--timeout",
            "2s",
        ],
    )
    .await;
    assert_eq!(out.code, Some(5), "stderr: {}", out.stderr);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(out.stderr.contains("timed out after 2s"), "{}", out.stderr);
    assert!(out.stderr.contains("run"), "{}", out.stderr);
}

#[tokio::test]
async fn watch_until_attention_on_a_stuck_task_exits_3() {
    let (d, id) = watch_setup("stuckwf", STUCK_WF).await;
    let out = watch_choco(&d, &id, &["--until", "attention", "--interval", "1s"]).await;
    assert_eq!(out.code, Some(3), "stderr: {}", out.stderr);
    assert!(out.stderr.contains("stuck"), "{}", out.stderr);
    assert!(out.stderr.contains(&id), "{}", out.stderr);
}

#[tokio::test]
async fn watch_until_attention_on_a_closing_task_exits_6() {
    let (d, id) = watch_setup("closing", CLOSING_WF).await;
    let out = watch_choco(&d, &id, &["--until", "attention", "--interval", "1s"]).await;
    assert_eq!(out.code, Some(6), "stderr: {}", out.stderr);
    assert!(
        out.stderr
            .contains(&format!("task {id} closed (last stage 'finished')")),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("without reaching"), "{}", out.stderr);
}

#[tokio::test]
async fn watch_until_attention_json_keeps_stdout_ndjson() {
    let gate = "ask_the_boss";
    let (code, rest, stderr, first, id) = attention_at_gate(gate, &["--json"]).await;
    assert_eq!(code, Some(0), "stderr: {stderr}");
    let lines: Vec<&str> = std::iter::once(first.trim_end())
        .chain(rest.lines())
        .collect();
    for line in &lines {
        serde_json::from_str::<Value>(line).unwrap_or_else(|e| panic!("{e}: {line}"));
    }
    let last: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(last["workflow_state"]["current_stage"], gate);
    assert!(!rest.contains("waiting for you"), "{rest}");
    assert!(
        stderr.contains(&format!("task {id} is waiting for you in stage '{gate}'")),
        "{stderr}"
    );
}

#[tokio::test]
async fn watch_json_is_ndjson() {
    let (d, id) = watch_setup("closing", CLOSING_WF).await;
    let out = run_choco_json(
        &d.base_url,
        &[
            "task",
            "status",
            &id,
            "--until",
            "closed",
            "--interval",
            "1s",
            "--timeout",
            &timeout_arg(),
        ],
    )
    .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let lines: Vec<&str> = out.stdout.lines().collect();
    assert!(lines.len() >= 2, "{}", out.stdout);
    for line in &lines {
        let v: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
        assert!(v.is_object() && v.get("id").is_some() && v.get("status").is_some());
    }
    let last: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(last["status"], "closed");
    // One line per change: consecutive lines differ in status, stage or trail.
    let key = |line: &str| {
        let v: Value = serde_json::from_str(line).unwrap();
        (
            v["status"].clone(),
            v["workflow_state"]["current_stage"].clone(),
            v["stage_trail"]
                .as_array()
                .map(|t| t.iter().map(|e| e["id"].clone()).collect::<Vec<_>>()),
        )
    };
    for pair in lines.windows(2) {
        assert_ne!(key(pair[0]), key(pair[1]), "repeated line: {}", pair[0]);
    }
}

#[tokio::test]
async fn watch_live_closes_with_0_and_ignores_stuck() {
    let (d, id) = watch_setup("closing", CLOSING_WF).await;
    let out = watch_choco(&d, &id, &["--live", "--interval", "1s"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);

    let (d, id) = watch_setup("stuckwf", STUCK_WF).await;
    let out = watch_choco(&d, &id, &["--live", "--interval", "1s", "--timeout", "3s"]).await;
    assert_eq!(out.code, Some(5), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("-> stuck"), "{}", out.stdout);
}

#[tokio::test]
async fn watch_gives_up_when_the_daemon_goes_away() {
    let (mut d, id) = watch_setup("gatewf", GATE_WF).await;
    let mut child = spawn_watcher(&d.base_url, &id, &["--until", "closed", "--interval", "1s"]);
    wait_for_first_line(&mut child).await;
    let killed_at = std::time::Instant::now();
    d.child.start_kill().unwrap();
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(1), "stderr: {stderr}");
    // Three strikes at a 1s interval: not an instant give-up.
    assert!(killed_at.elapsed() >= Duration::from_secs(2));
    assert!(
        stderr.contains("lost contact with chocofactoryd"),
        "{stderr}"
    );
    assert!(stderr.contains("last seen: open"), "{stderr}");
}

#[tokio::test]
async fn watch_first_poll_errors_are_fatal() {
    let base_url = format!("http://127.0.0.1:{}", free_port());
    let out = run_choco(
        &base_url,
        &[
            "task",
            "status",
            FAKE_WATCH_ID,
            "--until",
            "closed",
            "--interval",
            "1s",
        ],
    )
    .await;
    assert_eq!(out.code, Some(1));
    assert!(
        out.stderr
            .starts_with("error: failed to connect to chocofactoryd at"),
        "{}",
        out.stderr
    );

    let d = Daemon::spawn(TempHome::new()).await;
    let out = watch_choco(&d, FAKE_WATCH_ID, &["--until", "closed"]).await;
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.starts_with("error: "), "{}", out.stderr);
    assert!(
        out.stderr.to_lowercase().contains("not found")
            || out.stderr.to_lowercase().contains("no such"),
        "{}",
        out.stderr
    );
    assert_eq!(out.stdout, "");
}

#[tokio::test]
async fn watch_flag_misuse_is_a_usage_error() {
    for extra in [
        &["--until", "closed", "--interval", "5"][..],
        &["--until", "closed", "--interval", "0s"],
        &["--until", "closed", "--interval", "1d"],
        &["--until", "foo"],
        &["--until", "stage:"],
        &["--timeout", "5s"],
        &["--interval", "5s"],
    ] {
        let out = run_choco(
            "http://127.0.0.1:1",
            &[&["task", "status", "x"][..], extra].concat(),
        )
        .await;
        assert_eq!(out.code, Some(2), "{extra:?}: {}", out.stderr);
    }
}

/// A full-length task id no daemon here knows: the tests that exercise the
/// watcher's own transport/decode/timeout behaviour need an id that skips
/// prefix resolution (short ids are looked up in the task list first).
const FAKE_WATCH_ID: &str = "a1b2c3d4-0000-4000-8000-000000000001";

/// One scripted reply of the fake daemon.
#[derive(Clone, Copy)]
enum Reply {
    Open,
    NotFound,
    /// Accept, then drop the connection without answering.
    Drop,
    /// Accept, then never answer.
    Hang,
    /// A 200 whose body is JSON but not a task.
    NotATask,
}

/// A fake daemon answering `GET /tasks/{id}` from a script (then `Open`
/// forever once the script runs out).
async fn fake_daemon(script: Vec<Reply>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut script = script.into_iter();
        let mut held = Vec::new();
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let (code, body) = match script.next().unwrap_or(Reply::Open) {
                Reply::Drop => continue,
                Reply::Hang => {
                    held.push(sock);
                    continue;
                }
                Reply::NotATask => ("200 OK", r#"{"title":"x"}"#),
                Reply::NotFound => ("404 Not Found", r#"{"error":"no such task"}"#),
                Reply::Open => (
                    "200 OK",
                    r#"{"id":"a1b2c3d4-0000-4000-8000-000000000001","status":"open","workflow_state":{"current_stage":"wait"},"stage_trail":[]}"#,
                ),
            };
            let resp = format!(
                "HTTP/1.1 {code}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, resp.as_bytes()).await;
        }
    });
    base_url
}

#[tokio::test]
async fn watch_rides_out_connection_failures_and_resets_the_count() {
    use Reply::{Drop, Open};
    // Two failures, a success, two more failures: never three in a row.
    let base = fake_daemon(vec![Open, Drop, Drop, Open, Drop, Drop, Open]).await;
    let started = std::time::Instant::now();
    let child = spawn_watcher(
        &base,
        FAKE_WATCH_ID,
        &["--until", "closed", "--interval", "1s", "--timeout", "8s"],
    );
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(5), "stderr: {stderr}");
    assert!(started.elapsed() >= Duration::from_secs(7));
}

#[tokio::test]
async fn watch_gives_up_after_exactly_three_consecutive_connection_failures() {
    use Reply::{Drop, Open};
    // Open, then three drops: the third consecutive failure ends the watch
    // (exit 1) well before --timeout (a 4-strike limit would exit 5).
    let base = fake_daemon(vec![Open, Drop, Drop, Drop]).await;
    let child = spawn_watcher(
        &base,
        FAKE_WATCH_ID,
        &["--until", "closed", "--interval", "1s", "--timeout", "8s"],
    );
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("lost contact with chocofactoryd"),
        "{stderr}"
    );
}

#[tokio::test]
async fn watch_mid_watch_decode_error_is_fatal_at_once() {
    use Reply::{NotATask, Open};
    let base = fake_daemon(vec![Open, NotATask]).await;
    let child = spawn_watcher(
        &base,
        FAKE_WATCH_ID,
        &["--until", "closed", "--interval", "1s", "--timeout", "8s"],
    );
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(1), "stderr: {stderr}");
    assert!(stderr.contains("unexpected response"), "{stderr}");
}

#[tokio::test]
async fn watch_mid_watch_api_error_is_fatal_at_once() {
    use Reply::{NotFound, Open};
    let base = fake_daemon(vec![Open, NotFound]).await;
    let child = spawn_watcher(
        &base,
        FAKE_WATCH_ID,
        &["--until", "closed", "--interval", "1s"],
    );
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(1), "stderr: {stderr}");
    assert!(stderr.contains("no such task"), "{stderr}");
}

#[tokio::test]
async fn watch_timeout_bounds_a_poll_that_never_answers() {
    use Reply::{Hang, Open};
    let base = fake_daemon(vec![Open, Hang]).await;
    let child = spawn_watcher(
        &base,
        FAKE_WATCH_ID,
        &["--until", "closed", "--interval", "1s", "--timeout", "3s"],
    );
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(5), "stderr: {stderr}");
    assert!(stderr.contains("timed out"), "{stderr}");
}

#[tokio::test]
async fn watch_timeout_cuts_a_long_interval_short() {
    let (d, id) = watch_setup("gatewf", GATE_WF).await;
    let started = std::time::Instant::now();
    let child = spawn_watcher(
        &d.base_url,
        &id,
        &["--until", "closed", "--interval", "1h", "--timeout", "2s"],
    );
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(5), "stderr: {stderr}");
    // An assertion, not a wait: 10 s separates a 2 s cut-short from the 1 h
    // hang; `finish_watcher` already enforces `LOAD_ALLOWANCE`.
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn watch_timeout_bounds_a_first_poll_that_never_answers() {
    let base = fake_daemon(vec![Reply::Hang]).await;
    let child = spawn_watcher(
        &base,
        FAKE_WATCH_ID,
        &["--until", "closed", "--interval", "1s", "--timeout", "3s"],
    );
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(5), "stderr: {stderr}");
    assert!(stderr.contains("timed out"), "{stderr}");
}

#[tokio::test]
async fn watch_closed_stdout_pipe_exits_1_with_a_message() {
    let (d, id) = watch_setup("closing", CLOSING_WF).await;
    let mut child = spawn_watcher(&d.base_url, &id, &["--live", "--interval", "1s"]);
    wait_for_first_line(&mut child).await;
    drop(child.stdout.take());
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(1), "stderr: {stderr}");
    assert!(stderr.contains("failed writing to stdout"), "{stderr}");
}

// ---- Built-in and explicit workflows (#129) ----

/// `--workflow ./wf/x.yaml` run from another cwd is canonicalized client-side
/// and sent as an absolute `workflow_file`; `task status` shows that path. A
/// bare name is still sent as a name, and a missing file fails before any
/// request is made.
#[tokio::test]
async fn task_create_workflow_path_is_canonicalized_client_side() {
    let home = TempHome::new();
    let wf_path = home.write_workflow("x", ECHO_WORKFLOW_YAML);
    let canonical = std::fs::canonicalize(&wf_path).unwrap();
    // `<home>/test-workflows/x.yaml`, reached from `<home>` as `./test-workflows/x.yaml`.
    let cwd = home.0.clone();
    let daemon = Daemon::spawn(home).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();

    let created = Command::new(env!("CARGO_BIN_EXE_choco"))
        .current_dir(&cwd)
        .args(["--json", "--base-url", &daemon.base_url])
        .args(["task", "create", "--project", &project_id])
        .args(["--workflow", "./test-workflows/x.yaml"])
        .args(["--title", "t", "--prompt", "hi"])
        .output()
        .await
        .unwrap();
    assert!(
        created.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let task: Value = serde_json::from_slice(&created.stdout).unwrap();
    assert_eq!(
        task["workflow_path"],
        canonical.to_string_lossy().as_ref(),
        "the daemon records the canonical absolute path"
    );
    let id = task["id"].as_str().unwrap();
    let status = run_choco(&daemon.base_url, &["task", "status", id]).await;
    assert!(
        status.stdout.contains(canonical.to_str().unwrap()),
        "stdout: {}",
        status.stdout
    );

    // A name is still a name: resolves to the built-in `chat`.
    let by_name = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            "chat",
            "--title",
            "t",
            "--prompt",
            "hi",
        ],
    )
    .await;
    assert_eq!(by_name.code, Some(0), "stderr: {}", by_name.stderr);
    assert_eq!(
        by_name.json()["workflow_path"],
        format!("builtin:chat@{}", chocofactory_core::version::VERSION)
    );

    // A missing file fails client-side — nothing is listening here at all, so
    // reaching the network would be a connection error instead.
    let missing = run_choco(
        "http://127.0.0.1:1",
        &[
            "task",
            "create",
            "--project",
            "p",
            "--workflow",
            "missing.yaml",
            "--title",
            "t",
            "--prompt",
            "hi",
        ],
    )
    .await;
    assert_eq!(missing.code, Some(1));
    assert!(
        missing.stderr.contains("invalid --workflow 'missing.yaml'"),
        "stderr: {}",
        missing.stderr
    );
    assert!(
        !missing.stderr.contains("failed to connect"),
        "no request should be made: {}",
        missing.stderr
    );
}

/// `task status` on a built-in task labels the line `Workflow`, not
/// `Workflow file`, and shows the `builtin:` record.
#[tokio::test]
async fn task_status_renders_a_builtin_workflow_record() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();
    let task = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            &project_id,
            "--workflow",
            "chat",
            "--title",
            "t",
            "--prompt",
            "hi",
        ],
    )
    .await
    .json();
    let id = task["id"].as_str().unwrap();
    let status = run_choco(&daemon.base_url, &["task", "status", id]).await;
    assert_eq!(status.code, Some(0), "stderr: {}", status.stderr);
    let expected = format!("builtin:chat@{}", chocofactory_core::version::VERSION);
    assert!(
        status.stdout.lines().any(|l| l.starts_with("Workflow ")
            && l.contains(&expected)
            && !l.contains("Workflow file")),
        "stdout: {}",
        status.stdout
    );
    assert!(
        !status.stdout.contains("Workflow file"),
        "{}",
        status.stdout
    );
}

/// #164: the dashboard refuses to run without a terminal, before it touches
/// one or the daemon (nothing listens on this base URL).
#[tokio::test]
async fn dashboard_needs_an_interactive_terminal() {
    for args in [&["dashboard"][..], &["dash"][..]] {
        let out = run_choco("http://127.0.0.1:1", args).await;
        assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
        assert!(
            out.stderr.contains("needs an interactive terminal"),
            "{}",
            out.stderr
        );
        assert!(out.stderr.contains("choco task list"), "{}", out.stderr);
        assert!(
            out.stderr.contains("choco task status --live"),
            "{}",
            out.stderr
        );
        assert!(out.stdout.is_empty());
    }
}

// ---- `task list --search` (#293) ----

async fn make_project(daemon: &Daemon, name: &str) -> String {
    let p = run_choco_json(&daemon.base_url, &["project", "create", name])
        .await
        .json();
    p["id"].as_str().unwrap().to_string()
}

async fn make_chat_task(daemon: &Daemon, project_id: &str, title: &str) -> String {
    let out = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "create",
            "--project",
            project_id,
            "--workflow",
            "chat",
            "--title",
            title,
            "--prompt",
            "hi",
        ],
    )
    .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    out.json()["id"].as_str().unwrap().to_string()
}

fn titles(v: &Value) -> Vec<String> {
    let mut t: Vec<String> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap().to_string())
        .collect();
    t.sort();
    t
}

#[tokio::test]
async fn task_list_search_keeps_only_matching_rows() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let p = make_project(&daemon, "p").await;
    for title in ["alpha widget", "beta", "gamma"] {
        make_chat_task(&daemon, &p, title).await;
    }
    let out = run_choco_json(&daemon.base_url, &["task", "list", "--search", "widget"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(titles(&out.json()), ["alpha widget"]);
}

#[tokio::test]
async fn task_list_search_combines_with_status() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let p = make_project(&daemon, "p").await;
    make_chat_task(&daemon, &p, "match one").await;
    let two = make_chat_task(&daemon, &p, "match two").await;
    make_chat_task(&daemon, &p, "other").await;
    let c = run_choco(&daemon.base_url, &["task", "cancel", &two]).await;
    assert_eq!(c.code, Some(0), "stderr: {}", c.stderr);
    let out = run_choco_json(
        &daemon.base_url,
        &["task", "list", "--status", "open", "--search", "match"],
    )
    .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(titles(&out.json()), ["match one"]);
}

#[tokio::test]
async fn task_list_search_combines_with_project() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let a = make_project(&daemon, "a").await;
    let b = make_project(&daemon, "b").await;
    make_chat_task(&daemon, &a, "match").await;
    make_chat_task(&daemon, &b, "match").await;
    let out = run_choco_json(
        &daemon.base_url,
        &["task", "list", "--project", "a", "--search", "match"],
    )
    .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let rows = out.json();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["project_id"], a);
}

#[tokio::test]
async fn task_list_search_refuses_blank_text_before_any_request() {
    let base_url = format!("http://127.0.0.1:{}", free_port());
    for blank in ["  ", ""] {
        let out = run_choco(&base_url, &["task", "list", "--search", blank]).await;
        assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
        assert!(out.stderr.contains("--search"), "stderr: {}", out.stderr);
        assert!(out.stderr.contains("non-blank"), "stderr: {}", out.stderr);
        assert_eq!(out.stdout, "");
    }
}

#[tokio::test]
async fn task_list_search_errors_are_not_empty_results() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let with = run_choco(
        &daemon.base_url,
        &[
            "task",
            "list",
            "--search",
            "x",
            "--project",
            "no-such-project",
        ],
    )
    .await;
    let without = run_choco(
        &daemon.base_url,
        &["task", "list", "--project", "no-such-project"],
    )
    .await;
    assert_eq!(with.code, Some(1));
    assert_eq!(without.code, Some(1));
    assert_eq!(with.stderr, without.stderr);
    assert_eq!(with.stdout, "");
    assert_eq!(without.stdout, "");

    let base_url = format!("http://127.0.0.1:{}", free_port());
    for args in [
        &["task", "list", "--search", "x"][..],
        &["task", "list"][..],
    ] {
        let out = run_choco(&base_url, args).await;
        assert_eq!(out.code, Some(1));
        assert!(
            out.stderr
                .starts_with("error: failed to connect to chocofactoryd at"),
            "stderr: {}",
            out.stderr
        );
    }
}

#[tokio::test]
async fn task_list_search_with_no_match_is_an_empty_success() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let p = make_project(&daemon, "p").await;
    make_chat_task(&daemon, &p, "something").await;
    let out = run_choco(&daemon.base_url, &["task", "list", "--search", "nomatch"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.stdout.trim(), "No tasks matched.");
    let out = run_choco_json(&daemon.base_url, &["task", "list", "--search", "nomatch"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.json(), serde_json::json!([]));
}

#[tokio::test]
async fn task_list_search_json_rows_are_whole() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let p = make_project(&daemon, "p").await;
    let id = make_chat_task(&daemon, &p, "findable thing").await;
    make_chat_task(&daemon, &p, "other").await;
    let all = run_choco_json(&daemon.base_url, &["task", "list"])
        .await
        .json();
    let full = all
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap()
        .clone();
    let out = run_choco_json(&daemon.base_url, &["task", "list", "--search", "findable"]).await;
    let rows = out.json();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], full);
    assert!(rows[0].get("reviews").is_some() && rows[0].get("usage_total").is_some());
}

// ---------------------------------------------------------------------------
// #361: `--json` stdout is strict JSON for text that holds control bytes.
//
// The fixture stores real control characters through the real ingest path (a
// shell stage whose output holds every byte below 0x20, DEL, and invalid
// UTF-8), then every `--json` command that prints stored text is read back as
// raw bytes and parsed without repair.
// ---------------------------------------------------------------------------

/// Prints ESC sequences, every byte 0x00-0x1f, DEL, invalid UTF-8 (`ff fe`),
/// multibyte text and a trailing newline.
const CTL_WF: &str = r#"
name: ctl-bytes
stages:
  emit:
    kind: shell
    command: >-
      printf 'S\033[31mred\033[0m|\000\001\002\003\004\005\006\007\010\011\012\013\014\015\016\017\020\021\022\023\024\025\026\027\030\031\032\033\034\035\036\037|\177|\377\376|é🦀E\n'
    on:
      done: finish
  finish:
    kind: terminal
"#;

const CTL_TITLE: &str = "title \u{1b}[31mred \u{1b}[0m \u{1}\u{1f} x \u{7f}";
const CTL_PROJECT: &str = "proj \u{1b}[31mname";

/// What the stored `stdout_tail` must be, built char by char (not by running
/// the code under test). Invalid `ff fe` is already U+FFFD each at ingest,
/// and the event tail trims the final newline.
fn expected_ctl_tail() -> String {
    let mut s = String::from("S\u{1b}[31mred\u{1b}[0m|");
    for c in 0u32..=0x1f {
        s.push(char::from_u32(c).unwrap());
    }
    s.push_str("|\u{7f}|\u{fffd}\u{fffd}|é🦀E");
    s
}

/// `choco` with `--base-url`, bounded, keeping raw stdout/stderr bytes.
async fn run_choco_raw(base_url: &str, args: &[&str]) -> std::process::Output {
    tokio::time::timeout(
        LOAD_ALLOWANCE * 2,
        Command::new(env!("CARGO_BIN_EXE_choco"))
            .arg("--base-url")
            .arg(base_url)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap_or_else(|_| panic!("`choco {args:?}` was still running"))
    .expect("failed to spawn choco")
}

/// Runs `choco --json <args>`, expecting exit 0 and one strict JSON value.
async fn json_cmd(base_url: &str, label: &str, args: &[&str]) -> Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let out = run_choco_raw(base_url, &full).await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "{label}: stderr {}",
        String::from_utf8_lossy(&out.stderr)
    );
    support::json_stdout(label, &out)
}

struct CtlFixture {
    daemon: Daemon,
    ctl_id: String,
    plain_id: String,
    project_ctl_id: String,
}

/// A daemon with a closed control-byte task, a closed ordinary task, an
/// ordinary project (holding both tasks) and an empty control-byte project.
async fn ctl_fixture() -> CtlFixture {
    let home = TempHome::new();
    let wf = home.write_workflow("ctl-bytes", CTL_WF);
    let wf = wf.to_str().unwrap().to_string();
    let daemon = Daemon::spawn(home).await;
    let base = daemon.base_url.clone();
    let proj = json_cmd(&base, "project create", &["project", "create", "demo"]).await;
    let proj_id = proj["id"].as_str().unwrap().to_string();
    let create = |title: &'static str| {
        let base = base.clone();
        let wf = wf.clone();
        let proj_id = proj_id.clone();
        async move {
            let t = json_cmd(
                &base,
                "task create",
                &[
                    "task",
                    "create",
                    "--project",
                    &proj_id,
                    "--workflow",
                    &wf,
                    "--title",
                    title,
                    "--prompt",
                    "p",
                ],
            )
            .await;
            assert_eq!(t["title"], title, "task create echoes the exact title");
            t["id"].as_str().unwrap().to_string()
        }
    };
    let ctl_id = create(CTL_TITLE).await;
    let plain_id = create("ordinary plain").await;
    let pc = json_cmd(
        &base,
        "project create (control name)",
        &["project", "create", CTL_PROJECT],
    )
    .await;
    assert_eq!(pc["name"], CTL_PROJECT);
    // Polled over the daemon's own API: the CLI output is what the tests
    // assert on, so it must not also be what they wait on.
    for id in [&ctl_id, &plain_id] {
        wait_until("the fixture task to close", || async {
            let v: Value = reqwest::get(format!("{base}/tasks/{id}"))
                .await
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;
            if v["status"] == "closed" {
                Ok(())
            } else {
                Err(format!("status {}", v["status"]))
            }
        })
        .await;
    }
    CtlFixture {
        daemon,
        ctl_id,
        plain_id,
        project_ctl_id: pc["id"].as_str().unwrap().to_string(),
    }
}

fn shell_output_event(events: &[Value]) -> &Value {
    events
        .iter()
        .find(|e| e["event_type"] == "shell_output")
        .unwrap_or_else(|| panic!("no shell_output event in {events:?}"))
}

#[tokio::test]
async fn json_output_with_stored_control_bytes_is_strict_json_on_every_path() {
    let f = ctl_fixture().await;
    let base = f.daemon.base_url.clone();

    // events: the payload text, in full, on the shell_output event of stage `emit`.
    let page = json_cmd(&base, "task events", &["task", "events", &f.ctl_id]).await;
    let events = page["events"].as_array().unwrap();
    let ev = shell_output_event(events);
    assert_eq!(ev["payload"]["stage"], "emit");
    assert_eq!(ev["task_id"], f.ctl_id.as_str());
    assert_eq!(ev["payload"]["stdout_tail"], expected_ctl_tail());

    // status: the title, on the exact id.
    let detail = json_cmd(&base, "task status", &["task", "status", &f.ctl_id]).await;
    assert_eq!(detail["id"], f.ctl_id.as_str());
    assert_eq!(detail["title"], CTL_TITLE);

    // list and search: a mixed set, the control row found by its id, the
    // ordinary row present in `list` and absent from the search.
    let list = json_cmd(&base, "task list", &["task", "list"]).await;
    let row = |v: &Value, id: &str| {
        v.as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
    };
    assert_eq!(row(&list, &f.ctl_id).unwrap()["title"], CTL_TITLE);
    assert!(row(&list, &f.plain_id).is_some());
    let found = json_cmd(
        &base,
        "task list --search",
        &["task", "list", "--search", "title"],
    )
    .await;
    assert_eq!(row(&found, &f.ctl_id).unwrap()["title"], CTL_TITLE);
    assert!(row(&found, &f.plain_id).is_none(), "{found}");

    // projects: the control-byte name, beside an ordinary project.
    let projects = json_cmd(&base, "project list", &["project", "list"]).await;
    let p = row(&projects, &f.project_ctl_id).unwrap();
    assert_eq!(p["name"], CTL_PROJECT);
    assert!(
        projects
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "demo")
    );
}

#[tokio::test]
async fn paging_events_one_at_a_time_keeps_every_control_byte_intact() {
    let f = ctl_fixture().await;
    let base = f.daemon.base_url.clone();
    // The task is closed, so no event can arrive while paging. The snapshot
    // comes straight from the daemon's API, not through `choco`.
    let snapshot: Value = reqwest::get(format!("{base}/tasks/{}/events", f.ctl_id))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        snapshot
            .get("next_token")
            .expect("snapshot must carry next_token (null when final)")
            .is_null(),
        "snapshot must be the whole log: {snapshot}"
    );
    let want = snapshot["events"].as_array().unwrap().clone();

    let mut got: Vec<Value> = Vec::new();
    let mut seen_tokens = std::collections::HashSet::new();
    let mut after: Option<String> = None;
    let mut shell_page_had_token = false;
    for _ in 0..=want.len() {
        let mut args = vec!["task", "events", &f.ctl_id, "--limit", "1"];
        if let Some(t) = &after {
            args.extend_from_slice(&["--after", t]);
        }
        let page = json_cmd(&base, "task events --limit 1", &args).await;
        let events = page["events"].as_array().unwrap();
        assert_eq!(events.len(), 1, "{page}");
        let token = page
            .get("next_token")
            .unwrap_or_else(|| panic!("task events --limit 1: next_token is missing: {page}"));
        if events[0]["event_type"] == "shell_output" {
            shell_page_had_token = !token.is_null();
        }
        got.extend(events.iter().cloned());
        match token {
            Value::Null => {
                after = None;
                break;
            }
            Value::String(t) => {
                assert!(!t.is_empty(), "{page}");
                assert!(seen_tokens.insert(t.clone()), "repeated token {t}");
                after = Some(t.clone());
            }
            other => panic!("next_token has the wrong type: {other}"),
        }
    }
    assert!(after.is_none(), "paging did not end with a null token");
    assert!(
        shell_page_had_token,
        "the control-byte page must be a non-final page"
    );
    assert_eq!(got, want, "paged events differ from the snapshot");
    assert_eq!(
        shell_output_event(&got)["payload"]["stdout_tail"],
        expected_ctl_tail()
    );
}

/// A shell stage held by a sentinel file, so the test sees the task open
/// before it lets it close.
fn held_ctl_wf(sentinel: &std::path::Path) -> String {
    format!(
        r#"
name: heldctl
stages:
  run:
    kind: shell
    command: "n=0; until [ -e '{}' ] || [ $n -ge 600 ]; do sleep 0.1; n=$((n+1)); done"
    on: {{ done: finished }}
  finished:
    kind: terminal
"#,
        sentinel.display()
    )
}

#[tokio::test]
async fn status_watch_emits_one_strict_json_line_per_change_with_control_bytes() {
    // Already closed: one line.
    let f = ctl_fixture().await;
    let out = run_choco_raw(
        &f.daemon.base_url,
        &[
            "--json",
            "task",
            "status",
            &f.ctl_id,
            "--until",
            "closed",
            "--interval",
            "1s",
            "--timeout",
            &timeout_arg(),
        ],
    )
    .await;
    assert_eq!(out.status.code(), Some(0));
    let lines = support::parse_ndjson("task status --until closed", &out.stdout);
    assert!(lines.iter().all(|l| l["title"] == CTL_TITLE));
    assert_eq!(lines.last().unwrap()["status"], "closed");

    // Changing: the first line is read before the stage is released, so
    // both the initial and the closed state are frames.
    let dir = TempHome::new();
    let sentinel = dir.0.join("go");
    let (d, id) = {
        let home = TempHome::new();
        let wf = home.write_workflow("heldctl", &held_ctl_wf(&sentinel));
        let daemon = Daemon::spawn(home).await;
        let base = daemon.base_url.clone();
        let proj = json_cmd(&base, "project create", &["project", "create", "demo"]).await;
        let t = json_cmd(
            &base,
            "task create",
            &[
                "task",
                "create",
                "--project",
                proj["id"].as_str().unwrap(),
                "--workflow",
                wf.to_str().unwrap(),
                "--title",
                CTL_TITLE,
                "--prompt",
                "p",
            ],
        )
        .await;
        (daemon, t["id"].as_str().unwrap().to_string())
    };
    let timeout = timeout_arg();
    let mut child = spawn_watcher(
        &d.base_url,
        &id,
        &[
            "--json",
            "--until",
            "closed",
            "--interval",
            "1s",
            "--timeout",
            &timeout,
        ],
    );
    let mut rd = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut raw = Vec::new();
    tokio::time::timeout(LOAD_ALLOWANCE, rd.read_until(b'\n', &mut raw))
        .await
        .expect("no first watch line")
        .unwrap();
    let first = support::parse_ndjson("task status --until closed (first line)", &raw);
    assert_eq!(first[0]["status"], "open", "{first:?}");
    std::fs::write(&sentinel, "").unwrap();
    tokio::time::timeout(LOAD_ALLOWANCE, rd.read_to_end(&mut raw))
        .await
        .expect("the watcher did not finish")
        .unwrap();
    let (code, stderr) = finish_watcher(child).await;
    assert_eq!(code, Some(0), "stderr: {stderr}");
    let lines = support::parse_ndjson("task status --until closed (changing)", &raw);
    assert!(lines.len() >= 2, "{lines:?}");
    assert!(lines.iter().all(|l| l["title"] == CTL_TITLE));
    assert_eq!(lines[0]["status"], "open");
    assert_eq!(lines.last().unwrap()["status"], "closed");
}

#[tokio::test]
async fn json_runtime_error_has_empty_stdout_and_exit_1() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let out = run_choco_raw(&daemon.base_url, &["--json", "task", "status", "nope"]).await;
    // choco's own exit status, not the status of a pipeline after it.
    assert_eq!(out.status.code(), Some(1));
    support::assert_empty_stdout("task status nope", &out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("error: "), "{err}");
    assert!(err.contains("nope"), "{err}");
}

// ---------------------------------------------------------------------------
// Every command with a response body prints exactly one strict JSON value
// under `--json` (#361, owner's review round). Each test runs the real CLI on
// one task or project and the daemon's own API on an identical twin, then
// compares the decoded fields. The twin is needed because these calls change
// state, so asking the API again about the same task would answer differently.
// ---------------------------------------------------------------------------

/// POSTs to the daemon directly and returns the decoded body of its 202/200.
async fn api_post(base: &str, path: &str, body: Option<Value>) -> Value {
    let client = reqwest::Client::new();
    let req = client.post(format!("{base}{path}"));
    let req = match body {
        Some(b) => req.json(&b),
        None => req,
    };
    let resp = req.send().await.expect("daemon API call failed");
    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert!(status.is_success(), "POST {path}: {status} {text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("POST {path}: not JSON ({e}): {text}"))
}

/// Creates `count` tasks of `wf` in one fresh project; returns their ids.
async fn make_twin_tasks(base: &str, wf: &str, count: usize) -> Vec<String> {
    let proj = json_cmd(base, "project create", &["project", "create", "demo"]).await;
    let proj_id = proj["id"].as_str().unwrap().to_string();
    let mut ids = Vec::new();
    for n in 0..count {
        let title = format!("twin {n}");
        let t = json_cmd(
            base,
            "task create",
            &[
                "task",
                "create",
                "--project",
                &proj_id,
                "--workflow",
                wf,
                "--title",
                &title,
                "--prompt",
                "p",
            ],
        )
        .await;
        ids.push(t["id"].as_str().unwrap().to_string());
    }
    ids
}

/// Waits (over the daemon's API, not the CLI under test) for the task to
/// reach `status`.
async fn wait_for_status(base: &str, id: &str, status: &str) {
    wait_until(&format!("task {id} to be {status}"), || async {
        let v: Value = reqwest::get(format!("{base}/tasks/{id}"))
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        if v["status"] == status {
            Ok(())
        } else {
            Err(format!("status {}", v["status"]))
        }
    })
    .await;
}

#[tokio::test]
async fn task_pause_and_resume_print_the_daemons_answer_as_strict_json() {
    let home = TempHome::new();
    let wf = home.write_workflow("gatewf", GATE_WF);
    let daemon = Daemon::spawn(home).await;
    let base = daemon.base_url.clone();
    let ids = make_twin_tasks(&base, wf.to_str().unwrap(), 2).await;
    let (cli, api) = (&ids[0], &ids[1]);

    // A gate holds no running work, so both pauses land at once and the
    // two answers must be identical.
    for (flag, mode) in [(None, "graceful"), (Some("--now"), "now")] {
        let mut args = vec!["task", "pause", cli.as_str()];
        args.extend(flag);
        let label = format!("task pause {}", flag.unwrap_or(""));
        let got = json_cmd(&base, label.trim(), &args).await;
        let want = api_post(
            &base,
            &format!("/tasks/{api}/pause"),
            Some(serde_json::json!({ "now": flag.is_some() })),
        )
        .await;
        assert_eq!(want["mode"], mode, "daemon answer: {want}");
        assert_eq!(want["status"], "paused", "daemon answer: {want}");
        assert_eq!(got, want, "{label}: CLI JSON differs from the daemon's");

        let got = json_cmd(&base, "task resume", &["task", "resume", cli]).await;
        let want = api_post(&base, &format!("/tasks/{api}/resume"), None).await;
        assert_eq!(want["stage"], "wait", "daemon answer: {want}");
        assert_eq!(got, want, "task resume: CLI JSON differs from the daemon's");
    }
}

#[tokio::test]
async fn task_retry_prints_the_daemons_answer_as_strict_json() {
    let home = TempHome::new();
    // Always fails, so both twins get stuck and stay retryable.
    let wf = home.write_workflow(
        "failwf",
        r#"
name: failwf
stages:
  run:
    kind: shell
    command: "false"
    on: { done: finished }
  finished:
    kind: terminal
"#,
    );
    let daemon = Daemon::spawn(home).await;
    let base = daemon.base_url.clone();
    let ids = make_twin_tasks(&base, wf.to_str().unwrap(), 2).await;
    for id in &ids {
        wait_for_status(&base, id, "stuck").await;
    }
    let got = json_cmd(&base, "task retry", &["task", "retry", &ids[0]]).await;
    let want = api_post(
        &base,
        &format!("/tasks/{}/retry", ids[1]),
        Some(serde_json::json!({ "mode": "auto" })),
    )
    .await;
    assert_eq!(want["stage"], "run", "daemon answer: {want}");
    assert_eq!(want["resumed"], false, "daemon answer: {want}");
    assert_eq!(got, want, "task retry: CLI JSON differs from the daemon's");
}

/// The files in `answer[key]`, as paths relative to `answer["dir"]`.
fn rel_files(answer: &Value, key: &str) -> Vec<String> {
    let dir = answer["dir"].as_str().unwrap();
    answer[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} is not an array: {answer}"))
        .iter()
        .map(|f| {
            let f = f.as_str().unwrap();
            f.strip_prefix(dir)
                .unwrap_or_else(|| panic!("{f} is not under {dir}"))
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn project_init_workflows_prints_the_daemons_answer_as_strict_json() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let base = daemon.base_url.clone();
    let (repo_cli, repo_api) = (TempRepoDir::new(), TempRepoDir::new());
    let mut ids = Vec::new();
    for (name, repo) in [("a", &repo_cli), ("b", &repo_api)] {
        let p = json_cmd(
            &base,
            "project create",
            &[
                "project",
                "create",
                name,
                "--repo",
                repo.0.to_str().unwrap(),
            ],
        )
        .await;
        ids.push(p["id"].as_str().unwrap().to_string());
    }

    let got = json_cmd(
        &base,
        "project init-workflows",
        &["project", "init-workflows", &ids[0]],
    )
    .await;
    let want = api_post(&base, &format!("/projects/{}/init-workflows", ids[1]), None).await;
    // The two projects live in different repos, so the directory and every
    // path under it differ; compare the paths relative to their directory.
    assert_ne!(got["dir"], want["dir"], "{got} vs {want}");
    assert!(
        got["dir"]
            .as_str()
            .unwrap()
            .ends_with(".chocofactory/workflows")
    );
    assert_eq!(rel_files(&got, "created"), rel_files(&want, "created"));
    assert_eq!(rel_files(&got, "existing"), rel_files(&want, "existing"));
    assert!(
        got["created"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f.as_str().is_some_and(|f| f.contains("coding-task.yaml"))),
        "the answer must list what it created: {got}"
    );

    // Run again: everything is now `existing`, and the daemon says the same.
    let got = json_cmd(
        &base,
        "project init-workflows (again)",
        &["project", "init-workflows", &ids[0]],
    )
    .await;
    let want = api_post(&base, &format!("/projects/{}/init-workflows", ids[1]), None).await;
    assert_eq!(rel_files(&got, "created"), rel_files(&want, "created"));
    assert_eq!(rel_files(&got, "existing"), rel_files(&want, "existing"));
    assert!(got["created"].as_array().unwrap().is_empty(), "{got}");
    assert!(!got["existing"].as_array().unwrap().is_empty(), "{got}");
}

/// `task send` and `task cancel` have no result, so under `--json` they print
/// nothing at all: not on stdout and not on stderr. (Server actions and
/// `update` are different: they move their messages to stderr.)
#[tokio::test]
async fn task_cancel_prints_nothing_anywhere_under_json() {
    let home = TempHome::new();
    let wf = home.write_workflow("gatewf", GATE_WF);
    let daemon = Daemon::spawn(home).await;
    let base = daemon.base_url.clone();
    let ids = make_twin_tasks(&base, wf.to_str().unwrap(), 3).await;

    let cases: [(&str, Vec<&str>); 2] = [
        ("task cancel", vec!["--json", "task", "cancel", &ids[1]]),
        (
            "task cancel --keep",
            vec!["--json", "task", "cancel", &ids[2], "--keep"],
        ),
    ];
    for (label, args) in cases {
        let out = run_choco_raw(&base, &args).await;
        assert_eq!(
            out.status.code(),
            Some(0),
            "{label}: stderr {}",
            String::from_utf8_lossy(&out.stderr)
        );
        support::assert_empty_stdout(label, &out);
        assert!(
            out.stderr.is_empty(),
            "{label}: stderr must be empty, got {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// For each answer the daemon can give a send, what `task send` says in
/// human and `--json` form. The client's reading of the body is the real one.
#[tokio::test]
async fn task_send_prints_what_the_daemon_says_it_did() {
    const ID: &str = "aaaaaaaa-0000-0000-0000-000000000001";
    let server = FxServer::start(vec![FxTask::new(ID, "p", "open")], vec![]).await;
    let sent = |action: &str, held: bool| {
        let mut body = fx_sent();
        body["action"] = action.into();
        body["held"] = held.into();
        body
    };
    let failed = |recorded: Value| serde_json::json!({"error": "boom", "recorded": recorded});
    let resume = format!("choco task resume {ID}");
    let status = format!("choco task status {ID}");

    // An accepted send: the words it must print and must not.
    let accepted: [(Value, &[&str], &[&str]); 4] = [
        (
            sent("recorded", false),
            &["Message recorded for subsequent turns; task state unchanged."],
            &["Gate", "chat", "resume"],
        ),
        (
            sent("gate_answer", true),
            &[
                "Gate answer recorded and retained as context",
                "held",
                &resume,
            ],
            &["unchanged", "chat"],
        ),
        (
            sent("gate_answer", false),
            &["Gate answer recorded and retained as context", &status],
            &["unchanged", "held", "resume"],
        ),
        (
            sent("chat_handoff", false),
            &["recorded and handed to the chat session", "no receipt"],
            &["unchanged", "Gate", "delivered"],
        ),
    ];
    for (body, says, never) in accepted {
        server.set(|s| s.send_reply = Some((202, body.clone())));
        let args = ["task", "send", ID, "--text", "go"];
        let human = run_choco(&server.base_url, &args).await;
        assert_eq!(human.code, Some(0), "{body}: {}", human.stderr);
        for words in says {
            assert!(human.stdout.contains(words), "{body}: {}", human.stdout);
        }
        for words in never {
            assert!(!human.stdout.contains(words), "{body}: {}", human.stdout);
        }
        let json = run_choco_json(&server.base_url, &args).await;
        assert_eq!(json.json(), body, "--json is the daemon's own answer");
    }

    // A failure: nothing on stdout, and stderr states what was committed.
    let refused: [(u16, Value, &[&str]); 5] = [
        (
            500,
            failed(sent("gate_answer", false)),
            &[
                "message m-1 was recorded",
                "the gate answer was applied",
                "boom",
                "Don't send the answer again",
                &status,
            ],
        ),
        (
            409,
            failed(sent("recorded", false)),
            &[
                "message m-1 was recorded",
                "the chat handoff failed: boom",
                "unconfirmed",
                "records a second copy and doesn't repair delivery",
            ],
        ),
        (
            409,
            failed(serde_json::json!({"action": "recorded"})),
            &[
                "boom",
                "its record could not be read",
                "before sending again",
            ],
        ),
        (
            202,
            serde_json::json!({"action": "recorded"}),
            &["accepted the send, but its answer could not be read"],
        ),
        (409, serde_json::json!({"error": "boom"}), &["boom"]),
    ];
    for (code, body, says) in refused {
        server.set(|s| s.send_reply = Some((code, body.clone())));
        let out = run_choco(&server.base_url, &["task", "send", ID, "--text", "go"]).await;
        assert_ne!(out.code, Some(0), "{body}");
        assert_eq!(out.stdout, "", "{body}");
        for words in says {
            assert!(out.stderr.contains(words), "{body}: {}", out.stderr);
        }
        // A bare refusal committed nothing and must not say it did.
        if body.get("recorded").is_none() && code != 202 {
            assert!(!out.stderr.contains("recorded"), "{}", out.stderr);
        }
    }
}

/// A send result as the daemon answers it.
fn fx_sent() -> serde_json::Value {
    serde_json::json!({"action": "recorded", "message_id": "m-1",
        "recorded_at": "2026-01-01T10:00:00Z", "held": false})
}

// ---- Short task ids (#378) ----
//
// A recorded-target fake daemon: `GET /tasks` serves a fixed, deliberately
// mixed list; every target route answers from its own stored task, never
// from the id in the request, and every request and effect is recorded, so
// a test can tell which task a command reached.

use axum::body::Body;
use axum::http::{HeaderValue, Request, Response, StatusCode};

/// Two tasks sharing the 8-byte prefix `8347d1b2`, in different projects and
/// states, and an unrelated one.
const ID_A: &str = "8347d1b2-fa0f-4474-9c3f-36e6a6904331";
const ID_B: &str = "8347d1b2-beef-4474-9c3f-36e6a6904332";
const ID_C: &str = "9a47d1b2-fa0f-4474-9c3f-36e6a6904333";
/// Shares only seven bytes (`8347d1b`) with A and B.
const ID_NEAR: &str = "8347d1b3-fa0f-4474-9c3f-36e6a6904334";

const LIST_SENTINEL: &str = "sentinel: the task list is unavailable (test-injected)";
const REFUSAL_SENTINEL: &str = "sentinel refusal: this task cannot do that now (test-injected)";

#[derive(Clone)]
struct FxTask {
    id: String,
    project: &'static str,
    status: &'static str,
    title: String,
}

impl FxTask {
    fn new(id: &str, project: &'static str, status: &'static str) -> Self {
        FxTask {
            id: id.to_string(),
            project,
            status,
            title: format!("title of {id}"),
        }
    }

    fn stage(&self) -> String {
        format!("stage-of-{}", self.id)
    }

    /// The task row alone, as `PATCH /tasks/{id}` returns it.
    fn row(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "project_id": self.project,
            "workflow_def": "wf",
            "title": self.title,
            "status": self.status,
            "config": {},
            "worktree_repo": null,
            "worktree_project": null,
            "stuck_reason": null,
            "paused_at": null,
            "kept_work": false,
            "workflow_path": null,
            "workflow_sha256": null,
            "base_ref": null,
            "base_commit": null,
            "closes": [],
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        })
    }

    /// The row as `GET /tasks` lists it.
    fn summary(&self) -> Value {
        let mut row = self.row();
        row["current_stage"] = self.stage().into();
        row["stage_entered_at"] = Value::Null;
        row["loop_counters"] = serde_json::json!({});
        row["reviews"] = serde_json::json!([]);
        row
    }

    /// What `GET /tasks/{id}` serves; `status` is passed in because a watch
    /// test changes it while the task runs.
    fn detail(&self, status: &str) -> Value {
        serde_json::json!({
            "id": self.id,
            "project_id": self.project,
            "title": self.title,
            "status": status,
            "stuck_reason": null,
            "workflow_state": { "current_stage": self.stage() },
            "stage_trail": [],
        })
    }
}

fn fx_event(id: &str, task_id: &str, text: &str) -> Value {
    serde_json::json!({
        "id": id,
        "task_id": task_id,
        "session_id": null,
        "event_type": "human_message",
        "payload": { "text": text },
        "created_at": "2026-01-02T03:04:05Z",
    })
}

#[derive(Clone)]
enum FxList {
    /// The whole stored list.
    All,
    /// A 500 with `{"error": LIST_SENTINEL}`.
    Api,
    /// A 200 with this exact body.
    Body(String),
    /// Record the request, then never answer.
    Hold,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FxReq {
    method: String,
    target: String,
    body: String,
}

struct FxInner {
    tasks: Vec<FxTask>,
    events: Vec<Value>,
    list: FxList,
    /// Every mutation answers 409 `REFUSAL_SENTINEL`.
    refuse: bool,
    /// Task detail reads `closed` instead of `open` once set.
    released: bool,
    /// Status the detail reports until `released`; `None` uses the stored one.
    held_status: Option<&'static str>,
    /// What `task send` is answered, when not the plain `202`.
    send_reply: Option<(u16, Value)>,
    /// Exact target paths that answer 409 with this message.
    target_errors: Vec<(String, String)>,
    requests: Vec<FxReq>,
    /// `(task id, verb)` for each mutation that was accepted.
    effects: Vec<(String, String)>,
    /// Set when a held list request's handler was dropped (client went away).
    hold_dropped: bool,
}

struct FxServer {
    base_url: String,
    inner: std::sync::Arc<std::sync::Mutex<FxInner>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for FxServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Flags the shared state when the request handler holding a list response
/// is dropped, i.e. when hyper noticed the client was gone.
struct HoldGuard(std::sync::Arc<std::sync::Mutex<FxInner>>);

impl Drop for HoldGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap().hold_dropped = true;
    }
}

fn fx_response(status: u16, body: Option<&Value>) -> Response<Body> {
    let mut resp = Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header(
            "x-chocofactory-version",
            chocofactory_core::version::VERSION,
        );
    let body = match body {
        Some(v) => {
            resp = resp.header("content-type", HeaderValue::from_static("application/json"));
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    resp.body(body).unwrap()
}

fn fx_error(status: u16, message: &str) -> Response<Body> {
    fx_response(status, Some(&serde_json::json!({ "error": message })))
}

async fn fx_handle(
    inner: std::sync::Arc<std::sync::Mutex<FxInner>>,
    req: Request<Body>,
) -> Response<Body> {
    let method = req.method().to_string();
    let target = req
        .uri()
        .path_and_query()
        .map(|p| p.to_string())
        .unwrap_or_default();
    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    let resp = fx_dispatch(&inner, method, target, body);
    if resp.headers().contains_key("x-fx-hold") {
        // The held list request: never answered. The guard records when
        // hyper drops this handler because the client went away.
        let _held = HoldGuard(inner.clone());
        std::future::pending::<()>().await;
    }
    resp
}

/// The synchronous part of the fake daemon; a response carrying `x-fx-hold`
/// means "hold this request open without answering".
fn fx_dispatch(
    inner: &std::sync::Arc<std::sync::Mutex<FxInner>>,
    method: String,
    target: String,
    body: String,
) -> Response<Body> {
    let path = target.split('?').next().unwrap().to_string();
    let query = target.split_once('?').map(|(_, q)| q.to_string());

    let mut guard = inner.lock().unwrap();
    guard.requests.push(FxReq {
        method: method.clone(),
        target: target.clone(),
        body: body.clone(),
    });

    if method == "GET" && path == "/tasks" {
        // A prefix lookup must ask for the whole list: any filter, limit or
        // order would hide rows from it.
        if query.is_some() {
            return fx_error(400, "the list must be requested without any query");
        }
        return match guard.list.clone() {
            FxList::All => {
                let rows: Vec<Value> = guard.tasks.iter().map(FxTask::summary).collect();
                fx_response(200, Some(&Value::Array(rows)))
            }
            FxList::Api => fx_error(500, LIST_SENTINEL),
            FxList::Body(text) => Response::builder()
                .status(200)
                .header(
                    "x-chocofactory-version",
                    chocofactory_core::version::VERSION,
                )
                .header("content-type", "application/json")
                .body(Body::from(text))
                .unwrap(),
            FxList::Hold => Response::builder()
                .header("x-fx-hold", "1")
                .body(Body::empty())
                .unwrap(),
        };
    }

    let Some(rest) = path.strip_prefix("/tasks/") else {
        return fx_error(404, "no such route");
    };
    let (id, verb) = match rest.split_once('/') {
        Some((id, verb)) => (id, verb),
        None => (rest, ""),
    };
    if let Some((_, message)) = guard.target_errors.iter().find(|(p, _)| *p == path) {
        return fx_error(409, message);
    }
    let Some(task) = guard.tasks.iter().find(|t| t.id == id).cloned() else {
        return fx_error(404, &format!("no such task '{id}'"));
    };
    let json_body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);

    match (method.as_str(), verb) {
        ("GET", "") => {
            let status = match (guard.released, guard.held_status) {
                (false, Some(held)) => held,
                _ if guard.released => "closed",
                _ => task.status,
            };
            fx_response(200, Some(&task.detail(status)))
        }
        ("GET", "events") => {
            let all: Vec<Value> = guard
                .events
                .iter()
                .filter(|e| e["task_id"] == task.id.as_str())
                .cloned()
                .collect();
            let q = query.unwrap_or_default();
            let param = |name: &str| {
                q.split('&')
                    .find_map(|kv| kv.strip_prefix(&format!("{name}=")))
                    .map(str::to_string)
            };
            let start = param("after")
                .map(|t| t.strip_prefix("tok-").unwrap().parse::<usize>().unwrap())
                .unwrap_or(0);
            let limit = param("limit")
                .map(|l| l.parse::<usize>().unwrap())
                .unwrap_or(100);
            let end = (start + limit).min(all.len());
            let next = (end < all.len()).then(|| format!("tok-{end}"));
            fx_response(
                200,
                Some(&serde_json::json!({ "events": all[start..end], "next_token": next })),
            )
        }
        ("POST" | "PATCH", verb)
            if matches!(
                verb,
                "messages" | "cancel" | "retry" | "pause" | "resume" | ""
            ) =>
        {
            if guard.refuse {
                return fx_error(409, REFUSAL_SENTINEL);
            }
            let verb = if verb.is_empty() { "config" } else { verb };
            guard.effects.push((task.id.clone(), verb.to_string()));
            match verb {
                "messages" => match &guard.send_reply {
                    Some((status, body)) => fx_response(*status, Some(body)),
                    None => fx_response(202, Some(&fx_sent())),
                },
                "cancel" => fx_response(202, None),
                "retry" => fx_response(
                    202,
                    Some(&serde_json::json!({
                        "stage": task.stage(),
                        "resumed": json_body["mode"] == "resume",
                        "adapter_session_id": null,
                        "fresh_reason": null,
                    })),
                ),
                "pause" => fx_response(
                    202,
                    Some(&serde_json::json!({
                        "status": "pausing",
                        "mode": if json_body["now"] == true { "now" } else { "graceful" },
                        "stage": task.stage(),
                        "running": 1,
                        "stop_failures": [],
                    })),
                ),
                "resume" => fx_response(
                    202,
                    Some(&serde_json::json!({
                        "stage": task.stage(),
                        "started": [task.stage()],
                        "resumed": [],
                    })),
                ),
                _ => {
                    let mut row = task.row();
                    row["config"] = json_body["config"].clone();
                    fx_response(200, Some(&row))
                }
            }
        }
        _ => fx_error(404, "no such route"),
    }
}

impl FxServer {
    async fn start(tasks: Vec<FxTask>, events: Vec<Value>) -> FxServer {
        let inner = std::sync::Arc::new(std::sync::Mutex::new(FxInner {
            tasks,
            events,
            list: FxList::All,
            refuse: false,
            released: false,
            held_status: None,
            send_reply: None,
            target_errors: Vec::new(),
            requests: Vec::new(),
            effects: Vec::new(),
            hold_dropped: false,
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let shared = inner.clone();
        let app = axum::Router::new().fallback(move |req: Request<Body>| {
            let shared = shared.clone();
            async move { fx_handle(shared, req).await }
        });
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        FxServer {
            base_url,
            inner,
            handle,
        }
    }

    fn set(&self, f: impl FnOnce(&mut FxInner)) {
        f(&mut self.inner.lock().unwrap());
    }

    /// Requests recorded since the last call, as `"METHOD target"`.
    fn take_requests(&self) -> Vec<FxReq> {
        std::mem::take(&mut self.inner.lock().unwrap().requests)
    }

    fn lines(reqs: &[FxReq]) -> Vec<String> {
        reqs.iter()
            .map(|r| format!("{} {}", r.method, r.target))
            .collect()
    }

    fn effects(&self) -> Vec<(String, String)> {
        self.inner.lock().unwrap().effects.clone()
    }
}

/// Eight tasks with distinct 8-byte prefixes and distinct states, projects,
/// titles and events, plus the A/B/NEAR/C set; the selected task of each
/// lookup has unrelated rows on both sides of it in the list.
fn fx_mixed_tasks() -> Vec<FxTask> {
    vec![
        FxTask::new(ID_C, "p3", "open"),
        FxTask::new("0aaaaaa1-1111-4222-8333-000000000001", "p1", "open"),
        FxTask::new("0aaaaaa2-1111-4222-8333-000000000002", "p1", "pausing"),
        FxTask::new("0aaaaaa3-1111-4222-8333-000000000003", "p2", "paused"),
        FxTask::new(ID_A, "p1", "open"),
        FxTask::new("0aaaaaa4-1111-4222-8333-000000000004", "p2", "stuck"),
        FxTask::new("0aaaaaa5-1111-4222-8333-000000000005", "p1", "closed"),
        FxTask::new(ID_B, "p2", "closed"),
        FxTask::new("0aaaaaa6-1111-4222-8333-000000000006", "p3", "cancelled"),
        FxTask::new(ID_NEAR, "p3", "open"),
    ]
}

fn fx_events_for(tasks: &[FxTask]) -> Vec<Value> {
    tasks
        .iter()
        .flat_map(|t| {
            [
                fx_event(
                    &format!("ev1-{}", t.id),
                    &t.id,
                    &format!("first of {}", t.id),
                ),
                fx_event(
                    &format!("ev2-{}", t.id),
                    &t.id,
                    &format!("second of {}", t.id),
                ),
            ]
        })
        .collect()
}

async fn fx_start_mixed() -> FxServer {
    let tasks = fx_mixed_tasks();
    let events = fx_events_for(&tasks);
    FxServer::start(tasks, events).await
}

fn fx_task(server: &FxServer, id: &str) -> FxTask {
    server
        .inner
        .lock()
        .unwrap()
        .tasks
        .iter()
        .find(|t| t.id == id)
        .unwrap()
        .clone()
}

fn fx_expected_events(server: &FxServer, id: &str) -> Vec<Value> {
    server
        .inner
        .lock()
        .unwrap()
        .events
        .iter()
        .filter(|e| e["task_id"] == id)
        .cloned()
        .collect()
}

/// A unique 8-byte prefix, a longer hyphen-bearing one and a 35-byte one
/// each select the stored task, in every lifecycle state, and `status` and
/// `events` report that task's own record. Each lookup is one unfiltered
/// `GET /tasks` and then one request on the full id.
#[tokio::test]
async fn task_prefix_status_and_events() {
    let server = fx_start_mixed().await;
    let selected: Vec<(String, &str)> = fx_mixed_tasks()
        .into_iter()
        .map(|t| (t.id.clone(), t.status))
        .collect();
    let mut states: Vec<&str> = selected.iter().map(|(_, s)| *s).collect();
    states.sort();
    states.dedup();
    assert_eq!(
        states,
        ["cancelled", "closed", "open", "paused", "pausing", "stuck"],
        "every lifecycle state is looked up"
    );

    for (full, status) in &selected {
        let task = fx_task(&server, full);
        let expected_detail = task.detail(status);
        let expected_events = fx_expected_events(&server, full);
        // B shares its 8 bytes with A, so it is selected by its longer prefix.
        let prefixes: Vec<&str> = if full == ID_B || full == ID_A {
            vec![&full[..13], &full[..35]]
        } else {
            vec![&full[..8], &full[..13], &full[..35]]
        };
        for prefix in prefixes {
            let out = run_choco_json(&server.base_url, &["task", "status", prefix]).await;
            assert_eq!(out.code, Some(0), "{prefix}: {}", out.stderr);
            assert_eq!(out.json(), expected_detail, "status {prefix}");
            assert_eq!(
                FxServer::lines(&server.take_requests()),
                vec!["GET /tasks".to_string(), format!("GET /tasks/{full}")],
                "status {prefix}"
            );

            let out = run_choco_json(&server.base_url, &["task", "events", prefix]).await;
            assert_eq!(out.code, Some(0), "{prefix}: {}", out.stderr);
            assert_eq!(
                out.json(),
                serde_json::json!({ "events": expected_events, "next_token": null }),
                "events {prefix}"
            );
            assert_eq!(
                FxServer::lines(&server.take_requests()),
                vec![
                    "GET /tasks".to_string(),
                    format!("GET /tasks/{full}/events")
                ],
                "events {prefix}"
            );
        }
    }

    // Matching is literal and case-sensitive over ids only: an uppercase
    // form of a real prefix, and a prefix that only a title starts with, are
    // refused without touching a task.
    server.set(|s| {
        s.tasks.push(FxTask {
            title: "feedbeef-title-only".to_string(),
            ..FxTask::new("0aaaaaa7-1111-4222-8333-000000000007", "p1", "open")
        });
        s.tasks.push(FxTask::new(
            "abcdef01-1111-4222-8333-000000000008",
            "p1",
            "open",
        ));
        // Holds `abcdef01` mid-id, so it is no match for that prefix.
        s.tasks.push(FxTask::new(
            "00000000-4222-4333-8333-0000abcdef01",
            "p1",
            "open",
        ));
    });
    let out = run_choco_json(&server.base_url, &["task", "status", "abcdef01"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.json()["id"], "abcdef01-1111-4222-8333-000000000008");
    server.take_requests();
    for refused in ["ABCDEF01", "feedbeef"] {
        let out = run_choco_json(&server.base_url, &["task", "status", refused]).await;
        assert_eq!(out.code, Some(1), "{refused}");
        assert_eq!(out.stderr, format!("error: no such task '{refused}'\n"));
        assert_eq!(out.stdout, "");
        assert_eq!(
            FxServer::lines(&server.take_requests()),
            vec!["GET /tasks".to_string()],
            "{refused}"
        );
    }
}

/// The argument vectors that carry a task id and valid options for each of
/// the eight commands, with `{}` standing for the id.
fn fx_commands() -> Vec<Vec<&'static str>> {
    vec![
        vec!["task", "status", "{}"],
        vec!["task", "status", "{}", "--until", "closed"],
        vec!["task", "events", "{}", "--limit", "1"],
        vec!["task", "send", "{}", "--text", "hello"],
        vec!["task", "cancel", "{}"],
        vec!["task", "retry", "{}"],
        vec!["task", "pause", "{}"],
        vec!["task", "resume", "{}"],
        vec!["task", "reconfigure", "{}", "--role-model", "coder=opus"],
    ]
}

fn fx_fill(template: &[&str], id: &str) -> Vec<String> {
    template
        .iter()
        .map(|a| {
            if *a == "{}" {
                id.to_string()
            } else {
                a.to_string()
            }
        })
        .collect()
}

async fn fx_run(server: &FxServer, args: &[String]) -> ChocoOutput {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_choco_json(&server.base_url, &refs).await
}

/// A prefix that matches several tasks stops every command before any
/// request on a target: it lists every match, sorted, and nothing else.
/// Three sets, so no single filter explains a pass: matches that differ in
/// state only, matches that differ in project only, and both at once.
#[tokio::test]
async fn task_prefix_ambiguity() {
    let mut tasks = fx_mixed_tasks();
    // Larger id first, so sorting is observable.
    tasks.push(FxTask::new(
        "5ee7a000-bbbb-4222-8333-000000000002",
        "p1",
        "closed",
    ));
    tasks.push(FxTask::new(
        "5ee7a000-aaaa-4222-8333-000000000001",
        "p1",
        "open",
    ));
    tasks.push(FxTask::new(
        "c0ffee11-bbbb-4222-8333-000000000004",
        "p2",
        "open",
    ));
    tasks.push(FxTask::new(
        "c0ffee11-aaaa-4222-8333-000000000003",
        "p1",
        "open",
    ));
    // Unrelated tasks that must not be listed: a seven-byte near miss.
    tasks.push(FxTask::new(
        "c0ffee12-aaaa-4222-8333-000000000005",
        "p1",
        "open",
    ));
    let events = fx_events_for(&tasks);
    let server = FxServer::start(tasks, events).await;

    let cases: [(&str, Vec<&str>); 3] = [
        // state differs, project the same
        (
            "5ee7a000",
            vec![
                "5ee7a000-aaaa-4222-8333-000000000001",
                "5ee7a000-bbbb-4222-8333-000000000002",
            ],
        ),
        // project differs, state the same
        (
            "c0ffee11",
            vec![
                "c0ffee11-aaaa-4222-8333-000000000003",
                "c0ffee11-bbbb-4222-8333-000000000004",
            ],
        ),
        // both differ: the reported case
        ("8347d1b2", vec![ID_B, ID_A]),
    ];
    for (prefix, mut expected) in cases {
        expected.sort();
        for template in fx_commands() {
            let args = fx_fill(&template, prefix);
            let out = fx_run(&server, &args).await;
            let why = format!("{args:?}");
            assert_eq!(out.code, Some(1), "{why}: {}", out.stderr);
            assert_eq!(out.stdout, "", "{why}");
            assert_eq!(
                out.stderr,
                format!("error: ambiguous id '{prefix}': {}\n", expected.join(", ")),
                "{why}"
            );
            assert_eq!(
                FxServer::lines(&server.take_requests()),
                vec!["GET /tasks".to_string()],
                "{why}"
            );
        }
    }
    assert_eq!(server.effects(), vec![], "no command reached a task");
}

/// Input too short to be a prefix, or a prefix nothing starts with, is a
/// no-such-task refusal; a seven-byte prefix does not resolve even though
/// exactly one task starts with it.
#[tokio::test]
async fn task_prefix_too_short_and_unknown() {
    let server = fx_start_mixed().await;
    // Exactly one task starts with these seven bytes.
    let seven = &ID_C[..7];
    assert_eq!(
        fx_mixed_tasks()
            .iter()
            .filter(|t| t.id.starts_with(seven))
            .count(),
        1
    );

    for (input, lists) in [(seven, 0), ("", 0), ("deadbeef", 1)] {
        // Mutations as well as reads: a refusal must not fall through to a task.
        for template in [
            vec!["task", "status", "{}"],
            vec!["task", "cancel", "{}"],
            vec!["task", "send", "{}", "--text", "hi"],
        ] {
            let args = fx_fill(&template, input);
            let out = fx_run(&server, &args).await;
            let why = format!("{args:?}");
            assert_eq!(out.code, Some(1), "{why}: {}", out.stderr);
            assert_eq!(out.stdout, "", "{why}");
            assert_eq!(
                out.stderr,
                format!("error: no such task '{input}'\n"),
                "{why}"
            );
            assert_eq!(
                FxServer::lines(&server.take_requests()),
                vec!["GET /tasks".to_string(); lists],
                "{why}"
            );
        }
    }
    assert_eq!(server.effects(), vec![]);

    // An unknown full id goes to its own endpoint, which reports it.
    let unknown = "11111111-2222-4333-8444-555555555555";
    let out = run_choco_json(&server.base_url, &["task", "status", unknown]).await;
    assert_eq!(out.code, Some(1));
    assert_eq!(out.stderr, format!("error: no such task '{unknown}'\n"));
    assert_eq!(
        FxServer::lines(&server.take_requests()),
        vec![format!("GET /tasks/{unknown}")]
    );

    // A missing id is clap's usage error, before any network use.
    let out = run_choco_json(&server.base_url, &["task", "status"]).await;
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("<ID>"), "{}", out.stderr);
    assert_eq!(server.take_requests(), vec![]);
}

/// An id of 36 bytes or more is sent as it is, to its own endpoint: no list
/// request, no UUID validation and no truncation.
#[tokio::test]
async fn task_prefix_full_ids_bypass_list() {
    let server = fx_start_mixed().await;
    server.set(|s| s.list = FxList::Api);

    let task = fx_task(&server, ID_C);
    let out = run_choco_json(&server.base_url, &["task", "status", ID_C]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.json(), task.detail("open"));
    assert_eq!(
        FxServer::lines(&server.take_requests()),
        vec![format!("GET /tasks/{ID_C}")]
    );

    let thirty_six = "z".repeat(36);
    let longer = format!("not-a-uuid-{}", "Z".repeat(40));
    assert_eq!(thirty_six.len(), 36);
    for id in [thirty_six, longer] {
        server.set(|s| {
            s.target_errors
                .push((format!("/tasks/{id}"), format!("distinct error for {id}")));
        });
        let out = run_choco_json(&server.base_url, &["task", "status", &id]).await;
        assert_eq!(out.code, Some(1));
        assert_eq!(out.stderr, format!("error: distinct error for {id}\n"));
        assert_eq!(
            FxServer::lines(&server.take_requests()),
            vec![format!("GET /tasks/{id}")]
        );
    }
}

/// Every id-bearing command reaches the selected task's own endpoint with
/// its flags and body intact, reads follow-up data from the same id, and a
/// daemon refusal after a successful lookup stays a refusal.
#[tokio::test]
async fn task_prefix_routes_all_commands() {
    let server = fx_start_mixed().await;
    let a = fx_task(&server, ID_A);
    // Unique among the set: it spells the A id only up to the second group.
    let prefix = &ID_A[..12];
    assert!(
        fx_mixed_tasks()
            .iter()
            .filter(|t| t.id.starts_with(prefix))
            .count()
            == 1
    );

    struct Route {
        args: Vec<&'static str>,
        requests: Vec<(&'static str, String, &'static str)>,
        stdout: Option<Value>,
        effect: Option<&'static str>,
    }
    let stage = a.stage();
    let cfg = serde_json::json!({ "roles": { "coder": { "model": "opus" } } });
    let mut reconfigured = a.row();
    reconfigured["config"] = cfg.clone();
    let t = |p: &str| format!("/tasks/{ID_A}{p}");
    let routes = vec![
        Route {
            args: vec!["task", "status", "{}"],
            requests: vec![("GET", t(""), "")],
            stdout: Some(a.detail("open")),
            effect: None,
        },
        Route {
            args: vec!["task", "events", "{}", "--limit", "1", "--after", "tok-1"],
            requests: vec![("GET", t("/events?limit=1&after=tok-1"), "")],
            stdout: Some(serde_json::json!({
                "events": [fx_expected_events(&server, ID_A)[1].clone()],
                "next_token": null
            })),
            effect: None,
        },
        Route {
            args: vec![
                "task",
                "send",
                "{}",
                "--text",
                "line one\nline two /approve",
            ],
            requests: vec![(
                "POST",
                t("/messages"),
                r#"{"text":"line one\nline two /approve"}"#,
            )],
            stdout: Some(fx_sent()),
            effect: Some("messages"),
        },
        Route {
            args: vec!["task", "cancel", "{}"],
            requests: vec![("POST", t("/cancel"), r#"{"keep":false}"#)],
            stdout: None,
            effect: Some("cancel"),
        },
        Route {
            args: vec!["task", "cancel", "{}", "--keep"],
            requests: vec![
                ("POST", t("/cancel"), r#"{"keep":true}"#),
                // `--keep` reads the task afterwards to name its worktree.
                ("GET", t(""), ""),
            ],
            stdout: None,
            effect: Some("cancel"),
        },
        Route {
            args: vec!["task", "retry", "{}"],
            requests: vec![("POST", t("/retry"), r#"{"mode":"auto"}"#)],
            stdout: Some(
                serde_json::json!({"stage": stage, "resumed": false, "adapter_session_id": null, "fresh_reason": null, "rewatched": false, "branches": [], "queued": null}),
            ),
            effect: Some("retry"),
        },
        Route {
            args: vec!["task", "retry", "{}", "--fresh"],
            requests: vec![("POST", t("/retry"), r#"{"mode":"fresh"}"#)],
            stdout: Some(
                serde_json::json!({"stage": stage, "resumed": false, "adapter_session_id": null, "fresh_reason": null, "rewatched": false, "branches": [], "queued": null}),
            ),
            effect: Some("retry"),
        },
        Route {
            args: vec!["task", "retry", "{}", "--resume"],
            requests: vec![("POST", t("/retry"), r#"{"mode":"resume"}"#)],
            stdout: Some(
                serde_json::json!({"stage": stage, "resumed": true, "adapter_session_id": null, "fresh_reason": null, "rewatched": false, "branches": [], "queued": null}),
            ),
            effect: Some("retry"),
        },
        Route {
            args: vec!["task", "pause", "{}"],
            requests: vec![("POST", t("/pause"), r#"{"now":false}"#)],
            stdout: Some(
                serde_json::json!({"status": "pausing", "mode": "graceful", "stage": stage, "running": 1, "stop_failures": []}),
            ),
            effect: Some("pause"),
        },
        Route {
            args: vec!["task", "pause", "{}", "--now"],
            requests: vec![("POST", t("/pause"), r#"{"now":true}"#)],
            stdout: Some(
                serde_json::json!({"status": "pausing", "mode": "now", "stage": stage, "running": 1, "stop_failures": []}),
            ),
            effect: Some("pause"),
        },
        Route {
            args: vec!["task", "resume", "{}"],
            requests: vec![("POST", t("/resume"), "")],
            stdout: Some(serde_json::json!({"stage": stage, "started": [stage], "resumed": []})),
            effect: Some("resume"),
        },
        Route {
            args: vec!["task", "reconfigure", "{}", "--role-model", "coder=opus"],
            requests: vec![(
                "PATCH",
                t(""),
                r#"{"config":{"roles":{"coder":{"model":"opus"}}}}"#,
            )],
            stdout: Some(reconfigured),
            effect: Some("config"),
        },
    ];

    for route in &routes {
        let args = fx_fill(&route.args, prefix);
        let why = format!("{args:?}");
        let effects_before = server.effects().len();
        let out = fx_run(&server, &args).await;
        assert_eq!(out.code, Some(0), "{why}: {}", out.stderr);
        match &route.stdout {
            Some(expected) => assert_eq!(&out.json(), expected, "{why}"),
            None => assert_eq!(out.stdout, "", "{why}"),
        }
        let mut expected = vec![FxReq {
            method: "GET".into(),
            target: "/tasks".into(),
            body: String::new(),
        }];
        expected.extend(route.requests.iter().map(|(m, t, b)| FxReq {
            method: m.to_string(),
            target: t.clone(),
            body: b.to_string(),
        }));
        let got = server.take_requests();
        assert_eq!(got, expected, "{why}");
        let effects = server.effects();
        let new_effects = &effects[effects_before..];
        match route.effect {
            Some(verb) => assert_eq!(new_effects, [(ID_A.to_string(), verb.to_string())], "{why}"),
            None => assert_eq!(new_effects, [], "{why}"),
        }
    }
    // Only the selected task ever took a mutation.
    assert!(
        server.effects().iter().all(|(id, _)| id == ID_A),
        "{:?}",
        server.effects()
    );

    // The daemon's own refusal of a lifecycle change still ends the command.
    server.set(|s| {
        s.refuse = true;
        s.effects.clear();
    });
    for template in fx_commands()
        .into_iter()
        .filter(|c| !matches!(c[1], "status" | "events"))
    {
        let args = fx_fill(&template, prefix);
        let why = format!("{args:?}");
        let out = fx_run(&server, &args).await;
        assert_eq!(out.code, Some(1), "{why}");
        assert_eq!(out.stdout, "", "{why}");
        assert_eq!(out.stderr, format!("error: {REFUSAL_SENTINEL}\n"), "{why}");
        server.take_requests();
    }
    assert_eq!(server.effects(), vec![]);
}

/// Real daemon, real state change: reconfigure by an eight-byte prefix
/// changes the intended task only.
#[tokio::test]
async fn task_prefix_reconfigure_changes_only_selected_task() {
    let home = TempHome::new();
    let wf_path = home.write_workflow("two-role", TWO_ROLE_WORKFLOW_YAML);
    let daemon = Daemon::spawn(home).await;
    let project = run_choco_json(&daemon.base_url, &["project", "create", "demo"])
        .await
        .json();
    let project_id = project["id"].as_str().unwrap().to_string();

    let mut ids = Vec::new();
    for title in ["target", "bystander"] {
        let created = run_choco_json(
            &daemon.base_url,
            &[
                "task",
                "create",
                "--project",
                &project_id,
                "--workflow",
                wf_path.to_str().unwrap(),
                "--title",
                title,
                "--prompt",
                "hello",
                "--role-model",
                "coder=opus",
                "--role-model",
                "reviewer=haiku",
            ],
        )
        .await;
        assert_eq!(created.code, Some(0), "{}", created.stderr);
        ids.push(created.json()["id"].as_str().unwrap().to_string());
    }
    let (target, bystander) = (ids[0].clone(), ids[1].clone());
    // The two random ids must differ within the prefix for it to mean anything.
    assert_ne!(target[..8], bystander[..8], "random ids collided; rerun");

    let before = reqwest::get(format!("{}/tasks/{bystander}", daemon.base_url))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();

    let patched = run_choco_json(
        &daemon.base_url,
        &[
            "task",
            "reconfigure",
            &target[..8],
            "--role-model",
            "coder=sonnet",
        ],
    )
    .await;
    assert_eq!(patched.code, Some(0), "{}", patched.stderr);
    let patched = patched.json();
    assert_eq!(patched["id"], target.as_str());
    assert_eq!(patched["config"]["roles"]["coder"]["model"], "sonnet");

    let get = |id: String| {
        let url = format!("{}/tasks/{id}", daemon.base_url);
        async move {
            reqwest::get(url)
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let target_after = get(target.clone()).await;
    assert_eq!(target_after["title"], "target");
    assert_eq!(target_after["config"]["roles"]["coder"]["model"], "sonnet");
    assert_eq!(
        target_after["config"]["roles"]["reviewer"]["model"],
        "haiku"
    );
    let bystander_after = get(bystander.clone()).await;
    assert_eq!(bystander_after["config"], before["config"]);
    assert_eq!(bystander_after["config"]["roles"]["coder"]["model"], "opus");
}

/// A prefix watch looks the task up once, then polls the stored full id
/// until the task really changes, and keeps the watch's exit codes.
#[tokio::test]
async fn task_prefix_watch_resolves_once() {
    for extra in [&["--until", "closed"][..], &["--live"][..]] {
        let server = fx_start_mixed().await;
        let prefix = &ID_A[..12];
        let mut child = Command::new(env!("CARGO_BIN_EXE_choco"))
            .args(["--json", "--base-url", &server.base_url])
            .args(["task", "status", prefix, "--interval", "1s"])
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut first = String::new();
        // Each stdout read is bounded: a lookup or poll that never answers
        // fails the test (the dropped child is killed) instead of hanging it.
        tokio::time::timeout(LOAD_ALLOWANCE, stdout.read_line(&mut first))
            .await
            .expect("no first frame within LOAD_ALLOWANCE")
            .unwrap();
        let first: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(first["id"], ID_A);
        assert_eq!(first["status"], "open");
        // A second lookup would be refused, so a re-resolving watch fails.
        server.set(|s| s.list = FxList::Api);
        // The transition is released only after the first frame was seen.
        wait_until("a second poll of the task", || async {
            let n = server
                .inner
                .lock()
                .unwrap()
                .requests
                .iter()
                .filter(|r| r.target == format!("/tasks/{ID_A}"))
                .count();
            if n >= 2 {
                Ok(())
            } else {
                Err(format!("{n} polls"))
            }
        })
        .await;
        server.set(|s| s.released = true);
        let mut rest = String::new();
        tokio::time::timeout(LOAD_ALLOWANCE, stdout.read_to_string(&mut rest))
            .await
            .expect("watcher stdout did not reach EOF within LOAD_ALLOWANCE")
            .unwrap();
        let (code, stderr) = finish_watcher(child).await;
        assert_eq!(code, Some(0), "{extra:?}: {stderr}");
        let last: Value = serde_json::from_str(rest.lines().last().unwrap()).unwrap();
        assert_eq!(last["id"], ID_A);
        assert_eq!(last["status"], "closed");
        for line in rest.lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["id"], ID_A, "{line}");
        }
        let lines = FxServer::lines(&server.take_requests());
        assert_eq!(
            lines.iter().filter(|l| *l == "GET /tasks").count(),
            1,
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .all(|l| l == "GET /tasks" || l == &format!("GET /tasks/{ID_A}")),
            "{lines:?}"
        );
        assert!(lines.len() >= 3, "{lines:?}");
    }

    // The watch's other exits, through a prefix.
    let server = fx_start_mixed().await;
    let paused = "0aaaaaa3-1111-4222-8333-000000000003";
    let open = "0aaaaaa1-1111-4222-8333-000000000001";
    let run = |p: &str, extra: &[&str]| {
        let mut args = vec!["task", "status", p, "--interval", "1s"];
        args.extend_from_slice(extra);
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let base = server.base_url.clone();
        async move {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run_choco(&base, &refs).await
        }
    };
    let out = run(&paused[..8], &["--until", "closed"]).await;
    assert_eq!(out.code, Some(7), "{}", out.stderr);
    assert!(out.stderr.contains(paused), "{}", out.stderr);
    let out = run(&paused[..8], &["--until", "paused"]).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let out = run(&open[..8], &["--until", "closed", "--timeout", "2s"]).await;
    assert_eq!(out.code, Some(5), "{}", out.stderr);
    assert!(out.stderr.contains(open), "{}", out.stderr);
}

/// `events` through a prefix pages exactly as the full id does.
#[tokio::test]
async fn task_prefix_events_pagination() {
    let server = fx_start_mixed().await;
    let prefix = &ID_A[..12];
    let expected = fx_expected_events(&server, ID_A);
    assert_eq!(expected.len(), 2);

    let first = run_choco_json(
        &server.base_url,
        &["task", "events", prefix, "--limit", "1"],
    )
    .await;
    assert_eq!(first.code, Some(0), "{}", first.stderr);
    assert_eq!(
        first.json(),
        serde_json::json!({ "events": [expected[0].clone()], "next_token": "tok-1" })
    );
    let second = run_choco_json(
        &server.base_url,
        &["task", "events", prefix, "--limit", "1", "--after", "tok-1"],
    )
    .await;
    assert_eq!(second.code, Some(0), "{}", second.stderr);
    assert_eq!(
        second.json(),
        serde_json::json!({ "events": [expected[1].clone()], "next_token": null })
    );
    server.take_requests();

    // The same pages by full id are identical.
    let full_first =
        run_choco_json(&server.base_url, &["task", "events", ID_A, "--limit", "1"]).await;
    let full_second = run_choco_json(
        &server.base_url,
        &["task", "events", ID_A, "--limit", "1", "--after", "tok-1"],
    )
    .await;
    assert_eq!(full_first.json(), first.json());
    assert_eq!(full_second.json(), second.json());
    assert_eq!(
        FxServer::lines(&server.take_requests()),
        vec![
            format!("GET /tasks/{ID_A}/events?limit=1"),
            format!("GET /tasks/{ID_A}/events?limit=1&after=tok-1"),
        ]
    );
}

/// A failed task list is reported as what it was; it is never read as "no
/// such task" and never lets the mutation through.
#[tokio::test]
async fn task_prefix_list_errors() {
    let server = fx_start_mixed().await;
    let good_row = fx_task(&server, ID_A).summary();
    let with_id = |id: Value| {
        let mut row = good_row.clone();
        match id {
            Value::String(s) if s == "<missing>" => {
                row.as_object_mut().unwrap().remove("id");
            }
            other => row["id"] = other,
        }
        Value::Array(vec![row]).to_string()
    };

    let decode_bodies = [
        "not json at all".to_string(),
        "null".to_string(),
        r#"{"tasks":[]}"#.to_string(),
        with_id(Value::String("<missing>".into())),
        with_id(Value::Null),
        with_id(serde_json::json!(8347)),
    ];
    for body in decode_bodies {
        server.set(|s| s.list = FxList::Body(body.clone()));
        let out = run_choco_json(&server.base_url, &["task", "cancel", &ID_A[..8]]).await;
        assert_eq!(out.code, Some(1), "{body}");
        assert_eq!(out.stdout, "", "{body}");
        assert!(
            out.stderr
                .starts_with("error: unexpected response from chocofactoryd:"),
            "{body}: {}",
            out.stderr
        );
        assert_eq!(
            FxServer::lines(&server.take_requests()),
            vec!["GET /tasks".to_string()],
            "{body}"
        );
    }

    server.set(|s| s.list = FxList::Api);
    let out = run_choco_json(&server.base_url, &["task", "cancel", &ID_A[..8]]).await;
    assert_eq!(out.code, Some(1));
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, format!("error: {LIST_SENTINEL}\n"));
    assert_eq!(
        FxServer::lines(&server.take_requests()),
        vec!["GET /tasks".to_string()]
    );
    assert_eq!(server.effects(), vec![]);

    // No daemon at all: the connection error, not a refusal about the id.
    let base_url = format!("http://127.0.0.1:{}", free_port());
    let out = run_choco_json(&base_url, &["task", "cancel", &ID_A[..8]]).await;
    assert_eq!(out.code, Some(1));
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr
            .starts_with("error: failed to connect to chocofactoryd at"),
        "{}",
        out.stderr
    );
}

/// SIGINT while the task list is still pending ends the command without
/// any request on a task and leaves every task as it was.
#[tokio::test]
async fn task_prefix_interrupted_lookup() {
    use std::os::unix::process::ExitStatusExt;
    let server = fx_start_mixed().await;
    server.set(|s| s.list = FxList::Hold);
    let before: Vec<String> = fx_mixed_tasks()
        .iter()
        .map(|t| t.status.to_string())
        .collect();

    let mut child = Command::new(env!("CARGO_BIN_EXE_choco"))
        .args(["--json", "--base-url", &server.base_url])
        .args(["task", "cancel", &ID_A[..8]])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_until("the held GET /tasks", || async {
        let seen = server.inner.lock().unwrap().requests.len();
        if seen >= 1 {
            Ok(())
        } else {
            Err("no request yet".to_string())
        }
    })
    .await;
    let pid = child.id().expect("child still running") as i32;
    // SAFETY: plain signal delivery to a child this test spawned and has not reaped.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);

    let status = tokio::time::timeout(LOAD_ALLOWANCE, child.wait())
        .await
        .expect("choco did not exit after SIGINT")
        .unwrap();
    assert!(!status.success());
    // Observed representation: killed by signal 2 (no exit code).
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .await
        .unwrap();
    assert_eq!(stdout, "");

    wait_until("the held list handler to be dropped", || async {
        if server.inner.lock().unwrap().hold_dropped {
            Ok(())
        } else {
            Err("handler still held".to_string())
        }
    })
    .await;
    assert_eq!(
        FxServer::lines(&server.take_requests()),
        vec!["GET /tasks".to_string()]
    );
    assert_eq!(server.effects(), vec![]);
    let after: Vec<String> = server
        .inner
        .lock()
        .unwrap()
        .tasks
        .iter()
        .map(|t| t.status.to_string())
        .collect();
    assert_eq!(after, before);
}

// ---- Plans (#432) ----

/// A daemon whose `hc` and `herdr-app` are recording fakes, and a registered
/// project `demo` with a plan configuration and an attention hook.
struct PlanRig {
    daemon: Daemon,
    project_id: String,
    /// The project's directory, under the daemon's `HOME`.
    repo: PathBuf,
    /// The fake `hc`'s own directory, holding its records.
    hc: PathBuf,
    /// One line for each run of the attention hook.
    alerts: PathBuf,
}

impl PlanRig {
    async fn new() -> Self {
        let home = TempHome::new();
        let repo = home.0.join("my project");
        let config = repo.join(".chocofactory/plans");
        std::fs::create_dir_all(&config).unwrap();
        let alerts = home.0.join("alerts.log");
        let hook = home.0.join("attention");
        chocofactory_test_support::write_executable(
            &hook,
            "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$2\" \"$3\" \"$4\" >> \"$1\"\n",
        );
        let agent = workspace_binary("mock-claude");
        let role = |name: &str| {
            format!(
                "  {name}:\n    prompt_file: role.md\n    cli: claude\n    \
                 commands: {{ claude: [{agent:?}] }}\n"
            )
        };
        let yaml = format!(
            "planner_role: lead\nfollower_role: watch\non_attention: [{hook:?}, {alerts:?}]\n\
             roles:\n{}{}{}",
            role("lead"),
            role("watch"),
            role("writer"),
        );
        std::fs::write(config.join("config.yaml"), yaml).unwrap();
        std::fs::write(config.join("role.md"), "Do your part.\n").unwrap();

        // A directory each, so that calls made at once keep their own records.
        let fake = include_str!("../../chocofactoryd/tests/fixtures/fake_herdr.sh");
        let (hc, app) = (home.0.join("hc-fake"), home.0.join("app-fake"));
        for (dir, name) in [(&hc, "hc"), (&app, "herdr-app")] {
            std::fs::create_dir_all(dir).unwrap();
            chocofactory_test_support::write_executable(&dir.join(name), fake);
        }
        let spaces = r#"{"spaces":[{"id":"s1","name":"main","machine":null}]}"#;
        std::fs::write(app.join("herdr-app.ls.reply"), spaces).unwrap();
        for n in 1..10 {
            let receipt = format!(r#"{{"state":"live","address":"t{n}"}}"#);
            std::fs::write(hc.join(format!("hc.run.{n}.reply")), receipt).unwrap();
            std::fs::write(hc.join(format!("hc.run.{n}.code")), "0").unwrap();
        }
        // A tab with no session label: can't tell, which changes nothing.
        std::fs::write(hc.join("hc.get.reply"), r#"{"state":"live"}"#).unwrap();
        std::fs::write(hc.join("hc.ls.reply"), r#"{"terminals":[]}"#).unwrap();
        let path = std::env::var("PATH").unwrap();
        let env = [
            ("PATH", format!("{}:{}:{path}", hc.display(), app.display())),
            (
                "CHOCOFACTORY_CHOCO_BINARY",
                env!("CARGO_BIN_EXE_choco").to_string(),
            ),
        ];
        let daemon = Daemon::spawn_with(home, &env).await;
        let create = [
            "project",
            "create",
            "demo",
            "--repo",
            repo.to_str().unwrap(),
        ];
        let project = run_choco_json(&daemon.base_url, &create).await;
        assert_eq!(project.code, Some(0), "stderr: {}", project.stderr);
        let project_id = project.json()["id"].as_str().unwrap().to_string();
        PlanRig {
            daemon,
            project_id,
            repo,
            hc,
            alerts,
        }
    }

    async fn choco(&self, args: &[&str]) -> ChocoOutput {
        run_choco(&self.daemon.base_url, args).await
    }

    async fn json(&self, args: &[&str]) -> Value {
        let out = run_choco_json(&self.daemon.base_url, args).await;
        assert_eq!(out.code, Some(0), "{args:?}: {}", out.stderr);
        out.json()
    }

    /// Runs `args`, which must fail saying exactly `error`.
    async fn refused(&self, args: &[&str], error: &str) {
        let out = self.choco(args).await;
        assert_ne!(out.code, Some(0), "{args:?}: {}", out.stdout);
        assert_eq!(out.stderr, format!("error: {error}\n"), "{args:?}");
    }

    /// Starts a plan and waits until its planner is recorded as running.
    async fn start(&self, extra: &[&str]) -> String {
        let mut args = vec!["plan", "start", "--project", "demo", "--space", "main"];
        args.extend(["--title", "Ship it", "--prompt", "- build all of it"]);
        args.extend_from_slice(extra);
        let plan = self.json(&args).await;
        let id = plan["id"].as_str().unwrap().to_string();
        self.wait(&id, |plan| plan["planner"]["state"] == "running")
            .await;
        id
    }

    async fn status(&self, id: &str) -> Value {
        self.json(&["plan", "status", id]).await
    }

    /// `plan apply` of the list in `file` against `revision`.
    fn apply<'a>(id: &'a str, revision: &'a str, file: &'a str) -> [&'a str; 7] {
        ["plan", "apply", id, "--revision", revision, "--file", file]
    }

    /// Polls the stored plan until `ready` accepts it.
    async fn wait(&self, id: &str, ready: impl Fn(&Value) -> bool) -> Value {
        wait_until("the plan to get there", || async {
            let plan = self.status(id).await;
            if ready(&plan) {
                Ok(plan)
            } else {
                Err(plan.to_string())
            }
        })
        .await
    }

    /// Each call of the fake `hc`, in order: its arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        (1..)
            .map_while(|n| std::fs::read_to_string(self.hc.join(format!("call.{n}"))).ok())
            .map(|call| call.split_terminator('\0').map(str::to_string).collect())
            .collect()
    }

    /// The command line holding `words` in the first prompt of `step`.
    fn printed(&self, id: &str, step: &str, words: &str) -> String {
        let first = format!("Choco plan {id}, step {step}\n");
        let prompt = self
            .calls()
            .into_iter()
            .filter_map(|mut call| call.pop())
            .find(|prompt| prompt.starts_with(&first))
            .unwrap_or_else(|| panic!("no prompt for step {step}"));
        let line = prompt.lines().find(|line| line.contains(words));
        let line = line.unwrap_or_else(|| panic!("no {words:?} line: {prompt}"));
        line.trim_start().to_string()
    }

    /// [`PlanRig::sh`], of a line that must succeed.
    async fn shell(&self, line: &str, stdin: &str) -> ChocoOutput {
        let output = self.sh(line, stdin).await;
        assert_eq!(output.code, Some(0), "{line}: {}", output.stderr);
        output
    }

    /// Runs a printed line as an agent would, through `/bin/sh`.
    async fn sh(&self, line: &str, stdin: &str) -> ChocoOutput {
        let mut child = Command::new("/bin/sh")
            .args(["-c", line])
            .current_dir(&self.repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(stdin.as_bytes()).await.unwrap();
        drop(input);
        let output = tokio::time::timeout(LOAD_ALLOWANCE, child.wait_with_output())
            .await
            .unwrap_or_else(|_| panic!("still running: {line}"))
            .unwrap();
        ChocoOutput {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            code: output.status.code(),
        }
    }

    /// Each `hc run` so far: the session its label names, and the agent's
    /// command.
    fn runs(&self) -> Vec<(String, Vec<String>)> {
        let calls = self.calls().into_iter().filter(|call| call[1] == "run");
        let run = |call: Vec<String>| {
            let session = call
                .iter()
                .find_map(|arg| arg.strip_prefix("choco.session="));
            let argv = call.iter().position(|arg| arg == "--").unwrap() + 1;
            (session.unwrap().to_string(), call[argv..].to_vec())
        };
        calls.map(run).collect()
    }

    /// What the next `hc get`, and only that one, prints and exits with.
    fn next_get(&self, code: &str, reply: &str) {
        let asked = std::fs::read_to_string(self.hc.join("hc.get.n"));
        let next: usize = asked.map_or(1, |n| n.trim().parse::<usize>().unwrap() + 1);
        std::fs::write(self.hc.join(format!("hc.get.{next}.code")), code).unwrap();
        std::fs::write(self.hc.join(format!("hc.get.{next}.reply")), reply).unwrap();
    }

    /// Gives the `writer` role a `--model` of `model`, and every role a prompt
    /// that names it.
    fn configure_writer(&self, model: &str) {
        let dir = self.repo.join(".chocofactory/plans");
        let config = std::fs::read_to_string(dir.join("config.yaml")).unwrap();
        let (others, writer) = config.split_once("  writer:").unwrap();
        let (command, rest) = writer.split_once("] }").unwrap();
        let command = command.split(", \"--model\"").next().unwrap();
        let config = format!("{others}  writer:{command}, \"--model\", \"{model}\"] }}{rest}");
        std::fs::write(dir.join("config.yaml"), config).unwrap();
        std::fs::write(dir.join("role.md"), format!("Work as {model}.\n")).unwrap();
    }

    /// Writes `yaml` for `plan apply --file` and returns the path.
    fn list_file(&self, yaml: &str) -> String {
        let path = self.repo.join("steps.yaml");
        std::fs::write(&path, yaml).unwrap();
        path.to_str().unwrap().to_string()
    }
}

const ONE_STEP: &str = "- id: a\n  role: writer\n  brief: Do a\n";

#[tokio::test]
async fn plan_agents_commands_work_as_printed() {
    let rig = PlanRig::new().await;
    let id = rig.start(&[]).await;
    let line = rig.printed(&id, "@planner", &format!("plan status '{id}'"));
    let shown = rig.shell(&line, "").await;
    let header = format!("plan          {id}\n");
    assert!(shown.stdout.starts_with(&header), "{}", shown.stdout);
    let line = rig.printed(&id, "@planner", "plan list --project");
    let listed = rig.shell(&line, "").await;
    assert!(listed.stdout.contains(&id), "{}", listed.stdout);
    let revision = rig.status(&id).await["revision"].to_string();
    let line = rig.printed(&id, "@planner", "plan apply");
    let asked = "--revision N --file PATH";
    assert!(line.contains(asked), "{line}");
    let line = line.replace(asked, &format!("--revision {revision} --file -"));
    let ticket = "https://linear.app/o/issue/T-1";
    let steps = format!(
        "{ONE_STEP}  ticket_url: {ticket}\n- id: b\n  role: writer\n  brief: Do b\n  needs: [a]\n"
    );
    rig.shell(&line, &steps).await;

    let plan = rig
        .wait(&id, |plan| plan["steps"][0]["state"] == "running")
        .await;
    assert_eq!(plan["planner"]["role"], "lead");
    assert_eq!(plan["follower"]["role"], "watch");
    let planner = plan["planner"]["session"].as_str().unwrap();
    assert_ne!(plan["steps"][0]["session"], planner);
    let mut wrong = vec!["plan", "done", &id, "a", "--session", planner];
    wrong.extend(["--result", "x"]);
    rig.refused(&wrong, "the step cannot accept a report for this session")
        .await;
    assert_eq!(rig.status(&id).await, plan);

    let pr = "https://github.com/o/r/pull/7?tab=files&view=split";
    let line = rig.printed(&id, "a", "plan progress");
    let line = line.replace("'URL'", &format!("'{pr}'"));
    let said = rig.shell(&line, "").await;
    let recorded = format!("plan {id}, step a: progress recorded\n");
    assert_eq!(said.stdout, recorded);
    let opened = rig.status(&id).await;
    let a = &opened["steps"][0];
    assert_eq!((&a["pr_url"], &a["ready"]), (&json!(pr), &json!(false)));
    assert_eq!(a["state"], "running");
    assert_eq!(opened["steps"][1]["state"], "pending");
    let needs = json!({"kind": "needs", "ids": ["a"]});
    assert_eq!(opened["steps"][1]["readiness"], needs);
    let line = line.replace("--ready no", "--ready yes --json");
    let ack: Value = serde_json::from_str(&rig.shell(&line, "").await.stdout).unwrap();
    assert_eq!(
        ack,
        json!({"plan_id": id, "step_id": "a", "recorded": "progress"})
    );
    let plan = rig.status(&id).await;
    let a = &plan["steps"][0];
    assert_eq!(a["spec"]["ticket_url"], ticket);
    assert_eq!((&a["pr_url"], &a["ready"]), (&json!(pr), &json!(true)));
    assert_eq!(a["state"], "running");
    assert_eq!(plan["steps"][1]["state"], "pending");
    assert_eq!(plan["steps"][1]["readiness"], needs);
    let session = a["session"].as_str().unwrap();
    let out = rig
        .choco(&["plan", "progress", &id, "a", "--session", session])
        .await;
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    let missing = "error: the following required arguments were not provided:\n  \
                   <--pr <URL>|--ready <READY>|--ticket <URL>>\n";
    assert!(out.stderr.starts_with(missing), "{}", out.stderr);
    assert_eq!(rig.status(&id).await, plan);

    let result = "- it \"worked\" in $HOME";
    let line = rig.printed(&id, "a", "plan done");
    let line = format!("{}'{result}'", line.strip_suffix("TEXT").unwrap());
    let done = rig.shell(&line, "").await;
    assert_eq!(
        done.stdout,
        format!("plan {id}, step a: recorded as done\n")
    );

    rig.wait(&id, |plan| plan["steps"][1]["state"] == "running")
        .await;
    let line = rig.printed(&id, "b", "plan block");
    let line = line.strip_suffix("TEXT").unwrap();
    let alert = format!("{id}|b|- no access to $HOME\n");
    for reason in ["- no access to $HOME", "still \"none\""] {
        let blocked = rig.shell(&format!("{line}'{reason}'"), "").await;
        let said = format!("plan {id}, step b: recorded as blocked\n");
        assert_eq!(blocked.stdout, said);
        assert_eq!(std::fs::read_to_string(&rig.alerts).unwrap(), alert);
    }

    let plan = rig.status(&id).await;
    assert_eq!(plan["steps"][0]["state"], "done");
    assert_eq!(plan["steps"][0]["result"], result);
    assert_eq!(plan["steps"][1]["state"], "blocked");
    assert_eq!(plan["steps"][1]["reason"], "still \"none\"");
}

#[tokio::test]
async fn plan_refusals_change_nothing() {
    let rig = PlanRig::new().await;
    let list = ["plan", "list", "--project", "demo"];
    assert_eq!(rig.choco(&list).await.stdout, "No plans.\n");
    let before = rig.json(&list).await;
    for (title, prompt, blank) in [(" \t", "Build it", "title"), ("Ship it", " \n", "prompt")] {
        let mut start = vec!["plan", "start", "--project", "demo", "--space", "main"];
        start.extend(["--title", title, "--prompt", prompt]);
        rig.refused(&start, &format!("{blank} must not be blank"))
            .await;
        assert_eq!(rig.json(&list).await, before);
    }
    let mut start = vec!["plan", "start", "--project", "demo", "--space", "main"];
    start.extend(["--title", "Ship it", "--prompt", "Build it"]);
    let said = rig.choco(&start).await.stdout;
    let id = said.split_whitespace().nth(1).unwrap().to_string();
    assert_eq!(
        said,
        format!(
            "plan {id} stored; this command does not launch its planner. Read it with: choco plan \
             status {id}\n"
        )
    );
    rig.wait(&id, |plan| plan["planner"]["state"] == "running")
        .await;
    let plan = rig.status(&id).await;
    let earlier = (plan["revision"].as_i64().unwrap() - 1).to_string();
    let file = rig.list_file(ONE_STEP);
    rig.refused(
        &PlanRig::apply(&id, &earlier, &file),
        "plan changed; read status and apply again",
    )
    .await;
    assert_eq!(rig.status(&id).await, plan);
}

#[tokio::test]
async fn plan_pause_resume_cancel() {
    let rig = PlanRig::new().await;
    let extra = ["--role", "writer", "--cli", "claude", "--ticket", "T-1"];
    let id = rig.start(&extra).await;
    let started = rig.status(&id).await;
    assert_eq!(started["planner"]["role"], "writer");
    assert_eq!(started["ticket"], "T-1");
    assert_eq!(started["project_id"], rig.project_id);
    let ack = |recorded: &str| serde_json::json!({"plan_id": id, "recorded": recorded});

    // With no steps yet a plan is `planning`, paused or not.
    for (verb, recorded, paused) in [("pause", "paused", true), ("resume", "resumed", false)] {
        assert_eq!(rig.json(&["plan", verb, &id]).await, ack(recorded));
        let plan = rig.status(&id).await;
        assert_eq!(plan["paused"], paused, "{verb}");
        assert_eq!(plan["state"], "planning", "{verb}");
    }
    // Paused again, so that the step added next is not started.
    rig.json(&["plan", "pause", &id]).await;
    let revision = rig.status(&id).await["revision"].to_string();
    let file = rig.list_file(ONE_STEP);
    let edited = rig.json(&PlanRig::apply(&id, &revision, &file)).await;
    assert_eq!(edited["state"], "paused");

    assert_eq!(rig.json(&["plan", "cancel", &id]).await, ack("cancelled"));
    let cancelled = rig.status(&id).await;
    assert_eq!(cancelled["state"], "cancelled");
    for kept in ["session", "terminal"] {
        assert!(cancelled["planner"][kept].is_string(), "{cancelled}");
        assert_eq!(cancelled["planner"][kept], started["planner"][kept]);
    }
    let revision = cancelled["revision"].to_string();
    rig.refused(
        &PlanRig::apply(&id, &revision, &file),
        "the plan is cancelled",
    )
    .await;
    assert_eq!(rig.status(&id).await, cancelled);

    let verbs: Vec<String> = rig.calls().into_iter().map(|c| c[1].clone()).collect();
    assert!(verbs.iter().any(|verb| verb == "run"), "{verbs:?}");
    let known = |verb: &String| ["run", "get", "ls"].contains(&verb.as_str());
    assert!(verbs.iter().all(known), "{verbs:?}");
}

#[tokio::test]
async fn plan_recovers_a_lost_agent() {
    let rig = PlanRig::new().await;
    let id = rig.start(&[]).await;
    // `b` waits for `a`, so nothing else starts while `a` is blocked.
    let steps = format!("{ONE_STEP}- id: b\n  role: writer\n  brief: Do b\n  needs: [a]\n");
    let file = rig.list_file(&steps);
    let revision = rig.status(&id).await["revision"].to_string();
    rig.json(&PlanRig::apply(&id, &revision, &file)).await;
    let plan = rig
        .wait(&id, |plan| plan["steps"][0]["state"] == "running")
        .await;
    let old = plan["steps"][0]["session"].as_str().unwrap().to_string();
    let done = rig.printed(&id, "a", "plan done");
    let done = format!("{}'shipped'", done.strip_suffix("TEXT").unwrap());
    let block = rig.printed(&id, "a", "plan block");
    let block = format!("{}'lost'", block.strip_suffix("TEXT").unwrap());
    rig.shell(&block, "").await;
    rig.json(&["plan", "pause", &id]).await;
    let runs = rig.runs().len();

    // hc lists no tab for the session, and finds nothing at the saved address.
    rig.next_get("3", "");
    rig.configure_writer("first");
    let retry = rig.printed(&id, "@follower", "plan retry");
    let retried = rig.shell(&retry.replace("TARGET", "a"), "").await;
    assert_eq!(
        retried.stdout,
        format!(
            "plan {id}, step a: fresh agent started in t4\n\
             Check what the earlier agent already changed before the work is repeated.\n"
        )
    );
    assert_eq!(rig.runs().len(), runs + 1);
    let before = rig.status(&id).await;
    let refused = rig.sh(&done, "").await;
    assert_eq!(
        refused.stderr,
        "error: the step cannot accept a report for this session\n"
    );
    assert_ne!(refused.code, Some(0));
    assert_eq!(rig.status(&id).await, before);

    let (session, argv) = rig.runs().pop().unwrap();
    assert_ne!(session, old);
    assert_eq!(before["steps"][0]["session"], session.as_str());
    assert_eq!(before["steps"][0]["state"], "running");
    assert_eq!(before["steps"][0]["terminal"], "t4");
    let agent = workspace_binary("mock-claude").display().to_string();
    let base = [agent.as_str(), "--model", "first"];
    assert_eq!(argv[..5], [&base[..], &["--session-id", &session]].concat());
    let [prompt] = &argv[5..] else {
        panic!("{argv:?}");
    };
    let header = format!("Choco plan {id}, step a\n");
    assert!(prompt.starts_with(&header), "{prompt}");
    assert!(prompt.contains("Work as first."), "{prompt}");
    let report = format!("--session '{session}' --result TEXT");
    assert!(prompt.contains(&report), "{prompt}");

    // As the minute check would leave a step whose tab has gone.
    let gone = "terminal finished or not found";
    let mut block = vec!["plan", "block", &id, "a", "--session", &session];
    block.extend(["--reason", gone]);
    rig.json(&block).await;
    let tab = serde_json::json!({"state": "finished", "labels": {"choco.session": session}});
    rig.next_get("0", &tab.to_string());
    rig.configure_writer("later");
    let ack = rig.json(&["plan", "reopen", &id, "a"]).await;
    let expected = serde_json::json!({"plan_id": id, "step_id": "a", "recorded": "reopened",
        "terminal": "t5"});
    assert_eq!(ack, expected);
    assert_eq!(rig.runs().len(), runs + 2);
    let (label, argv) = rig.runs().pop().unwrap();
    assert_eq!(label, session);
    assert_eq!(argv, [&base[..], &["--resume", &session]].concat());
    let step = &rig.status(&id).await["steps"][0];
    assert_eq!(step["state"], "running");
    assert_eq!(step["session"], session.as_str());
    assert_eq!(step["terminal"], "t5");
    assert_eq!(step["reason"], Value::Null);
}

/// [`run_choco`] with a `HOME` of the child's own, or none, from `cwd`.
async fn run_choco_in(
    home: Option<&std::ffi::OsStr>,
    cwd: &std::path::Path,
    base_url: &str,
    args: &[&str],
) -> ChocoOutput {
    let mut command = Command::new(env!("CARGO_BIN_EXE_choco"));
    command
        .arg("--base-url")
        .arg(base_url)
        .args(args)
        .current_dir(cwd)
        .kill_on_drop(true);
    match home {
        Some(home) => command.env("HOME", home),
        None => command.env_remove("HOME"),
    };
    let output = tokio::time::timeout(LOAD_ALLOWANCE, command.output())
        .await
        .unwrap_or_else(|_| panic!("`choco {args:?}` was still running"))
        .expect("failed to spawn choco");
    ChocoOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        code: output.status.code(),
    }
}

const START_COMMANDS: &str = ".config/chocofactory/plan-launchers.json";

#[tokio::test]
async fn plan_launchers_are_set_in_the_daemons_config_folder() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let home = daemon._home.0.clone();
    let file = home.join(START_COMMANDS);
    let run = |args: Vec<&'static str>| {
        let (home, base_url) = (home.clone(), daemon.base_url.clone());
        async move { run_choco_in(Some(home.as_os_str()), &home, &base_url, &args).await }
    };
    let get = vec!["--json", "plan", "launchers", "get"];
    let set = |flags: &[&'static str]| {
        let mut args = vec!["--json", "plan", "launchers", "set"];
        args.extend_from_slice(flags);
        args
    };
    let stored = || -> Value { serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap() };
    let said = |out: &ChocoOutput, json: &str| {
        assert_eq!(out.code, Some(0), "{}", out.stderr);
        assert_eq!(out.stdout, format!("{json}\n"));
    };

    said(
        &run(get.clone()).await,
        r#"{"claude":"claude","omp":"omp"}"#,
    );
    assert!(!file.exists(), "get writes nothing");

    let both = r#"{"claude":"claude","omp":"aig  omp"}"#;
    said(&run(set(&["--omp", "aig  omp"])).await, both);
    assert_eq!(
        stored(),
        serde_json::json!({"claude": "claude", "omp": "aig  omp"})
    );
    said(&run(get.clone()).await, both);

    let quoted = r#"{"claude":"'/a b/cc' --x","omp":"aig  omp"}"#;
    said(&run(set(&["--claude", "'/a b/cc' --x"])).await, quoted);
    let human = run(vec!["plan", "launchers", "get"]).await;
    said(&human, "claude: '/a b/cc' --x\nomp: aig  omp");

    let reset = r#"{"claude":"'/a b/cc' --x","omp":"omp"}"#;
    said(&run(set(&["--omp", ""])).await, reset);
    assert_eq!(
        stored(),
        serde_json::json!({"claude": "'/a b/cc' --x", "omp": ""})
    );
    let human = run(set(&["--omp", "aig\nomp\u{2028}\u{2029}"]).split_off(1)).await;
    said(
        &human,
        "claude: '/a b/cc' --x\nomp: aig\\nomp\\u{2028}\\u{2029}",
    );

    let none = run(set(&[])).await;
    assert_eq!(none.code, Some(2), "{}", none.stderr);
    assert!(none.stderr.contains("required"), "{}", none.stderr);

    let before = std::fs::read(&file).unwrap();
    for (flags, flag, word) in [
        (
            &["--claude", "claude --print", "--omp", "omp"][..],
            "--claude",
            "--print",
        ),
        (&["--omp", "aig omp -r"], "--omp", "-r"),
    ] {
        let refused = run(set(flags)).await;
        assert_eq!(refused.code, Some(1), "{}", refused.stdout);
        assert_eq!(refused.stdout, "");
        assert_eq!(
            refused.stderr,
            format!("error: {flag}: the argument \"{word}\" is not allowed in a start command\n")
        );
        assert_eq!(std::fs::read(&file).unwrap(), before, "{flags:?}");
    }

    // An invalid file fails `get` and a one-flag `set`, and both flags repair it.
    let bad = r#"{"claude": "claude", "omp": 5}"#;
    std::fs::write(&file, bad).unwrap();
    let reason = format!(
        "error: {}: \"omp\" must be a string, not 5\n",
        file.display()
    );
    for args in [get.clone(), set(&["--omp", "fine"])] {
        let refused = run(args.clone()).await;
        assert_eq!(refused.code, Some(1), "{args:?}: {}", refused.stdout);
        assert_eq!(refused.stdout, "", "{args:?}");
        assert_eq!(refused.stderr, reason, "{args:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), bad, "{args:?}");
    }
    let repaired = r#"{"claude":"cc","omp":"aig omp"}"#;
    said(
        &run(set(&["--claude", "cc", "--omp", "aig omp"])).await,
        repaired,
    );
    assert_eq!(
        stored(),
        serde_json::json!({"claude": "cc", "omp": "aig omp"})
    );

    // A save that fails prints no commands.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let failed = run(set(&["--claude", "cc", "--omp", "aig omp"])).await;
    assert_eq!(failed.code, Some(1), "{}", failed.stdout);
    assert_eq!(failed.stdout, "");
    let said = format!("error: {}: cannot write the file: ", file.display());
    assert!(failed.stderr.starts_with(&said), "{}", failed.stderr);
}

#[tokio::test]
async fn plan_launchers_refuse_any_folder_but_the_daemons() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let home = daemon._home.0.clone();
    let file = home.join(START_COMMANDS);
    let old = r#"{"omp": "aig omp"}"#;
    std::fs::write(&file, old).unwrap();
    let other = TempHome::new();
    let theirs = home.join(".config/chocofactory").display().to_string();
    let ours = other.0.join(".config/chocofactory").display().to_string();
    let commands = [
        &["plan", "launchers", "get"][..],
        &["plan", "launchers", "set", "--claude", "cc", "--omp", "o"],
    ];
    let unchanged = || {
        assert_eq!(std::fs::read_to_string(&file).unwrap(), old);
        assert!(!other.0.join(".config").exists(), "nothing made");
    };
    let not_utf8 = {
        use std::os::unix::ffi::OsStringExt as _;
        let mut bytes = other.0.clone().into_os_string().into_vec();
        bytes.push(0xff);
        std::ffi::OsString::from_vec(bytes)
    };
    let relative = std::ffi::OsString::from("relative");
    let unknown = "cannot determine this user's config folder: ";
    for (case, user_home, needles) in [
        (
            "another HOME",
            Some(other.0.as_os_str()),
            vec![format!(
                "the daemon's config folder is {theirs}, but this user's is {ours}"
            )],
        ),
        ("no HOME", None, vec![format!("{unknown}HOME is not set")]),
        (
            "a relative HOME",
            Some(relative.as_os_str()),
            vec![unknown.to_string(), "is not an absolute path".to_string()],
        ),
        (
            "a HOME that is not UTF-8",
            Some(not_utf8.as_os_str()),
            vec![unknown.to_string(), "is not valid UTF-8".to_string()],
        ),
    ] {
        for args in commands {
            let refused = run_choco_in(user_home, &other.0, &daemon.base_url, args).await;
            assert_eq!(refused.code, Some(1), "{case}: {}", refused.stdout);
            assert_eq!(refused.stdout, "", "{case}");
            for needle in &needles {
                assert!(
                    refused.stderr.contains(needle),
                    "{case}: {}",
                    refused.stderr
                );
            }
            unchanged();
            assert!(!other.0.join("relative").exists(), "{case}");
        }
    }

    // With no daemon, the usual connection error and no write.
    let base_url = format!("http://127.0.0.1:{}", free_port());
    for args in commands {
        let out = run_choco_in(Some(other.0.as_os_str()), &other.0, &base_url, args).await;
        assert_eq!(out.code, Some(1), "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        let said =
            format!("error: failed to connect to chocofactoryd at {base_url} (is it running?): ");
        assert!(out.stderr.starts_with(&said), "{}", out.stderr);
        unchanged();
    }
}

#[tokio::test]
async fn plan_roles_lists_roles_and_clis_without_commands_or_prompts() {
    let daemon = Daemon::spawn(TempHome::new()).await;
    let home = daemon._home.0.clone();
    let repo = home.join("my project");
    let plans = repo.join(".chocofactory/plans");
    std::fs::create_dir_all(&plans).unwrap();
    // Declared against alphabetical order. The prompts are not UTF-8, so
    // reading their text would fail.
    let config = "\
planner_role: writer
follower_role: driver
roles:
  writer:
    prompt_file: role.md
    cli: omp
    commands:
      omp: [omp, --model, secret-omp]
      claude: [claude, --model, secret-claude]
  driver:
    prompt_file: role.md
    cli: claude
    commands:
      claude: [claude]
";
    std::fs::write(plans.join("config.yaml"), config).unwrap();
    std::fs::write(plans.join("role.md"), [0xff, 0xfe]).unwrap();
    // This computer's start commands are no concern of the list.
    std::fs::write(home.join(START_COMMANDS), "not JSON").unwrap();
    let repo_arg = repo.to_str().unwrap();
    let create = ["project", "create", "demo", "--repo", repo_arg];
    let project = run_choco_json(&daemon.base_url, &create).await.json();
    let id = project["id"].as_str().unwrap().to_string();

    let client = reqwest::Client::new();
    let route = |id: &str| {
        let url = format!("{}/projects/{id}/plan-roles", daemon.base_url);
        let request = client.get(url).send();
        async move {
            let response = request.await.unwrap();
            let status = response.status().as_u16();
            (status, response.json::<Value>().await.unwrap())
        }
    };
    let expected = serde_json::json!({
        "planner_role": "writer",
        "roles": [
            {"name": "driver", "cli": "claude", "clis": ["claude"]},
            {"name": "writer", "cli": "omp", "clis": ["claude", "omp"]},
        ],
    });
    assert_eq!(route(&id).await, (200, expected.clone()));
    for named in ["demo", &id] {
        let listed = run_choco_json(&daemon.base_url, &["plan", "roles", "--project", named]).await;
        assert_eq!(listed.code, Some(0), "{}", listed.stderr);
        assert_eq!(listed.json(), expected, "{named}");
    }
    let list = ["plan", "roles", "--project", "demo"];
    let human = run_choco(&daemon.base_url, &list).await;
    assert_eq!(
        human.stdout,
        "driver: default claude; available claude\n\
         writer: default omp; available claude, omp\n"
    );
    let (status, body) = route("no-such-project").await;
    assert_eq!(status, 404, "{body}");

    // A name with a line break stays on one line.
    let broken = config.replace("  driver:", "  \"dri\\nver\":");
    let broken = broken.replace("follower_role: driver", "follower_role: \"dri\\nver\"");
    std::fs::write(plans.join("config.yaml"), broken).unwrap();
    let human = run_choco(&daemon.base_url, &list).await;
    assert_eq!(
        human.stdout,
        "dri\\nver: default claude; available claude\n\
         writer: default omp; available claude, omp\n",
        "{}",
        human.stderr
    );

    // A configuration that is refused is refused as `plan start` refuses it.
    let refused = config.replace("cli: omp", "cli: codex");
    std::fs::write(plans.join("config.yaml"), refused).unwrap();
    let start = serde_json::json!({
        "project_id": id, "space": "main", "title": "T", "prompt": "P",
    });
    let url = format!("{}/plans", daemon.base_url);
    let started = client.post(url).json(&start).send().await.unwrap();
    assert_eq!(started.status().as_u16(), 400);
    let started = started.json::<Value>().await.unwrap();
    assert_eq!(route(&id).await, (400, started));
}

#[tokio::test]
async fn plan_start_refuses_an_invalid_start_command_file() {
    let rig = PlanRig::new().await;
    let home = rig.repo.parent().unwrap();
    let file = home.join(START_COMMANDS);
    std::fs::write(&file, r#"{"omp": "aig omp""#).unwrap();
    // Valid in every other way: a real project and a space the fake lists.
    let start = serde_json::json!({
        "project_id": rig.project_id, "space": "main", "title": "T", "prompt": "P",
    });
    let url = format!("{}/plans", rig.daemon.base_url);
    let client = reqwest::Client::new();
    let response = client.post(&url).json(&start).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 400);
    let body = response.json::<Value>().await.unwrap();
    let error = body["error"].as_str().unwrap();
    assert!(
        error.starts_with(&format!("{}: not valid JSON", file.display())),
        "{error}"
    );
    let list = ["plan", "list", "--project", "demo"];
    assert_eq!(rig.json(&list).await, serde_json::json!([]), "none stored");

    std::fs::remove_file(&file).unwrap();
    let response = client.post(&url).json(&start).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 201);
}
