//! HTTP client for `chocofactoryd`'s API (P1-9, design §6.2). One method
//! per endpoint; request bodies are built with `serde_json::json!()` rather
//! than importing `chocofactoryd`'s own request structs — it's a bin-only
//! crate, and depending on the daemon's internal API-layer types here would
//! be backwards coupling. The plan endpoints' bodies are the shared types of
//! `chocofactory_core::plans`.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chocofactory_core::models::{
    Event, PauseOutcome, Project, ResumeOutcome, RetryMode, RetryOutcome, SendAction, SendOutcome,
    Task,
};
use chocofactory_core::plans::{
    CreatePlan, PlanAck, PlanDetail, PlanRoles, PlanSummary, RecoverStep, ReplacePending,
    ReportBlocked, ReportDone, ReportProgress,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One page of `GET /tasks/{id}/events`. Defined here rather than imported
/// because the daemon's `EventsPage` lives in its bin-only API layer;
/// `Event` itself does come from `chocofactory-core`.
#[derive(Debug, Serialize, Deserialize)]
pub struct EventsPage {
    pub events: Vec<Event>,
    /// `Some` iff more events may follow — pass it back as `--after`.
    pub next_token: Option<String>,
}

/// `POST /projects/{id}/init-workflows`'s response (issue #88) — mirrors
/// `chocofactoryd::api::projects::InitWorkflowsResponse`, which isn't
/// exported (bin-only API layer), so this is `choco`'s own copy of the
/// shape.
#[derive(Debug, Serialize, Deserialize)]
pub struct InitWorkflowsResult {
    pub dir: String,
    pub created: Vec<String>,
    pub existing: Vec<String>,
}

/// Length of a stored task id (a hyphenated UUID), in bytes.
const FULL_TASK_ID_LEN: usize = 36;
/// Shortest task id prefix `choco` resolves.
const MIN_TASK_ID_PREFIX_LEN: usize = 8;

/// A non-success response's error message, and its body.
async fn error_body(resp: reqwest::Response) -> (String, Value) {
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    // The daemon always sends `{"error": "..."}` (`api/error.rs`), and
    // that message is self-contained enough to show verbatim. Anything
    // else on this path didn't come from the daemon — a proxy's HTML
    // 502, say — so fall back to the status code rather than a bare
    // "unknown error" that gives the user nothing to act on.
    let message = match body.get("error").and_then(Value::as_str) {
        Some(message) => message.to_string(),
        None => format!("chocofactoryd returned HTTP {status}"),
    };
    (message, body)
}

/// Mirrors this repo's hand-rolled `Display`-impl error convention
/// (`ApiError`, `EngineError`, ...) rather than pulling in `anyhow`/`thiserror`.
#[derive(Debug)]
pub enum ClientError {
    /// The request never got a response — connection refused, DNS, TLS,
    /// timeout, etc. Carries the underlying `reqwest::Error` text rather
    /// than discarding it, so a failure that isn't actually "daemon is
    /// down" (e.g. a malformed `--base-url`) still shows its real cause.
    Connect { base_url: String, source: String },
    /// Daemon responded with a 4xx/5xx; carries its `{"error": ...}` body.
    Api(String),
    /// A `task send` that failed after its message committed: the body's
    /// `error`, and its `recorded` object.
    SendRecorded {
        task_id: String,
        error: String,
        recorded: SendOutcome,
    },
    /// Response body wasn't the JSON shape expected.
    Decode(String),
    /// `--project <name>` matched no project.
    NoSuchProject(String),
    /// `--project <name>` matched several — `projects.name` has no unique
    /// constraint (`0001_init.sql`), so this is a reachable state, not a
    /// theoretical one. Resolved by passing the id instead.
    AmbiguousProject { name: String, ids: Vec<String> },
    /// A task id argument was shorter than a usable prefix, or no task id
    /// starts with it. Carries the argument as typed.
    NoSuchTask(String),
    /// A task id prefix matched several tasks; `ids` holds every matching
    /// full id, sorted ascending. Nothing was run.
    AmbiguousTask { prefix: String, ids: Vec<String> },
    /// A `--role-*`/`--config` flag couldn't be turned into task config.
    /// Always reported rather than skipped: silently dropping an override
    /// would run the task on a model the caller didn't ask for.
    InvalidConfig(String),
    /// `project create --folder`/`project update --folder` couldn't be resolved
    /// to an absolute, existing directory client-side (issue #88) — the
    /// daemon's own cwd differs from the user's, so `choco` canonicalizes
    /// before ever sending a request, and a failure here is reported
    /// instead of forwarding a path the daemon would just reject anyway.
    InvalidRepoPath(String),
    /// `task create --workflow <path>` named a file that couldn't be
    /// canonicalized or isn't a regular file. Carries the value and why.
    InvalidWorkflowPath(String),
    /// `plan apply` could not get a step list from its `--file`, so nothing
    /// was sent. Holds the full message.
    StepList(String),
    /// `task status --live/--until` lost the daemon mid-watch and gave up
    /// after repeated connection failures. Holds the full message.
    LostContact(String),
    /// `plan launchers` read or wrote nothing it shouldn't: the config folder
    /// could not be matched with the daemon's, or the file or a value was
    /// refused. Holds the full message.
    Launchers(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Connect { base_url, source } => write!(
                f,
                "failed to connect to chocofactoryd at {base_url} (is it running?): {source}"
            ),
            ClientError::Api(message) => write!(f, "{message}"),
            ClientError::SendRecorded {
                task_id,
                error,
                recorded,
            } => {
                let id = &recorded.message_id;
                let at = recorded.recorded_at.to_rfc3339();
                match recorded.action {
                    SendAction::GateAnswer => write!(
                        f,
                        "message {id} was recorded at {at}: the gate answer was applied and kept \
                         as context, but what came next failed: {error}. Don't send the answer \
                         again; see `choco task status {task_id}`."
                    ),
                    // A chat's failed handoff commits `recorded`; no failure
                    // carries `chat_handoff`, and if one did, the handoff it
                    // names is the part that failed.
                    SendAction::Recorded | SendAction::ChatHandoff => write!(
                        f,
                        "message {id} was recorded at {at} as operator context, but the chat \
                         handoff failed: {error}. Whether the session got it is unconfirmed. \
                         Sending it again records a second copy and doesn't repair delivery."
                    ),
                }
            }
            ClientError::LostContact(message) => write!(f, "{message}"),
            ClientError::Decode(msg) => write!(f, "unexpected response from chocofactoryd: {msg}"),
            ClientError::NoSuchProject(name) => {
                write!(f, "no project named '{name}' (try `choco project list`)")
            }
            ClientError::AmbiguousProject { name, ids } => write!(
                f,
                "'{name}' matches {} projects — pass one of these ids instead: {}",
                ids.len(),
                ids.join(", ")
            ),
            ClientError::NoSuchTask(input) => write!(f, "no such task '{input}'"),
            ClientError::AmbiguousTask { prefix, ids } => {
                write!(f, "ambiguous id '{prefix}': {}", ids.join(", "))
            }
            ClientError::InvalidConfig(msg) => write!(f, "{msg}"),
            ClientError::InvalidRepoPath(msg) => write!(f, "{msg}"),
            ClientError::InvalidWorkflowPath(msg) => write!(f, "{msg}"),
            ClientError::StepList(msg) => write!(f, "{msg}"),
            ClientError::Launchers(msg) => write!(f, "{msg}"),
        }
    }
}

