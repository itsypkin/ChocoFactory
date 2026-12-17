//! The `omp` adapter (oh-my-pi, a fork of the Pi coding agent): `cli: omp`.
//!
//! One `omp --mode rpc` process per session, driven over its JSONL RPC
//! protocol. The operator's existing omp login is used as is: this adapter
//! never passes `--profile`, never logs in and never reads or links a
//! credential file. Isolation from the operator's own setup is a per-spawn
//! `--config` overlay file plus flags (see [`overlay`] and [`build_args`]).
//!
//! `report_outcome` is a host tool: omp calls back over stdio, the driver
//! validates the call with the same code `choco mcp-serve` uses
//! (`chocofactory_core::mcp::check_report_call`) and reports the call to the
//! engine as an ordinary `ToolCall` / `ToolResult` pair under the qualified
//! tool name, so the engine has no omp-specific path.
//!
//! `get_context` (#369) is the second host tool, registered only when the
//! launch carries a complete task binding. Its calls go through the same
//! shared client `choco mcp-serve` uses and are reported the same way, under
//! their own qualified name. A context call is never a report: it touches
//! none of the report state, and the engine's report filters match the
//! qualified `report_outcome` name exactly.

use std::collections::{HashMap, VecDeque};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use chocofactory_core::context_tool::{self, ContextClient};
use chocofactory_core::mcp::{
    GET_CONTEXT_TOOL_NAME, HOST_TOOL_NAMES, REPORT_OUTCOME_TOOL_NAME, StageReport,
    check_report_call, qualified_get_context_tool_name, qualified_report_outcome_tool_name,
    tool_definition,
};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::pi_family::{
    MessageNormalizer, SessionStats, TurnMessages, parse_message_usage, parse_session_stats,
    read_lf_line, read_repo_instructions, render_instruction_files, split_turn_usage, stats_delta,
};
use super::{
    AdapterError, AgentAdapter, AgentEvent, AgentHandle, BillingMode, InterruptionEvidence,
    Isolation, RoleConfig, RoleTool, TurnUsage, UsageCounting, report_instruction,
    usage_limit_text,
};

/// The system prompt an isolated role gets when its definition has none.
/// Omitting `--system-prompt` would let the operator's `SYSTEM.md` load.
const DEFAULT_SYSTEM_PROMPT: &str =
    "You are a coding agent working in this repository. Follow the instructions below.\n";

/// What `--append-system-prompt` holds when there is nothing to put in it.
/// The flag is always passed: it stops `~/.omp/agent/APPEND_SYSTEM.md`
/// from loading.
const NO_INSTRUCTIONS: &str = "No repository instruction files were found.\n";

/// The repo-relative instruction files an omp role gets, in this order.
const INSTRUCTION_FILES: [&str; 4] = ["CLAUDE.md", "AGENTS.md", ".omp/AGENTS.md", ".omp/RULES.md"];

const BASE_TOOLS: [&str; 7] = ["read", "bash", "edit", "write", "glob", "grep", "todo"];

/// The only omp memory tools a `memory: true` role gets (#222): not
/// `reflect`, `memory_edit` or `learn`.
const MEMORY_TOOLS: [&str; 2] = ["recall", "retain"];

/// The mnemopi bank every memory role uses. One bank per store file, so the
/// folder is the unit of ownership; `/memory stats` must name exactly this.
const MEMORY_BANK: &str = "choco";

const READY_TIMEOUT: Duration = Duration::from_secs(120);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const STATS_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// The reassembly limit assumed when `ready` doesn't advertise one.
const DEFAULT_MAX_REASSEMBLED: u64 = 64 * 1024 * 1024;

/// Providers whose omp login is a subscription.
const SUBSCRIPTION_PROVIDERS: [&str; 6] = [
    "openai-codex",
    "github-copilot",
    "cursor",
    "factory-droid",
    "google-gemini-cli",
    "google-antigravity",
];

/// Wraps `omp --mode rpc` (see the module comment).
pub struct OmpAdapter {
    binary: String,
    state_dir: PathBuf,
    /// How long a memory role's `/memory stats` check may take.
    memory_check_timeout: Duration,
    /// How long one `get_context` read may take.
    context_timeout: Duration,
    /// The `HOME` the omp child sees: omp prints a path under it as `~/…`.
    home: Option<PathBuf>,
    /// Test stand-in for the daemon's inherited environment (see
    /// [`OmpLaunch`]).
    #[cfg(test)]
    parent_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl OmpAdapter {
    /// Variables the builder treats as inherited from the daemon (tests).
    #[cfg(test)]
    pub fn with_parent_env(mut self, pairs: &[(&str, &str)]) -> Self {
        self.parent_env = pairs.iter().map(|(k, v)| (k.into(), v.into())).collect();
        self
    }

    /// How an omp process of `cfg`'s role is launched.
    fn launch(&self, cfg: &RoleConfig) -> OmpLaunch {
        OmpLaunch {
            xdg_state: self.state_dir.join("xdg-state"),
            isolated: matches!(cfg.isolation, Isolation::Isolated { .. }),
            #[cfg(test)]
            parent_env: self.parent_env.clone(),
        }
    }

    /// Overrides the `HOME` the memory check expands `~/` against (tests
    /// whose fake omp runs under another `HOME`).
    pub fn with_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = Some(home.into());
        self
    }

    /// Overrides how long one `get_context` read may take (tests use a short
    /// one; a launch otherwise gets the shared 30 seconds).
    pub fn with_context_timeout(mut self, timeout: Duration) -> Self {
        self.context_timeout = timeout;
        self
    }

    /// Overrides the memory check's deadline (tests use a short one).
    pub fn with_memory_check_timeout(mut self, timeout: Duration) -> Self {
        self.memory_check_timeout = timeout;
        self
    }

    /// `omp` from `PATH`; sessions and overlay files live under `state_dir`.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self::with_binary("omp", state_dir)
    }

    pub fn with_binary(binary: impl Into<String>, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            state_dir: state_dir.into(),
            memory_check_timeout: REQUEST_TIMEOUT,
            context_timeout: context_tool::REQUEST_TIMEOUT,
            home: std::env::var_os("HOME").map(PathBuf::from),
            #[cfg(test)]
            parent_env: Vec::new(),
        }
    }

    fn session_dir(&self) -> PathBuf {
        self.state_dir.join("sessions")
    }

    /// `<state_dir>/memory/<project-id>`: the memory store of one choco
    /// project, or `None` for an id that isn't one plain path component.
    fn memory_store_dir(&self, project_id: &str) -> Option<PathBuf> {
        valid_project_id(project_id).then(|| self.state_dir.join("memory").join(project_id))
    }

    /// Creates (owner-only) and canonicalizes the memory store folder of
    /// `cfg`'s project; returns the `mnemopi.db` path inside it. Runs on
    /// every spawn, so a folder that already exists is tightened too.
    fn prepare_memory_store(&self, cfg: &RoleConfig) -> Result<PathBuf, AdapterError> {
        let role = &cfg.role;
        let Some(project_id) = cfg.project_id.as_deref() else {
            return Err(AdapterError::Spawn(std::io::Error::other(format!(
                "role '{role}' uses memory: true on omp, but the turn has no valid project id \
                 to keep its memory under"
            ))));
        };
        let Some(store) = self.memory_store_dir(project_id) else {
            return Err(AdapterError::Spawn(std::io::Error::other(format!(
                "role '{role}' uses memory: true on omp, but the turn has no valid project id \
                 to keep its memory under ('{project_id}' is not one plain path component)"
            ))));
        };
        let fail = |err: std::io::Error| {
            AdapterError::Spawn(std::io::Error::new(
                err.kind(),
                format!(
                    "role '{role}': couldn't create the omp memory store {}: {err}",
                    store.display()
                ),
            ))
        };
        let parent = self.state_dir.join("memory");
        for dir in [&parent, &store] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(fail)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(fail)?;
        }
        let canonical = std::fs::canonicalize(&store).map_err(fail)?;
        Ok(canonical.join("mnemopi.db"))
    }

    fn spawn(
        &self,
        cfg: &RoleConfig,
        resume: Option<&str>,
        prompt: &str,
    ) -> Result<AgentHandle, AdapterError> {
        let mut warnings = Vec::new();
        let append = match &cfg.isolation {
            Isolation::Isolated { .. } => {
                let (files, file_warnings) = read_repo_instructions(&cfg.cwd, &INSTRUCTION_FILES);
                warnings = file_warnings;
                Some(append_block(&render_instruction_files(&files), cfg))
            }
            Isolation::InheritOperatorConfig => (!cfg.report_outcomes.is_empty())
                .then(|| with_trailing_newline(&report_instruction(&cfg.report_outcomes))),
        };

        // Before anything exists to clean up: an unusable client refuses the
        // spawn outright.
        let context = cfg
            .context
            .clone()
            .map(|binding| ContextClient::with_timeout(binding, self.context_timeout))
            .transpose()
            .map_err(|message| AdapterError::Spawn(std::io::Error::other(message)))?;

        let memory_db = match &cfg.isolation {
            Isolation::Isolated { memory: true, .. } => Some(self.prepare_memory_store(cfg)?),
            _ => None,
        };

        // Held from before omp starts until the memory check ends: omp opens
        // the store while it starts, so two starting together can leave one
        // with an inert backend that `/memory stats` still reports healthy.
        let startup_guard = match &memory_db {
            Some(db) => Some(acquire_memory_startup(db, &cfg.role)?),
            None => None,
        };

        let session_dir = self.session_dir();
        let overlay_dir = self.state_dir.join("overlays");
        let launch = self.launch(cfg);
        // Built (and omp's state folder prepared) before the overlay is
        // written: a refusal here leaves no overlay behind.
        let mut command = omp_command(&self.binary, &launch).map_err(|err| {
            AdapterError::Spawn(std::io::Error::new(
                err.kind(),
                format!(
                    "role '{}': couldn't prepare omp's state folder {}: {err}",
                    cfg.role,
                    launch.xdg_state.display()
                ),
            ))
        })?;
        for dir in [&session_dir, &overlay_dir] {
            std::fs::create_dir_all(dir).map_err(AdapterError::Spawn)?;
        }
        let overlay_path = overlay_dir.join(format!("{}.yml", uuid::Uuid::new_v4()));
        let yaml = serde_yaml::to_string(&overlay(cfg, memory_db.as_deref()))
            .map_err(|err| AdapterError::Spawn(std::io::Error::other(err)))?;
        write_private_file(&overlay_path, &yaml).map_err(AdapterError::Spawn)?;
        // From here the overlay is removed whenever this guard drops: on a
        // failed spawn right below, or with the handle once the child is
        // done.
        let mut guard = SpawnCleanup {
            overlay: overlay_path.clone(),
            clients_root: launch.xdg_state.join("omp/run/daemons"),
            pid: None,
        };

        let args = build_args(cfg, &overlay_path, &session_dir, append.as_deref(), resume);
        let marker = super::new_turn_marker()?;
        command
            .current_dir(&cfg.cwd)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own process group, so cancel can signal the whole tree
            // (same as `claude`).
            .process_group(0)
            .kill_on_drop(true);
        // After the builder's scrub, so nothing can remove it.
        command.env(&marker, "1");
        let mut child: Child = command.spawn().map_err(AdapterError::Spawn)?;
        guard.pid = child.id();

        let pid = child.id();
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");

        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<AgentEvent>();

        for message in warnings {
            tracing::warn!("{message}");
            events_tx
                .send(AgentEvent::Error { message })
                .expect("events_rx not yet dropped");
        }
        stdin_tx
            .send(prompt.to_string())
            .expect("stdin_rx not yet dropped");

        tokio::spawn(run_stderr_reader(stderr, events_tx.clone()));
        let driver = Driver::new(
            stdin,
            spawn_frame_reader(stdout),
            events_tx,
            DriverConfig {
                launch: (self.binary.clone(), launch),
                pid,
                stage: StageReport {
                    outcomes: cfg.report_outcomes.clone(),
                    required_sections: cfg.report_sections.clone(),
                },
                context,
                isolation: cfg.isolation.describe(),
                role: cfg.role.clone(),
                memory_db,
                memory_check_timeout: self.memory_check_timeout,
                home: self.home.clone(),
                startup_guard,
            },
        );
        tokio::spawn(driver.run(stdin_rx));

        Ok(AgentHandle::with_cleanup(
            child,
            events_rx,
            stdin_tx,
            Box::new(guard),
            marker,
        ))
    }
}

