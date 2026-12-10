//! How an MCP server is configured. Kept apart from the client that talks to
//! the servers (`mcp`, behind the `mcp` feature) because profiles and plugin
//! manifests carry these values whether or not that client is built in.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// A text question an MCP server may put to the person through one tool.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub tool: String,
    pub field: String,
    pub message: String,
    pub title: Option<String>,
}

/// Configuration for a single MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Stable profile-scoped connector id. Legacy entries without an id use
    /// their display name until a management mutation assigns one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Human-readable connector name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Disabled connectors remain configured but are never spawned/connected.
    #[serde(default = "default_mcp_enabled")]
    pub enabled: bool,
    /// Operator allowlist entry that authorized this stdio configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowlist_entry_id: Option<String>,
    /// Stdio transport: command to spawn.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// HTTP transport: URL of the MCP server endpoint.
    #[serde(default)]
    pub url: Option<String>,
    /// HTTP transport: additional headers (e.g. `Authorization` for a static
    /// bearer token). Ignored when `oauth` is set.
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// HTTP transport: perform the OAuth 2.1 authorization-code flow against
    /// this server. Tokens are obtained interactively via `octos mcp login`
    /// and loaded from the OS keyring at runtime. Requires `url`.
    #[serde(default)]
    pub oauth: bool,
    /// OAuth scopes to request during `octos mcp login` (server-specific).
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Optional override for the M8.8 concurrency class assigned to every
    /// tool exposed by this server.
    ///
    /// Accepted values: `"safe"`, `"exclusive"` (case-insensitive). Absent →
    /// `Safe` (read-only common case). Unknown values resolve to the
    /// conservative `Exclusive` side (fail-safe: a typo must not silently
    /// downgrade enforcement).
    #[serde(default)]
    pub concurrency_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_elicitation: Option<Policy>,
}

fn default_mcp_enabled() -> bool {
    true
}

impl McpServerConfig {
    /// Stable authority retained by a discovered Chat transport, apart from its display label.
    pub fn same_chat_transport(&self, other: &Self) -> bool {
        self.id == other.id
            && self.enabled == other.enabled
            && self.allowlist_entry_id == other.allowlist_entry_id
            && self.url == other.url
            && self.command == other.command
            && self.args == other.args
            && self.env == other.env
            && self.headers == other.headers
            && self.oauth == other.oauth
            && self.scopes == other.scopes
            && self.text_elicitation == other.text_elicitation
            && self.resolved_concurrency_class() == other.resolved_concurrency_class()
    }
    /// Stable id for management/status APIs. Legacy entries fall back to the
    /// display name and are assigned an id on the next management mutation.
    pub fn connector_id(&self) -> String {
        self.id
            .clone()
            .unwrap_or_else(|| self.display_name().to_string())
    }

    pub fn transport_name(&self) -> &'static str {
        if self.url.is_some() { "http" } else { "stdio" }
    }

    /// Resolve the configured concurrency class for tools spawned by this
    /// server. Absent/`"safe"` → `Safe`; `"exclusive"` → `Exclusive`; unknown
    /// → `Exclusive` (fail-safe).
    pub fn resolved_concurrency_class(&self) -> crate::tools::ConcurrencyClass {
        match self
            .concurrency_class
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            None | Some("safe") => crate::tools::ConcurrencyClass::Safe,
            Some("exclusive") => crate::tools::ConcurrencyClass::Exclusive,
            Some(_) => crate::tools::ConcurrencyClass::Exclusive,
        }
    }

    /// A stable, human-readable name for this server (for logs / keyring keys).
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .or(self.command.as_deref())
            .or(self.url.as_deref())
            .unwrap_or("unknown")
    }
}

/// A Chat grant must identify exactly one management row, including offline and legacy rows.
pub fn unique_chat_connector_ids(configs: &[McpServerConfig]) -> std::collections::HashSet<String> {
    let mut eligible = HashMap::new();
    for config in configs {
        eligible
            .entry(config.connector_id())
            .and_modify(|unique| *unique = false)
            .or_insert_with(|| config.id.as_ref().is_some_and(|id| !id.trim().is_empty()));
    }
    eligible
        .into_iter()
        .filter_map(|(id, unique)| unique.then_some(id))
        .collect()
}