/// `id` as one segment of a URL path: a `/`, `?` or `#` in it is escaped.
fn segment(id: &str) -> String {
    let mut url = reqwest::Url::parse("http://host").expect("a valid URL");
    url.path_segments_mut()
        .expect("an http URL has a path")
        .push(id);
    url.path().trim_start_matches('/').to_string()
}

/// What `--workflow` resolved to: a name for the daemon to resolve, or an
/// absolute, canonical file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowArg {
    Name(String),
    File(String),
}

/// Interprets `--workflow`. A path (contains `/`, or ends in `.yaml`/`.yml`)
/// is canonicalized here, because the daemon's working directory differs
/// from the user's; it must be a file. Anything else is a name.
pub fn workflow_arg(value: &str) -> Result<WorkflowArg, ClientError> {
    let is_path = value.contains('/') || value.ends_with(".yaml") || value.ends_with(".yml");
    if !is_path {
        return Ok(WorkflowArg::Name(value.to_string()));
    }
    let invalid = |why: String| {
        ClientError::InvalidWorkflowPath(format!("invalid --workflow '{value}': {why}"))
    };
    let canonical = std::fs::canonicalize(value).map_err(|err| invalid(err.to_string()))?;
    if !canonical.is_file() {
        return Err(invalid("not a file".to_string()));
    }
    Ok(WorkflowArg::File(canonical.to_string_lossy().into_owned()))
}

/// `POST /tasks` inputs, grouped into a struct rather than passed as eight
/// positional parameters (which is what `create_task` used to need an
/// `#[allow(clippy::too_many_arguments)]` for).
pub struct CreateTaskParams<'a> {
    pub project_id: &'a str,
    pub workflow: &'a WorkflowArg,
    pub title: &'a str,
    pub prompt: &'a str,
    /// Already-assembled task config, or `None` to send no config at all.
    /// Build it with [`build_task_config`].
    pub config: Option<Value>,
    /// The `--base` value, sent only when given.
    pub base: Option<&'a str>,
    /// The `--closes` issues, sent only when there are any.
    pub closes: &'a [u64],
}

/// Assembles the task-level `config` object (design §5.5) from the CLI's
/// `--config` blob, the repeatable `--role-*` flags, and `--repo`.
///
/// Layered least- to most-specific, so the typed flags win per *field* and
/// don't clobber sibling fields the `--config` blob set for the same role:
/// `--config` -> `--role-*` -> `--repo`.
///
/// Returns `None` when nothing was supplied, so `choco task create` with no
/// config flags keeps sending `"config": null` rather than an empty object.
///
/// Every malformed input is an error, never a skipped override — running on
/// a model the caller didn't ask for is worse than failing loudly.
pub fn build_task_config(
    overrides: &RoleOverrides<'_>,
    repo: Option<&str>,
) -> Result<Option<Value>, ClientError> {
    let mut config = match overrides.config {
        Some(raw) => {
            let parsed: Value = serde_json::from_str(raw).map_err(|err| {
                ClientError::InvalidConfig(format!("--config is not valid JSON: {err}"))
            })?;
            if !parsed.is_object() {
                return Err(ClientError::InvalidConfig(
                    "--config must be a JSON object, e.g. \
                     '{\"roles\":{\"coder\":{\"model\":\"opus\"}}}'"
                        .to_string(),
                ));
            }
            reject_smuggled_prompt_file(&parsed)?;
            parsed
        }
        None => json!({}),
    };

    // Tracks which (role, field) pairs the typed flags have already set, so a
    // repeated flag is reported instead of silently taking the last value.
    let mut seen: Vec<(String, &str)> = Vec::new();
    let groups: [(&[String], &str, bool); 4] = [
        (overrides.role_cli, "cli", false),
        (overrides.role_model, "model", false),
        (overrides.role_system_prompt, "system_prompt", false),
        (
            overrides.role_system_prompt_file,
            "system_prompt",
            /* from_file */ true,
        ),
    ];

    for (values, field, from_file) in groups {
        let flag = match (field, from_file) {
            ("cli", _) => "--role-cli",
            ("model", _) => "--role-model",
            (_, false) => "--role-system-prompt",
            (_, true) => "--role-system-prompt-file",
        };
        for raw in values {
            let (role, value) = split_role_value(raw, flag)?;
            if seen.iter().any(|(r, f)| r == role && *f == field) {
                return Err(ClientError::InvalidConfig(format!(
                    "'{field}' given more than once for role '{role}' — \
                     pass a single value per role per field"
                )));
            }
            seen.push((role.to_string(), field));

            let value = if from_file {
                std::fs::read_to_string(value).map_err(|err| {
                    ClientError::InvalidConfig(format!(
                        "{flag}: failed to read '{value}' for role '{role}': {err}"
                    ))
                })?
            } else {
                value.to_string()
            };

            // `config` is known to be an object (checked above / built as
            // one), and each level is replaced if it isn't an object, so a
            // `--config` blob with a non-object `roles` can't panic here.
            let roles = config
                .as_object_mut()
                .expect("config is an object")
                .entry("roles")
                .or_insert_with(|| json!({}));
            if !roles.is_object() {
                *roles = json!({});
            }
            let role_entry = roles
                .as_object_mut()
                .expect("roles is an object")
                .entry(role)
                .or_insert_with(|| json!({}));
            if !role_entry.is_object() {
                *role_entry = json!({});
            }
            role_entry
                .as_object_mut()
                .expect("role entry is an object")
                .insert(field.to_string(), Value::String(value));
        }
    }

    if let Some(cwd) = repo {
        config
            .as_object_mut()
            .expect("config is an object")
            .insert("cwd".to_string(), Value::String(cwd.to_string()));
    }

    if config.as_object().is_some_and(|map| map.is_empty()) {
        return Ok(None);
    }
    Ok(Some(config))
}