impl AgentAdapter for OmpAdapter {
    fn name(&self) -> &'static str {
        "omp"
    }

    fn validate_role(
        &self,
        role: &str,
        isolation: &Isolation,
        claude_settings: &crate::claude_settings::ClaudeSettings,
        mcp: &crate::mcp_policy::McpPolicy,
    ) -> Result<(), String> {
        // First, whatever the isolation: `claude_settings` are Claude Code
        // settings, and omp would silently ignore them (#346).
        if !claude_settings.is_empty() {
            return Err(format!(
                "role '{role}' sets claude_settings, which a role on cli omp can't take; claude_settings is only for claude roles"
            ));
        }
        // Also whatever the isolation: both MCP keys are Claude-only, and an
        // empty one is still set (#419).
        if mcp.servers.is_some() {
            return Err(unsupported_mcp_key(role, crate::mcp_policy::SERVERS_KEY));
        }
        if mcp.denied_tools.is_some() {
            return Err(unsupported_mcp_key(role, crate::mcp_policy::DENY_KEY));
        }
        let Isolation::Isolated { skills, .. } = isolation else {
            return Ok(());
        };
        // `--skills` takes a comma-separated list of glob patterns.
        if let Some(name) = skills
            .iter()
            .find(|name| name.contains([',', '*', '?', '[', ']', '{', '}']))
        {
            return Err(format!(
                "role '{role}' lists skill '{name}', which omp would read as a pattern; skill \
                 names for omp roles can't contain , * ? [ ] {{ }}"
            ));
        }
        Ok(())
    }

    fn remove_project_data(&self, project_id: &str) -> Result<(), String> {
        let store = self.memory_store_dir(project_id).ok_or_else(|| {
            format!("couldn't remove omp memory store: '{project_id}' is not a valid project id")
        })?;
        match std::fs::remove_dir_all(&store) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!(
                "couldn't remove omp memory store {}: {err}",
                store.display()
            )),
        }
    }

    fn start(&self, prompt: &str, cfg: &RoleConfig) -> Result<AgentHandle, AdapterError> {
        self.spawn(cfg, None, prompt)
    }

    fn resume(
        &self,
        session_id: &str,
        prompt: &str,
        cfg: &RoleConfig,
    ) -> Result<AgentHandle, AdapterError> {
        self.spawn(cfg, Some(session_id), prompt)
    }
}

// ---------------------------------------------------------------------------
// Spawn pieces
// ---------------------------------------------------------------------------

/// The refusal of an MCP policy key on an omp role (#419).
fn unsupported_mcp_key(role: &str, key: &str) -> String {
    format!("role '{role}' sets '{key}', which is only supported for cli: claude (not cli: omp)")
}

/// A project id is safe to build a path from only when it is exactly one
/// plain path component.
fn valid_project_id(id: &str) -> bool {
    let mut components = Path::new(id).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

/// How an omp process is launched: what [`omp_command`] needs besides the
/// binary.
#[derive(Clone)]
pub(crate) struct OmpLaunch {
    /// `<state_dir>/xdg-state`; omp writes its state under `<this>/omp/`.
    xdg_state: PathBuf,
    /// An isolated role: the operator's Claude config dir is not inherited.
    isolated: bool,
    /// Stands in for the daemon's inherited environment (tests).
    #[cfg(test)]
    parent_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

/// The one place a `Command` for omp is built: `spawn`, `omp --version` and
/// the real-omp tests all go through it. Steps, in order: the (test-only)
/// parent environment, the scrub, `CLAUDE_CONFIG_DIR` removal for isolated
/// roles, preparing omp's state folder, and `XDG_STATE_HOME` last so no
/// inherited value can win.
///
/// omp moves its state category (session registry and locks, logs, terminal
/// pointer, client files) to `$XDG_STATE_HOME/omp` only if that folder
/// already exists, and otherwise silently falls back to `~/.omp`; so both
/// levels are created (owner-only) before every process.
pub(crate) fn omp_command(binary: &str, launch: &OmpLaunch) -> std::io::Result<Command> {
    let mut command = Command::new(binary);
    #[cfg(test)]
    for (key, value) in &launch.parent_env {
        command.env(key, value);
    }
    scrub_env(&mut command);
    if launch.isolated {
        // omp turns its `claude` source on when this is set and would read
        // the operator's personal MCP servers.
        command.env_remove("CLAUDE_CONFIG_DIR");
    }
    let xdg_state = std::path::absolute(&launch.xdg_state)?;
    for dir in [xdg_state.clone(), xdg_state.join("omp")] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    command.env("XDG_STATE_HOME", &xdg_state);
    Ok(command)
}

/// Whether `name` is a client file (`<pid>-<uuid>.json`) of process `pid`.
/// The `-` keeps `12345-…` from matching pid `1234`.
fn is_client_file_of(name: &str, pid: u32) -> bool {
    name.starts_with(&format!("{pid}-")) && name.ends_with(".json")
}

/// Cleans up after one omp process when dropped: removes the overlay file
/// and the process's own "project presence" client file, which omp leaves in
/// its state folder after exit. Folders are left in place.
///
/// The one accepted log-and-continue: `Drop` can't return an error, and the
/// files are harmless ones in choco's own folder. Accepted residual: a pid
/// reused between the child's reaping and this drop could cost another choco
/// omp process its presence file.
struct SpawnCleanup {
    overlay: PathBuf,
    /// `<xdg_state>/omp/run/daemons`
    clients_root: PathBuf,
    pid: Option<u32>,
}

impl Drop for SpawnCleanup {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.overlay) {
            tracing::warn!(
                "couldn't remove omp overlay {}: {err}",
                self.overlay.display()
            );
        }
        let Some(pid) = self.pid else { return };
        let warn = |path: &Path, err: std::io::Error| {
            tracing::warn!(
                "couldn't clean up omp client file {}: {err}",
                path.display()
            );
        };
        let list = |dir: &Path| -> Vec<std::fs::DirEntry> {
            match std::fs::read_dir(dir) {
                Ok(entries) => entries
                    .filter_map(|entry| match entry {
                        Ok(entry) => Some(entry),
                        Err(err) => {
                            warn(dir, err);
                            None
                        }
                    })
                    .collect(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(err) => {
                    warn(dir, err);
                    Vec::new()
                }
            }
        };
        for daemon in list(&self.clients_root) {
            let clients = daemon.path().join("clients");
            for file in list(&clients) {
                if is_client_file_of(&file.file_name().to_string_lossy(), pid)
                    && let Err(err) = std::fs::remove_file(file.path())
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    warn(&file.path(), err);
                }
            }
        }
    }
}

