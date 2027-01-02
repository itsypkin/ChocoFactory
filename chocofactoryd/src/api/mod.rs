//! chocofactoryd's HTTP/WS API layer (P1-9, design §6.1, §6.2): project
//! CRUD, task create/list/status, send-message, a live events WebSocket,
//! and plans (store, read, edit, report on, pause, cancel and recover). No auth — bound to `127.0.0.1` only by whoever calls
//! [`router`] (Q15).

mod error;
mod events;
mod plans;
mod projects;
mod server;
pub(crate) mod tasks;
mod ws;

use std::sync::Arc;

use axum::Router;
use axum::http::HeaderValue;
use axum::middleware;
use axum::response::Response;
use axum::routing::{get, post, put};
use sqlx::SqlitePool;
use tokio::sync::Notify;

use crate::engine::WorkflowEngine;
use crate::plans::recover::Recoveries;

pub use error::ApiError;
pub use server::{ExeStamp, ServerInfo};

/// Shared state every handler gets via `State<AppState>`. Cheap to clone
/// (a pool handle, two `Arc`s) — axum clones it per request.
#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub engine: Arc<WorkflowEngine>,
    pub events_notify: Arc<Notify>,
    pub server: Arc<ServerInfo>,
    /// The way to the plan loop, which recovers lost agents.
    pub recoveries: Recoveries,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/projects", post(projects::create).get(projects::list))
        .route(
            "/projects/{id}",
            get(projects::get)
                .patch(projects::update)
                .delete(projects::delete),
        )
        .route(
            "/projects/{id}/init-workflows",
            post(projects::init_workflows),
        )
        .route("/tasks", post(tasks::create).get(tasks::list))
        .route("/tasks/{id}", get(tasks::get).patch(tasks::update_config))
        .route("/tasks/{id}/messages", post(tasks::send_message))
        .route("/tasks/{id}/cancel", post(tasks::cancel))
        .route("/tasks/{id}/retry", post(tasks::retry))
        .route("/tasks/{id}/pause", post(tasks::pause))
        .route("/tasks/{id}/resume", post(tasks::resume))
        .route("/tasks/{id}/context", get(tasks::context))
        .route("/tasks/{id}/events", get(events::list))
        .route("/tasks/{id}/events/live", get(ws::task_events))
        .route("/projects/{id}/plan-roles", get(plans::roles))
        .route("/plans", post(plans::create).get(plans::list))
        .route("/plans/{id}", get(plans::get))
        .route("/plans/{id}/pending", put(plans::replace_pending))
        .route("/plans/{id}/steps/{step}/done", post(plans::done))
        .route("/plans/{id}/steps/{step}/block", post(plans::block))
        .route("/plans/{id}/steps/{step}/progress", post(plans::progress))
        .route("/plans/{id}/pause", post(plans::pause))
        .route("/plans/{id}/resume", post(plans::resume))
        .route("/plans/{id}/cancel", post(plans::cancel))
        .route("/plans/{id}/reopen", post(plans::reopen))
        .route("/plans/{id}/retry", post(plans::retry))
        .route("/server", get(server::get))
        .with_state(state)
        // Every response, 404s and error bodies included, names the daemon's
        // version so a client can notice a mismatch.
        .layer(middleware::map_response(add_version_header))
}

async fn add_version_header(mut response: Response) -> Response {
    response.headers_mut().insert(
        "x-chocofactory-version",
        HeaderValue::from_static(chocofactory_core::version::VERSION),
    );
    response
}

