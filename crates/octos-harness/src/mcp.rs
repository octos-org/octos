use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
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

use crate::{context, sandbox, tools, tools::Output};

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
    configs: BTreeMap<String, McpConfig>,
}

struct RemoteTool {
    server_name: String,
    remote_name: String,
    spec: ToolSpec,
    client: Arc<RunningService<RoleClient, ()>>,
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
        let client = tokio::time::timeout(Duration::from_secs(25), async {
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
                    let http_client = build_pinned_http_client(&url, allow_private).await?;
                    let mut config = StreamableHttpClientTransportConfig::with_uri(url);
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
                    spec,
                    client: client.clone(),
                },
            );
        }
        let count = pending.len();
        self.tools.extend(pending);
        self.configs.insert(name.to_string(), saved_config);
        Ok(count)
    }

    /// Connect a fresh `McpManager` containing all configured servers with `extra_env`
    /// merged into every stdio server's environment (used for role-isolated child sessions).
    pub async fn clone_with_env(&self, extra_env: BTreeMap<String, String>) -> Result<Self> {
        let mut cloned = Self::default();
        for (name, cfg) in &self.configs {
            cloned
                .connect(name, apply_extra_env(cfg, &extra_env))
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
        let cfg = self
            .configs
            .get(server_name)
            .ok_or_else(|| eyre!("unknown MCP server `{server_name}`"))?;
        let mut cloned = Self::default();
        cloned
            .connect(server_name, apply_extra_env(cfg, &extra_env))
            .await?;
        Ok(cloned)
    }

    /// Return `(server_name, local_driver_tool_name, tool_prefix)` for every connected server
    /// that exposes the generic `workflow_driver` MCP tool.
    pub(crate) fn workflow_drivers(&self) -> Vec<(String, String, String)> {
        self.tools
            .iter()
            .filter(|(_, tool)| tool.remote_name == "workflow_driver")
            .map(|(local_name, tool)| {
                let prefix = sanitize_tool_name(&format!("mcp__{}__", tool.server_name));
                (tool.server_name.clone(), local_name.clone(), prefix)
            })
            .collect()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .filter(|tool| tool.remote_name != "workflow_driver")
            .map(|tool| tool.spec.clone())
            .collect()
    }

    /// Invoke a connected MCP tool directly and parse its first text payload as JSON.
    pub(crate) async fn call_json(
        &self,
        local_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let call = ToolCall {
            id: "internal".into(),
            name: local_name.into(),
            arguments,
            signature: None,
            invalid_arguments: false,
        };
        let out = self.call(&call).await?;
        let text = out
            .content
            .iter()
            .find_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or("");
        if out.is_error {
            bail!("{text}");
        }
        serde_json::from_str(text).map_err(|e| eyre!("invalid JSON from {local_name}: {e}: {text}"))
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
                && content.len() < 4
                && image.data.len() <= MAX_MCP_IMAGE_BYTES * 4 / 3 + 1024
            {
                content.push(Block::Image {
                    media_type: image.mime_type.clone(),
                    data: image.data.clone(),
                });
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
        if matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "accept"
                | "host"
                | "content-length"
                | "transfer-encoding"
                | "mcp-session-id"
                | "last-event-id"
        ) {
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
    let truthy = |key: &str| {
        std::env::var(key)
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    };
    truthy("OCTOS_MCP_ALLOW_LOCAL") || truthy("OCTOS_ALLOW_PRIVATE_URLS")
}

#[cfg(test)]
async fn validate_http_url_with_policy(url: &str, allow_local: bool) -> Result<()> {
    let _ = build_pinned_http_client(url, allow_local).await?;
    Ok(())
}

async fn build_pinned_http_client(url: &str, allow_local: bool) -> Result<reqwest::Client> {
    let (host, port) = parse_http_host_port(url)?;
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none());

    if allow_local {
        return builder
            .build()
            .map_err(|e| eyre!("failed to build MCP HTTP client: {e}"));
    }

    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() {
        bail!("MCP URL is missing a host");
    }
    if normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
        || normalized == "metadata"
        || normalized == "metadata.google.internal"
        || normalized == "metadata.goog"
    {
        bail!(
            "MCP URL host {host} targets a local or metadata endpoint (set OCTOS_ALLOW_PRIVATE_URLS=1 to allow)"
        );
    }

    if let Ok(ip) = normalized.parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            bail!(
                "MCP URL targets disallowed IP address {ip} (set OCTOS_ALLOW_PRIVATE_URLS=1 to allow)"
            );
        }
        return builder
            .build()
            .map_err(|e| eyre!("failed to build MCP HTTP client: {e}"));
    }
    if let Some(v4) = parse_ipv4_literal(&normalized) {
        let ip = IpAddr::V4(v4);
        if is_blocked_ip(ip) {
            bail!(
                "MCP URL targets disallowed IP address {ip} (set OCTOS_ALLOW_PRIVATE_URLS=1 to allow)"
            );
        }
        return builder
            .build()
            .map_err(|e| eyre!("failed to build MCP HTTP client: {e}"));
    }

    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((normalized.as_str(), port))
        .await
        .map_err(|error| eyre!("failed to resolve MCP host {host}: {error}"))?
        .collect();
    let ips: Vec<IpAddr> = addrs.iter().map(std::net::SocketAddr::ip).collect();
    validate_resolved_ips(&host, &ips)?;
    builder = builder.resolve_to_addrs(&normalized, &addrs);
    builder
        .build()
        .map_err(|e| eyre!("failed to build MCP HTTP client: {e}"))
}