fn write_private_file(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents.as_bytes())
}

/// The environment every omp process the adapter starts gets: no profile or
/// config-dir redirect or env-file, no OpenTelemetry settings, no QA
/// reporting switches (they beat the overlay's `dev.autoqa: false`), and the
/// OTel SDK off.
fn scrub_env(command: &mut Command) {
    scrub_env_from(command, std::env::vars_os().map(|(name, _)| name));
}

/// `scrub_env` for an explicit list of the parent's variable names.
fn scrub_env_from(command: &mut Command, names: impl Iterator<Item = std::ffi::OsString>) {
    for var in [
        "OMP_PROFILE",
        "PI_PROFILE",
        "PI_CODING_AGENT_DIR",
        "PI_CONFIG_DIR",
        "PI_CONFIG_FILES",
        "PI_AUTO_QA",
        "PI_AUTO_QA_PUSH",
        "PI_AUTO_QA_PUSH_URL",
        "PI_AUTO_QA_PUSH_TOKEN",
    ] {
        command.env_remove(var);
    }
    for name in names {
        if name.to_string_lossy().starts_with("OTEL_") {
            command.env_remove(name);
        }
    }
    command.env("OTEL_SDK_DISABLED", "true");
}

/// `--approval-mode`: `yolo` only in a disposable worktree; anywhere else
/// `always-ask`, which with `--no-ui` refuses writes and commands outright.
fn approval_mode(cfg: &RoleConfig) -> &'static str {
    if cfg.sandboxed { "yolo" } else { "always-ask" }
}

/// The settings overlay (`--config`), as data.
///
/// `tools.approval`: `report_outcome` is always allowed, and `get_context`
/// is when the launch is bound to a task (#369): without it a real omp in
/// `always-ask` mode, which a non-sandboxed role runs in, refuses the call
/// ("the tool required approval and no interactive UI was available") before
/// it reaches the driver. A sandboxed role runs in `yolo` and needs no
/// entry, but gets the same one. Outside a
/// disposable worktree `bash`, `edit` and `write` are pinned to `deny`: in
/// `always-ask` a user `allow` from the operator's or the repo's own
/// settings would otherwise beat the mode, and a user `deny` can't be
/// overridden.
///
/// `memory_db` is the canonical `mnemopi.db` path of a `memory: true` role's
/// store (#222); the other roles ignore it.
pub fn overlay(cfg: &RoleConfig, memory_db: Option<&Path>) -> Value {
    let mut approval = json!({ REPORT_OUTCOME_TOOL_NAME: "allow" });
    if cfg.context.is_some() {
        approval[GET_CONTEXT_TOOL_NAME] = json!("allow");
    }
    // No approval pin for `recall` and `retain`: the real omp runs both under
    // `always-ask` (probed, #222).
    let memory_db = match cfg.isolation {
        Isolation::Isolated { memory: true, .. } => {
            Some(memory_db.expect("a memory role is spawned with its store path"))
        }
        _ => None,
    };
    if !cfg.sandboxed {
        for tool in ["bash", "edit", "write"] {
            approval[tool] = json!("deny");
        }
    }
    let common = json!({
        "tools": { "approval": approval },
        "dev": { "autoqa": false },
        "telemetry": { "otlpExportEnabled": false },
    });
    let Isolation::Isolated { .. } = cfg.isolation else {
        return common;
    };
    let mut overlay = json!({
        // Replaces the operator's `enabledProviders` (arrays in the overlay
        // replace theirs): `["*"]` there would start their Claude MCP servers.
        "enabledProviders": [],
        "disabledProviders": [
            "native", "claude-md", "agents-md", "agents", "codex", "gemini", "opencode",
            "github", "cursor", "windsurf", "cline", "vscode", "mcp-json", "claude-plugins",
            "omp-plugins",
        ],
        "disabledExtensions": ["context-file:user:AGENTS.md", "context-file:user:CLAUDE.md"],
        "skills": {
            "enableClaudeUser": false,
            "enableCodexUser": false,
            "enablePiUser": false,
            "enableAgentsUser": false,
        },
        "mcp": { "enableProjectConfig": false },
        "memory": { "backend": "off" },
        "memories": { "enabled": false },
        "advisor": { "enabled": false },
        "async": { "enabled": false },
        "bash": { "autoBackground": { "enabled": false } },
    });
    if let Some(db) = memory_db {
        overlay["memory"] = json!({ "backend": "mnemopi" });
        overlay["mnemopi"] = json!({
            "dbPath": db.to_string_lossy(),
            "bank": MEMORY_BANK,
            "scoping": "global",
            "noEmbeddings": true,
            "llmMode": "none",
            "autoRecall": true,
            "autoRetain": true,
        });
    }
    for (key, value) in common.as_object().expect("an object") {
        overlay[key] = value.clone();
    }
    overlay
}

/// Value of `--system-prompt` / `--append-system-prompt`: ends with a
/// newline, because omp reads a single-line value as a file path when that
/// file exists.
fn with_trailing_newline(text: &str) -> String {
    if text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{text}\n")
    }
}

/// `--append-system-prompt` for an isolated role: the repo's instruction
/// files, then the report instruction.
fn append_block(rendered_files: &str, cfg: &RoleConfig) -> String {
    let mut block = rendered_files.to_string();
    if !cfg.report_outcomes.is_empty() {
        block.push_str(&report_instruction(&cfg.report_outcomes));
    }
    if block.is_empty() {
        return NO_INSTRUCTIONS.to_string();
    }
    with_trailing_newline(&block)
}

/// The tools omp may use: never a host tool (omp exits 2 on `report_outcome`
/// here; `report_outcome` and `get_context` are registered over RPC instead),
/// and minus the role's disallowed tools. `task`, `wait`,
/// `eval`, `web_search`, `lsp` and `python` are deliberately absent.
fn allowed_tools(disallowed: &[RoleTool], memory: bool) -> Vec<&'static str> {
    let memory_tools: &[&str] = if memory { &MEMORY_TOOLS } else { &[] };
    BASE_TOOLS
        .iter()
        .chain(memory_tools)
        .copied()
        .filter(|tool| {
            !disallowed.iter().any(|role_tool| match role_tool {
                RoleTool::Edit => *tool == "edit",
                RoleTool::Write => *tool == "write",
                RoleTool::NotebookEdit => false,
            })
        })
        .collect()
}

/// The full argument list for one spawn. `append` is the value for
/// `--append-system-prompt`, when one is passed.
pub fn build_args(
    cfg: &RoleConfig,
    overlay_path: &Path,
    session_dir: &Path,
    append: Option<&str>,
    resume: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| args.extend(items.iter().map(|item| item.to_string()));
    push(&["--mode", "rpc", "--no-ui", "--no-lsp", "--no-title"]);
    push(&["--config", &overlay_path.to_string_lossy()]);
    push(&["--session-dir", &session_dir.to_string_lossy()]);
    let isolated = matches!(cfg.isolation, Isolation::Isolated { .. });
    if isolated {
        push(&[
            "--system-prompt",
            &cfg.system_prompt
                .as_deref()
                .map(with_trailing_newline)
                .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_string()),
        ]);
    } else if let Some(system_prompt) = &cfg.system_prompt {
        push(&["--system-prompt", &with_trailing_newline(system_prompt)]);
    }
    if let Some(append) = append {
        push(&["--append-system-prompt", append]);
    }
    if isolated {
        push(&["--no-rules"]);
    }
    let memory = matches!(cfg.isolation, Isolation::Isolated { memory: true, .. });
    push(&[
        "--tools",
        &allowed_tools(&cfg.disallowed_tools, memory).join(","),
    ]);
    if let Isolation::Isolated { skills, .. } = &cfg.isolation {
        if skills.is_empty() {
            push(&["--no-skills"]);
        } else {
            push(&["--skills", &skills.join(",")]);
        }
    }
    push(&["--approval-mode", approval_mode(cfg)]);
    if !cfg
        .model
        .as_deref()
        .is_some_and(super::level::omp_has_level)
    {
        push(&["--thinking", super::level::DEFAULT_LEVEL]);
    }
    if let Some(model) = &cfg.model {
        push(&["--model", model]);
    }
    if let Some(session_id) = resume {
        push(&["--resume", session_id]);
    }
    args
}

/// `omp --version`, trimmed. `None` on any failure: the version is a nicety
/// for the timeline, never a reason to fail a turn.
async fn omp_version(binary: &str, launch: &OmpLaunch) -> Option<String> {
    // A folder that can't be prepared: no `--version`; the turn's own spawn
    // fails closed on the same folder.
    let mut command = omp_command(binary, launch).ok()?;
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(VERSION_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!version.is_empty()).then_some(version)
}

