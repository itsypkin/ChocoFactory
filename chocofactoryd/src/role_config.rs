//! Role config resolution (design §5.5, Q8; P1-8 LLD §2.3): merges a
//! role's `cli`/`model`/system prompt from three layers, most specific
//! wins independently per field — task-level `config.roles.<name>` →
//! workflow-def `roles:` block → global config. All three layers are
//! keyed by role name with the same shape; this function is generic over
//! `role_name` (it never assumes a particular name), which is exactly
//! what lets #17/P2-6 resolve several roles on one task by calling this
//! once per role, without changing this module at all.
//!
//! `claude_settings` (#346) is the exception: it has two layers, global
//! config then workflow definition, merged key by key (`resolve_claude_settings`).
//! Task config cannot set it.

use std::fmt;

use serde_json::Value;

use crate::adapter::RoleConfig;
use crate::claude_settings::ClaudeSettings;
use crate::global_config::{
    GlobalConfig, WorkflowOnlyKeyError, check_workflow_only_claude_settings,
};
use crate::workflow_def::RoleDef;

#[derive(Debug)]
pub struct ResolvedRoleConfig {
    pub cli: String,
    pub model: String,
    pub role_config: RoleConfig,
}

#[derive(Debug)]
pub enum RoleConfigError {
    /// `cli`/`model` had no value in any of the three layers.
    MissingField { role: String, field: &'static str },
    /// A resolved `system_prompt_file` (workflow-def or global layer)
    /// couldn't be read — both loaders already checked it exists at their
    /// own load time, so this is only reachable via a TOCTOU (the file
    /// removed in between) rather than an authoring mistake.
    SystemPromptIo(std::io::Error),
    /// The global config's `claude_settings` for this role holds a key only
    /// a workflow file may set (#346). Checked per role, when its turn
    /// resolves, so editing one in while the daemon runs stops only that role.
    WorkflowOnlyClaudeSettings(WorkflowOnlyKeyError),
}

impl fmt::Display for RoleConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RoleConfigError::MissingField { role, field } => write!(
                f,
                "role '{role}' has no '{field}' from task config, workflow definition, or global config"
            ),
            RoleConfigError::SystemPromptIo(err) => {
                write!(f, "failed to read resolved system prompt file: {err}")
            }
            RoleConfigError::WorkflowOnlyClaudeSettings(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for RoleConfigError {}

/// What the current stage asks of this turn's report: the outcomes it can
/// route on (#73) and the sections the report must carry (#95).
///
/// Passed as one value rather than two `Vec<String>` parameters side by
/// side, where a caller swapping them would compile and then quietly teach
/// the tool the wrong vocabulary.
#[derive(Debug, Default, Clone)]
pub struct StageReport {
    pub outcomes: Vec<String>,
    pub sections: Vec<String>,
}

/// The `cli` half of [`resolve`]: task config, then workflow definition,
/// then global config. `resolve` calls this, so the two can't diverge.
pub fn resolve_cli(
    role_name: &str,
    role_def: &RoleDef,
    global: &GlobalConfig,
    task_config: &Value,
) -> Result<String, RoleConfigError> {
    let task_role = task_config.get("roles").and_then(|r| r.get(role_name));
    let global_role = global.roles.get(role_name);
    resolve_string_field(
        task_role,
        "cli",
        role_def.cli.as_deref(),
        global_role.and_then(|g| g.cli.as_deref()),
    )
    .ok_or_else(|| RoleConfigError::MissingField {
        role: role_name.to_string(),
        field: "cli",
    })
}

/// The `model` half of [`resolve`], layered like [`resolve_cli`].
pub fn resolve_model(
    role_name: &str,
    role_def: &RoleDef,
    global: &GlobalConfig,
    task_config: &Value,
) -> Result<String, RoleConfigError> {
    let task_role = task_config.get("roles").and_then(|r| r.get(role_name));
    let global_role = global.roles.get(role_name);
    resolve_string_field(
        task_role,
        "model",
        role_def.model.as_deref(),
        global_role.and_then(|g| g.model.as_deref()),
    )
    .ok_or_else(|| RoleConfigError::MissingField {
        role: role_name.to_string(),
        field: "model",
    })
}

/// The role's merged `claude_settings` (#346): the global config's layer, then
/// each top-level key of the workflow's layer replacing it whole (no deep
/// merge, and a workflow `null` wins), then top-level `null`s removed because
/// Claude Code discards the entire `--settings` on one. Never reads task
/// config. Refuses a global-config layer holding a workflow-only key.
pub fn resolve_claude_settings(
    role_name: &str,
    role_def: &RoleDef,
    global: &GlobalConfig,
) -> Result<ClaudeSettings, RoleConfigError> {
    let mut merged = match global.roles.get(role_name) {
        Some(role) => {
            check_workflow_only_claude_settings(role_name, &role.claude_settings)
                .map_err(RoleConfigError::WorkflowOnlyClaudeSettings)?;
            role.claude_settings.clone()
        }
        None => ClaudeSettings::default(),
    };
    merged.overlay(&role_def.claude_settings);
    merged.drop_null_keys();
    Ok(merged)
}

/// Resolves `role_name`'s final `cli`/`model`/system prompt against the
/// three layers, plus `cwd`/`sandboxed`/`report` (stage- or task-wide, not
/// per-role — passed straight through, not resolved here).
#[allow(clippy::too_many_arguments)]
pub fn resolve(
    role_name: &str,
    role_def: &RoleDef,
    global: &GlobalConfig,
    task_config: &Value,
    cwd: std::path::PathBuf,
    sandboxed: bool,
    report: StageReport,
    project_id: &str,
) -> Result<ResolvedRoleConfig, RoleConfigError> {
    let task_role = task_config.get("roles").and_then(|r| r.get(role_name));
    let global_role = global.roles.get(role_name);

    let cli = resolve_cli(role_name, role_def, global, task_config)?;

    let model = resolve_model(role_name, role_def, global, task_config)?;

    let claude_settings = resolve_claude_settings(role_name, role_def, global)?;

    let system_prompt = if let Some(text) = task_role
        .and_then(|r| r.get("system_prompt"))
        .and_then(Value::as_str)
    {
        Some(text.to_string())
    } else if let Some(path) = &role_def.system_prompt_file {
        Some(std::fs::read_to_string(path).map_err(RoleConfigError::SystemPromptIo)?)
    } else if let Some(path) = global_role.and_then(|g| g.system_prompt_file.as_ref()) {
        Some(std::fs::read_to_string(path).map_err(RoleConfigError::SystemPromptIo)?)
    } else {
        None
    };

    Ok(ResolvedRoleConfig {
        cli,
        model: model.clone(),
        role_config: RoleConfig {
            context: None,
            cwd,
            model: Some(model),
            system_prompt,
            sandboxed,
            report_outcomes: report.outcomes,
            report_sections: report.sections,
            // Straight from the workflow definition, never layered: task
            // config and global config must not be able to loosen it (#90).
            isolation: role_def.isolation.clone(),
            // Same rule (#172): a task creator must not loosen enforcement.
            disallowed_tools: role_def.disallowed_tools.clone(),
            // Same rule (#419): the chosen servers and blocked tools are the
            // workflow's alone.
            mcp: role_def.mcp.clone(),
            // Stage- and task-derived, passed straight through (#222).
            role: role_name.to_string(),
            project_id: Some(project_id.to_string()),
            claude_settings,
        },
    })
}

/// `task_role`/`workflow_def_value`/`global_value` in decreasing
/// precedence, matching the wrong-type-or-absent-means-not-set convention
/// `engine.rs` already uses for `task.config.get("cwd")`.
fn resolve_string_field(
    task_role: Option<&Value>,
    key: &str,
    workflow_def_value: Option<&str>,
    global_value: Option<&str>,
) -> Option<String> {
    task_role
        .and_then(|r| r.get(key))
        .and_then(Value::as_str)
        .or(workflow_def_value)
        .or(global_value)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn role_def(cli: Option<&str>, model: Option<&str>) -> RoleDef {
        RoleDef {
            mcp: Default::default(),
            claude_settings: Default::default(),
            disallowed_tools: Vec::new(),
            read_only: false,
            cli: cli.map(str::to_string),
            model: model.map(str::to_string),
            system_prompt_file: None,
            isolation: crate::adapter::Isolation::default(),
        }
    }

    #[test]
    fn task_level_wins_over_workflow_def_and_global() {
        let mut global = GlobalConfig::default();
        global.roles.insert(
            "chat".to_string(),
            crate::global_config::GlobalRoleConfig {
                claude_settings: Default::default(),
                cli: Some("global-cli".to_string()),
                model: Some("global-model".to_string()),
                system_prompt_file: None,
            },
        );
        let def = role_def(Some("def-cli"), Some("def-model"));
        let task_config = json!({ "roles": { "chat": { "model": "haiku" } } });

        let resolved = resolve(
            "chat",
            &def,
            &global,
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();
        assert_eq!(resolved.cli, "def-cli"); // no task-level override, workflow-def wins
        assert_eq!(resolved.model, "haiku"); // task-level override wins
    }

    /// #90: isolation comes from the workflow definition alone. A task's
    /// own config is HTTP input, and letting it set
    /// `inherit_operator_config` would let any task creator hand an agent
    /// the operator's whole CLI setup.
    #[test]
    fn isolation_comes_from_the_workflow_definition_not_task_or_global_config() {
        let mut def = role_def(Some("cli"), Some("model"));
        def.isolation = crate::adapter::Isolation::Isolated {
            skills: vec!["run-tests".to_string()],
            memory: false,
        };
        let task_config = json!({
            "roles": { "coder": {
                "inherit_operator_config": true,
                "isolation": "inherit",
                "skills": ["everything"],
                "memory": true,
            } }
        });

        let resolved = resolve(
            "coder",
            &def,
            &GlobalConfig::default(),
            &task_config,
            "/cwd".into(),
            true,
            StageReport::default(),
            "p",
        )
        .unwrap();
        assert_eq!(resolved.role_config.isolation, def.isolation);
    }

    /// #172: like isolation, enforcement comes from the workflow definition
    /// only; task-level keys are ignored.
    #[test]
    fn disallowed_tools_come_from_the_workflow_definition_not_task_config() {
        use crate::adapter::RoleTool;
        let mut def = role_def(Some("cli"), Some("model"));
        def.disallowed_tools = RoleTool::ALL.to_vec();
        def.read_only = true;
        let task_config = json!({"roles":{"reviewer":{"read_only":false,"disallowed_tools":[]}}});
        let resolved = resolve(
            "reviewer",
            &def,
            &GlobalConfig::default(),
            &task_config,
            "/cwd".into(),
            true,
            StageReport::default(),
            "p",
        )
        .unwrap();
        assert_eq!(
            resolved.role_config.disallowed_tools,
            RoleTool::ALL.to_vec()
        );
    }

    /// #419: the chosen servers and blocked MCP tools are the workflow's
    /// alone, whether it sets them or not.
    #[test]
    fn mcp_policy_comes_from_the_workflow_definition_not_task_config() {
        use crate::mcp_policy::{McpDeny, McpPolicy, McpServer};
        let task_config = json!({"roles":{"reviewer":{
            "mcp_servers": {"task": {"type": "http", "url": "https://task.example"}},
            "disallowed_mcp_tools": ["task/tool"],
        }}});
        let resolve_with = |mcp: McpPolicy| {
            let mut def = role_def(Some("cli"), Some("model"));
            def.mcp = mcp;
            resolve(
                "reviewer",
                &def,
                &GlobalConfig::default(),
                &task_config,
                "/cwd".into(),
                true,
                StageReport::default(),
                "p",
            )
            .unwrap()
            .role_config
            .mcp
        };
        let workflow = McpPolicy {
            servers: Some(
                [(
                    "wf".to_string(),
                    McpServer::Http {
                        url: "https://wf.example".into(),
                    },
                )]
                .into_iter()
                .collect(),
            ),
            denied_tools: Some(vec![McpDeny {
                server: "wf".into(),
                tool: None,
            }]),
        };
        // Each field on its own, so a task-config read of the map and one of
        // the list each fail at their own assertion.
        let set = resolve_with(workflow.clone());
        assert_eq!(set.servers, workflow.servers, "servers of a set policy");
        assert_eq!(
            set.denied_tools, workflow.denied_tools,
            "denied tools of a set policy"
        );
        let unset = resolve_with(McpPolicy::default());
        assert_eq!(unset.servers, None, "servers of an unset policy");
        assert_eq!(unset.denied_tools, None, "denied tools of an unset policy");
        // Mixed: a workflow that sets one key leaves the other unset, though
        // the task config carries both.
        let only_servers = resolve_with(McpPolicy {
            denied_tools: None,
            ..workflow.clone()
        });
        assert_eq!(only_servers.denied_tools, None);
        assert_eq!(only_servers.servers, workflow.servers);
        let only_denies = resolve_with(McpPolicy {
            servers: None,
            ..workflow.clone()
        });
        assert_eq!(only_denies.servers, None);
        assert_eq!(only_denies.denied_tools, workflow.denied_tools);
    }

    /// #67: `sandboxed` is passed straight through, not resolved against
    /// any of the three layers (it's not part of `RoleDef`/task config/
    /// global config at all — it's `definition.worktree`, a workflow-wide
    /// property the caller already knows). `ClaudeAdapter::spawn` gates
    /// bypassing `claude`'s own permission prompts on this field, so a
    /// silent drop here would be a security regression, not just a lost
    /// value.
    #[test]
    fn sandboxed_passes_straight_through_to_the_role_config() {
        let def = role_def(Some("cli"), Some("model"));
        let global = GlobalConfig::default();
        let task_config = json!({});

        let not_sandboxed = resolve(
            "chat",
            &def,
            &global,
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();
        assert!(!not_sandboxed.role_config.sandboxed);

        let sandboxed = resolve(
            "chat",
            &def,
            &global,
            &task_config,
            "/cwd".into(),
            true,
            StageReport::default(),
            "p",
        )
        .unwrap();
        assert!(sandboxed.role_config.sandboxed);
    }

    #[test]
    fn workflow_def_wins_over_global_when_task_is_silent() {
        let mut global = GlobalConfig::default();
        global.roles.insert(
            "chat".to_string(),
            crate::global_config::GlobalRoleConfig {
                claude_settings: Default::default(),
                cli: Some("global-cli".to_string()),
                model: Some("global-model".to_string()),
                system_prompt_file: None,
            },
        );
        let def = role_def(Some("def-cli"), None);
        let task_config = json!({});

        let resolved = resolve(
            "chat",
            &def,
            &global,
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();
        assert_eq!(resolved.cli, "def-cli");
        assert_eq!(resolved.model, "global-model");
    }

    #[test]
    fn global_fills_in_when_task_and_workflow_def_are_both_silent() {
        let mut global = GlobalConfig::default();
        global.roles.insert(
            "chat".to_string(),
            crate::global_config::GlobalRoleConfig {
                claude_settings: Default::default(),
                cli: Some("global-cli".to_string()),
                model: Some("global-model".to_string()),
                system_prompt_file: None,
            },
        );
        let def = role_def(None, None);
        let task_config = json!({});

        let resolved = resolve(
            "chat",
            &def,
            &global,
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();
        assert_eq!(resolved.cli, "global-cli");
        assert_eq!(resolved.model, "global-model");
    }

    #[test]
    fn missing_field_in_every_layer_is_an_error() {
        let def = role_def(None, None);
        let task_config = json!({});

        let err = resolve(
            "chat",
            &def,
            &GlobalConfig::default(),
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap_err();
        assert!(matches!(
            err,
            RoleConfigError::MissingField { field, .. } if field == "cli"
        ));
    }

    #[test]
    fn task_level_system_prompt_is_inline_text_not_a_file() {
        let def = role_def(Some("cli"), Some("model"));
        let task_config = json!({ "roles": { "chat": { "system_prompt": "be nice" } } });

        let resolved = resolve(
            "chat",
            &def,
            &GlobalConfig::default(),
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();
        assert_eq!(
            resolved.role_config.system_prompt.as_deref(),
            Some("be nice")
        );
    }

    /// The security invariant the whole task-config layer is designed around
    /// (P1-8 LLD, "Deliberate omission"): there is no `system_prompt_file`
    /// field at the task level, because task config is the least-trusted
    /// layer — it arrives over HTTP (`POST /tasks`, and since P2-6 also
    /// `PATCH /tasks/{id}`) — and must never make the daemon read a path off
    /// disk. `task_level_system_prompt_is_inline_text_not_a_file` only pins
    /// the positive half; without this, adding a task-level file branch would
    /// reopen the path-traversal class silently.
    #[test]
    fn a_task_level_system_prompt_file_is_ignored_not_read() {
        let secret = temp_prompt("secret.md", "SHOULD NEVER BE READ");
        let def = role_def(Some("cli"), Some("model"));
        let task_config = json!({
            "roles": { "coder": { "system_prompt_file": secret.to_str().unwrap() } }
        });

        let resolved = resolve(
            "coder",
            &def,
            &GlobalConfig::default(),
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();

        // Ignored entirely: not read, and not an error either.
        assert_eq!(resolved.role_config.system_prompt, None);
    }

    /// Same invariant, but with a lower layer also in play: the task-level
    /// path must not win over — or be read instead of — the workflow-def file.
    #[test]
    fn a_task_level_system_prompt_file_cannot_override_the_workflow_def_file() {
        let secret = temp_prompt("secret.md", "SHOULD NEVER BE READ");
        let def = RoleDef {
            mcp: Default::default(),
            claude_settings: Default::default(),
            disallowed_tools: Vec::new(),
            read_only: false,
            cli: Some("cli".to_string()),
            model: Some("model".to_string()),
            system_prompt_file: Some(temp_prompt("def.md", "from the workflow definition")),
            isolation: crate::adapter::Isolation::default(),
        };
        let task_config = json!({
            "roles": { "coder": { "system_prompt_file": secret.to_str().unwrap() } }
        });

        let resolved = resolve(
            "coder",
            &def,
            &GlobalConfig::default(),
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();

        assert_eq!(
            resolved.role_config.system_prompt.as_deref(),
            Some("from the workflow definition")
        );
    }

    /// The other half of the task-config contract (P1-8 LLD): a missing or
    /// wrong-shaped `roles` key, an unknown role name, or a wrong-typed field
    /// deliberately means "not overridden" and falls through to the next
    /// layer — never a validation error. `api::tasks::update_config`'s docs
    /// claim this leniency is preserved, so it needs pinning: `merge_config`
    /// will happily store any of these shapes, and turning one into an error
    /// later would wedge the task's next turn.
    #[test]
    fn malformed_task_config_falls_through_instead_of_erroring() {
        let def = role_def(Some("def-cli"), Some("def-model"));
        let cases = [
            // No `roles` key at all.
            json!({}),
            // `roles` present but not an object.
            json!({ "roles": 7 }),
            json!({ "roles": "nope" }),
            json!({ "roles": ["coder"] }),
            // `roles` an object, but this role's entry isn't.
            json!({ "roles": { "coder": 7 } }),
            // Only *another* role is configured — resolving `coder` must not
            // pick up `reviewer`'s settings or complain about the extra key.
            json!({ "roles": { "reviewer": { "model": "reviewer-model" } } }),
            // Right shape, wrong types for every field.
            json!({ "roles": { "coder": { "cli": 1, "model": true, "system_prompt": [] } } }),
            // Wholly non-object config (reachable: `POST /tasks` doesn't
            // constrain the shape, and RFC 7396 lets a patch replace it).
            json!("not a config"),
            json!(42),
        ];

        for task_config in cases {
            let resolved = resolve(
                "coder",
                &def,
                &GlobalConfig::default(),
                &task_config,
                "/cwd".into(),
                false,
                StageReport::default(),
                "p",
            )
            .unwrap_or_else(|err| panic!("config {task_config} should not error, got {err}"));

            assert_eq!(resolved.cli, "def-cli", "config {task_config}");
            assert_eq!(resolved.model, "def-model", "config {task_config}");
            assert_eq!(resolved.role_config.system_prompt, None, "{task_config}");
        }
    }

    #[test]
    fn resolving_two_different_role_names_never_cross_contaminates() {
        // Directly de-risks #17: proves `resolve` reads whatever
        // `role_name` it's given, not a name baked into its own logic.
        let mut global = GlobalConfig::default();
        global.roles.insert(
            "coder".to_string(),
            crate::global_config::GlobalRoleConfig {
                claude_settings: Default::default(),
                cli: Some("coder-global-cli".to_string()),
                model: None,
                system_prompt_file: None,
            },
        );
        global.roles.insert(
            "reviewer".to_string(),
            crate::global_config::GlobalRoleConfig {
                claude_settings: Default::default(),
                cli: Some("reviewer-global-cli".to_string()),
                model: None,
                system_prompt_file: None,
            },
        );
        let coder_def = role_def(None, Some("coder-model"));
        let reviewer_def = role_def(None, Some("reviewer-model"));
        let task_config = json!({
            "roles": {
                "coder": { "model": "coder-task-model" },
                "reviewer": { "model": "reviewer-task-model" }
            }
        });

        let coder = resolve(
            "coder",
            &coder_def,
            &global,
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();
        let reviewer = resolve(
            "reviewer",
            &reviewer_def,
            &global,
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();

        assert_eq!(coder.cli, "coder-global-cli");
        assert_eq!(coder.model, "coder-task-model");
        assert_eq!(reviewer.cli, "reviewer-global-cli");
        assert_eq!(reviewer.model, "reviewer-task-model");
    }

    /// Writes `name` under a fresh temp dir and returns the full path. Both
    /// loaders resolve `system_prompt_file` to an absolute path before
    /// `resolve` ever sees it, so these tests can hand it one directly.
    fn temp_prompt(name: &str, contents: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("chocofactory-sp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn global_with_prompt(role: &str, path: std::path::PathBuf) -> GlobalConfig {
        let mut global = GlobalConfig::default();
        global.roles.insert(
            role.to_string(),
            crate::global_config::GlobalRoleConfig {
                claude_settings: Default::default(),
                cli: Some("cli".to_string()),
                model: Some("model".to_string()),
                system_prompt_file: Some(path),
            },
        );
        global
    }

    /// The workflow-def file branch, previously uncovered: a definition that
    /// pins its own prompt file beats the global default.
    #[test]
    fn workflow_def_system_prompt_file_beats_the_global_one() {
        let def_path = temp_prompt("def.md", "from the workflow definition");
        let global_path = temp_prompt("global.md", "from global config");
        let def = RoleDef {
            mcp: Default::default(),
            claude_settings: Default::default(),
            disallowed_tools: Vec::new(),
            read_only: false,
            cli: Some("cli".to_string()),
            model: Some("model".to_string()),
            system_prompt_file: Some(def_path),
            isolation: crate::adapter::Isolation::default(),
        };
        let global = global_with_prompt("coder", global_path);

        let resolved = resolve(
            "coder",
            &def,
            &global,
            &json!({}),
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();

        assert_eq!(
            resolved.role_config.system_prompt.as_deref(),
            Some("from the workflow definition")
        );
    }

    /// The global file branch, previously uncovered.
    #[test]
    fn global_system_prompt_file_is_read_when_the_workflow_def_is_silent() {
        let global_path = temp_prompt("global.md", "from global config");
        let def = role_def(Some("cli"), Some("model"));
        let global = global_with_prompt("coder", global_path);

        let resolved = resolve(
            "coder",
            &def,
            &global,
            &json!({}),
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();

        assert_eq!(
            resolved.role_config.system_prompt.as_deref(),
            Some("from global config")
        );
    }

    /// Task-level inline text outranks a workflow-def *file* — the two
    /// system-prompt sources are different shapes, so this crossing of layers
    /// is worth pinning separately from the `cli`/`model` precedence tests.
    #[test]
    fn task_level_system_prompt_beats_a_workflow_def_file() {
        let def_path = temp_prompt("def.md", "from the workflow definition");
        let def = RoleDef {
            mcp: Default::default(),
            claude_settings: Default::default(),
            disallowed_tools: Vec::new(),
            read_only: false,
            cli: Some("cli".to_string()),
            model: Some("model".to_string()),
            system_prompt_file: Some(def_path),
            isolation: crate::adapter::Isolation::default(),
        };
        let task_config = json!({ "roles": { "coder": { "system_prompt": "inline wins" } } });

        let resolved = resolve(
            "coder",
            &def,
            &GlobalConfig::default(),
            &task_config,
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();

        assert_eq!(
            resolved.role_config.system_prompt.as_deref(),
            Some("inline wins")
        );
    }

    /// #17/P2-6: two roles, each with its *own* prompt file, must resolve to
    /// their own text. A shared-state or wrong-key bug in the file branches
    /// would hand both roles the same prompt.
    #[test]
    fn two_roles_resolve_their_own_separate_system_prompt_files() {
        let coder_def = RoleDef {
            mcp: Default::default(),
            claude_settings: Default::default(),
            disallowed_tools: Vec::new(),
            read_only: false,
            cli: Some("cli".to_string()),
            model: Some("model".to_string()),
            system_prompt_file: Some(temp_prompt("coder-system.md", "you write code")),
            isolation: crate::adapter::Isolation::default(),
        };
        let reviewer_def = RoleDef {
            mcp: Default::default(),
            claude_settings: Default::default(),
            disallowed_tools: Vec::new(),
            read_only: false,
            cli: Some("cli".to_string()),
            model: Some("model".to_string()),
            system_prompt_file: Some(temp_prompt("reviewer-system.md", "you review code")),
            isolation: crate::adapter::Isolation::default(),
        };
        let global = GlobalConfig::default();

        let coder = resolve(
            "coder",
            &coder_def,
            &global,
            &json!({}),
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();
        let reviewer = resolve(
            "reviewer",
            &reviewer_def,
            &global,
            &json!({}),
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();

        assert_eq!(
            coder.role_config.system_prompt.as_deref(),
            Some("you write code")
        );
        assert_eq!(
            reviewer.role_config.system_prompt.as_deref(),
            Some("you review code")
        );
    }

    /// A `system_prompt_file` that vanished between load and resolve is
    /// surfaced as an error, not silently swallowed into "no system prompt" —
    /// a role would otherwise run unprompted and nobody would know.
    #[test]
    fn an_unreadable_system_prompt_file_is_an_error_not_a_silent_none() {
        let path = temp_prompt("gone.md", "text");
        std::fs::remove_file(&path).unwrap();
        let def = RoleDef {
            mcp: Default::default(),
            claude_settings: Default::default(),
            disallowed_tools: Vec::new(),
            read_only: false,
            cli: Some("cli".to_string()),
            model: Some("model".to_string()),
            system_prompt_file: Some(path),
            isolation: crate::adapter::Isolation::default(),
        };

        let err = resolve(
            "coder",
            &def,
            &GlobalConfig::default(),
            &json!({}),
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap_err();

        assert!(matches!(err, RoleConfigError::SystemPromptIo(_)), "{err:?}");
    }

    // ---- claude_settings (#346) ----

    fn settings(yaml: &str) -> crate::claude_settings::ClaudeSettings {
        crate::claude_settings::ClaudeSettings::from_yaml(Some(serde_yaml::from_str(yaml).unwrap()))
            .unwrap()
    }

    fn global_with(yaml: &str) -> GlobalConfig {
        let mut global = GlobalConfig::default();
        global.roles.insert(
            "coder".to_string(),
            crate::global_config::GlobalRoleConfig {
                claude_settings: settings(yaml),
                ..Default::default()
            },
        );
        global
    }

    fn def_with(yaml: &str) -> RoleDef {
        RoleDef {
            claude_settings: settings(yaml),
            ..role_def(Some("claude"), Some("sonnet"))
        }
    }

    /// D2: the workflow wins key by key, with no deep merge.
    #[test]
    fn the_workflow_layer_replaces_whole_top_level_keys_of_the_global_layer() {
        let global = global_with("env: {A: from-global}\nattribution: {commit: global-c}");
        let merged =
            resolve_claude_settings("coder", &def_with("env: {B: from-workflow}"), &global)
                .unwrap();
        assert_eq!(merged.keys_sorted(), vec!["attribution", "env"]);
        assert_eq!(
            merged.map()["env"],
            serde_json::json!({"B": "from-workflow"}),
            "no A: the env mapping is not merged"
        );
        assert_eq!(
            merged.map()["attribution"],
            serde_json::json!({"commit": "global-c"})
        );
    }

    /// R10: a workflow `null` wins over the global value, and is then removed
    /// because Claude Code discards the whole `--settings` on a top-level null.
    #[test]
    fn a_top_level_null_removes_the_key_instead_of_reaching_claude() {
        let global = global_with("env: {A: from-global}\nattribution: {commit: global-c}");
        let merged = resolve_claude_settings("coder", &def_with("env: ~"), &global).unwrap();
        assert_eq!(merged.keys_sorted(), vec!["attribution"]);
        // A null alone leaves nothing extra.
        let merged =
            resolve_claude_settings("coder", &def_with("env: ~"), &GlobalConfig::default())
                .unwrap();
        assert!(merged.is_empty());
    }

    /// R4: task config cannot set it, whatever it holds.
    #[test]
    fn task_config_cannot_set_claude_settings() {
        let resolved = resolve(
            "coder",
            &def_with("attribution: {commit: wf}"),
            &GlobalConfig::default(),
            &json!({"roles": {"coder": {"claude_settings": {"outputStyle": "task-style"}}}}),
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();
        assert_eq!(
            resolved.role_config.claude_settings.keys_sorted(),
            vec!["attribution"]
        );
    }

    /// R3: the workflow file may set the workflow-only keys; only the global
    /// layer is checked, and only for its own role.
    #[test]
    fn a_workflow_may_set_workflow_only_keys_but_the_global_layer_may_not() {
        let merged = resolve_claude_settings(
            "coder",
            &def_with("hooks: {SessionStart: []}"),
            &GlobalConfig::default(),
        )
        .unwrap();
        assert_eq!(merged.keys_sorted(), vec!["hooks"]);

        let global = global_with("hooks: {}\nattribution: {commit: ''}");
        let err = resolve_claude_settings("coder", &def_with("env: {A: b}"), &global).unwrap_err();
        assert!(matches!(
            err,
            RoleConfigError::WorkflowOnlyClaudeSettings(_)
        ));
        assert_eq!(
            err.to_string(),
            "role 'coder' sets claude_settings 'hooks' in the global config, which only a workflow file may set"
        );
        // Another role of the same config is not stopped.
        assert!(resolve_claude_settings("chat", &def_with("env: {A: b}"), &global).is_ok());
    }

    #[test]
    fn resolve_fills_the_role_configs_settings_and_propagates_the_global_refusal() {
        let resolved = resolve(
            "coder",
            &def_with("env: {B: b}"),
            &global_with("attribution: {commit: c}"),
            &json!({}),
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap();
        assert_eq!(
            resolved.role_config.claude_settings.keys_sorted(),
            vec!["attribution", "env"]
        );
        let err = resolve(
            "coder",
            &def_with(""),
            &global_with("outputStyle: x"),
            &json!({}),
            "/cwd".into(),
            false,
            StageReport::default(),
            "p",
        )
        .unwrap_err();
        assert!(matches!(
            err,
            RoleConfigError::WorkflowOnlyClaudeSettings(_)
        ));
    }
}
