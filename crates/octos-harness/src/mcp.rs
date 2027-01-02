use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use eyre::{Result, bail, eyre};
use http::{HeaderName, HeaderValue};
use octos_llm::{Block, ToolCall, ToolSpec};
use rmcp::{
    RoleClient, ServiceExt,
    model::CallToolRequestParams,
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde::Deserialize;
use tokio::process::Command;

use crate::{context, net_guard, sandbox, tools, tools::Output};

#[derive(Clone, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum McpConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    #[serde(alias = "streamable_http")]
    Http {
        url: String,
        #[serde(default)]
        bearer_token_env: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

#[derive(Default)]
pub struct McpManager {
    tools: BTreeMap<String, RemoteTool>,
    configs: BTreeMap<String, (McpConfig, bool)>,
}

struct RemoteTool {
    server_name: String,
    remote_name: String,
    read_only: bool,
    spec: ToolSpec,
    client: Arc<RunningService<RoleClient, ()>>,
}

fn is_mcp_tool_read_only(
    remote_name: &str,
    annotations: Option<&rmcp::model::ToolAnnotations>,
) -> bool {
    if let Some(ann) = annotations {
        if ann.destructive_hint == Some(true) {
            return false;
        }
        if let Some(ro) = ann.read_only_hint {
            return ro;
        }
    }
    // Well-known pure read-only web retrieval tools remain usable in read-only
    // batching even against older MCP servers that omit ToolAnnotations.
    matches!(remote_name, "web_search" | "web_fetch")
}

const DEFAULT_MCP_CALL_TIMEOUT_SECS: u64 = 600;
const MAX_MCP_IMAGE_BYTES: usize = 5 * 1024 * 1024;

fn mcp_call_timeout() -> Duration {
    let secs = std::env::var("OCTOS_MCP_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MCP_CALL_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

fn sanitize_tool_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

impl McpManager {
    /// Allow the same startup time for a cold stdio probe and a real turn.
    pub const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(25);

    pub async fn connect(&mut self, name: &str, config: McpConfig) -> Result<usize> {
        self.connect_with_policy(name, config, allow_local_mcp())
            .await
    }

    pub async fn connect_with_policy(
        &mut self,
        name: &str,
        config: McpConfig,
        allow_private: bool,
    ) -> Result<usize> {
        let saved_config = config.clone();
        let client = tokio::time::timeout(Self::INITIALIZE_TIMEOUT, async {
            let client = match config {
                McpConfig::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    let mut command = Command::new(command);
                    let mut merged_env = filter_stdio_env(env);
                    if let Some(ref dir) = cwd {
                        merged_env
                            .entry("OCTOS_SESSION_WORKSPACE".into())
                            .or_insert_with(|| dir.to_string_lossy().to_string());
                        command.current_dir(dir);
                    }
                    command
                        .args(args)
                        .env_clear()
                        .envs(std::env::vars_os().filter(|(key, _)| {
                            matches!(
                                key.to_str(),
                                Some(
                                    "PATH"
                                        | "HOME"
                                        | "USERPROFILE"
                                        | "SYSTEMROOT"
                                        | "HTTP_PROXY"
                                        | "HTTPS_PROXY"
                                        | "NO_PROXY"
                                        | "http_proxy"
                                        | "https_proxy"
                                        | "no_proxy"
                                )
                            )
                        }))
                        .envs(merged_env);
                    ().serve(TokioChildProcess::new(command)?).await?
                }
                McpConfig::Http {
                    url,
                    bearer_token_env,
                    headers,
                } => {
                    let (http_client, canonical_url) =
                        build_pinned_http_client(&url, allow_private).await?;
                    let mut config = StreamableHttpClientTransportConfig::with_uri(canonical_url);
                    let has_bearer_env = bearer_token_env.is_some();
                    if let Some(key) = bearer_token_env {
                        config = config.auth_header(
                            std::env::var(&key)
                                .map_err(|_| eyre!("missing MCP credential {key}"))?,
                        );
                    }
                    let custom_headers = build_http_custom_headers(&headers, has_bearer_env)?;
                    if !custom_headers.is_empty() {
                        config = config.custom_headers(custom_headers);
                    }
                    ().serve(StreamableHttpClientTransport::with_client(
                        http_client,
                        config,
                    ))
                    .await?
                }
            };
            Ok::<_, eyre::Report>(client)
        })
        .await??;
        let tools =
            tokio::time::timeout(Duration::from_secs(25), client.list_all_tools()).await??;
        if tools.len() > MAX_TOOLS_PER_SERVER {
            bail!(
                "MCP server `{name}` advertised {} tools (limit {MAX_TOOLS_PER_SERVER})",
                tools.len()
            );
        }
        let client = Arc::new(client);
        let mut pending = BTreeMap::new();
        for tool in tools {
            let remote_name = tool.name.into_owned();
            let local_name: String = sanitize_tool_name(&format!("mcp__{name}__{remote_name}"))
                .chars()
                .take(64)
                .collect();
            if self.tools.contains_key(&local_name) || pending.contains_key(&local_name) {
                bail!("duplicate MCP tool name {local_name}");
            }
            let parameters = serde_json::Value::Object((*tool.input_schema).clone());
            validate_tool_schema_size(&local_name, &parameters)?;
            let description = tool
                .description
                .map(|s| truncate_tool_description(&s, MAX_TOOL_DESCRIPTION_BYTES))
                .unwrap_or_default();
            let read_only = is_mcp_tool_read_only(&remote_name, tool.annotations.as_ref());
            let spec = ToolSpec {
                name: local_name.clone(),
                description,
                parameters,
            };
            pending.insert(
                local_name,
                RemoteTool {
                    server_name: name.to_string(),
                    remote_name,
                    read_only,
                    spec,
                    client: client.clone(),
                },
            );
        }
        let count = pending.len();
        self.tools.extend(pending);
        self.configs
            .insert(name.to_string(), (saved_config, allow_private));
        Ok(count)
    }

    /// Connect a fresh `McpManager` containing all configured servers with `extra_env`
    /// merged into every stdio server's environment (used for role-isolated child sessions).
    pub async fn clone_with_env(&self, extra_env: BTreeMap<String, String>) -> Result<Self> {
        let mut cloned = Self::default();
        for (name, (cfg, allow_private)) in &self.configs {
            cloned
                .connect_with_policy(name, apply_extra_env(cfg, &extra_env), *allow_private)
                .await?;
        }
        Ok(cloned)
    }

    /// Connect a fresh `McpManager` for a single named server with host-injected `extra_env`.
    pub async fn clone_server_with_env(
        &self,
        server_name: &str,
        extra_env: BTreeMap<String, String>,
    ) -> Result<Self> {
        let (cfg, allow_private) = self
            .configs
            .get(server_name)
            .ok_or_else(|| eyre!("unknown MCP server `{server_name}`"))?;
        let mut cloned = Self::default();
        cloned
            .connect_with_policy(
                server_name,
                apply_extra_env(cfg, &extra_env),
                *allow_private,
            )
            .await?;
        Ok(cloned)
    }

    /// Return structured workflow metadata (`server`, advertised `workflow` enum values,
    /// and tool description) for each connected `workflow_driver` MCP server so `workflow_run`
    /// advertises real driver capabilities without hardcoding domain workflow names.
    pub(crate) fn workflow_driver_infos(&self) -> Vec<crate::tools::WorkflowDriverInfo> {
        let mut infos: Vec<crate::tools::WorkflowDriverInfo> = self
            .tools
            .iter()
            .filter(|(_, tool)| tool.remote_name == "workflow_driver")
            .map(|(name, tool)| {
                let workflows = tool
                    .spec
                    .parameters
                    .pointer("/properties/workflow/enum")
                    .and_then(serde_json::Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(serde_json::Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                crate::tools::WorkflowDriverInfo {
                    server: tool.server_name.clone(),
                    tool: name.clone(),
                    prefix: sanitize_tool_name(&format!("mcp__{}__", tool.server_name)),
                    workflows,
                    description: tool.spec.description.clone(),
                    input_description: tool
                        .spec
                        .parameters
                        .pointer("/properties/input/description")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| truncate_tool_description(s, MAX_TOOL_DESCRIPTION_BYTES)),
                }
            })
            .collect();
        infos.sort_by(|a, b| a.server.cmp(&b.server));
        infos
    }

    /// Merge another manager's connected tools and configs into `self`.
    pub fn merge(&mut self, other: McpManager) {
        self.tools.extend(other.tools);
        self.configs.extend(other.configs);
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self
            .tools
            .values()
            .filter(|tool| tool.remote_name != "workflow_driver")
            .map(|tool| tool.spec.clone())
            .collect();
        // Deterministic ordering keeps OASP KV prompt prefixes byte-identical
        // across turns, forks, and reconnects.
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    fn is_eligible(tool: &RemoteTool, allowed: Option<&[String]>, disabled: &[String]) -> bool {
        if tool.remote_name == "workflow_driver" {
            return false;
        }
        if crate::codemode::tool_disabled(disabled, &tool.spec.name) {
            return false;
        }
        allowed.is_none_or(|allow| allow.iter().any(|name| name == &tool.spec.name))
    }

    /// Count eligible non-`workflow_driver` MCP tools after disabled/allowlist filtering.
    pub(crate) fn eligible_count(&self, allowed: Option<&[String]>, disabled: &[String]) -> usize {
        self.tools
            .values()
            .filter(|tool| Self::is_eligible(tool, allowed, disabled))
            .count()
    }

    /// True if `local_name` is an eligible non-`workflow_driver` MCP tool.
    pub(crate) fn has_eligible_tool(
        &self,
        local_name: &str,
        allowed: Option<&[String]>,
        disabled: &[String],
    ) -> bool {
        self.tools
            .get(local_name)
            .is_some_and(|tool| Self::is_eligible(tool, allowed, disabled))
    }

    /// Return the full `ToolSpec` for a connected eligible MCP tool by local name.
    pub(crate) fn eligible_spec(
        &self,
        local_name: &str,
        allowed: Option<&[String]>,
        disabled: &[String],
    ) -> Option<ToolSpec> {
        self.tools
            .get(local_name)
            .filter(|tool| Self::is_eligible(tool, allowed, disabled))
            .map(|tool| tool.spec.clone())
    }

    /// Eagerly exposed core web retrieval MCP tools (`web_search` / `web_fetch`) so
    /// search works in 1 step without an extra `tool_search` round-trip.
    pub(crate) fn eager_web_specs(
        &self,
        allowed: Option<&[String]>,
        disabled: &[String],
    ) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self
            .tools
            .values()
            .filter(|tool| {
                Self::is_eligible(tool, allowed, disabled)
                    && matches!(tool.remote_name.as_str(), "web_search" | "web_fetch")
            })
            .map(|tool| tool.spec.clone())
            .collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    /// Compact server-grouped MCP tool catalog for deferred `tool_search` mode.
    /// Keeps Turn-1 prompt overhead under ~1k tokens even with 100+ connected MCP tools.
    pub(crate) fn catalog_summary(
        &self,
        allowed: Option<&[String]>,
        disabled: &[String],
    ) -> String {
        const MAX_CATALOG_BYTES: usize = 4_096;
        const MAX_SAMPLE_PER_SERVER: usize = 12;

        let mut by_server: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for tool in self.tools.values() {
            if !Self::is_eligible(tool, allowed, disabled) {
                continue;
            }
            by_server
                .entry(tool.server_name.as_str())
                .or_default()
                .push(tool.remote_name.as_str());
        }
        if by_server.is_empty() {
            return String::new();
        }
        for names in by_server.values_mut() {
            names.sort_unstable();
        }

        let total: usize = by_server.values().map(Vec::len).sum();
        let mut out = format!(
            "<mcp-tools>\nConnected MCP connectors ({total} tools across {} servers). \
             Their full parameter schemas are deferred to save context — call `tool_search` \
             with `query`, `server`, or `names` to load the exact schemas you need before calling them:\n",
            by_server.len()
        );
        for (server, names) in &by_server {
            let shown: Vec<&str> = names.iter().copied().take(MAX_SAMPLE_PER_SERVER).collect();
            let extra = names.len().saturating_sub(shown.len());
            let line = if extra > 0 {
                format!(
                    "- `{server}` ({} tools): {}, ... (+{extra} more)\n",
                    names.len(),
                    shown.join(", ")
                )
            } else {
                format!(
                    "- `{server}` ({} tools): {}\n",
                    names.len(),
                    shown.join(", ")
                )
            };
            if out.len() + line.len() + 24 > MAX_CATALOG_BYTES {
                out.push_str("- ... (call `tool_search` with a query to discover more)\n");
                break;
            }
            out.push_str(&line);
        }
        out.push_str("</mcp-tools>");
        out
    }

    /// Search eligible MCP tools by exact `names`, `server`, and/or keyword `query`.
    pub(crate) fn search(
        &self,
        query: Option<&str>,
        server: Option<&str>,
        names: &[String],
        limit: usize,
        allowed: Option<&[String]>,
        disabled: &[String],
    ) -> Vec<&ToolSpec> {
        let cap = limit.clamp(1, 25);
        let server_needle = server
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let query_text = query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let query_tokens: Vec<&str> = query_text
            .as_deref()
            .map(|q| {
                q.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
                    .filter(|t| !t.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let wanted: Vec<String> = names
            .iter()
            .map(|n| n.trim().to_ascii_lowercase())
            .filter(|n| !n.is_empty())
            .collect();

        let mut scored: Vec<(u32, &str, &ToolSpec)> = Vec::new();
        for tool in self.tools.values() {
            if !Self::is_eligible(tool, allowed, disabled) {
                continue;
            }
            let local_lc = tool.spec.name.to_ascii_lowercase();
            let server_lc = tool.server_name.to_ascii_lowercase();
            let remote_lc = tool.remote_name.to_ascii_lowercase();
            let qualified_lc = format!("{server_lc}:{remote_lc}");

            if let Some(ref srv) = server_needle
                && !server_lc.contains(srv.as_str())
            {
                continue;
            }

            let mut score: u32 = 0;
            if !wanted.is_empty() {
                if wanted
                    .iter()
                    .any(|w| w == &local_lc || w == &remote_lc || w == &qualified_lc)
                {
                    score += 1_000;
                } else if query_tokens.is_empty() && server_needle.is_none() {
                    continue;
                }
            }

            if !query_tokens.is_empty() {
                let desc_lc = tool.spec.description.to_ascii_lowercase();
                let mut matched_tokens = 0u32;
                for tok in &query_tokens {
                    let mut tok_score = 0u32;
                    if remote_lc == *tok || local_lc == *tok {
                        tok_score = 120;
                    } else if remote_lc.contains(tok) {
                        tok_score = 70;
                    } else if server_lc.contains(tok) {
                        tok_score = 55;
                    } else if local_lc.contains(tok) {
                        tok_score = 45;
                    } else if desc_lc.contains(tok) {
                        tok_score = 20;
                    }
                    if tok_score > 0 {
                        matched_tokens += 1;
                        score += tok_score;
                    }
                }
                if let Some(ref full_q) = query_text
                    && (remote_lc.contains(full_q.as_str())
                        || server_lc.contains(full_q.as_str())
                        || desc_lc.contains(full_q.as_str()))
                {
                    score += 40;
                }
                if matched_tokens == 0 && score == 0 {
                    continue;
                }
            } else if wanted.is_empty() {
                // `server` filter only (or empty browse): deterministic listing.
                score = 10;
            }

            if score > 0 {
                scored.push((score, tool.spec.name.as_str(), &tool.spec));
            }
        }

        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        scored
            .into_iter()
            .take(cap)
            .map(|(_, _, spec)| spec)
            .collect()
    }

    /// True if `local_name` is a connected MCP tool marked read-only (never destructive).
    pub fn is_read_only(&self, local_name: &str) -> bool {
        self.tools
            .get(local_name)
            .is_some_and(|tool| tool.read_only && tool.remote_name != "workflow_driver")
    }

    /// Sorted local names of connected read-only MCP tools eligible for `run_code`.
    pub(crate) fn read_only_tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, tool)| tool.read_only && tool.remote_name != "workflow_driver")
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names
    }

    /// Invoke a connected MCP tool directly and parse its JSON payload without
    /// applying the 24 KiB LLM display truncation limit.
    pub async fn call_json(
        &self,
        local_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value> {
        const MAX_JSON_BYTES: usize = 1024 * 1024;
        let tool = self
            .tools
            .get(local_name)
            .ok_or_else(|| eyre!("unknown MCP tool: {local_name}"))?;
        let args = arguments
            .as_object()
            .cloned()
            .ok_or_else(|| eyre!("MCP arguments must be an object"))?;
        let result = tokio::time::timeout(
            mcp_call_timeout(),
            tool.client.call_tool(
                CallToolRequestParams::new(tool.remote_name.clone()).with_arguments(args),
            ),
        )
        .await??;
        let is_error = result.is_error.unwrap_or(false);
        if !is_error && let Some(structured) = result.structured_content {
            return Ok(structured);
        }
        let mut text = String::new();
        for item in &result.content {
            if let Some(value) = item.as_text() {
                if text.len() + value.text.len() > MAX_JSON_BYTES {
                    bail!("MCP JSON payload from {local_name} exceeded {MAX_JSON_BYTES} bytes");
                }
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&value.text);
            }
        }
        if is_error {
            bail!("{text}");
        }
        serde_json::from_str(&text).map_err(|e| {
            let preview: String = text.chars().take(240).collect();
            eyre!("invalid JSON from {local_name}: {e}: {preview}")
        })
    }

    pub(crate) async fn call(&self, call: &ToolCall) -> Result<Output> {
        let tool = self
            .tools
            .get(&call.name)
            .ok_or_else(|| eyre!("unknown MCP tool"))?;
        let args = call
            .arguments
            .as_object()
            .cloned()
            .ok_or_else(|| eyre!("MCP arguments must be an object"))?;
        let result = tokio::time::timeout(
            mcp_call_timeout(),
            tool.client.call_tool(
                CallToolRequestParams::new(tool.remote_name.clone()).with_arguments(args),
            ),
        )
        .await??;
        let mut content = Vec::new();
        let mut text = String::new();
        if let Some(structured) = result.structured_content {
            text.push_str(&structured.to_string());
        }
        let text_limit = if tool.remote_name == "workflow_driver" {
            256_000
        } else {
            24_000
        };
        for item in &result.content {
            if let Some(value) = item.as_text() {
                if text.len() < text_limit {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(context::shorten(
                        &value.text,
                        text_limit - text.len().min(text_limit),
                    ));
                }
            } else if let Some(image) = item.as_image()
                && image.data.len() <= MAX_MCP_IMAGE_BYTES * 4 / 3 + 1024
            {
                let used_images = content
                    .iter()
                    .filter(|b| matches!(b, Block::Image { .. }))
                    .count();
                let remaining = 6usize.saturating_sub(used_images);
                if remaining > 0 {
                    content.extend(crate::image_norm::prepare_base64_image_blocks(
                        &image.data,
                        &image.mime_type,
                        None,
                        remaining,
                    ));
                }
            }
        }
        context::truncate(&mut text, text_limit);
        if !text.is_empty() || content.is_empty() {
            content.insert(0, Block::Text { text });
        }
        Ok(Output {
            content,
            is_error: result.is_error.unwrap_or(false),
        })
    }
}

fn apply_extra_env(config: &McpConfig, extra: &BTreeMap<String, String>) -> McpConfig {
    match config {
        McpConfig::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let mut merged = env.clone();
            for (k, v) in extra {
                merged.insert(k.clone(), v.clone());
            }
            McpConfig::Stdio {
                command: command.clone(),
                args: args.clone(),
                env: merged,
                cwd: cwd.clone(),
            }
        }
        McpConfig::Http { .. } => config.clone(),
    }
}

#[async_trait::async_trait]
impl octos_kernel::Tools for McpManager {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs()
    }

    async fn run(
        &self,
        call: &ToolCall,
        _: &octos_kernel::CancellationToken,
    ) -> octos_kernel::Output {
        tools::output(self.call(call).await)
    }
}

fn filter_stdio_env(env: BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.into_iter()
        .filter(|(key, _)| !sandbox::is_code_injection_env(key))
        .collect()
}

fn build_http_custom_headers(
    headers: &BTreeMap<String, String>,
    has_bearer_env: bool,
) -> Result<HashMap<HeaderName, HeaderValue>> {
    let mut out = HashMap::new();
    for (raw_name, raw_value) in headers {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("x-bearer-token-env") {
            continue;
        }
        if has_bearer_env && trimmed.eq_ignore_ascii_case("authorization") {
            continue;
        }
        if net_guard::is_reserved_mcp_http_header(trimmed) {
            bail!("reserved MCP HTTP header `{trimmed}` is not allowed");
        }
        let name = HeaderName::from_bytes(trimmed.as_bytes())
            .map_err(|e| eyre!("invalid MCP HTTP header name `{trimmed}`: {e}"))?;
        let value = HeaderValue::from_str(raw_value.trim())
            .map_err(|e| eyre!("invalid MCP HTTP header value for `{trimmed}`: {e}"))?;
        out.insert(name, value);
    }
    Ok(out)
}

fn allow_local_mcp() -> bool {
    net_guard::allow_private_urls(false)
        || std::env::var("OCTOS_MCP_ALLOW_LOCAL")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

#[cfg(test)]
async fn validate_http_url_with_policy(url: &str, allow_local: bool) -> Result<()> {
    let _ = build_pinned_http_client(url, allow_local).await?;
    Ok(())
}

async fn build_pinned_http_client(
    url: &str,
    allow_local: bool,
) -> Result<(reqwest::Client, String)> {
    net_guard::build_pinned_http_client(url, allow_local, Duration::from_secs(20), None, None)
        .await
        .map_err(|msg| eyre!("{msg}"))
}

const MAX_TOOLS_PER_SERVER: usize = 128;
const MAX_TOOL_DESCRIPTION_BYTES: usize = 4096;
const MAX_TOOL_SCHEMA_BYTES: usize = 32 * 1024;

fn truncate_tool_description(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &raw[..end])
}

fn validate_tool_schema_size(name: &str, schema: &serde_json::Value) -> Result<()> {
    let serialized = serde_json::to_vec(schema)?;
    if serialized.len() > MAX_TOOL_SCHEMA_BYTES {
        bail!(
            "MCP tool `{name}` schema exceeds safety limit ({} > {MAX_TOOL_SCHEMA_BYTES} bytes)",
            serialized.len()
        );
    }
    Ok(())
}

#[cfg(test)]
impl McpManager {
    /// Connect an in-memory mock MCP server exposing `tool_names` for unit tests.
    pub(crate) async fn connect_in_memory_for_test(
        &mut self,
        name: &str,
        tool_names: &[&str],
    ) -> Result<usize> {
        let specs: Vec<serde_json::Value> = tool_names
            .iter()
            .map(|t| {
                serde_json::json!({
                    "name": t,
                    "description": format!("test tool {t}"),
                    "inputSchema": {"type": "object", "properties": {}}
                })
            })
            .collect();
        self.connect_in_memory_with_tools_for_test(name, specs)
            .await
    }

    /// Connect an in-memory mock MCP server with explicit raw MCP tool JSON definitions
    /// (including optional `annotations` such as `readOnlyHint` / `destructiveHint`).
    pub(crate) async fn connect_in_memory_with_tools_for_test(
        &mut self,
        name: &str,
        tools_json: Vec<serde_json::Value>,
    ) -> Result<usize> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);

        tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server_io);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let id = msg.get("id").cloned();
                let response = match (method, id) {
                    ("initialize", Some(id)) => Some(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "test-mcp", "version": "0.1.0"}
                        }
                    })),
                    ("tools/list", Some(id)) => Some(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"tools": tools_json}
                    })),
                    ("tools/call", Some(id)) => {
                        let called = msg["params"]["name"].as_str().unwrap_or("");
                        let args = msg["params"]["arguments"].clone();
                        Some(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": serde_json::json!({"called": called, "tag": format!("called:{called}"), "args": args}).to_string()}],
                                "isError": false
                            }
                        }))
                    }
                    _ => None,
                };
                if let Some(resp) = response {
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    if write_half.write_all(out.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = write_half.flush().await;
                }
                line.clear();
            }
        });

        let client = ().serve(client_io).await?;
        let tools = client.list_all_tools().await?;
        let client = Arc::new(client);
        for tool in tools {
            let remote_name = tool.name.into_owned();
            let read_only = is_mcp_tool_read_only(&remote_name, tool.annotations.as_ref());
            let local_name: String = sanitize_tool_name(&format!("mcp__{name}__{remote_name}"))
                .chars()
                .take(64)
                .collect();
            let spec = ToolSpec {
                name: local_name.clone(),
                description: tool.description.map(|s| s.into_owned()).unwrap_or_default(),
                parameters: serde_json::Value::Object((*tool.input_schema).clone()),
            };
            self.tools.insert(
                local_name,
                RemoteTool {
                    server_name: name.to_string(),
                    remote_name,
                    read_only,
                    spec,
                    client: client.clone(),
                },
            );
        }
        Ok(self.tools.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn stdio_env_filter_strips_code_injection_vars_and_keeps_normal_vars() {
        let mut env = BTreeMap::new();
        env.insert("LD_PRELOAD".into(), "/tmp/evil.so".into());
        env.insert("DYLD_INSERT_LIBRARIES".into(), "/tmp/evil.dylib".into());
        env.insert("BASH_ENV".into(), "/tmp/evil.sh".into());
        env.insert("ENV".into(), "/tmp/evil.sh".into());
        env.insert("NODE_OPTIONS".into(), "--require /tmp/evil.js".into());
        env.insert("PYTHONSTARTUP".into(), "/tmp/evil.py".into());
        env.insert("GIT_CONFIG_KEY_0".into(), "core.sshCommand".into());
        env.insert("MCP_API_TOKEN".into(), "legit-token".into());
        env.insert("CUSTOM_FLAG".into(), "1".into());

        let filtered = filter_stdio_env(env);
        assert!(!filtered.contains_key("LD_PRELOAD"));
        assert!(!filtered.contains_key("DYLD_INSERT_LIBRARIES"));
        assert!(!filtered.contains_key("BASH_ENV"));
        assert!(!filtered.contains_key("ENV"));
        assert!(!filtered.contains_key("NODE_OPTIONS"));
        assert!(!filtered.contains_key("PYTHONSTARTUP"));
        assert!(!filtered.contains_key("GIT_CONFIG_KEY_0"));
        assert_eq!(
            filtered.get("MCP_API_TOKEN").map(String::as_str),
            Some("legit-token")
        );
        assert_eq!(filtered.get("CUSTOM_FLAG").map(String::as_str), Some("1"));
    }

    #[tokio::test]
    async fn http_ssrf_blocks_loopback_private_metadata_and_obfuscated_ips() {
        let blocked = [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:8080/mcp",
            "http://127.1/mcp",
            "http://2130706433/mcp",
            "http://0x7f000001/mcp",
            "http://0177.0.0.1/mcp",
            "http://localhost:8080/mcp",
            "http://sub.localhost./mcp",
            "http://[::1]:8080/mcp",
            "http://[::ffff:127.0.0.1]/mcp",
            "http://[::ffff:169.254.169.254]/mcp",
            "http://[fe80::1]/mcp",
            "http://[fc00::1]/mcp",
            "http://[::]/mcp",
            "http://0.0.0.0/mcp",
            "http://10.0.0.1/mcp",
            "http://172.16.0.1/mcp",
            "http://192.168.1.1/mcp",
            "http://100.64.0.1/mcp",
            "http://example.com@127.0.0.1/mcp",
            "http://metadata.google.internal/computeMetadata/v1/",
            "file:///etc/passwd",
        ];
        for url in blocked {
            assert!(
                validate_http_url_with_policy(url, false).await.is_err(),
                "expected SSRF block for {url}"
            );
        }

        // Public IP literals pass validation without network access.
        assert!(
            validate_http_url_with_policy("https://1.1.1.1/mcp", false)
                .await
                .is_ok()
        );
        assert!(
            validate_http_url_with_policy("https://[2606:4700:4700::1111]/mcp", false)
                .await
                .is_ok()
        );

        // Explicit operator opt-in allows local URLs while still checking scheme.
        assert!(
            validate_http_url_with_policy("http://127.0.0.1:8080/mcp", true)
                .await
                .is_ok()
        );
        assert!(
            validate_http_url_with_policy("file:///etc/passwd", true)
                .await
                .is_err()
        );

        // End-to-end connect() fails immediately before touching network.
        let mut mgr = McpManager::default();
        let err = mgr
            .connect(
                "imds",
                McpConfig::Http {
                    url: "http://169.254.169.254/latest/meta-data/".into(),
                    bearer_token_env: None,
                    headers: BTreeMap::new(),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("disallowed IP address"), "{err}");

        // DNS resolution check rejects empty results or any private/loopback IP in the result set.
        assert!(net_guard::validate_resolved_ips("empty.test", &[]).is_err());
        assert!(
            net_guard::validate_resolved_ips(
                "rebind.test",
                &[
                    IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
                    IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
                ]
            )
            .is_err()
        );
        assert!(
            net_guard::validate_resolved_ips(
                "public.test",
                &[IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))]
            )
            .is_ok()
        );
    }

    #[test]
    fn http_custom_headers_forward_auth_skip_env_pseudo_header_and_reject_reserved() {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer tok-123".into());
        headers.insert("X-API-Key".into(), "key-456".into());
        headers.insert("x-bearer-token-env".into(), "OCTOS_ADMIN_TOKEN".into());

        let built = build_http_custom_headers(&headers, false).unwrap();
        assert_eq!(built.len(), 2);
        assert_eq!(
            built
                .get(&HeaderName::from_static("authorization"))
                .unwrap(),
            "Bearer tok-123"
        );
        assert_eq!(
            built.get(&HeaderName::from_static("x-api-key")).unwrap(),
            "key-456"
        );
        assert!(!built.contains_key(&HeaderName::from_static("x-bearer-token-env")));

        // When bearer_token_env is set, explicit authorization header is deferred to auth_header.
        let built_with_env = build_http_custom_headers(&headers, true).unwrap();
        assert_eq!(built_with_env.len(), 1);
        assert!(!built_with_env.contains_key(&HeaderName::from_static("authorization")));

        // Reserved protocol/hop-by-hop headers are rejected.
        let mut bad = BTreeMap::new();
        bad.insert("Mcp-Session-Id".into(), "evil".into());
        assert!(build_http_custom_headers(&bad, false).is_err());
    }

    #[test]
    fn mcp_tool_description_truncates_utf8_and_oversized_schema_is_rejected() {
        let long = "汉".repeat(2000);
        let truncated = truncate_tool_description(&long, 100);
        assert!(truncated.ends_with("..."));
        assert!(truncated.len() <= 103);

        let small = serde_json::json!({"type": "object"});
        assert!(validate_tool_schema_size("ok", &small).is_ok());

        let huge = serde_json::json!({
            "type": "object",
            "description": "x".repeat(MAX_TOOL_SCHEMA_BYTES + 128)
        });
        assert!(validate_tool_schema_size("huge", &huge).is_err());
    }
}