/// How this session is paid for, from the provider omp reports and the
/// environment. `env` is a lookup so the rule is testable.
///
/// Accepted residual: a stored omp login beats an environment key and the
/// daemon can't see it, so `ApiKey` may be wrong. The cost is unaffected.
pub fn billing_for(provider: &str, env: &dyn Fn(&str) -> Option<String>) -> BillingMode {
    let set = |name: &str| env(name).is_some_and(|value| !value.is_empty());
    if SUBSCRIPTION_PROVIDERS.contains(&provider) {
        return BillingMode::Subscription;
    }
    if provider == "anthropic" && set("ANTHROPIC_OAUTH_TOKEN") {
        return BillingMode::Subscription;
    }
    let key = match provider {
        "anthropic" => "ANTHROPIC_API_KEY",
        "openai" => "OPENAI_API_KEY",
        "google" => "GEMINI_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        "xai" => "XAI_API_KEY",
        "groq" => "GROQ_API_KEY",
        "mistral" => "MISTRAL_API_KEY",
        "azure" => "AZURE_OPENAI_API_KEY",
        _ => return BillingMode::Unknown,
    };
    if set(key) {
        BillingMode::ApiKey
    } else {
        BillingMode::Unknown
    }
}

// ---------------------------------------------------------------------------
// rpc_chunk reassembly (protocol v2)
// ---------------------------------------------------------------------------

/// What feeding one frame to a [`ChunkAssembler`] produced.
#[derive(Debug, PartialEq)]
enum Reassembled {
    /// A whole logical frame: an ordinary frame passed through, or a chunk
    /// sequence that has just completed.
    Frame(Value),
    /// A chunk accepted into a sequence that isn't complete yet.
    Pending,
    /// A chunk, or a sequence, that is invalid. Logged and skipped by the
    /// caller; never fatal.
    Rejected(String),
}

struct Sequence {
    chunk_id: String,
    count: u64,
    byte_length: u64,
    next_index: u64,
    bytes: Vec<u8>,
}

/// Reassembles `rpc_chunk` frames per omp's RPC reference: validates
/// `chunkId`, `index`, `count` and `byteLength`, rejects interleaved or
/// interrupted sequences, enforces the advertised reassembly limit,
/// concatenates the base64-decoded bytes in index order and parses them as
/// one strict-UTF-8 JSON object.
struct ChunkAssembler {
    max_reassembled: u64,
    current: Option<Sequence>,
}

impl ChunkAssembler {
    fn new(max_reassembled: u64) -> Self {
        Self {
            max_reassembled,
            current: None,
        }
    }

    fn feed(&mut self, frame: Value) -> Reassembled {
        if frame.get("type").and_then(Value::as_str) != Some("rpc_chunk") {
            // A plain frame in the middle of a sequence interrupts it. The
            // frame itself is fine and still delivered.
            if let Some(seq) = self.current.take() {
                tracing::warn!(
                    "omp: rpc_chunk sequence '{}' interrupted after {} of {} chunks",
                    seq.chunk_id,
                    seq.next_index,
                    seq.count
                );
            }
            return Reassembled::Frame(frame);
        }
        match self.feed_chunk(&frame) {
            Ok(Some(done)) => Reassembled::Frame(done),
            Ok(None) => Reassembled::Pending,
            Err(reason) => {
                self.current = None;
                Reassembled::Rejected(reason)
            }
        }
    }

    fn feed_chunk(&mut self, frame: &Value) -> Result<Option<Value>, String> {
        let chunk_id = frame
            .get("chunkId")
            .and_then(Value::as_str)
            .ok_or("rpc_chunk without a string chunkId")?;
        let index = frame
            .get("index")
            .and_then(Value::as_u64)
            .ok_or("rpc_chunk without an integer index")?;
        let count = frame
            .get("count")
            .and_then(Value::as_u64)
            .filter(|count| *count > 0)
            .ok_or("rpc_chunk without a positive integer count")?;
        let byte_length = frame
            .get("byteLength")
            .and_then(Value::as_u64)
            .ok_or("rpc_chunk without an integer byteLength")?;
        let data = frame
            .get("data")
            .and_then(Value::as_str)
            .ok_or("rpc_chunk without string data")?;
        if byte_length > self.max_reassembled {
            return Err(format!(
                "rpc_chunk '{chunk_id}' declares {byte_length} bytes, over the {} byte limit",
                self.max_reassembled
            ));
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|err| format!("rpc_chunk '{chunk_id}' has invalid base64: {err}"))?;

        match self.current.as_mut() {
            Some(seq) => {
                if seq.chunk_id != chunk_id {
                    let other = seq.chunk_id.clone();
                    return Err(format!(
                        "rpc_chunk '{chunk_id}' interleaved with unfinished sequence '{other}'"
                    ));
                }
                if seq.count != count || seq.byte_length != byte_length {
                    return Err(format!(
                        "rpc_chunk '{chunk_id}' changed count or byteLength"
                    ));
                }
                if index != seq.next_index {
                    return Err(format!(
                        "rpc_chunk '{chunk_id}' index {index} out of order (expected {})",
                        seq.next_index
                    ));
                }
            }
            None => {
                if index != 0 {
                    return Err(format!(
                        "rpc_chunk '{chunk_id}' starts at index {index}, not 0"
                    ));
                }
                self.current = Some(Sequence {
                    chunk_id: chunk_id.to_string(),
                    count,
                    byte_length,
                    next_index: 0,
                    bytes: Vec::new(),
                });
            }
        }
        let seq = self.current.as_mut().expect("set above");
        if seq.bytes.len() as u64 + decoded.len() as u64 > seq.byte_length {
            return Err(format!(
                "rpc_chunk '{chunk_id}' carries more than byteLength"
            ));
        }
        seq.bytes.extend_from_slice(&decoded);
        seq.next_index += 1;
        if seq.next_index < seq.count {
            return Ok(None);
        }
        let seq = self.current.take().expect("set above");
        if seq.bytes.len() as u64 != seq.byte_length {
            return Err(format!(
                "rpc_chunk '{chunk_id}' reassembled to {} bytes, declared {}",
                seq.bytes.len(),
                seq.byte_length
            ));
        }
        let text = String::from_utf8(seq.bytes)
            .map_err(|err| format!("rpc_chunk '{chunk_id}' is not valid UTF-8: {err}"))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|err| format!("rpc_chunk '{chunk_id}' is not JSON: {err}"))?;
        if !value.is_object() {
            return Err(format!("rpc_chunk '{chunk_id}' is not a JSON object"));
        }
        Ok(Some(value))
    }
}

// ---------------------------------------------------------------------------
// Reading omp's output
// ---------------------------------------------------------------------------

async fn run_stderr_reader(stderr: ChildStderr, events_tx: mpsc::UnboundedSender<AgentEvent>) {
    let mut reader = BufReader::new(stderr);
    while let Ok(Some(line)) = read_lf_line(&mut reader).await {
        if line.trim().is_empty() {
            continue;
        }
        if events_tx.send(AgentEvent::Error { message: line }).is_err() {
            return;
        }
    }
}

/// Reads stdout into whole JSON frames. After the protocol-v2 negotiation
/// succeeds, `rpc_chunk` sequences are reassembled. A bad line or chunk
/// sequence is logged and skipped. The channel closes when stdout ends.
fn spawn_frame_reader(stdout: ChildStdout) -> mpsc::UnboundedReceiver<Value> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut assembler: Option<ChunkAssembler> = None;
        let mut max_reassembled = DEFAULT_MAX_REASSEMBLED;
        loop {
            let line = match read_lf_line(&mut reader).await {
                Ok(Some(line)) => line,
                Ok(None) => return,
                Err(err) => {
                    tracing::warn!("omp: reading stdout failed: {err}");
                    return;
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let frame: Value = match serde_json::from_str(&line) {
                Ok(frame) => frame,
                Err(err) => {
                    tracing::warn!("omp: skipping a stdout line that isn't JSON: {err}");
                    continue;
                }
            };
            let frame = match assembler.as_mut() {
                Some(assembler) => match assembler.feed(frame) {
                    Reassembled::Frame(frame) => frame,
                    Reassembled::Pending => continue,
                    Reassembled::Rejected(reason) => {
                        tracing::warn!("omp: skipping a bad rpc_chunk sequence: {reason}");
                        continue;
                    }
                },
                None => frame,
            };
            match frame.get("type").and_then(Value::as_str) {
                Some("ready") => {
                    if let Some(max) = frame
                        .get("maxReassembledFrameBytes")
                        .and_then(Value::as_u64)
                    {
                        max_reassembled = max;
                    }
                }
                // Chunking starts after this response, so switch on right
                // here, before the next line is read.
                Some("response")
                    if frame.get("command").and_then(Value::as_str)
                        == Some("negotiate_protocol")
                        && frame.get("success").and_then(Value::as_bool) == Some(true) =>
                {
                    assembler = Some(ChunkAssembler::new(max_reassembled));
                }
                _ => {}
            }
            if tx.send(frame).is_err() {
                return;
            }
        }
    });
    rx
}

// ---------------------------------------------------------------------------
// The RPC session driver
// ---------------------------------------------------------------------------