/// Shared HTTP-level test harness (P1-9): every `api/*.rs` module's tests
/// drive a real axum server bound to an ephemeral `127.0.0.1` port over
/// `db::connect_in_memory()`, matching the rest of this codebase's
/// preference (`session.rs`, `engine.rs`) for exercising real behavior —
/// real subprocess, real timing, and here, a real bound socket — over
/// mocks.
#[cfg(test)]
pub mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use serde_json::Value;
    use sqlx::SqlitePool;
    use tokio::sync::Notify;

    use super::{AppState, ExeStamp, ServerInfo, router};
    use crate::adapter::{AgentAdapter, ClaudeAdapter, Registry};
    use crate::db;
    use crate::engine::WorkflowEngine;
    use crate::session::SessionManager;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("chocofactoryd-api-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const CHAT_WORKFLOW_YAML: &str = r#"
name: chat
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

    fn fixture_binary(name: &str) -> String {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    pub struct TestResponse {
        status: u16,
        body: Vec<u8>,
        headers: reqwest::header::HeaderMap,
    }

    impl TestResponse {
        pub fn status(&self) -> u16 {
            self.status
        }

        pub fn header(&self, name: &str) -> Option<String> {
            self.headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        }

        pub fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap_or(Value::Null)
        }
    }

    pub struct TestServer {
        base_url: String,
        pub ws_url: String,
        client: reqwest::Client,
        workflows_dir: TempDir,
        /// A separate, empty temp directory — distinct from `workflows_dir`
        /// — for tests that need a real, absolute, existing directory to use
        /// as a project's `repo_path` (issue #88), without it being confused
        /// with the global workflows directory `workflows_dir` already is.
        repo_dir: TempDir,
        pool: SqlitePool,
        dispatcher: tokio::task::JoinHandle<()>,
        state: AppState,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.dispatcher.abort();
        }
    }

    impl TestServer {
        /// Boots a real server with the `fake_claude.py` fixture (already
        /// used by `session.rs`/`engine.rs`'s tests — a persistent echo
        /// script) wired in as the `claude` binary, so a test creating a
        /// `chat` task exercises a real (if fake) live session end to end.
        pub async fn start() -> Self {
            Self::start_with_adapter_binary("fake_claude.py").await
        }

        /// Like [`Self::start`], but with a different fixture binary — e.g.
        /// `fake_claude_oneshot.py`, which exits cleanly right away, for
        /// tests that need a single-shot `agent_turn` to actually complete
        /// and auto-advance.
        pub async fn start_with_adapter_binary(binary: &str) -> Self {
            Self::start_with_binaries(binary, "choco").await
        }

        /// [`Self::start_with_adapter_binary`] that also names the `choco`
        /// binary `GET /server` reports.
        pub async fn start_with_binaries(binary: &str, choco_binary: &str) -> Self {
            Self::start_inner(binary, choco_binary, None, false).await
        }

        /// [`Self::start`] with an `omp` adapter registered too. Its binary
        /// doesn't exist, so a test using it must never reach a turn on omp.
        pub async fn start_with_omp() -> Self {
            Self::start_inner("fake_claude.py", "choco", None, true).await
        }

        /// [`Self::start`] with the engine reading a global config file at
        /// `global_config_path`, which the test writes after boot — the
        /// same as editing the file while the daemon runs.
        pub async fn start_with_global_config(global_config_path: PathBuf) -> Self {
            Self::start_inner("fake_claude.py", "choco", Some(global_config_path), false).await
        }

        async fn start_inner(
            binary: &str,
            choco_binary: &str,
            global_config_path: Option<PathBuf>,
            with_omp: bool,
        ) -> Self {
            let binary = binary.to_string();
            Self::start_built(
                move |dir| {
                    let adapter: Arc<dyn AgentAdapter> =
                        Arc::new(ClaudeAdapter::with_binary(fixture_binary(&binary)));
                    let mut adapters = vec![adapter];
                    if with_omp {
                        adapters.push(Arc::new(crate::adapter::OmpAdapter::with_binary(
                            "omp-that-is-not-installed",
                            dir.join("omp-state"),
                        )));
                    }
                    adapters
                },
                choco_binary,
                global_config_path,
            )
            .await
        }

        /// A server whose adapters `make` builds, given the server's own
        /// scratch directory (for an adapter's state folder). For tests that
        /// run real CLIs.
        pub async fn start_with_adapters(
            make: impl FnOnce(&std::path::Path) -> Vec<Arc<dyn AgentAdapter>>,
            choco_binary: &str,
        ) -> Self {
            Self::start_built(make, choco_binary, None).await
        }

        async fn start_built(
            make: impl FnOnce(&std::path::Path) -> Vec<Arc<dyn AgentAdapter>>,
            choco_binary: &str,
            global_config_path: Option<PathBuf>,
        ) -> Self {
            let pool = db::connect_in_memory().await.unwrap();
            let workflows_dir = TempDir::new();
            let events_notify = Arc::new(Notify::new());
            let adapters = make(&workflows_dir.0);
            let session_manager = SessionManager::new(
                pool.clone(),
                Registry::new(adapters),
                chrono::Duration::hours(1),
                Arc::clone(&events_notify),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let engine = WorkflowEngine::new(
                pool.clone(),
                session_manager,
                workflows_dir.0.clone(),
                global_config_path,
                Arc::clone(&events_notify),
            )
            // As the daemon does, with the address it actually bound.
            .with_context_base_url(&format!("http://{addr}"))
            .unwrap();
            // The queue dispatcher, as the daemon runs it, but with a tick so
            // long that only a wake can start a queued turn: a test that
            // changes a cap proves the change wakes it.
            engine
                .turn_gate()
                .set_tick(std::time::Duration::from_secs(3600));
            let dispatcher = engine.start_dispatcher();
            let state = AppState {
                pool: pool.clone(),
                engine,
                events_notify,
                server: Arc::new(ServerInfo {
                    pid: std::process::id(),
                    port: addr.port(),
                    started_at: chrono::Utc::now(),
                    config_root: workflows_dir.0.clone(),
                    exe: ExeStamp::capture().ok(),
                    choco_binary: choco_binary.to_string(),
                }),
                // No plan loop runs here, so a recovery answers as when
                // stopping.
                recoveries: crate::plans::recover::channel(tokio::sync::watch::channel(None).1).0,
            };
            let handler_state = state.clone();
            tokio::spawn(async move {
                let _ = axum::serve(listener, router(state)).await;
            });
            TestServer {
                base_url: format!("http://{addr}"),
                ws_url: format!("ws://{addr}"),
                client: reqwest::Client::new(),
                workflows_dir,
                repo_dir: TempDir::new(),
                pool,
                dispatcher,
                state: handler_state,
            }
        }

        /// The `http://127.0.0.1:<port>` address this server is listening on.
        pub fn base_url(&self) -> &str {
            &self.base_url
        }

        /// The state the handlers get, for a test that calls one directly.
        pub fn state(&self) -> AppState {
            self.state.clone()
        }

        pub fn pool(&self) -> &SqlitePool {
            &self.pool
        }

        /// A real, absolute, empty directory — usable as a project's
        /// `repo_path` (issue #88) without touching `workflows_dir`.
        pub fn temp_dir(&self) -> PathBuf {
            self.repo_dir.0.clone()
        }

        pub fn seed_chat_workflow(&self) {
            std::fs::write(self.workflows_dir.0.join("chat.yaml"), CHAT_WORKFLOW_YAML).unwrap();
        }

        /// Where this server's built-in `<name>.yaml` lives (the engine's
        /// built-in directory), for tests that edit or delete it.
        pub fn builtin_workflow_path(&self, name: &str) -> PathBuf {
            self.workflows_dir.0.join(format!("{name}.yaml"))
        }

        /// The state folder of the omp adapter [`Self::start_with_omp`]
        /// registers.
        pub fn omp_state_dir(&self) -> PathBuf {
            self.workflows_dir.0.join("omp-state")
        }

        pub fn write_workflow(&self, name: &str, yaml: &str) {
            std::fs::write(self.workflows_dir.0.join(format!("{name}.yaml")), yaml).unwrap();
        }

        async fn to_response(resp: reqwest::Response) -> TestResponse {
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            let body = resp.bytes().await.unwrap().to_vec();
            TestResponse {
                status,
                body,
                headers,
            }
        }

        pub async fn get(&self, path: &str) -> TestResponse {
            let resp = self
                .client
                .get(format!("{}{path}", self.base_url))
                .send()
                .await
                .unwrap();
            Self::to_response(resp).await
        }

        /// A POST with no body and no content type at all.
        pub async fn post_empty(&self, path: &str) -> TestResponse {
            let resp = self
                .client
                .post(format!("{}{path}", self.base_url))
                .send()
                .await
                .unwrap();
            Self::to_response(resp).await
        }

        /// A POST running in its own task, so a test can abort it to
        /// simulate a client that disconnects mid-request.
        pub fn spawn_post(&self, path: &str, body: Value) -> tokio::task::JoinHandle<()> {
            let client = self.client.clone();
            let url = format!("{}{path}", self.base_url);
            tokio::spawn(async move {
                let _ = client.post(url).json(&body).send().await;
            })
        }

        pub async fn post(&self, path: &str, body: Value) -> TestResponse {
            let resp = self
                .client
                .post(format!("{}{path}", self.base_url))
                .json(&body)
                .send()
                .await
                .unwrap();
            Self::to_response(resp).await
        }

        pub async fn patch(&self, path: &str, body: Value) -> TestResponse {
            let resp = self
                .client
                .patch(format!("{}{path}", self.base_url))
                .json(&body)
                .send()
                .await
                .unwrap();
            Self::to_response(resp).await
        }

        pub async fn delete(&self, path: &str) -> TestResponse {
            let resp = self
                .client
                .delete(format!("{}{path}", self.base_url))
                .send()
                .await
                .unwrap();
            Self::to_response(resp).await
        }
    }
}
