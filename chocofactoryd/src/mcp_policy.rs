//! A Claude role's chosen MCP servers and blocked MCP tools (#419): the
//! workflow-only `mcp_servers` and `disallowed_mcp_tools` role keys.
//!
//! This module owns the shape and the spelling. It never connects to a
//! server, checks that an executable or a tool exists, or reads a value for
//! a secret. Errors name the problem and never carry a value, because a
//! value can be a token.

use std::fmt;

use indexmap::IndexMap;
use serde_json::{Value, json};
use serde_yaml::Value as Yaml;

use chocofactory_core::mcp::MCP_SERVER_NAME;

use crate::serde_util::RawMapOrKind;

/// The two optional values, as one policy. `None` is unset (missing or
/// `null` in the workflow); `Some` of an empty map or list is set and empty.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpPolicy {
    /// The servers the role's agents get, in declaration order. Claude only.
    pub servers: Option<IndexMap<String, McpServer>>,
    /// The tools Claude Code must hide, in declaration order. Claude only.
    pub denied_tools: Option<Vec<McpDeny>>,
}

/// One declared server: the transport only. There is no member for a
/// credential (`env`, `headers` are refused at load), but a URL or an
/// argument is stored as written, so a secret put there would be too: the
/// docs say never to.
#[derive(Debug, Clone, PartialEq)]
pub enum McpServer {
    Stdio {
        command: String,
        args: Option<Vec<String>>,
    },
    Http {
        url: String,
    },
    Sse {
        url: String,
    },
}

/// One `server/tool` or `server/*` entry, spelled as Claude Code exposes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpDeny {
    pub server: String,
    /// `None` is the whole server (`server/*`).
    pub tool: Option<String>,
}

impl McpServer {
    /// The `--mcp-config` entry for this server.
    pub fn to_json(&self) -> Value {
        match self {
            McpServer::Stdio { command, args } => {
                let mut entry = json!({ "type": "stdio", "command": command });
                if let Some(args) = args {
                    entry["args"] = json!(args);
                }
                entry
            }
            McpServer::Http { url } => json!({ "type": "http", "url": url }),
            McpServer::Sse { url } => json!({ "type": "sse", "url": url }),
        }
    }
}

impl McpDeny {
    /// The `--disallowedTools` token: `mcp__server__tool`, or the bare
    /// `mcp__server` for a whole server. The one encoder for both isolation
    /// modes; Claude Code's own matching decides what it covers.
    pub fn claude_rule(&self) -> String {
        match &self.tool {
            Some(tool) => format!("mcp__{}__{tool}", self.server),
            None => format!("mcp__{}", self.server),
        }
    }
}

impl McpPolicy {
    pub fn is_unset(&self) -> bool {
        self.servers.is_none() && self.denied_tools.is_none()
    }

    /// The `--disallowedTools` tokens, in declaration order.
    pub fn claude_deny_rules(&self) -> Vec<String> {
        self.denied_tools
            .iter()
            .flatten()
            .map(McpDeny::claude_rule)
            .collect()
    }

    /// Converts the raw YAML of the two role keys. `None` is unset: the
    /// loader's field decoders turn a missing key and a `null` into `None`
    /// before this is called, so a `Some` is never `null`. Any other shape
    /// problem is a [`McpProblem`] naming the key.
    pub fn from_yaml(
        servers: Option<RawMapOrKind>,
        denied: Option<Yaml>,
    ) -> Result<Self, McpProblem> {
        let servers = servers
            .map(|value| {
                parse_servers(value).map_err(|problem| McpProblem {
                    key: SERVERS_KEY,
                    problem,
                })
            })
            .transpose()?;
        let denied_tools = denied
            .map(|value| {
                parse_denies(value).map_err(|problem| McpProblem {
                    key: DENY_KEY,
                    problem,
                })
            })
            .transpose()?;
        Ok(Self {
            servers,
            denied_tools,
        })
    }
}

pub const SERVERS_KEY: &str = "mcp_servers";
pub const DENY_KEY: &str = "disallowed_mcp_tools";

/// Why a role's MCP keys are unusable: the key and a description that never
/// holds a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpProblem {
    pub key: &'static str,
    pub problem: String,
}

impl fmt::Display for McpProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "'{}' {}", self.key, self.problem)
    }
}

/// The plain name both a server key and each part of a deny entry use:
/// nonempty ASCII letters, digits, `_` and `-`.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn kind_name(value: &Yaml) -> &'static str {
    match value {
        Yaml::Null => "null",
        Yaml::Bool(_) => "a boolean",
        Yaml::Number(_) => "a number",
        Yaml::String(_) => "a string",
        Yaml::Sequence(_) => "a list",
        Yaml::Mapping(_) => "a mapping",
        Yaml::Tagged(_) => "a tagged value",
    }
}