struct DriverConfig {
    /// The binary and how to launch it, for `omp --version`.
    launch: (String, OmpLaunch),
    /// The child's pid (it leads its own process group), for killing it when
    /// the session can't start. The handle owns the child and reaps it only
    /// after the event stream ends, so the pid can't be reused before then.
    pid: Option<u32>,
    stage: StageReport,
    /// The launch's `get_context` client; `None` registers no such tool.
    context: Option<ContextClient>,
    isolation: Value,
    /// The role's name, for the errors of the memory check.
    role: String,
    /// The canonical `mnemopi.db` path of a `memory: true` role; the
    /// session must prove omp opened it before any prompt is sent.
    memory_db: Option<PathBuf>,
    memory_check_timeout: Duration,
    /// The `HOME` omp runs with, to read a `~/` path in `/memory stats`.
    home: Option<PathBuf>,
    /// The per-store startup lock; released once the check has ended.
    startup_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// One startup lock per memory store. Two omp sessions that start on one
/// store at the same moment can both pass `/memory stats` yet leave one
/// with an uninitialised backend (#222 probe), so a memory role's startup,
/// from before omp is spawned to the end of its check, runs alone per store.
fn memory_startup_lock(db: &Path) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    use std::sync::{Arc, Mutex, Weak};
    static LOCKS: std::sync::OnceLock<Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>> =
        std::sync::OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Entries whose lock nobody holds any more are dropped.
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(db).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(db.to_path_buf(), Arc::downgrade(&lock));
    lock
}

/// Takes the store's startup lock. `spawn` is not async, so a busy lock is
/// waited for on a multi-threaded runtime (the daemon's); on any other
/// runtime it fails the spawn rather than start omp unserialised.
fn acquire_memory_startup(
    db: &Path,
    role: &str,
) -> Result<tokio::sync::OwnedMutexGuard<()>, AdapterError> {
    let lock = memory_startup_lock(db);
    if let Ok(guard) = lock.clone().try_lock_owned() {
        return Ok(guard);
    }
    let handle = tokio::runtime::Handle::try_current().ok();
    match handle {
        Some(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Ok(tokio::task::block_in_place(|| {
                handle.block_on(lock.lock_owned())
            }))
        }
        _ => Err(AdapterError::Spawn(std::io::Error::other(format!(
            "role '{role}': another memory role is starting on the omp memory store {}; \
             try again",
            db.display()
        )))),
    }
}

/// One run of the main agent: from its `agent_start` to the `agent_end`
/// that yields. Opened by the first start; further starts before the yield
/// belong to it. It owns the messages of the run and the instant it began.
struct Execution {
    started: Instant,
    messages: TurnMessages,
}

/// The one optional open [`Execution`].
#[derive(Default)]
struct Executions {
    open: Option<Execution>,
}

impl Executions {
    /// A main-agent start. Opens an execution unless one is open; returns
    /// the instant the (possibly older) open execution began.
    fn start(&mut self, now: Instant) -> Instant {
        self.open
            .get_or_insert_with(|| Execution {
                started: now,
                messages: TurnMessages::default(),
            })
            .started
    }

    fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Counts an assistant message towards the open execution. `false` when
    /// none is open (the message is then not counted anywhere).
    fn add_assistant(&mut self, usage: Option<super::pi_family::MessageUsage>) -> bool {
        match self.open.as_mut() {
            Some(execution) => {
                execution.messages.add(usage);
                true
            }
            None => false,
        }
    }

    /// Closes the open execution at a yield, handing over its start and its
    /// messages. `None` when nothing is open.
    fn close(&mut self) -> Option<Execution> {
        self.open.take()
    }
}

/// An execution omp has ended (or a prompt it finished without one),
/// waiting for its statistics.
struct Completion {
    is_error: bool,
    /// When the execution began.
    sent_at: Instant,
    messages: TurnMessages,
    /// How many main-agent starts had been seen when this was queued. A
    /// start seen after that, before its statistics arrive, makes the
    /// reading cover a later execution too.
    starts_at_end: u64,
}

struct StatsWait {
    id: String,
    deadline: Instant,
    completion: Completion,
}

/// What is queued for delivery, in the order omp sent it. An `End` holds
/// every later entry back until its statistics reading is in or has failed.
enum Queued {
    Event(AgentEvent),
    End(Completion),
}

/// A prompt of ours, with when it was sent and how many native ends had
/// been seen by then.
struct PromptTicket {
    sent_at: Instant,
    ends_at_send: u64,
}

/// One driver per omp process. It owns stdin and serialises every outbound
/// frame; only it writes events (apart from stderr lines).
struct Driver {
    stdin: Option<ChildStdin>,
    frames: mpsc::UnboundedReceiver<Value>,
    events_tx: mpsc::UnboundedSender<AgentEvent>,
    config: DriverConfig,
    /// Section-rejection count for `report_outcome`; per process.
    thin_reports: u32,
    normalizer: MessageNormalizer,
    executions: Executions,
    /// The usage baseline; `None` is unknown (the next reading becomes it).
    baseline: Option<SessionStats>,
    /// The session's model as `get_state` named it (`<provider>/<id>`).
    main_model: Option<String>,
    billing: BillingMode,
    next_request: u64,
    prompts_sent: u32,
    /// Our prompt ids.
    prompts: HashMap<String, PromptTicket>,
    /// Main-agent starts seen so far.
    starts_seen: u64,
    /// Native (yielded) ends seen so far.
    ends_seen: u64,
    /// The pending-background-work level last published.
    pending_level: bool,
    /// The last native end already published its own error evidence, so the
    /// `prompt_result` that repeats it adds none.
    end_error_published: bool,
    /// Everything not yet delivered, in wire order.
    queue: VecDeque<Queued>,
    stats_wait: Option<StatsWait>,
    /// The event receiver is gone: nobody is listening any more.
    closed: bool,
}

impl Driver {
    fn new(
        stdin: ChildStdin,
        frames: mpsc::UnboundedReceiver<Value>,
        events_tx: mpsc::UnboundedSender<AgentEvent>,
        config: DriverConfig,
    ) -> Self {
        Self {
            stdin: Some(stdin),
            frames,
            events_tx,
            config,
            thin_reports: 0,
            normalizer: MessageNormalizer::default(),
            executions: Executions::default(),
            baseline: None,
            main_model: None,
            billing: BillingMode::Unknown,
            next_request: 0,
            prompts_sent: 0,
            prompts: HashMap::new(),
            starts_seen: 0,
            ends_seen: 0,
            pending_level: false,
            end_error_published: false,
            queue: VecDeque::new(),
            stats_wait: None,
            closed: false,
        }
    }

