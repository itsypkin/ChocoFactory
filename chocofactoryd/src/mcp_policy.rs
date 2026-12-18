//! A Claude role's chosen MCP servers and blocked MCP tools (#419): the
//! workflow-only `mcp_servers` and `disallowed_mcp_tools` role keys.
//!
//! The shape of a server is plain serde: a tagged enum with
//! `deny_unknown_fields`, so a member a transport doesn't take (`env` and
//! `headers` included) is refused by serde, whose error may name it. This module
//! adds only the spelling of a server name, the reserved name and the
//! spelling of a blocked tool.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use chocofactory_core::mcp::MCP_SERVER_NAME;

pub const SERVERS_KEY: &str = "mcp_servers";
pub const DENY_KEY: &str = "disallowed_mcp_tools";

/// The two optional values, as one policy. `None` is unset (missing or
/// `null` in the workflow); `Some` of an empty map or list is set and empty.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpPolicy {
    /// The servers the role's agents get, in declaration order. Claude only.
    pub servers: Option<IndexMap<String, McpServer>>,
    /// The tools Claude Code must hide, in declaration order. Claude only.
    pub denied_tools: Option<Vec<McpDeny>>,
}

/// One declared server, serialized as its `--mcp-config` entry. There is no
/// member for a credential (`env` and `headers` are members of no type, so a definition with either fails to load),
/// but a URL or an argument is stored as written, so a secret put there would
/// be too: the docs say never to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum McpServer {
    Stdio {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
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
    /// The `--disallowedTools` tokens, in declaration order.
    pub fn claude_deny_rules(&self) -> Vec<String> {
        self.denied_tools
            .iter()
            .flatten()
            .map(McpDeny::claude_rule)
            .collect()
    }

    /// Checks what serde can't: a server name is plain, choco's own server
    /// name is reserved, and each blocked tool is plain `server/tool` or
    /// `server/*`. The noncanonical-name error does not echo the rejected key.
    pub fn new(
        servers: Option<IndexMap<String, McpServer>>,
        denied: Option<Vec<String>>,
    ) -> Result<Self, String> {
        if servers.iter().flatten().any(|(name, _)| !plain(name)) {
            return Err(
                "'mcp_servers' has a server name that is not nonempty ASCII letters, digits, \
                 '_' and '-'"
                    .to_string(),
            );
        }
        if servers
            .iter()
            .flatten()
            .any(|(name, _)| name == MCP_SERVER_NAME)
        {
            return Err(format!(
                "'mcp_servers' has a server named '{MCP_SERVER_NAME}', which is choco's own and reserved"
            ));
        }
        let denied_tools = denied
            .map(|entries| {
                entries
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| {
                        parse_deny(entry).ok_or_else(|| {
                            format!(
                                "'disallowed_mcp_tools' entry {} must be 'server/tool' or \
                                 'server/*', where each part is nonempty ASCII letters, digits, \
                                 '_' and '-'",
                                index + 1
                            )
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        Ok(Self {
            servers,
            denied_tools,
        })
    }
}

/// A server or tool name: nonempty ASCII letters, digits, `_` and `-`.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `server/tool` or `server/*`: exactly one `/`, plain names, `*` only as
/// the whole tool part.
fn parse_deny(text: &str) -> Option<McpDeny> {
    let (server, tool) = text.split_once('/')?;
    if !plain(server) {
        return None;
    }
    if tool == "*" {
        return Some(McpDeny {
            server: server.to_string(),
            tool: None,
        });
    }
    plain(tool).then(|| McpDeny {
        server: server.to_string(),
        tool: Some(tool.to_string()),
    })
}