fn parse_servers(value: RawMapOrKind) -> Result<IndexMap<String, McpServer>, String> {
    let mapping = match value {
        RawMapOrKind::Map(mapping) => mapping,
        RawMapOrKind::Other(kind) => {
            return Err(format!("must be a mapping of server names, not {kind}"));
        }
    };
    let mut servers = IndexMap::new();
    for (name, entry) in mapping {
        let Yaml::String(name) = name else {
            return Err("has a server name that is not a string".to_string());
        };
        if !is_plain_name(&name) {
            return Err(format!(
                "has the server name '{name}'; names are nonempty ASCII letters, digits, '_' and '-'"
            ));
        }
        if name == MCP_SERVER_NAME {
            return Err(format!(
                "has a server named '{name}', which is choco's own and reserved"
            ));
        }
        let server = parse_server(entry).map_err(|problem| format!("server '{name}' {problem}"))?;
        // The loader's duplicate-key guard already refused a repeated name.
        servers.insert(name, server);
    }
    Ok(servers)
}

const STDIO_MEMBERS: &[&str] = &["type", "command", "args"];
const URL_MEMBERS: &[&str] = &["type", "url"];

fn parse_server(entry: Yaml) -> Result<McpServer, String> {
    let Yaml::Mapping(entry) = entry else {
        return Err(format!("must be a mapping, not {}", kind_name(&entry)));
    };
    // Presence first, whatever the value (even null or `{}`): a credential
    // must not be dropped without a word.
    for (key, advice) in [
        (
            "env",
            "sets 'env'; a stdio server gets the daemon's launch environment, so put its token \
             there (daemon.env), not in the workflow",
        ),
        (
            "headers",
            "sets 'headers'; a hosted server's credentials come from the login stored in Claude \
             Code (/mcp), not from the workflow",
        ),
    ] {
        if entry.contains_key(key) {
            return Err(advice.to_string());
        }
    }
    let kind = match entry.get("type") {
        Some(Yaml::String(kind)) => kind.as_str(),
        Some(other) => {
            return Err(format!(
                "needs 'type' to be stdio, http or sse, not {}",
                kind_name(other)
            ));
        }
        None => return Err("needs a 'type': stdio, http or sse".to_string()),
    };
    let allowed = match kind {
        "stdio" => STDIO_MEMBERS,
        "http" | "sse" => URL_MEMBERS,
        _ => return Err("needs 'type' to be stdio, http or sse".to_string()),
    };
    for key in entry.keys() {
        match key {
            Yaml::String(key) if allowed.contains(&key.as_str()) => {}
            Yaml::String(key) => {
                return Err(format!(
                    "has the member '{key}', which type {kind} doesn't take"
                ));
            }
            _ => return Err("has a member name that is not a string".to_string()),
        }
    }
    let required = |key: &str| -> Result<String, String> {
        match entry.get(key) {
            Some(Yaml::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
            Some(Yaml::String(_)) => Err(format!("has a blank '{key}'")),
            Some(other) => Err(format!(
                "needs '{key}' to be a string, not {}",
                kind_name(other)
            )),
            None => Err(format!("needs '{key}'")),
        }
    };
    Ok(match kind {
        "stdio" => {
            let command = required("command")?;
            let args = match entry.get("args") {
                None => None,
                Some(Yaml::Sequence(items)) => Some(
                    items
                        .iter()
                        .map(|item| match item {
                            Yaml::String(text) => Ok(text.clone()),
                            other => Err(format!(
                                "needs every 'args' entry to be a string, not {}",
                                kind_name(other)
                            )),
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                Some(other) => {
                    return Err(format!(
                        "needs 'args' to be a list of strings, not {}",
                        kind_name(other)
                    ));
                }
            };
            McpServer::Stdio { command, args }
        }
        "http" => McpServer::Http {
            url: required("url")?,
        },
        _ => McpServer::Sse {
            url: required("url")?,
        },
    })
}

fn parse_denies(value: Yaml) -> Result<Vec<McpDeny>, String> {
    let Yaml::Sequence(items) = value else {
        return Err(format!(
            "must be a list of 'server/tool' entries, not {}",
            kind_name(&value)
        ));
    };
    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let position = index + 1;
            let Yaml::String(text) = item else {
                return Err(format!(
                    "entry {position} must be a string, not {}",
                    kind_name(&item)
                ));
            };
            parse_deny(&text).ok_or_else(|| {
                format!(
                    "entry {position} must be 'server/tool' or 'server/*', where each part is \
                     nonempty ASCII letters, digits, '_' and '-'"
                )
            })
        })
        .collect()
}

/// `server/tool` or `server/*`: exactly one `/`, plain names, `*` only as
/// the whole tool part.
fn parse_deny(text: &str) -> Option<McpDeny> {
    let (server, tool) = text.split_once('/')?;
    if !is_plain_name(server) {
        return None;
    }
    if tool == "*" {
        return Some(McpDeny {
            server: server.to_string(),
            tool: None,
        });
    }
    is_plain_name(tool).then(|| McpDeny {
        server: server.to_string(),
        tool: Some(tool.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_args_are_omitted_when_absent_and_an_array_when_supplied_even_empty() {
        let stdio = |args| McpServer::Stdio {
            command: "/bin/c".into(),
            args,
        };
        assert_eq!(
            stdio(None).to_json(),
            json!({ "type": "stdio", "command": "/bin/c" })
        );
        assert_eq!(
            stdio(Some(vec![])).to_json(),
            json!({ "type": "stdio", "command": "/bin/c", "args": [] })
        );
    }
}