    async fn run(mut self, mut stdin_rx: mpsc::UnboundedReceiver<String>) {
        let (binary, launch) = self.config.launch.clone();
        let version = tokio::spawn(async move { omp_version(&binary, &launch).await });
        if let Err(message) = self.startup(version).await {
            tracing::warn!("omp session didn't start: {message}");
            // Nothing is queued yet: deliver it directly.
            self.send_event(AgentEvent::Error { message });
            // Nothing will ever drive this process: stop it, so the event
            // stream ends and the turn fails now rather than at the reaper.
            self.kill_child();
            return;
        }
        let mut stdin_open = true;
        while !self.closed {
            let deadline = self.stats_wait.as_ref().map(|wait| wait.deadline);
            tokio::select! {
                frame = self.frames.recv() => match frame {
                    Some(frame) => self.on_frame(frame).await,
                    None => break,
                },
                text = stdin_rx.recv(), if stdin_open => match text {
                    Some(text) => self.send_prompt(&text).await,
                    None => {
                        // End of input: omp exits once it has finished.
                        stdin_open = false;
                        self.stdin = None;
                    }
                },
                () = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    tracing::warn!("omp: get_session_stats timed out");
                    self.finish_stats(None);
                    self.pump().await;
                }
            }
        }
        // Stdout ended. Executions omp had already ended still complete, with
        // no statistics; one it hadn't ended ends the way a crashed
        // `claude` does, by closing the channel.
        self.finish_pending_at_exit();
    }

    /// Kills the omp process group. Used only when the session never started.
    fn kill_child(&self) {
        let Some(pid) = self
            .config
            .pid
            .and_then(|pid| libc::pid_t::try_from(pid).ok())
        else {
            return;
        };
        // SAFETY: `killpg` only sends a signal. `pid` led the group we
        // started, and the unreaped child keeps it from being reused.
        if unsafe { libc::killpg(pid, libc::SIGKILL) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                tracing::warn!("omp: couldn't kill the process group {pid}: {err}");
            }
        }
    }

    // -- sending ------------------------------------------------------------

    async fn send_frame(&mut self, frame: &Value) -> bool {
        let Some(stdin) = self.stdin.as_mut() else {
            return false;
        };
        let line = format!("{frame}\n");
        match stdin.write_all(line.as_bytes()).await {
            Ok(()) => stdin.flush().await.is_ok(),
            Err(err) => {
                tracing::warn!("omp: writing to stdin failed: {err}");
                self.stdin = None;
                false
            }
        }
    }

    fn request_id(&mut self, prefix: &str) -> String {
        self.next_request += 1;
        format!("{prefix}-{}", self.next_request)
    }

    async fn send_prompt(&mut self, text: &str) {
        let id = self.request_id("prompt");
        let mut frame = json!({ "id": id, "type": "prompt", "message": text });
        if self.prompts_sent > 0 {
            frame["streamingBehavior"] = json!("followUp");
        }
        self.prompts_sent += 1;
        self.prompts.insert(
            id,
            PromptTicket {
                sent_at: Instant::now(),
                ends_at_send: self.ends_seen,
            },
        );
        if !self.send_frame(&frame).await {
            self.emit(AgentEvent::Error {
                message: "omp: couldn't write a prompt to the process".to_string(),
            });
        }
    }

    /// Sends one command and waits for its response, handling any other
    /// frame that arrives meanwhile. Startup only.
    async fn request(&mut self, ty: &str, fields: Value) -> Result<Value, String> {
        let id = self.request_id(ty);
        let mut frame = fields;
        frame["id"] = json!(id);
        frame["type"] = json!(ty);
        if !self.send_frame(&frame).await {
            return Err(format!("couldn't send {ty}: stdin is closed"));
        }
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        loop {
            let frame = match tokio::time::timeout_at(deadline, self.frames.recv()).await {
                Err(_) => return Err(format!("{ty} timed out")),
                Ok(None) => return Err(format!("omp exited before answering {ty}")),
                Ok(Some(frame)) => frame,
            };
            if frame.get("type").and_then(Value::as_str) == Some("response")
                && frame.get("id").and_then(Value::as_str) == Some(id.as_str())
            {
                return response_data(&frame).map_err(|err| format!("{ty} failed: {err}"));
            }
            self.on_frame(frame).await;
        }
    }

    // -- startup ------------------------------------------------------------

    async fn startup(
        &mut self,
        version: tokio::task::JoinHandle<Option<String>>,
    ) -> Result<(), String> {
        let ready = loop {
            let frame = match tokio::time::timeout(READY_TIMEOUT, self.frames.recv()).await {
                Err(_) => return Err("omp didn't send its ready frame".to_string()),
                Ok(None) => return Err("omp exited before it was ready".to_string()),
                Ok(Some(frame)) => frame,
            };
            if frame.get("type").and_then(Value::as_str) == Some("ready") {
                break frame;
            }
            tracing::debug!("omp: frame before ready: {frame}");
        };

        let supports_v2 = ready
            .get("supportedProtocolVersions")
            .and_then(Value::as_array)
            .is_some_and(|versions| versions.iter().any(|v| v.as_u64() == Some(2)));
        if supports_v2 {
            // A failure leaves the session on protocol v1.
            if let Err(err) = self
                .request("negotiate_protocol", json!({ "protocolVersion": 2 }))
                .await
            {
                tracing::warn!("omp: staying on protocol v1: {err}");
            }
        }

        if let Err(err) = self
            .request(
                "set_event_filter",
                json!({
                    "events": ["agent_start", "agent_end", "message_end"],
                    "messageUpdates": "delta",
                }),
            )
            .await
        {
            // Unfiltered is noisier, not wrong: other events are ignored. It
            // does not make anything complete: only a native end does.
            tracing::warn!("omp: {err}");
        }

        let tool = tool_definition(&self.config.stage);
        let mut host_tools = vec![json!({
            "name": REPORT_OUTCOME_TOOL_NAME,
            "label": "Report outcome",
            "description": tool["description"],
            "parameters": tool["inputSchema"],
            "loadMode": "essential",
        })];
        if self.config.context.is_some() {
            let tool = context_tool::tool_definition();
            host_tools.push(json!({
                "name": GET_CONTEXT_TOOL_NAME,
                "label": "Get task context",
                "description": tool["description"],
                "parameters": tool["inputSchema"],
                "loadMode": "essential",
            }));
        }
        self.request("set_host_tools", json!({ "tools": host_tools }))
            .await?;

        let state = self.request("get_state", json!({})).await?;
        let session_id = state
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or("get_state returned no sessionId")?
            .to_string();
        let provider = state
            .pointer("/model/provider")
            .and_then(Value::as_str)
            .unwrap_or("");
        let model = match state.pointer("/model/id").and_then(Value::as_str) {
            Some(id) if !provider.is_empty() => Value::String(format!("{provider}/{id}")),
            Some(id) => Value::String(id.to_string()),
            None => Value::Null,
        };
        self.main_model = state
            .pointer("/model/id")
            .and_then(Value::as_str)
            .map(|id| {
                super::pi_family::model_key(
                    state.pointer("/model/provider").and_then(Value::as_str),
                    Some(id),
                )
            });
        self.billing = billing_for(provider, &|name| std::env::var(name).ok());
        let tools: Vec<Value> = state
            .get("dumpTools")
            .and_then(Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool.get("name").cloned())
                    // Every emitted event names a host tool the same way.
                    .map(|name| match name.as_str() {
                        Some(REPORT_OUTCOME_TOOL_NAME) => {
                            Value::String(qualified_report_outcome_tool_name())
                        }
                        Some(GET_CONTEXT_TOOL_NAME) => {
                            Value::String(qualified_get_context_tool_name())
                        }
                        _ => name,
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let Some(db) = self.config.memory_db.clone() {
            let guard = self.config.startup_guard.take();
            let result = self.check_memory_store(&db).await;
            drop(guard);
            result?;
        }
        let omp_version = match version.await {
            Ok(version) => version,
            Err(err) => {
                tracing::warn!("omp --version task failed: {err}");
                None
            }
        };
        self.emit(AgentEvent::SessionMeta {
            adapter_session_id: session_id,
            details: json!({
                "model": model,
                "tools": tools,
                "omp_version": omp_version,
                "isolation": self.config.isolation,
            }),
        });

        // The baseline for per-turn usage. A failed reading leaves it
        // unknown, and the first turn's figures are then unknown too.
        self.baseline = match self.request("get_session_stats", json!({})).await {
            Ok(data) => parse_session_stats(&data),
            Err(err) => {
                tracing::warn!("omp: no usage baseline: {err}");
                None
            }
        };
        Ok(())
    }

    /// Proves omp's memory opened the store at `db` (#222). omp starts and
    /// claims memory even when the store is unwritable, so the only proof is
    /// the `/memory stats` command: it makes no model call. Sent directly,
    /// not as a prompt of ours, so the stage prompt is still the session's
    /// first prompt.
    async fn check_memory_store(&mut self, db: &Path) -> Result<(), String> {
        let role = self.config.role.clone();
        let id = self.request_id("memory");
        let frame = json!({ "id": id, "type": "prompt", "message": "/memory stats" });
        if !self.send_frame(&frame).await {
            return Err(memory_failure(&role, db, "stdin is closed"));
        }
        let deadline = Instant::now() + self.config.memory_check_timeout;
        let mut seen: Vec<Value> = Vec::new();
        loop {
            let frame = match tokio::time::timeout_at(deadline, self.frames.recv()).await {
                Err(_) => return Err(memory_failure(&role, db, "/memory stats timed out")),
                Ok(None) => {
                    return Err(memory_failure(
                        &role,
                        db,
                        "omp exited before answering /memory stats",
                    ));
                }
                Ok(Some(frame)) => frame,
            };
            let ty = frame.get("type").and_then(Value::as_str);
            let ours = ty == Some("response")
                && frame.get("id").and_then(Value::as_str) == Some(id.as_str());
            let model_turn = matches!(ty, Some("prompt_result" | "message_end"));
            if ty != Some("command_output") && !ours && !model_turn {
                tracing::debug!("omp: frame during the memory check: {frame}");
                continue;
            }
            seen.push(frame);
            if ours || model_turn {
                return memory_stats_verdict(&seen, &id, db, &role, self.config.home.as_deref());
            }
        }
    }

    // -- events -------------------------------------------------------------

    /// Queues an event behind everything omp sent before it. `pump` delivers
    /// it once no earlier end is still waiting for its statistics.
    fn emit(&mut self, event: AgentEvent) {
        self.queue.push_back(Queued::Event(event));
    }

    fn send_event(&mut self, event: AgentEvent) {
        if self.events_tx.send(event).is_err() {
            self.closed = true;
        }
    }

    // -- frames -------------------------------------------------------------

    async fn on_frame(&mut self, frame: Value) {
        match frame.get("type").and_then(Value::as_str) {
            Some("agent_start") => self.on_agent_start(),
            Some("agent_end") => self.on_agent_end(&frame),
            Some("message_end") => self.on_message_end(&frame),
            Some("host_tool_call") => self.on_host_tool_call(&frame).await,
            Some("prompt_result") => self.on_prompt_result(&frame),
            Some("session_settled") => self.on_session_settled(),
            Some("response") => self.on_response(&frame).await,
            Some("host_tool_cancel") => {
                tracing::debug!("omp: host_tool_cancel ignored: {frame}");
            }
            other => tracing::debug!("omp: ignoring frame {other:?}"),
        }
        self.pump().await;
    }

    /// The main agent started running. Opens the execution unless one is
    /// open already; a start never ends or resets anything.
    fn on_agent_start(&mut self) {
        self.starts_seen += 1;
        self.end_error_published = false;
        self.executions.start(Instant::now());
        self.emit(AgentEvent::ExecutionStarted);
    }

    /// The main agent's run ended. Only a `yielded: true` end completes the
    /// open execution; its status is the final assistant message of the
    /// run, never an earlier prompt's result.
    fn on_agent_end(&mut self, frame: &Value) {
        if frame.get("yielded").and_then(Value::as_bool) != Some(true) {
            tracing::debug!("omp: agent_end without yielded:true leaves the execution open");
            return;
        }
        let Some(execution) = self.executions.close() else {
            tracing::debug!("omp: a yielded agent_end with no open execution");
            return;
        };
        self.ends_seen += 1;
        // Published first, so a report-less end goes straight into the
        // right wait.
        let pending = frame.get("awaitingAsyncWork").and_then(Value::as_bool) == Some(true);
        self.publish_pending(pending);
        let status = native_end_status(frame);
        self.end_error_published = status.evidence.is_some();
        if let Some(event) = status.evidence {
            self.emit(event);
        }
        self.queue.push_back(Queued::End(Completion {
            is_error: status.is_error,
            sent_at: execution.started,
            messages: execution.messages,
            starts_at_end: self.starts_seen,
        }));
    }

    /// Settlement clears pending background work. It completes nothing.
    fn on_session_settled(&mut self) {
        self.publish_pending(false);
    }

    /// Publishes the pending level when it changed.
    fn publish_pending(&mut self, pending: bool) {
        if pending != self.pending_level {
            self.pending_level = pending;
            self.emit(AgentEvent::BackgroundJobs {
                running: Vec::new(),
                pending,
            });
        }
    }

    fn on_message_end(&mut self, frame: &Value) {
        let Some(message) = frame.get("message") else {
            tracing::warn!("omp: message_end without a message");
            return;
        };
        if message.get("role").and_then(Value::as_str) == Some("assistant")
            && !self.executions.add_assistant(parse_message_usage(message))
        {
            tracing::debug!("omp: an assistant message outside an execution isn't counted");
        }
        for event in self.normalizer.normalize(message, &HOST_TOOL_NAMES) {
            self.emit(event);
        }
    }

    async fn on_host_tool_call(&mut self, frame: &Value) {
        let id = frame.get("id").and_then(Value::as_str);
        let (Some(id), Some(tool_call_id), Some(tool_name)) = (
            id,
            frame.get("toolCallId").and_then(Value::as_str),
            frame.get("toolName").and_then(Value::as_str),
        ) else {
            tracing::warn!("omp: malformed host_tool_call: {frame}");
            // omp waits for an answer to a call that has an id.
            if let Some(id) = id {
                let reply = host_tool_result(id, "malformed host_tool_call", true);
                self.send_frame(&reply).await;
            }
            return;
        };
        let arguments = frame.get("arguments").cloned().unwrap_or_else(|| json!({}));
        match tool_name {
            REPORT_OUTCOME_TOOL_NAME => self.on_report_call(id, tool_call_id, arguments).await,
            // Only a registered tool can be called: with no binding the
            // name falls to the unknown-tool refusal below.
            GET_CONTEXT_TOOL_NAME if self.config.context.is_some() => {
                self.on_context_call(id, tool_call_id, frame.get("arguments"))
                    .await
            }
            _ => {
                tracing::warn!("omp: unknown host tool '{tool_name}'");
                let reply = host_tool_result(id, &format!("unknown host tool '{tool_name}'"), true);
                self.send_frame(&reply).await;
            }
        }
    }

    async fn on_report_call(&mut self, id: &str, tool_call_id: &str, arguments: Value) {
        let qualified = qualified_report_outcome_tool_name();
        self.emit(AgentEvent::ToolCall {
            tool_use_id: tool_call_id.to_string(),
            tool: qualified.clone(),
            input: arguments.clone(),
        });
        let check = check_report_call(&self.config.stage, &mut self.thin_reports, &arguments);
        let reply = host_tool_result(id, &check.text, check.is_error);
        let delivered = self.send_frame(&reply).await;
        // A report omp never heard back about is not an accepted report.
        let (output, is_error) = if delivered {
            (check.text, check.is_error)
        } else {
            (
                "omp could not be sent the reply to report_outcome".to_string(),
                true,
            )
        };
        self.emit(AgentEvent::ToolResult {
            tool_use_id: tool_call_id.to_string(),
            tool: qualified,
            output,
            is_error,
        });
    }

    /// One `get_context` call: a read-only request through the shared client,
    /// logged as an ordinary tool call and result. It touches no report
    /// state (not the rejection count, not acceptance), and the engine's
    /// report filters never match its qualified name. The read is awaited
    /// here, so frames queue behind it for at most the client's timeout; a
    /// cancelled call finishes its bounded read and the reply is discarded.
    async fn on_context_call(&mut self, id: &str, tool_call_id: &str, arguments: Option<&Value>) {
        let Some(client) = self.config.context.clone() else {
            return;
        };
        let qualified = qualified_get_context_tool_name();
        // Missing arguments are not defaulted into a usable call.
        let arguments = arguments.cloned().unwrap_or(Value::Null);
        self.emit(AgentEvent::ToolCall {
            tool_use_id: tool_call_id.to_string(),
            tool: qualified.clone(),
            input: arguments.clone(),
        });
        let output = client.call(&arguments).await;
        let reply = host_tool_result(id, &output.text, output.is_error);
        let delivered = self.send_frame(&reply).await;
        let (text, is_error) = if delivered {
            (output.text, output.is_error)
        } else {
            (
                "omp could not be sent the reply to get_context".to_string(),
                true,
            )
        };
        self.emit(AgentEvent::ToolResult {
            tool_use_id: tool_call_id.to_string(),
            tool: qualified,
            output: text,
            is_error,
        });
    }

    /// A prompt's result. It supplies admission and error evidence, never a
    /// successful end: only the execution's own `agent_end` does that.
    fn on_prompt_result(&mut self, frame: &Value) {
        let Some(ticket) = frame
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| self.prompts.remove(id))
        else {
            tracing::debug!("omp: prompt_result for a prompt we didn't send: {frame}");
            return;
        };
        let status = frame.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "error" && !std::mem::take(&mut self.end_error_published) {
            let error = frame.get("error").cloned().unwrap_or(Value::Null);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("omp reported an error")
                .to_string();
            let status = error.get("httpStatus").and_then(Value::as_u64);
            self.emit(error_evidence(message, status));
        }
        // A failed prompt that never ran an execution to a native end (and
        // has none open) ends the turn here, as failed. A prompt that did
        // run is ended by its execution's own `agent_end`.
        if status != "completed"
            && !self.executions.is_open()
            && self.ends_seen <= ticket.ends_at_send
        {
            self.queue.push_back(Queued::End(Completion {
                is_error: true,
                sent_at: ticket.sent_at,
                messages: TurnMessages::default(),
                starts_at_end: self.starts_seen,
            }));
        }
    }

    /// A response nobody is waiting on in `request`: the statistics reading
    /// of a finishing turn, or a prompt's own response.
    async fn on_response(&mut self, frame: &Value) {
        let id = frame.get("id").and_then(Value::as_str);
        if let Some(wait) = &self.stats_wait
            && id == Some(wait.id.as_str())
        {
            let reading = match response_data(frame) {
                Ok(data) => parse_session_stats(&data).or_else(|| {
                    tracing::warn!("omp: get_session_stats returned an unreadable shape");
                    None
                }),
                Err(err) => {
                    tracing::warn!("omp: get_session_stats failed: {err}");
                    None
                }
            };
            self.finish_stats(reading);
            return;
        }
        if frame.get("command").and_then(Value::as_str) == Some("prompt")
            && frame.pointer("/data/agentInvoked").and_then(Value::as_bool) == Some(false)
            && let Some(ticket) = id.and_then(|id| self.prompts.remove(id))
        {
            // A builtin slash command finished without an agent turn; omp
            // sends no `prompt_result` for it, so the response completes it.
            // While the main agent is running it is not that run's end.
            if self.executions.is_open() {
                tracing::warn!("omp: a builtin command answered during an execution; not an end");
                return;
            }
            self.queue.push_back(Queued::End(Completion {
                is_error: false,
                sent_at: ticket.sent_at,
                messages: TurnMessages::default(),
                starts_at_end: self.starts_seen,
            }));
            return;
        }
        if frame.get("success").and_then(Value::as_bool) == Some(false) {
            tracing::warn!("omp: a command failed: {frame}");
            // A prompt omp rejects before admitting it (a `/skill:` or
            // slash command, a throwing extension input handler) gets only
            // this response: omp drops its result ticket, so no
            // `prompt_result` follows. The response ends the turn. If a
            // `prompt_result` does follow, its id is no longer pending and
            // it is skipped, so the turn completes once.
            if frame.get("command").and_then(Value::as_str) == Some("prompt")
                && let Some(ticket) = id.and_then(|id| self.prompts.remove(id))
            {
                let message = frame
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("omp rejected the prompt")
                    .to_string();
                self.emit(AgentEvent::Error { message });
                // Other work of ours is still active or pending: a
                // completion carries no prompt id, so ending a turn here
                // would end that work early. Report the rejection only.
                if self.prompts.is_empty() && !self.executions.is_open() && !self.pending_level {
                    self.queue.push_back(Queued::End(Completion {
                        is_error: true,
                        sent_at: ticket.sent_at,
                        messages: TurnMessages::default(),
                        starts_at_end: self.starts_seen,
                    }));
                }
            }
        }
    }

    // -- completion ---------------------------------------------------------

    /// Delivers the queue in order, stopping at an end whose statistics are
    /// still being read.
    async fn pump(&mut self) {
        while self.stats_wait.is_none() {
            match self.queue.pop_front() {
                None => return,
                Some(Queued::Event(event)) => self.send_event(event),
                Some(Queued::End(completion)) => {
                    let id = self.request_id("stats");
                    let frame = json!({ "id": id, "type": "get_session_stats" });
                    if self.send_frame(&frame).await {
                        self.stats_wait = Some(StatsWait {
                            id,
                            deadline: Instant::now() + STATS_TIMEOUT,
                            completion,
                        });
                    } else {
                        self.complete(completion, None);
                    }
                }
            }
        }
    }

    /// Ends the outstanding statistics wait with `reading` (`None` = failed).
    /// The caller pumps the queue afterwards.
    fn finish_stats(&mut self, reading: Option<SessionStats>) {
        let Some(wait) = self.stats_wait.take() else {
            return;
        };
        self.complete(wait.completion, reading);
    }

    fn complete(&mut self, completion: Completion, reading: Option<SessionStats>) {
        // A reading taken after a later execution started also counts that
        // execution's usage: it belongs to neither end. It is dropped, and
        // the baseline with it, so the later end is unknown too.
        let reading = if reading.is_some() && self.starts_seen > completion.starts_at_end {
            tracing::warn!("omp: statistics overlap a later execution; usage is unknown");
            None
        } else {
            reading
        };
        let delta = match (&self.baseline, &reading) {
            (Some(before), Some(now)) => Some(stats_delta(before, now)),
            _ => None,
        };
        // A failed reading invalidates the baseline; the next good one
        // becomes the new one.
        self.baseline = reading;
        let messages = &completion.messages;
        let (tokens, cost_usd, models) =
            split_turn_usage(self.main_model.as_deref(), messages, delta);
        let usage = TurnUsage {
            cost_usd,
            tokens,
            models,
            wall_time_ms: Some(
                u64::try_from(completion.sent_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            ),
            model_turns: Some(messages.assistant_messages),
            billing: self.billing,
            counting: UsageCounting::PerTurn,
        };
        self.send_event(AgentEvent::TurnCompleted {
            is_error: completion.is_error,
            usage,
        });
    }

    /// Stdout ended: delivers the queue in order. Ends already seen complete
    /// with unknown figures; an execution still open completes nothing.
    fn finish_pending_at_exit(&mut self) {
        if self.stats_wait.is_some() {
            self.finish_stats(None);
        }
        while let Some(entry) = self.queue.pop_front() {
            match entry {
                Queued::Event(event) => self.send_event(event),
                Queued::End(completion) => self.complete(completion, None),
            }
        }
    }
}

/// How an execution ended, from its closing `agent_end`.
struct NativeEnd {
    is_error: bool,
    /// The error evidence to record before the end, if any.
    evidence: Option<AgentEvent>,
}

/// The error evidence for an end or prompt result: a structured 429 or a
/// usage-limit message is an interruption, anything else an error.
fn error_evidence(message: String, status: Option<u64>) -> AgentEvent {
    if status == Some(429) {
        AgentEvent::Interrupted {
            message,
            detected_by: InterruptionEvidence::Structured,
        }
    } else if usage_limit_text(&message) {
        AgentEvent::Interrupted {
            message,
            detected_by: InterruptionEvidence::MessageText,
        }
    } else {
        AgentEvent::Error { message }
    }
}

/// The outcome of the run that `agent_end` closes: its last assistant
/// message's `stopReason` (`stop`, `length` and `toolUse` are normal;
/// `error` and `aborted` are failures). An end with no readable final
/// assistant message or an unknown reason is a failure, never a guess.
fn native_end_status(frame: &Value) -> NativeEnd {
    let failed = |message: &str| NativeEnd {
        is_error: true,
        evidence: Some(AgentEvent::Error {
            message: message.to_string(),
        }),
    };
    let last = frame
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages
                .iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        });
    let Some(last) = last else {
        return failed("omp ended an execution without a readable final assistant message");
    };
    match last.get("stopReason").and_then(Value::as_str) {
        Some("stop" | "length" | "toolUse") => NativeEnd {
            is_error: false,
            evidence: None,
        },
        Some("error") => {
            let message = last
                .get("errorMessage")
                .and_then(Value::as_str)
                .unwrap_or("omp ended the execution with an error")
                .to_string();
            NativeEnd {
                is_error: true,
                evidence: Some(error_evidence(
                    message,
                    last.get("errorStatus").and_then(Value::as_u64),
                )),
            }
        }
        Some("aborted") => failed("omp aborted the execution"),
        _ => failed("omp ended an execution with an unreadable stop reason"),
    }
}