/// Rejects `roles.<name>.system_prompt_file` in a `--config` blob.
///
/// The daemon has no such field by design — task config is the least-trusted
/// of the three layers, so it can't ask the daemon to read a path off disk —
/// which means sending one is a guaranteed silent no-op. Reporting it beats
/// letting someone believe they set a system prompt and never find out they
/// didn't. `--role-system-prompt-file` is the supported spelling: `choco`
/// reads the file here and sends its text.
///
/// Only this one field is checked, deliberately: everything else unknown is
/// left alone, because the daemon's own rule is that unrecognized task-config
/// content means "not overridden", never an error.
fn reject_smuggled_prompt_file(config: &Value) -> Result<(), ClientError> {
    let Some(roles) = config.get("roles").and_then(Value::as_object) else {
        return Ok(());
    };
    for (role, settings) in roles {
        if settings
            .as_object()
            .is_some_and(|s| s.contains_key("system_prompt_file"))
        {
            return Err(ClientError::InvalidConfig(format!(
                "--config sets roles.{role}.system_prompt_file, which the daemon \
                 never reads (task config may not reference files) — use \
                 --role-system-prompt-file {role}=<path> instead"
            )));
        }
    }
    Ok(())
}

/// Splits a `ROLE=VALUE` flag argument on its *first* `=`, so a value may
/// itself contain `=` (a system prompt often will).
fn split_role_value<'a>(raw: &'a str, flag: &str) -> Result<(&'a str, &'a str), ClientError> {
    let (role, value) = raw.split_once('=').ok_or_else(|| {
        ClientError::InvalidConfig(format!(
            "{flag} expects ROLE=VALUE, got '{raw}' (no '=' found)"
        ))
    })?;
    if role.is_empty() {
        return Err(ClientError::InvalidConfig(format!(
            "{flag}: role name is empty in '{raw}'"
        )));
    }
    // An empty value would be forwarded faithfully — `--model ''` on the
    // agent's command line — which is never what `--role-model coder=` meant.
    if value.is_empty() {
        return Err(ClientError::InvalidConfig(format!(
            "{flag}: value is empty in '{raw}' (nothing to set for role '{role}')"
        )));
    }
    Ok((role, value))
}

/// The `--role-*`/`--config` flag values [`build_task_config`] reads.
///
/// A borrowed view rather than `cli::RoleOverrideArgs` itself, so this
/// module stays independent of the `clap` layer (and the unit tests below can
/// build cases without constructing a parser).
#[derive(Default)]
pub struct RoleOverrides<'a> {
    pub role_cli: &'a [String],
    pub role_model: &'a [String],
    pub role_system_prompt: &'a [String],
    pub role_system_prompt_file: &'a [String],
    pub config: Option<&'a str>,
}

pub struct Client {
    http: reqwest::Client,
    base_url: String,
    /// Set once the first response has been inspected for version skew.
    version_checked: AtomicBool,
}

impl Client {
    pub fn new(base_url: String) -> Self {
        Client {
            http: reqwest::Client::new(),
            base_url,
            version_checked: AtomicBool::new(false),
        }
    }

    /// Marks the skew check as done, for callers that report skew themselves.
    pub fn without_version_check(self) -> Self {
        self.version_checked.store(true, Ordering::Relaxed);
        self
    }