fn validate_resolved_ips(host: &str, ips: &[IpAddr]) -> Result<()> {
    if ips.is_empty() {
        bail!("MCP host {host} resolved to no addresses");
    }
    for &ip in ips {
        if is_blocked_ip(ip) {
            bail!(
                "MCP URL host {host} resolves to disallowed address {ip} (set OCTOS_MCP_ALLOW_LOCAL=1 to allow)"
            );
        }
    }
    Ok(())
}

fn parse_http_host_port(url: &str) -> Result<(String, u16)> {
    if url
        .chars()
        .any(|c| c.is_control() || c.is_ascii_whitespace() || c == '\\')
    {
        bail!("MCP URL contains invalid characters");
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        bail!("MCP URL must use HTTP or HTTPS");
    };
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else if scheme.eq_ignore_ascii_case("http") {
        80
    } else {
        bail!("MCP URL must use HTTP or HTTPS");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        bail!("MCP URL is missing a host");
    }
    let host_port = match authority.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => authority,
    };
    if host_port.is_empty() {
        bail!("MCP URL is missing a host");
    }

    let (host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((v6_raw, tail)) = after_open.split_once(']') else {
            bail!("MCP URL has an unclosed IPv6 literal");
        };
        if v6_raw.parse::<Ipv6Addr>().is_err() {
            bail!("MCP URL has an invalid IPv6 host");
        }
        let port = parse_optional_port(tail, default_port)?;
        (v6_raw.to_string(), port)
    } else if let Some((h, port_tail)) = host_port.split_once(':') {
        if port_tail.contains(':') {
            bail!("MCP URL has an invalid host");
        }
        let port = parse_optional_port(&format!(":{port_tail}"), default_port)?;
        (h.to_string(), port)
    } else {
        (host_port.to_string(), default_port)
    };

    if host.is_empty() || host.contains('%') {
        bail!("MCP URL has an invalid host");
    }
    Ok((host, port))
}

fn parse_optional_port(tail: &str, default_port: u16) -> Result<u16> {
    if tail.is_empty() {
        return Ok(default_port);
    }
    let Some(port_str) = tail.strip_prefix(':') else {
        bail!("MCP URL has an invalid port");
    };
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        bail!("MCP URL has an invalid port");
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| eyre!("MCP URL has an invalid port"))?;
    if port == 0 {
        bail!("MCP URL port must be non-zero");
    }
    Ok(port)
}

/// Parse standard and non-standard numeric IPv4 forms (`127.1`, `0x7f000001`,
/// `2130706433`, `0177.0.0.1`) that WHATWG URL parsers accept as IPv4 literals.
fn parse_ipv4_literal(host: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let mut nums = Vec::with_capacity(parts.len());
    for part in parts {
        let val = if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            if hex.is_empty() {
                return None;
            }
            u64::from_str_radix(hex, 16).ok()?
        } else if part.len() > 1 && part.starts_with('0') {
            u64::from_str_radix(part, 8).ok()?
        } else {
            part.parse::<u64>().ok()?
        };
        nums.push(val);
    }
    let last = *nums.last()?;
    for &n in &nums[..nums.len() - 1] {
        if n > 0xff {
            return None;
        }
    }
    let addr: u32 = match nums.as_slice() {
        [a] if last <= u32::MAX as u64 => *a as u32,
        [a, b] if last <= 0x00ff_ffff => ((*a as u32) << 24) | (*b as u32),
        [a, b, c] if last <= 0xffff => ((*a as u32) << 24) | ((*b as u32) << 16) | (*c as u32),
        [a, b, c, d] if last <= 0xff => {
            ((*a as u32) << 24) | ((*b as u32) << 16) | ((*c as u32) << 8) | (*d as u32)
        }
        _ => return None,
    };
    Some(Ipv4Addr::from(addr))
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

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0 // 0.0.0.0/8 ("this network")
                || (a == 100 && (b & 0b1100_0000) == 64) // 100.64.0.0/10 (CGNAT)
                || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmark
                || a >= 240 // 240.0.0.0/4 reserved
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(v4));
            }
            if let Some(v4) = v6.to_ipv4() {
                return is_blocked_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            // NAT64 well-known prefix 64:ff9b::/96
            if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0] {
                let embedded = Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    seg[6] as u8,
                    (seg[7] >> 8) as u8,
                    seg[7] as u8,
                );
                return is_blocked_ip(IpAddr::V4(embedded));
            }
            (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 (unique local)
                || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 (link-local)
                || (seg[0] & 0xffc0) == 0xfec0 // fec0::/10 (site-local)
        }
    }
}

#[cfg(test)]
impl McpManager {
    /// Connect an in-memory mock MCP server exposing `tool_names` for unit tests.
    pub(crate) async fn connect_in_memory_for_test(
        &mut self,
        name: &str,
        tool_names: &[&str],
    ) -> Result<usize> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let tools_json: Vec<serde_json::Value> = tool_names
            .iter()
            .map(|t| {
                serde_json::json!({
                    "name": t,
                    "description": format!("test tool {t}"),
                    "inputSchema": {"type": "object", "properties": {}}
                })
            })
            .collect();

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
                        Some(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": format!("called:{called}")}],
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
            let local_name = format!("mcp__{name}__{remote_name}");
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
        assert!(validate_resolved_ips("empty.test", &[]).is_err());
        assert!(
            validate_resolved_ips(
                "rebind.test",
                &[
                    IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
                    IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
                ]
            )
            .is_err()
        );
        assert!(
            validate_resolved_ips("public.test", &[IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))]).is_ok()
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