fn memory_failure(role: &str, db: &Path, reason: &str) -> String {
    format!(
        "role '{role}': omp's memory store {} didn't open: {reason}",
        db.display()
    )
}

/// Whether one `/memory stats` table row names the bank and database file
/// choco expects: first cell exactly the bank, last cell (one pair of
/// backticks trimmed) exactly the path.
fn stats_row(line: &str, expected_db: &Path, home: Option<&Path>) -> Result<(), (String, String)> {
    let inner = line.trim().trim_start_matches('|').trim_end_matches('|');
    let cells: Vec<&str> = inner.split('|').map(str::trim).collect();
    let first = cells.first().copied().unwrap_or("").to_string();
    let last = cells.last().copied().unwrap_or("");
    let last = last
        .strip_prefix('`')
        .and_then(|rest| rest.strip_suffix('`'))
        .unwrap_or(last)
        .to_string();
    if cells.len() > 1 && first == MEMORY_BANK && same_db_path(&last, expected_db, home) {
        Ok(())
    } else {
        Err((first, last))
    }
}

/// Whether the printed Database cell names `expected_db`. omp prints a path
/// under its `HOME` as `~/…`, so that form is expanded against `home` (and
/// its canonical form, for a symlinked `HOME`); a `~/` path that expands
/// anywhere else does not match.
fn same_db_path(printed: &str, expected_db: &Path, home: Option<&Path>) -> bool {
    if let Some(rest) = printed.strip_prefix("~/") {
        let Some(home) = home else { return false };
        let canonical = std::fs::canonicalize(home).ok();
        return home.join(rest) == expected_db
            || canonical.is_some_and(|home| home.join(rest) == expected_db);
    }
    Path::new(printed) == expected_db
}