    /// `GET /server`, with a caller-chosen timeout.
    pub async fn server_status(
        &self,
        timeout: Duration,
    ) -> Result<chocofactory_core::models::ServerStatus, ClientError> {
        let resp = self
            .send(
                self.http
                    .get(format!("{}/server", self.base_url))
                    .timeout(timeout),
            )
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    /// Warns once on stderr when the daemon's version differs from this
    /// binary's. Never fails and never touches stdout.
    fn check_version(&self, resp: &reqwest::Response) {
        if self.version_checked.swap(true, Ordering::Relaxed) {
            return;
        }
        let ours = chocofactory_core::version::VERSION;
        match resp.headers().get("x-chocofactory-version") {
            Some(theirs) => {
                let theirs = String::from_utf8_lossy(theirs.as_bytes());
                if theirs != ours {
                    eprintln!(
                        "warning: choco {ours} is talking to chocofactoryd {theirs}; run `choco server restart` (or `choco update`)"
                    );
                }
            }
            None => eprintln!(
                "warning: chocofactoryd doesn't report a version (it predates choco {ours}); restart it"
            ),
        }
    }

    async fn send(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ClientError> {
        let resp = builder.send().await.map_err(|err| ClientError::Connect {
            base_url: self.base_url.clone(),
            source: err.to_string(),
        })?;
        self.check_version(&resp);
        Ok(resp)
    }

    /// Turns a non-2xx response into `ClientError::Api`, extracting the
    /// `{"error": "..."}` body `api/error.rs` always sends. `Ok(resp)` is
    /// returned unchanged for 2xx.
    async fn check_status(
        &self,
        resp: reqwest::Response,
    ) -> Result<reqwest::Response, ClientError> {
        if resp.status().is_success() {
            return Ok(resp);
        }
        Err(ClientError::Api(error_body(resp).await.0))
    }

    async fn decode<T: serde::de::DeserializeOwned>(
        &self,
        resp: reqwest::Response,
    ) -> Result<T, ClientError> {
        resp.json()
            .await
            .map_err(|err| ClientError::Decode(err.to_string()))
    }

    /// Sends a plan request and reads its JSON answer. No timeout is set: the
    /// answer to a report that newly blocks a step waits for the daemon's
    /// attempt to run the attention command.
    async fn answer<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, ClientError> {
        let resp = self.send(request).await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    /// The URL of one plan, with `rest` after it.
    fn plan_url(&self, id: &str, rest: &str) -> String {
        format!("{}/plans/{}{rest}", self.base_url, segment(id))
    }

    pub async fn start_plan(&self, input: &CreatePlan) -> Result<PlanDetail, ClientError> {
        let url = format!("{}/plans", self.base_url);
        self.answer(self.http.post(url).json(input)).await
    }

    /// `GET /projects/{id}/plan-roles`.
    pub async fn plan_roles(&self, project_id: &str) -> Result<PlanRoles, ClientError> {
        let url = format!(
            "{}/projects/{}/plan-roles",
            self.base_url,
            segment(project_id)
        );
        self.answer(self.http.get(url)).await
    }

    pub async fn list_plans(&self, project_id: &str) -> Result<Vec<PlanSummary>, ClientError> {
        let url = format!("{}/plans", self.base_url);
        let request = self.http.get(url).query(&[("project_id", project_id)]);
        self.answer(request).await
    }

    pub async fn plan(&self, id: &str) -> Result<PlanDetail, ClientError> {
        self.answer(self.http.get(self.plan_url(id, ""))).await
    }

    pub async fn replace_pending(
        &self,
        id: &str,
        input: &ReplacePending,
    ) -> Result<PlanDetail, ClientError> {
        let url = self.plan_url(id, "/pending");
        self.answer(self.http.put(url).json(input)).await
    }

    pub async fn report_done(
        &self,
        id: &str,
        step: &str,
        input: &ReportDone,
    ) -> Result<PlanAck, ClientError> {
        let url = self.plan_url(id, &format!("/steps/{}/done", segment(step)));
        self.answer(self.http.post(url).json(input)).await
    }

    pub async fn report_blocked(
        &self,
        id: &str,
        step: &str,
        input: &ReportBlocked,
    ) -> Result<PlanAck, ClientError> {
        let url = self.plan_url(id, &format!("/steps/{}/block", segment(step)));
        self.answer(self.http.post(url).json(input)).await
    }

    pub async fn report_progress(
        &self,
        id: &str,
        step: &str,
        input: &ReportProgress,
    ) -> Result<PlanAck, ClientError> {
        let url = self.plan_url(id, &format!("/steps/{}/progress", segment(step)));
        self.answer(self.http.post(url).json(input)).await
    }

    pub async fn pause_plan(&self, id: &str) -> Result<PlanAck, ClientError> {
        self.answer(self.http.post(self.plan_url(id, "/pause")))
            .await
    }

    pub async fn resume_plan(&self, id: &str) -> Result<PlanAck, ClientError> {
        self.answer(self.http.post(self.plan_url(id, "/resume")))
            .await
    }

    pub async fn cancel_plan(&self, id: &str) -> Result<PlanAck, ClientError> {
        self.answer(self.http.post(self.plan_url(id, "/cancel")))
            .await
    }

    /// `verb` is `reopen` or `retry`.
    pub async fn recover_step(
        &self,
        id: &str,
        verb: &str,
        target: String,
    ) -> Result<PlanAck, ClientError> {
        let url = self.plan_url(id, &format!("/{verb}"));
        let input = RecoverStep { target };
        self.answer(self.http.post(url).json(&input)).await
    }

    /// `repo_path` must already be an absolute, existing directory — the
    /// caller (`choco project create --folder`) canonicalizes it client-side
    /// before this is ever called (issue #88); the daemon validates but
    /// does not canonicalize.
    pub async fn create_project(
        &self,
        name: &str,
        repo_path: Option<&str>,
        max_agents: Option<u32>,
    ) -> Result<Project, ClientError> {
        let resp = self
            .send(
                self.http
                    .post(format!("{}/projects", self.base_url))
                    .json(&json!({
                        "name": name,
                        "repo_path": repo_path,
                        "max_agents": max_agents,
                    })),
            )
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    /// Builds the `PATCH /projects/{id}` request body — split out from
    /// [`Self::update_project`] so the absent/null/present distinction is
    /// unit-testable without a network round trip.
    ///
    /// `name: None` and `repo_path: None` (the *outer* `None`) both mean
    /// "don't send this key at all", which the daemon reads as "leave
    /// unchanged" — the same absent-vs-null shape `serde_util::
    /// deserialize_some` decodes on the daemon side. `repo_path: Some(None)`
    /// sends `"repo_path": null`, which clears it.
    fn update_project_request(
        &self,
        id: &str,
        name: Option<&str>,
        repo_path: Option<Option<&str>>,
        max_agents: Option<u32>,
    ) -> reqwest::RequestBuilder {
        let mut body = serde_json::Map::new();
        if let Some(name) = name {
            body.insert("name".to_string(), json!(name));
        }
        if let Some(repo_path) = repo_path {
            body.insert("repo_path".to_string(), json!(repo_path));
        }
        // `0` removes the project's own cap; absent leaves it alone.
        if let Some(max_agents) = max_agents {
            body.insert("max_agents".to_string(), json!(max_agents));
        }
        self.http
            .patch(format!("{}/projects/{id}", self.base_url))
            .json(&Value::Object(body))
    }

    pub async fn update_project(
        &self,
        id: &str,
        name: Option<&str>,
        repo_path: Option<Option<&str>>,
        max_agents: Option<u32>,
    ) -> Result<Project, ClientError> {
        let resp = self
            .send(self.update_project_request(id, name, repo_path, max_agents))
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    pub async fn init_workflows(&self, id: &str) -> Result<InitWorkflowsResult, ClientError> {
        let resp = self
            .send(
                self.http
                    .post(format!("{}/projects/{id}/init-workflows", self.base_url)),
            )
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    pub async fn list_projects(&self) -> Result<Vec<Project>, ClientError> {
        let resp = self
            .send(self.http.get(format!("{}/projects", self.base_url)))
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    /// Resolves a user-supplied `--project` value, which may be either an
    /// id or a name, to an id.
    ///
    /// Tries id first so an exact id always wins, then falls back to an
    /// exact name match. `projects.name` carries no unique constraint, so a
    /// name matching several projects is an error naming the candidates
    /// rather than an arbitrary pick.
    pub async fn resolve_project(&self, name_or_id: &str) -> Result<String, ClientError> {
        let projects = self.list_projects().await?;
        if projects.iter().any(|p| p.id == name_or_id) {
            return Ok(name_or_id.to_string());
        }
        let matches: Vec<&Project> = projects.iter().filter(|p| p.name == name_or_id).collect();
        match matches.as_slice() {
            [only] => Ok(only.id.clone()),
            [] => Err(ClientError::NoSuchProject(name_or_id.to_string())),
            many => Err(ClientError::AmbiguousProject {
                name: name_or_id.to_string(),
                ids: many.iter().map(|p| p.id.clone()).collect(),
            }),
        }
    }

    /// Resolves a `choco task` id argument to the stored full task id: a full
    /// id or a unique literal, case-sensitive prefix of one.
    ///
    /// Length alone decides the path: `FULL_TASK_ID_LEN` bytes or more is
    /// returned unchanged (the endpoint reports an unknown one), fewer than
    /// `MIN_TASK_ID_PREFIX_LEN` is refused without any request, and anything
    /// between is matched against one unfiltered `GET /tasks` — every
    /// project and status. Read-only: nothing is written or cached.
    pub async fn resolve_task_id(&self, input: &str) -> Result<String, ClientError> {
        if input.len() >= FULL_TASK_ID_LEN {
            return Ok(input.to_string());
        }
        if input.len() < MIN_TASK_ID_PREFIX_LEN {
            return Err(ClientError::NoSuchTask(input.to_string()));
        }
        let tasks = self.list_tasks(None, None).await?;
        let mut ids: Vec<String> = tasks
            .into_iter()
            .map(|t| t.task.id)
            .filter(|id| id.starts_with(input))
            .collect();
        ids.sort();
        match ids.len() {
            0 => Err(ClientError::NoSuchTask(input.to_string())),
            1 => Ok(ids.remove(0)),
            _ => Err(ClientError::AmbiguousTask {
                prefix: input.to_string(),
                ids,
            }),
        }
    }

    pub async fn list_events(
        &self,
        id: &str,
        limit: Option<usize>,
        after: Option<&str>,
    ) -> Result<EventsPage, ClientError> {
        let mut query: Vec<(&str, String)> = Vec::new();
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        if let Some(after) = after {
            query.push(("after", after.to_string()));
        }
        let resp = self
            .send(
                self.http
                    .get(format!("{}/tasks/{id}/events", self.base_url))
                    .query(&query),
            )
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    /// Builds the `POST /tasks` request body — split out from
    /// [`Self::create_task`] so the flag -> `config` mapping is
    /// unit-testable without a network round trip.
    fn create_task_request(&self, params: &CreateTaskParams<'_>) -> reqwest::RequestBuilder {
        let mut body = json!({
            "project_id": params.project_id,
            "title": params.title,
            "prompt": params.prompt,
            "config": params.config,
        });
        if let Some(base) = params.base {
            body["base"] = json!(base);
        }
        if !params.closes.is_empty() {
            body["closes"] = json!(params.closes);
        }
        match params.workflow {
            WorkflowArg::Name(name) => body["workflow_def"] = json!(name),
            WorkflowArg::File(path) => body["workflow_file"] = json!(path),
        }
        self.http
            .post(format!("{}/tasks", self.base_url))
            .json(&body)
    }

    pub async fn create_task(&self, params: &CreateTaskParams<'_>) -> Result<Task, ClientError> {
        let resp = self.send(self.create_task_request(params)).await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    fn update_task_config_request(&self, id: &str, config: &Value) -> reqwest::RequestBuilder {
        self.http
            .patch(format!("{}/tasks/{id}", self.base_url))
            .json(&json!({ "config": config }))
    }

    /// `PATCH /tasks/{id}` — merges `config` into the task's existing config.
    pub async fn update_task_config(&self, id: &str, config: &Value) -> Result<Task, ClientError> {
        let resp = self
            .send(self.update_task_config_request(id, config))
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    /// Returns the raw `TaskDetail` JSON (`Task` fields flattened +
    /// `workflow_state`) rather than a typed struct — `TaskDetail` isn't
    /// exported from `chocofactory-core`, and the raw shape is exactly what
    /// a delegating agent needs to poll `workflow_state.current_stage`.
    pub async fn get_task(&self, id: &str) -> Result<Value, ClientError> {
        let resp = self
            .send(self.http.get(format!("{}/tasks/{id}", self.base_url)))
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    /// Builds the `GET /tasks` query pairs — omitting a filter entirely
    /// rather than sending it as the literal string `"null"` — split out
    /// from [`Self::list_tasks`] so it's unit-testable directly.
    fn list_tasks_query<'a>(
        project_id: Option<&'a str>,
        status: Option<&'a str>,
    ) -> Vec<(&'static str, &'a str)> {
        let mut query = Vec::new();
        if let Some(project_id) = project_id {
            query.push(("project_id", project_id));
        }
        if let Some(status) = status {
            query.push(("status", status));
        }
        query
    }

    pub async fn list_tasks(
        &self,
        project_id: Option<&str>,
        status: Option<&str>,
    ) -> Result<Vec<chocofactory_core::models::TaskSummary>, ClientError> {
        let query = Self::list_tasks_query(project_id, status);
        let resp = self
            .send(
                self.http
                    .get(format!("{}/tasks", self.base_url))
                    .query(&query),
            )
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    /// `GET /tasks` summary rows with the dashboard's filters: `status` may
    /// be a comma-separated list (`None` sends no filter), `order` is `id` or `updated_desc`.
    pub async fn list_task_summaries(
        &self,
        project_id: Option<&str>,
        status: Option<&str>,
        order: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<chocofactory_core::models::TaskSummary>, ClientError> {
        let mut query: Vec<(&str, String)> = Vec::new();
        if let Some(status) = status {
            query.push(("status", status.to_string()));
        }
        if let Some(project_id) = project_id {
            query.push(("project_id", project_id.to_string()));
        }
        if let Some(order) = order {
            query.push(("order", order.to_string()));
        }
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        let resp = self
            .send(
                self.http
                    .get(format!("{}/tasks", self.base_url))
                    .query(&query),
            )
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Sends a message to a task. A failure that came after the message
    /// committed is [`ClientError::SendRecorded`], never a plain `Api` error.
    pub async fn send_message(&self, id: &str, text: &str) -> Result<SendOutcome, ClientError> {
        let resp = self
            .send(
                self.http
                    .post(format!("{}/tasks/{id}/messages", self.base_url))
                    .json(&json!({ "text": text })),
            )
            .await?;
        if !resp.status().is_success() {
            let (error, body) = error_body(resp).await;
            let Some(recorded) = body.get("recorded") else {
                return Err(ClientError::Api(error));
            };
            return Err(match SendOutcome::deserialize(recorded) {
                Ok(recorded) => ClientError::SendRecorded {
                    task_id: id.to_string(),
                    error,
                    recorded,
                },
                Err(err) => ClientError::Decode(format!(
                    "the daemon reported a failure ({error}) after recording the message, but \
                     its record could not be read ({err}); check `choco task events {id}` before \
                     sending again"
                )),
            });
        }
        resp.json().await.map_err(|err| {
            ClientError::Decode(format!(
                "the daemon accepted the send, but its answer could not be read ({err}); check \
                 `choco task events {id}` before sending again"
            ))
        })
    }

    /// Cancels a task (#69). The body carries only `keep` (#102): leave the
    /// worktree and branch for a person. The daemon answers `202` with no
    /// body, so there is nothing to decode.
    pub async fn cancel_task(&self, id: &str, keep: bool) -> Result<(), ClientError> {
        let resp = self
            .send(
                self.http
                    .post(format!("{}/tasks/{id}/cancel", self.base_url))
                    .json(&json!({ "keep": keep })),
            )
            .await?;
        self.check_status(resp).await?;
        Ok(())
    }

    /// Re-runs a stuck task's current stage (X-4, issue #61), resuming its
    /// interrupted agent session when `mode` allows and the daemon finds
    /// one worth resuming (#92). The `202` carries a `RetryOutcome` saying
    /// which of the two happened.
    ///
    /// Needs a daemon that speaks #92: an older one answers this `202` with
    /// an empty body, which is reported as a decode failure rather than
    /// guessed at. The two binaries ship from this repo together, so that
    /// is a skewed install to fix, not a case to paper over.
    /// Pauses a task (#295). `now` also stops running turns and commands.
    pub async fn pause_task(&self, id: &str, now: bool) -> Result<PauseOutcome, ClientError> {
        let resp = self
            .send(
                self.http
                    .post(format!("{}/tasks/{id}/pause", self.base_url))
                    .json(&json!({ "now": now })),
            )
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    /// Resumes a pausing or paused task (#295).
    pub async fn resume_task(&self, id: &str) -> Result<ResumeOutcome, ClientError> {
        let resp = self
            .send(
                self.http
                    .post(format!("{}/tasks/{id}/resume", self.base_url)),
            )
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }

    pub async fn retry_task(&self, id: &str, mode: RetryMode) -> Result<RetryOutcome, ClientError> {
        let resp = self
            .send(
                self.http
                    .post(format!("{}/tasks/{id}/retry", self.base_url))
                    .json(&json!({ "mode": mode })),
            )
            .await?;
        let resp = self.check_status(resp).await?;
        self.decode(resp).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> Client {
        Client::new("http://127.0.0.1:4141".to_string())
    }

    static EMPTY_NAME: WorkflowArg = WorkflowArg::Name(String::new());

    fn params(config: Option<Value>) -> CreateTaskParams<'static> {
        CreateTaskParams {
            project_id: "p",
            workflow: &EMPTY_NAME,
            title: "t",
            prompt: "hi",
            config,
            base: None,
            closes: &[],
        }
    }

    #[test]
    fn create_task_request_sends_base_only_when_given() {
        let body = body_of(client().create_task_request(&params(None)));
        assert!(body.get("base").is_none(), "{body}");
        let mut with = params(None);
        with.base = Some("origin/main");
        let body = body_of(client().create_task_request(&with));
        assert_eq!(body["base"], "origin/main");
    }

    #[test]
    fn create_task_request_sends_closes_only_when_given() {
        let body = body_of(client().create_task_request(&params(None)));
        assert!(body.get("closes").is_none(), "{body}");
        let mut with = params(None);
        with.closes = &[152, 126];
        let body = body_of(client().create_task_request(&with));
        assert_eq!(body["closes"], json!([152, 126]));
    }

    fn body_of(req: reqwest::RequestBuilder) -> Value {
        let req = req.build().unwrap();
        serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap()
    }

    /// `strs(&["a=b"])` — the `Vec<String>` shape clap produces.
    fn strs(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn create_task_includes_config_cwd_when_repo_is_given() {
        let config = build_task_config(&RoleOverrides::default(), Some("/repo")).unwrap();
        let body = body_of(client().create_task_request(&params(config)));
        assert_eq!(body["config"]["cwd"], "/repo");
    }

    #[test]
    fn create_task_sends_null_config_when_repo_is_absent() {
        let config = build_task_config(&RoleOverrides::default(), None).unwrap();
        assert!(config.is_none());
        let body = body_of(client().create_task_request(&params(config)));
        assert!(body["config"].is_null());
    }

    // --- update_project_request: absent vs. null vs. present (issue #88) ---

    #[test]
    fn update_project_request_omits_repo_path_when_not_given() {
        let body = body_of(client().update_project_request("p1", Some("renamed"), None, None));
        assert_eq!(body["name"], "renamed");
        assert!(
            body.get("repo_path").is_none(),
            "repo_path must be absent, not null, when unchanged: {body}"
        );
    }

    #[test]
    fn update_project_request_sends_null_to_clear_repo_path() {
        let body = body_of(client().update_project_request("p1", None, Some(None), None));
        assert!(body.get("name").is_none());
        assert!(body["repo_path"].is_null());
    }

    #[test]
    fn update_project_request_sends_max_agents_only_when_given() {
        let body = body_of(client().update_project_request("p1", None, None, Some(0)));
        assert_eq!(body, json!({ "max_agents": 0 }));
        let body = body_of(client().update_project_request("p1", Some("n"), None, None));
        assert!(body.get("max_agents").is_none(), "{body}");
    }

    #[test]
    fn update_project_request_sends_the_new_repo_path() {
        let body = body_of(client().update_project_request("p1", None, Some(Some("/repo")), None));
        assert_eq!(body["repo_path"], "/repo");
    }

    #[test]
    fn update_task_config_patches_the_task_with_the_config_wrapped() {
        let config = json!({ "roles": { "coder": { "model": "opus" } } });
        let req = client()
            .update_task_config_request("task-1", &config)
            .build()
            .unwrap();
        assert_eq!(req.method(), "PATCH");
        assert!(req.url().path().ends_with("/tasks/task-1"));
        let body: Value = serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(body["config"], config);
    }

    // --- build_task_config: the P2-6 multi-role surface ---

    /// The headline case for #17: two roles configured independently in one
    /// invocation, each landing under its own key.
    #[test]
    fn build_config_sets_more_than_one_role_at_once() {
        let overrides = RoleOverrides {
            role_model: &strs(&["coder=opus", "reviewer=sonnet"]),
            role_cli: &strs(&["reviewer=claude"]),
            ..RoleOverrides::default()
        };

        let config = build_task_config(&overrides, Some("/repo"))
            .unwrap()
            .unwrap();

        assert_eq!(config["roles"]["coder"]["model"], "opus");
        assert_eq!(config["roles"]["reviewer"]["model"], "sonnet");
        assert_eq!(config["roles"]["reviewer"]["cli"], "claude");
        assert_eq!(config["cwd"], "/repo");
        // `coder` got no --role-cli, so nothing is invented for it.
        assert!(config["roles"]["coder"].get("cli").is_none());
    }

    /// A typed flag overrides only the field it names, leaving the rest of
    /// that role's `--config` object intact — the "typed flags win per field"
    /// rule, not "per role".
    #[test]
    fn build_config_typed_flag_beats_config_blob_without_erasing_siblings() {
        let overrides = RoleOverrides {
            role_model: &strs(&["coder=opus"]),
            config: Some(
                r#"{"roles":{"coder":{"model":"sonnet","cli":"claude"},
                             "reviewer":{"model":"haiku"}},"extra":1}"#,
            ),
            ..RoleOverrides::default()
        };

        let config = build_task_config(&overrides, None).unwrap().unwrap();

        assert_eq!(config["roles"]["coder"]["model"], "opus");
        assert_eq!(config["roles"]["coder"]["cli"], "claude");
        assert_eq!(config["roles"]["reviewer"]["model"], "haiku");
        assert_eq!(config["extra"], 1);
    }

    #[test]
    fn build_config_repo_overrides_a_cwd_from_the_config_blob() {
        let overrides = RoleOverrides {
            config: Some(r#"{"cwd":"/from-blob"}"#),
            ..RoleOverrides::default()
        };
        let config = build_task_config(&overrides, Some("/from-flag"))
            .unwrap()
            .unwrap();
        assert_eq!(config["cwd"], "/from-flag");
    }

    #[test]
    fn build_config_reads_a_system_prompt_from_a_file_client_side() {
        let dir = std::env::temp_dir().join(format!("choco-sp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coder-system.md");
        std::fs::write(&path, "be careful").unwrap();

        let overrides = RoleOverrides {
            role_system_prompt_file: &strs(&[&format!("coder={}", path.display())]),
            ..RoleOverrides::default()
        };
        let config = build_task_config(&overrides, None).unwrap().unwrap();

        // Sent as inline text: the daemon is never handed a path, because
        // task config is the least-trusted config layer.
        assert_eq!(config["roles"]["coder"]["system_prompt"], "be careful");
        assert!(
            config["roles"]["coder"].get("system_prompt_file").is_none(),
            "must not forward a path to the daemon"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn build_config_splits_on_the_first_equals_so_values_may_contain_one() {
        let overrides = RoleOverrides {
            role_system_prompt: &strs(&["coder=x = y = z"]),
            ..RoleOverrides::default()
        };
        let config = build_task_config(&overrides, None).unwrap().unwrap();
        assert_eq!(config["roles"]["coder"]["system_prompt"], "x = y = z");
    }

    /// A `--config` blob whose `roles` (or a role entry) isn't an object
    /// must not panic the index-and-insert path below it.
    #[test]
    fn build_config_replaces_a_non_object_roles_from_the_config_blob() {
        for blob in [r#"{"roles":7}"#, r#"{"roles":{"coder":"nope"}}"#] {
            let overrides = RoleOverrides {
                role_model: &strs(&["coder=opus"]),
                config: Some(blob),
                ..RoleOverrides::default()
            };
            let config = build_task_config(&overrides, None).unwrap().unwrap();
            assert_eq!(
                config["roles"]["coder"]["model"], "opus",
                "blob {blob} produced {config}"
            );
        }
    }

    // --- error cases: every bad input is reported, never silently dropped ---

    fn expect_err(overrides: &RoleOverrides<'_>) -> String {
        match build_task_config(overrides, None) {
            Err(ClientError::InvalidConfig(msg)) => msg,
            other => panic!("expected InvalidConfig, got {other:?}"),
        }
    }

    #[test]
    fn build_config_rejects_a_flag_without_an_equals() {
        let msg = expect_err(&RoleOverrides {
            role_model: &strs(&["opus"]),
            ..RoleOverrides::default()
        });
        assert!(msg.contains("--role-model"), "{msg}");
        assert!(msg.contains("ROLE=VALUE"), "{msg}");
    }

    #[test]
    fn build_config_rejects_an_empty_role_name() {
        let msg = expect_err(&RoleOverrides {
            role_model: &strs(&["=opus"]),
            ..RoleOverrides::default()
        });
        assert!(msg.contains("role name is empty"), "{msg}");
    }

    #[test]
    fn build_config_rejects_the_same_role_and_field_twice() {
        let msg = expect_err(&RoleOverrides {
            role_model: &strs(&["coder=opus", "coder=sonnet"]),
            ..RoleOverrides::default()
        });
        assert!(msg.contains("more than once"), "{msg}");
        assert!(msg.contains("coder"), "{msg}");
    }

    /// Both system-prompt flags target the same field, so asking for both is
    /// a conflict rather than a silent winner.
    #[test]
    fn build_config_rejects_inline_and_file_system_prompt_for_one_role() {
        let msg = expect_err(&RoleOverrides {
            role_system_prompt: &strs(&["coder=inline"]),
            role_system_prompt_file: &strs(&["coder=/some/path"]),
            ..RoleOverrides::default()
        });
        assert!(msg.contains("more than once"), "{msg}");
    }

    #[test]
    fn build_config_rejects_an_unreadable_system_prompt_file() {
        let msg = expect_err(&RoleOverrides {
            role_system_prompt_file: &strs(&["coder=/definitely/not/here.md"]),
            ..RoleOverrides::default()
        });
        assert!(msg.contains("/definitely/not/here.md"), "{msg}");
        assert!(msg.contains("coder"), "{msg}");
    }

    #[test]
    fn build_config_rejects_an_empty_value() {
        for raw in ["coder=", "coder"] {
            let msg = expect_err(&RoleOverrides {
                role_model: &strs(&[raw]),
                ..RoleOverrides::default()
            });
            assert!(msg.contains("--role-model"), "{raw} gave: {msg}");
        }
        // Specifically the empty-value case, which would otherwise be
        // forwarded as `--model ''` to the agent.
        let msg = expect_err(&RoleOverrides {
            role_model: &strs(&["coder="]),
            ..RoleOverrides::default()
        });
        assert!(msg.contains("value is empty"), "{msg}");
    }

    /// `system_prompt_file` has no meaning at the task level by design, so
    /// smuggling one through `--config` would be a silent no-op. Reported
    /// instead, pointing at the flag that does work.
    #[test]
    fn build_config_rejects_a_system_prompt_file_smuggled_through_config() {
        let msg = expect_err(&RoleOverrides {
            config: Some(r#"{"roles":{"coder":{"system_prompt_file":"/etc/passwd"}}}"#),
            ..RoleOverrides::default()
        });
        assert!(msg.contains("system_prompt_file"), "{msg}");
        assert!(msg.contains("--role-system-prompt-file"), "{msg}");

        // Other unrecognized keys are left alone: the daemon's own rule is
        // that unknown task-config content means "not overridden", not an
        // error, and `choco` shouldn't be stricter than the thing it calls.
        let config = build_task_config(
            &RoleOverrides {
                config: Some(r#"{"roles":{"coder":{"future_field":"x"}},"unknown":1}"#),
                ..RoleOverrides::default()
            },
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(config["roles"]["coder"]["future_field"], "x");
        assert_eq!(config["unknown"], 1);
    }

    #[test]
    fn build_config_rejects_malformed_and_non_object_config_json() {
        let msg = expect_err(&RoleOverrides {
            config: Some("{not json"),
            ..RoleOverrides::default()
        });
        assert!(msg.contains("not valid JSON"), "{msg}");

        for blob in ["[1,2]", "\"text\"", "7", "null"] {
            let msg = expect_err(&RoleOverrides {
                config: Some(blob),
                ..RoleOverrides::default()
            });
            assert!(
                msg.contains("must be a JSON object"),
                "blob {blob} gave: {msg}"
            );
        }
    }

    #[test]
    fn list_tasks_query_omits_absent_filters_rather_than_sending_null() {
        assert_eq!(Client::list_tasks_query(None, None), Vec::new());
        assert_eq!(
            Client::list_tasks_query(Some("p"), None),
            vec![("project_id", "p")]
        );
        assert_eq!(
            Client::list_tasks_query(Some("p"), Some("open")),
            vec![("project_id", "p"), ("status", "open")]
        );
        assert_eq!(
            Client::list_tasks_query(None, Some("open")),
            vec![("status", "open")]
        );
    }
}