/// The verdict on a `/memory stats` check, from the frames seen between
/// sending it (request `id`) and its response. The store counts as open
/// only when a `command_output` table row names bank `choco` and exactly
/// `expected_db`, and then our response says `success: true` with
/// `agentInvoked: false`. Anything else, including a model turn, is an
/// error that names the role and the path. Shared by the driver and the
/// real-omp tests.
pub fn memory_stats_verdict(
    frames: &[Value],
    id: &str,
    expected_db: &Path,
    role: &str,
    home: Option<&Path>,
) -> Result<(), String> {
    let fail = |reason: &str| Err(memory_failure(role, expected_db, reason));
    let mut matched = false;
    let mut near_misses: Vec<String> = Vec::new();
    for frame in frames {
        match frame.get("type").and_then(Value::as_str) {
            Some("prompt_result" | "message_end") => {
                return fail("omp started a model turn for /memory stats");
            }
            Some("command_output") => {
                let text = frame.get("text").and_then(Value::as_str).unwrap_or("");
                for line in text
                    .lines()
                    .filter(|line| line.trim_start().starts_with('|'))
                {
                    match stats_row(line, expected_db, home) {
                        Ok(()) => matched = true,
                        // The header and separator rows are not banks.
                        Err((bank, _))
                            if bank == "Bank" || bank.chars().all(|c| c == '-' || c == ':') => {}
                        Err((bank, path)) => near_misses.push(format!("bank '{bank}' at '{path}'")),
                    }
                }
            }
            Some("response") if frame.get("id").and_then(Value::as_str) == Some(id) => {
                if frame.get("success").and_then(Value::as_bool) != Some(true) {
                    let error = frame
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("no error text");
                    return fail(error);
                }
                if !matched {
                    let saw = if near_misses.is_empty() {
                        "no memory table".to_string()
                    } else {
                        near_misses.join(", ")
                    };
                    return fail(&format!(
                        "/memory stats didn't show bank '{MEMORY_BANK}' at that path (saw {saw})"
                    ));
                }
                if frame.pointer("/data/agentInvoked").and_then(Value::as_bool) != Some(false) {
                    return fail("omp invoked the model for /memory stats");
                }
                return Ok(());
            }
            _ => {}
        }
    }
    fail("omp never answered /memory stats")
}

/// `data` of a successful response, or its error text.
fn response_data(frame: &Value) -> Result<Value, String> {
    if frame.get("success").and_then(Value::as_bool) == Some(true) {
        Ok(frame.get("data").cloned().unwrap_or(Value::Null))
    } else {
        Err(frame
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("no error text")
            .to_string())
    }
}

/// The reply to a `host_tool_call`; the top-level `isError` is set only
/// when the call is rejected.
fn host_tool_result(id: &str, text: &str, is_error: bool) -> Value {
    let mut reply = json!({
        "type": "host_tool_result",
        "id": id,
        "result": { "content": [{ "type": "text", "text": text }], "isError": is_error },
    });
    if is_error {
        reply["isError"] = json!(true);
    }
    reply
}

#[cfg(test)]
#[path = "omp_tests.rs"]
mod tests;
