//! External MCP connector manager (stdio + HTTP JSON-RPC probe) and OASP/HTTP SSRF wrappers.
//!
//! All core IP/hostname/DNS-pinning SSRF checks live in [`octos_harness::net_guard`]; local
//! `SKILL.md` discovery and installation live in [`crate::skills`].

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use octos_store::{Store, mask_secret};
use octos_ui_protocol::{
    McpConnectorConfig, McpConnectorStatus, McpConnectorTestResult, McpToolInfo, McpTransport,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::RwLock;

pub use octos_harness::net_guard::{
    allow_private_urls, is_disallowed_ip, read_bounded_response_bytes, validate_http_url_static,
    validate_url_host_static,
};

pub use crate::skills::{
    infer_skill_name, install_skill, install_skill_bundle, list_local_skills, remove_skill,
    validate_skill_name,
};

fn is_allowed_oasp_wss_host(domain: &str) -> bool {
    let Ok(raw) = std::env::var("OCTOS_OASP_ALLOWED_HOSTS") else {
        return false;
    };
    let needle = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    raw.split(',').any(|entry| {
        let candidate = entry.trim().trim_end_matches('.').to_ascii_lowercase();
        !candidate.is_empty() && candidate == needle
    })
}

/// Synchronously validate an LLM provider `base_url` against disallowed schemes (including
/// `unix://` / raw socket paths when `!allow_private`) and private/local literal hosts.
pub fn validate_llm_base_url_static(
    provider: &str,
    raw_url: &str,
    allow_private: bool,
) -> Result<(), String> {
    let trimmed = raw_url.trim();
    if matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "oasp" | "gaac-oasp" | "gaac_oasp"
    ) {
        if allow_private {
            if trimmed.is_empty() {
                return Err("OASP base_url must not be empty".into());
            }
            return Ok(());
        }
        let ws_url = octos_llm::oasp::normalize_ws_url(trimmed).map_err(|_| {
            "OASP unix sockets and non-HTTP/WS URLs require solo mode or OCTOS_ALLOW_PRIVATE_URLS=1"
                .to_string()
        })?;
        validate_url_host_static(&ws_url, false)?;
        if ws_url.scheme() == "wss"
            && let Some(url::Host::Domain(domain)) = ws_url.host()
            && !is_allowed_oasp_wss_host(domain)
        {
            return Err(
                "OASP wss:// domain endpoints require solo mode, OCTOS_ALLOW_PRIVATE_URLS=1, or OCTOS_OASP_ALLOWED_HOSTS"
                    .into(),
            );
        }
        return Ok(());
    }
    let _ = validate_http_url_static(trimmed, allow_private)?;
    Ok(())
}

/// Validate an OASP endpoint at connection time (rejecting `unix://` and private DNS resolutions
/// when `!allow_private`). Returns the safe URL to dial:
/// - Plaintext `ws://` domains are resolved once, verified public, and IP-pinned so `oasp-sdk`
///   cannot perform a second rebinding DNS lookup.
/// - `wss://` domain endpoints fail closed when `!allow_private` unless explicitly listed in
///   `OCTOS_OASP_ALLOWED_HOSTS` (because `oasp-sdk` does not yet expose a DNS-pinned TLS dialer).
pub async fn validate_oasp_endpoint(raw_url: &str, allow_private: bool) -> Result<String, String> {
    if allow_private {
        return Ok(raw_url.trim().to_string());
    }
    let mut ws_url = octos_llm::oasp::normalize_ws_url(raw_url.trim()).map_err(|_| {
        "OASP unix sockets and non-HTTP/WS URLs require solo mode or OCTOS_ALLOW_PRIVATE_URLS=1"
            .to_string()
    })?;
    validate_url_host_static(&ws_url, false)?;
    if let Some(url::Host::Domain(domain)) = ws_url.host().map(|h| h.to_owned()) {
        if ws_url.scheme() == "wss" && !is_allowed_oasp_wss_host(&domain) {
            return Err(
                "OASP wss:// domain endpoints require solo mode, OCTOS_ALLOW_PRIVATE_URLS=1, or OCTOS_OASP_ALLOWED_HOSTS"
                    .into(),
            );
        }
        let port = ws_url.port_or_known_default().unwrap_or(80);
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((domain.as_str(), port))
            .await
            .map_err(|e| format!("failed to resolve host `{domain}`: {e}"))?
            .collect();
        let ips: Vec<IpAddr> = addrs.iter().map(SocketAddr::ip).collect();
        octos_harness::net_guard::validate_resolved_ips(&domain, &ips)?;
        if ws_url.scheme() == "ws" {
            let pinned_ip = addrs[0].ip();
            let host_lit = match pinned_ip {
                IpAddr::V4(v4) => v4.to_string(),
                IpAddr::V6(v6) => format!("[{v6}]"),
            };
            ws_url
                .set_host(Some(&host_lit))
                .map_err(|e| format!("failed to pin OASP host `{domain}`: {e}"))?;
        }
    }
    Ok(ws_url.into())
}

pub(crate) const MAX_PROBE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MCP_CACHE_ENTRIES: usize = 256;
const MAX_MCP_PROBE_TOOLS: usize = 128;
const MAX_MCP_PROBE_DESC_BYTES: usize = 4096;
const MAX_MCP_PROBE_SCHEMA_BYTES: usize = 32 * 1024;
const MAX_STDIO_PROBE_LINE_BYTES: usize = 1024 * 1024;

/// Validate an outbound LLM HTTP(S) URL (including DNS resolution when `!allow_private`) and
/// return a streaming-capable `reqwest::Client` with redirects disabled and resolved IPs pinned.
pub async fn build_safe_llm_http_client(
    raw_url: &str,
    allow_private: bool,
) -> Result<reqwest::Client, String> {
    let (client, _) = octos_harness::net_guard::build_pinned_http_client(
        raw_url,
        allow_private,
        Duration::from_secs(20),
        Some(Duration::from_secs(300)),
        None,
    )
    .await?;
    Ok(client)
}

/// Validate an outbound HTTP(S) URL (including DNS resolution when `!allow_private`) and return a
/// `reqwest::Client` with redirects disabled and resolved addresses pinned.
pub async fn build_safe_http_client(
    raw_url: &str,
    allow_private: bool,
    timeout: Duration,
) -> Result<reqwest::Client, String> {
    let (client, _) = octos_harness::net_guard::build_pinned_http_client(
        raw_url,
        allow_private,
        timeout,
        None,
        Some(timeout),
    )
    .await?;
    Ok(client)
}

fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie" | "x-api-key" | "api-key"
    ) || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("key")
        || lower.contains("auth")
        || lower.contains("password")
        || lower.contains("credential")
        || lower.contains("bearer")
}

/// Mask `env` values and sensitive HTTP `headers` before returning an MCP connector to clients.
pub fn redact_connector_secrets(connector: &McpConnectorConfig) -> McpConnectorConfig {
    let transport = match &connector.transport {
        McpTransport::Stdio { command, args, env } => {
            let masked_env: BTreeMap<String, String> = env
                .iter()
                .map(|(k, v)| (k.clone(), mask_secret(v)))
                .collect();
            McpTransport::Stdio {
                command: command.clone(),
                args: args.clone(),
                env: masked_env,
            }
        }
        McpTransport::Http { url, headers } => {
            let masked_headers: BTreeMap<String, String> = headers
                .iter()
                .map(|(k, v)| {
                    if is_sensitive_header_name(k) {
                        (k.clone(), mask_secret(v))
                    } else {
                        (k.clone(), v.clone())
                    }
                })
                .collect();
            McpTransport::Http {
                url: url.clone(),
                headers: masked_headers,
            }
        }
    };
    McpConnectorConfig {
        id: connector.id.clone(),
        profile_id: connector.profile_id.clone(),
        name: connector.name.clone(),
        transport,
        enabled: connector.enabled,
        created_at: connector.created_at,
        updated_at: connector.updated_at,
    }
}

#[derive(Debug, Clone)]
struct CachedMcpState {
    state: String,
    tools: Vec<McpToolInfo>,
    oauth: Option<bool>,
    authorization: Option<String>,
    error: Option<String>,
}

struct HttpProbeError {
    message: String,
    auth_required: bool,
}

impl HttpProbeError {
    fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            auth_required: false,
        }
    }

    fn auth_required(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            auth_required: true,
        }
    }
}

fn extract_sse_event_json(event_block: &str) -> Option<Value> {
    let mut data_lines = Vec::new();
    for raw_line in event_block.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    let payload = data_lines.join("\n");
    let trimmed = payload.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return None;
    }
    serde_json::from_str::<Value>(trimmed).ok()
}

fn is_matching_jsonrpc_response(val: &Value, expected_id: Option<u64>) -> bool {
    if val.get("result").is_none() && val.get("error").is_none() {
        return false;
    }
    match expected_id {
        Some(id) => {
            val.get("id").and_then(Value::as_u64) == Some(id)
                || val.get("id").is_none_or(Value::is_null)
        }
        None => true,
    }
}

fn find_sse_event_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some((i, i + 2));
        }
        if i + 3 < buf.len()
            && buf[i] == b'\r'
            && buf[i + 1] == b'\n'
            && buf[i + 2] == b'\r'
            && buf[i + 3] == b'\n'
        {
            return Some((i, i + 4));
        }
        i += 1;
    }
    None
}

/// Extract a JSON-RPC payload from either plain `application/json` or Streamable HTTP
/// `text/event-stream` responses (supporting multi-line `data:` blocks).
#[cfg(test)]
fn parse_mcp_http_payload(content_type: &str, bytes: &[u8]) -> eyre::Result<Value> {
    if content_type
        .to_ascii_lowercase()
        .contains("text/event-stream")
    {
        let text = std::str::from_utf8(bytes)?;
        let normalized = text.replace("\r\n", "\n");
        let mut last_json: Option<Value> = None;
        for block in normalized.split("\n\n") {
            if let Some(val) = extract_sse_event_json(block) {
                if is_matching_jsonrpc_response(&val, None) {
                    return Ok(val);
                }
                last_json = Some(val);
            }
        }
        return last_json.ok_or_else(|| eyre::eyre!("empty MCP SSE response"));
    }
    Ok(serde_json::from_slice(bytes)?)
}

/// Read an MCP HTTP response incrementally so keep-alive `text/event-stream` servers return as
/// soon as the target JSON-RPC response event arrives instead of blocking until EOF/timeout.
async fn read_mcp_http_payload(
    mut resp: reqwest::Response,
    content_type: &str,
    expected_id: Option<u64>,
    max_bytes: usize,
) -> eyre::Result<Value> {
    if content_type
        .to_ascii_lowercase()
        .contains("text/event-stream")
    {
        let mut buf: Vec<u8> = Vec::new();
        let mut total_bytes: usize = 0;
        let mut last_json: Option<Value> = None;
        while let Some(chunk) = resp.chunk().await? {
            total_bytes = total_bytes.saturating_add(chunk.len());
            if total_bytes > max_bytes {
                eyre::bail!("MCP SSE response exceeded safety limit ({max_bytes} bytes)");
            }
            buf.extend_from_slice(&chunk);
            while let Some((end, next)) = find_sse_event_boundary(&buf) {
                let block_text = std::str::from_utf8(&buf[..end])?;
                let parsed = extract_sse_event_json(block_text);
                buf.drain(..next);
                if let Some(val) = parsed {
                    if is_matching_jsonrpc_response(&val, expected_id) {
                        return Ok(val);
                    }
                    last_json = Some(val);
                }
            }
        }
        if !buf.is_empty() {
            let block_text = std::str::from_utf8(&buf)?;
            if let Some(val) = extract_sse_event_json(block_text) {
                if is_matching_jsonrpc_response(&val, expected_id) {
                    return Ok(val);
                }
                last_json = Some(val);
            }
        }
        return last_json.ok_or_else(|| eyre::eyre!("empty MCP SSE response"));
    }
    let body_bytes = read_bounded_response_bytes(resp, max_bytes).await?;
    Ok(serde_json::from_slice(&body_bytes)?)
}

fn validate_jsonrpc_response(val: &Value, step: &str) -> Result<(), HttpProbeError> {
    if let Some(err) = val.get("error") {
        let code = err.get("code").and_then(Value::as_i64);
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let detail = match (code, msg) {
            (Some(c), Some(m)) => format!("code {c}: {m}"),
            (Some(c), None) => format!("code {c}"),
            (None, Some(m)) => m.to_string(),
            (None, None) => "error object returned".to_string(),
        };
        let clean: String = detail
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(256)
            .collect();
        return Err(HttpProbeError::other(format!(
            "MCP {step} returned JSON-RPC error ({})",
            clean.trim()
        )));
    }
    if val.get("result").is_none() {
        return Err(HttpProbeError::other(format!(
            "MCP {step} response missing JSON-RPC result"
        )));
    }
    Ok(())
}

/// Tracks live connection status and discovered tools for configured external MCP servers.
pub struct McpManager {
    cache: RwLock<HashMap<String, CachedMcpState>>,
    oauth: Arc<crate::mcp_oauth::McpOAuthManager>,
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl McpManager {
    pub fn new() -> Self {
        Self::new_with_oauth(Arc::new(crate::mcp_oauth::McpOAuthManager::new()))
    }

    pub fn new_with_oauth(oauth: Arc<crate::mcp_oauth::McpOAuthManager>) -> Self {
        Self {
            cache: RwLock::new(HashMap::new()),
            oauth,
        }
    }

    pub async fn status_list(
        &self,
        store: &Store,
        profile_id: &str,
        allow_private_urls: bool,
        allow_stdio: bool,
    ) -> eyre::Result<Vec<McpConnectorStatus>> {
        let connectors = store.list_mcp_connectors(profile_id)?;
        let mut out = Vec::with_capacity(connectors.len());
        for c in connectors {
            let stored_oauth = crate::mcp_oauth::has_oauth_record(store, &c.id);
            let (oauth_provider, oauth_ready_mode) =
                crate::mcp_oauth::inspect_oauth_ready_mode(store, &c, profile_id);
            if !c.enabled {
                out.push(McpConnectorStatus {
                    connector: redact_connector_secrets(&c),
                    state: "disabled".into(),
                    tools: Vec::new(),
                    oauth: stored_oauth.then_some(true),
                    authorization: None,
                    oauth_provider,
                    oauth_ready_mode,
                    error: None,
                });
                continue;
            }
            if !allow_stdio && matches!(c.transport, McpTransport::Stdio { .. }) {
                out.push(McpConnectorStatus {
                    connector: redact_connector_secrets(&c),
                    state: "disabled".into(),
                    tools: Vec::new(),
                    oauth: None,
                    authorization: None,
                    oauth_provider: None,
                    oauth_ready_mode: None,
                    error: Some("stdio MCP connectors require solo mode or admin authority".into()),
                });
                continue;
            }
            let cached = self.cache.read().await.get(&c.id).cloned();
            if let Some(hit) = cached {
                let oauth = hit.oauth.or_else(|| stored_oauth.then_some(true));
                let authorization = hit.authorization.or_else(|| {
                    (stored_oauth && hit.state == "connected").then(|| "authorized".to_string())
                });
                out.push(McpConnectorStatus {
                    connector: redact_connector_secrets(&c),
                    state: hit.state,
                    tools: hit.tools,
                    oauth,
                    authorization,
                    oauth_provider,
                    oauth_ready_mode,
                    error: hit.error,
                });
            } else {
                // Lazily probe newly added enabled connectors on first status query.
                out.push(self.reconnect(store, c, allow_private_urls).await);
            }
        }
        Ok(out)
    }

    pub async fn reconnect(
        &self,
        store: &Store,
        connector: McpConnectorConfig,
        allow_private_urls: bool,
    ) -> McpConnectorStatus {
        let stored_oauth = crate::mcp_oauth::has_oauth_record(store, &connector.id);
        let (oauth_provider, oauth_ready_mode) =
            crate::mcp_oauth::inspect_oauth_ready_mode(store, &connector, &connector.profile_id);
        if !connector.enabled {
            self.cache.write().await.remove(&connector.id);
            return McpConnectorStatus {
                connector: redact_connector_secrets(&connector),
                state: "disabled".into(),
                tools: Vec::new(),
                oauth: stored_oauth.then_some(true),
                authorization: None,
                oauth_provider,
                oauth_ready_mode,
                error: None,
            };
        }

        let effective = self
            .oauth
            .resolve_connector_with_oauth(store, connector.clone(), allow_private_urls)
            .await;

        let has_explicit_auth = matches!(
            &effective.transport,
            McpTransport::Http { headers, .. }
                if headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("authorization"))
        );

        let probed: Result<Vec<McpToolInfo>, HttpProbeError> = match &effective.transport {
            McpTransport::Http { url, headers } => {
                self.probe_http(url, headers, allow_private_urls).await
            }
            McpTransport::Stdio { command, args, env } => self
                .probe_stdio(command, args, env)
                .await
                .map_err(|e| HttpProbeError::other(e.to_string())),
        };

        let unauthenticated_oauth_resource = if probed.is_ok()
            && !stored_oauth
            && !has_explicit_auth
            && let McpTransport::Http { ref url, .. } = effective.transport
        {
            crate::mcp_oauth::probe_oauth_protected_resource(url, allow_private_urls).await
        } else {
            false
        };

        let cached = match probed {
            Ok(tools) => CachedMcpState {
                state: "connected".into(),
                tools,
                oauth: (stored_oauth || unauthenticated_oauth_resource).then_some(true),
                authorization: if stored_oauth {
                    Some("authorized".to_string())
                } else if unauthenticated_oauth_resource {
                    Some("required".to_string())
                } else {
                    None
                },
                error: None,
            },
            Err(err) => CachedMcpState {
                state: "error".into(),
                tools: Vec::new(),
                oauth: (err.auth_required || stored_oauth).then_some(true),
                authorization: err.auth_required.then(|| "required".to_string()),
                error: Some(err.message),
            },
        };
        {
            let mut cache = self.cache.write().await;
            if cache.len() >= MAX_MCP_CACHE_ENTRIES
                && !cache.contains_key(&connector.id)
                && let Some(evict_key) = cache.keys().next().cloned()
            {
                cache.remove(&evict_key);
            }
            cache.insert(connector.id.clone(), cached.clone());
        }
        McpConnectorStatus {
            connector: redact_connector_secrets(&connector),
            state: cached.state,
            tools: cached.tools,
            oauth: cached.oauth,
            authorization: cached.authorization,
            oauth_provider,
            oauth_ready_mode,
            error: cached.error,
        }
    }

    pub async fn clear_cache(&self) {
        self.cache.write().await.clear();
    }

    pub async fn remove_cached(&self, id: &str) {
        self.cache.write().await.remove(id);
    }

    /// Probe an unsaved or overridden MCP transport directly without persisting or mutating cache.
    pub async fn test_transport(
        &self,
        transport: &McpTransport,
        allow_private_urls: bool,
        stored_oauth: bool,
    ) -> McpConnectorTestResult {
        let started = Instant::now();
        let has_explicit_auth = matches!(
            transport,
            McpTransport::Http { headers, .. }
                if headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("authorization"))
        );
        let probed: Result<Vec<McpToolInfo>, HttpProbeError> = match transport {
            McpTransport::Http { url, headers } => {
                self.probe_http(url, headers, allow_private_urls).await
            }
            McpTransport::Stdio { command, args, env } => self
                .probe_stdio(command, args, env)
                .await
                .map_err(|e| HttpProbeError::other(e.to_string())),
        };
        let unauthenticated_oauth_resource = if probed.is_ok()
            && !stored_oauth
            && !has_explicit_auth
            && let McpTransport::Http { url, .. } = transport
        {
            crate::mcp_oauth::probe_oauth_protected_resource(url, allow_private_urls).await
        } else {
            false
        };
        let latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        match probed {
            Ok(tools) if unauthenticated_oauth_resource => McpConnectorTestResult {
                ok: false,
                state: "auth_required".into(),
                latency_ms,
                tool_count: tools.len(),
                tools,
                oauth: Some(true),
                authorization: Some("required".to_string()),
                error: Some(
                    "Auth required: MCP server advertises OAuth Protected Resource metadata".into(),
                ),
            },
            Ok(tools) => McpConnectorTestResult {
                ok: true,
                state: "connected".into(),
                latency_ms,
                tool_count: tools.len(),
                tools,
                oauth: stored_oauth.then_some(true),
                authorization: stored_oauth.then(|| "authorized".to_string()),
                error: None,
            },
            Err(err) => McpConnectorTestResult {
                ok: false,
                state: if err.auth_required {
                    "auth_required".into()
                } else {
                    "error".into()
                },
                latency_ms,
                tool_count: 0,
                tools: Vec::new(),
                oauth: (err.auth_required || stored_oauth).then_some(true),
                authorization: err.auth_required.then(|| "required".to_string()),
                error: Some(err.message),
            },
        }
    }

    /// Probe a saved connector (applying stored OAuth tokens) and refresh its cached status
    /// when it is currently enabled.
    pub async fn test_saved_connector(
        &self,
        store: &Store,
        connector: McpConnectorConfig,
        allow_private_urls: bool,
    ) -> McpConnectorTestResult {
        let stored_oauth = crate::mcp_oauth::has_oauth_record(store, &connector.id);
        let effective = self
            .oauth
            .resolve_connector_with_oauth(store, connector.clone(), allow_private_urls)
            .await;
        let result = self
            .test_transport(&effective.transport, allow_private_urls, stored_oauth)
            .await;
        if connector.enabled {
            let cached = CachedMcpState {
                state: if result.ok || (result.state == "auth_required" && result.tool_count > 0) {
                    "connected".into()
                } else {
                    "error".into()
                },
                tools: result.tools.clone(),
                oauth: result.oauth,
                authorization: result.authorization.clone(),
                error: if result.state == "auth_required" && result.tool_count > 0 {
                    None
                } else {
                    result.error.clone()
                },
            };
            let mut cache = self.cache.write().await;
            if cache.len() >= MAX_MCP_CACHE_ENTRIES
                && !cache.contains_key(&connector.id)
                && let Some(evict_key) = cache.keys().next().cloned()
            {
                cache.remove(&evict_key);
            }
            cache.insert(connector.id, cached);
        }
        result
    }

    async fn probe_http(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        allow_private_urls: bool,
    ) -> Result<Vec<McpToolInfo>, HttpProbeError> {
        let (http, canonical_url) = octos_harness::net_guard::build_pinned_http_client(
            url,
            allow_private_urls,
            Duration::from_secs(10),
            None,
            Some(Duration::from_secs(10)),
        )
        .await
        .map_err(HttpProbeError::other)?;
        let init_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "octos", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        let mut req = http
            .post(&canonical_url)
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body);
        for (k, v) in headers {
            if !octos_harness::net_guard::is_reserved_mcp_http_header(k) {
                req = req.header(k, v);
            }
        }
        let resp = req
            .send()
            .await
            .map_err(|e| HttpProbeError::other(e.to_string()))?;
        if resp.status().as_u16() == 401 {
            return Err(HttpProbeError::auth_required(
                "Auth required: MCP server returned HTTP 401 Unauthorized",
            ));
        }
        if !resp.status().is_success() {
            return Err(HttpProbeError::other(format!(
                "MCP HTTP initialize failed: {}",
                resp.status()
            )));
        }
        let session_hdr = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let init_ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json")
            .to_string();
        let init_val = read_mcp_http_payload(resp, &init_ct, Some(1), MAX_PROBE_RESPONSE_BYTES)
            .await
            .map_err(|e| HttpProbeError::other(format!("MCP HTTP initialize failed: {e}")))?;
        validate_jsonrpc_response(&init_val, "initialize")?;

        // Best-effort MCP Streamable HTTP `notifications/initialized`.
        let mut notif_req = http
            .post(&canonical_url)
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }));
        for (k, v) in headers {
            if !octos_harness::net_guard::is_reserved_mcp_http_header(k) {
                notif_req = notif_req.header(k, v);
            }
        }
        if let Some(ref sid) = session_hdr {
            notif_req = notif_req.header("mcp-session-id", sid);
        }
        let _ = notif_req.send().await;

        let list_body = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        });
        let mut list_req = http
            .post(&canonical_url)
            .header("Accept", "application/json, text/event-stream")
            .json(&list_body);
        for (k, v) in headers {
            if !octos_harness::net_guard::is_reserved_mcp_http_header(k) {
                list_req = list_req.header(k, v);
            }
        }
        if let Some(sid) = session_hdr {
            list_req = list_req.header("mcp-session-id", sid);
        }
        let list_resp = list_req
            .send()
            .await
            .map_err(|e| HttpProbeError::other(e.to_string()))?;
        if list_resp.status().as_u16() == 401 {
            return Err(HttpProbeError::auth_required(
                "Auth required: MCP server returned HTTP 401 Unauthorized",
            ));
        }
        if !list_resp.status().is_success() {
            return Err(HttpProbeError::other(format!(
                "MCP HTTP tools/list failed: {}",
                list_resp.status()
            )));
        }
        let content_type = list_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json")
            .to_string();
        let val =
            read_mcp_http_payload(list_resp, &content_type, Some(2), MAX_PROBE_RESPONSE_BYTES)
                .await
                .map_err(|e| HttpProbeError::other(e.to_string()))?;
        validate_jsonrpc_response(&val, "tools/list")?;
        Ok(parse_mcp_tools(&val))
    }

    async fn probe_stdio(
        &self,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> eyre::Result<Vec<McpToolInfo>> {
        // Scrub host secrets & code-injection env vars just like octos-harness McpManager.
        let filtered_env: BTreeMap<String, String> = env
            .iter()
            .filter(|(k, _)| !octos_harness::sandbox::is_code_injection_env(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut cmd = Command::new(command);
        cmd.args(args)
            .env_clear()
            .envs(std::env::vars().filter(|(k, _)| {
                matches!(
                    k.as_str(),
                    "PATH"
                        | "HOME"
                        | "USER"
                        | "LOGNAME"
                        | "SHELL"
                        | "LANG"
                        | "TERM"
                        | "TMPDIR"
                        | "TEMP"
                        | "TMP"
                        | "XDG_RUNTIME_DIR"
                        | "SYSTEMROOT"
                        | "WINDIR"
                        | "HTTP_PROXY"
                        | "HTTPS_PROXY"
                        | "NO_PROXY"
                        | "http_proxy"
                        | "https_proxy"
                        | "no_proxy"
                ) || k.starts_with("LC_")
            }))
            .envs(filtered_env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| eyre::eyre!("missing child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| eyre::eyre!("missing child stdout"))?;
        let mut reader = BufReader::new(stdout);

        async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
            reader: &mut R,
            max_bytes: usize,
        ) -> eyre::Result<Option<String>> {
            use tokio::io::AsyncReadExt as _;
            let mut raw = Vec::new();
            let n = reader
                .take((max_bytes as u64).saturating_add(1))
                .read_until(b'\n', &mut raw)
                .await?;
            if n == 0 {
                return Ok(None);
            }
            if raw.len() > max_bytes {
                eyre::bail!("MCP stdio response line exceeds safety limit ({max_bytes} bytes)");
            }
            let text = String::from_utf8(raw)?;
            Ok(Some(text.trim_end_matches(['\r', '\n']).to_string()))
        }

        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "octos", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        stdin
            .write_all(format!("{}\n", serde_json::to_string(&init)?).as_bytes())
            .await?;
        stdin.flush().await?;

        let init_line = tokio::time::timeout(
            octos_harness::McpManager::INITIALIZE_TIMEOUT,
            read_bounded_line(&mut reader, MAX_STDIO_PROBE_LINE_BYTES),
        )
        .await??
        .ok_or_else(|| eyre::eyre!("MCP server closed stdout during initialize"))?;
        let init_val: Value = serde_json::from_str(&init_line)?;
        validate_jsonrpc_response(&init_val, "initialize").map_err(|e| eyre::eyre!(e.message))?;

        let list = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        });
        stdin
            .write_all(format!("{}\n", serde_json::to_string(&list)?).as_bytes())
            .await?;
        stdin.flush().await?;

        let line = tokio::time::timeout(
            Duration::from_secs(5),
            read_bounded_line(&mut reader, MAX_STDIO_PROBE_LINE_BYTES),
        )
        .await??
        .ok_or_else(|| eyre::eyre!("MCP server closed stdout"))?;
        let _ = child.kill().await;
        let val: Value = serde_json::from_str(&line)?;
        validate_jsonrpc_response(&val, "tools/list").map_err(|e| eyre::eyre!(e.message))?;
        Ok(parse_mcp_tools(&val))
    }
}

fn parse_mcp_tools(val: &Value) -> Vec<McpToolInfo> {
    val["result"]["tools"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .take(MAX_MCP_PROBE_TOOLS)
                .filter_map(|t| {
                    let name = t.get("name")?.as_str()?.chars().take(128).collect();
                    let description = t.get("description").and_then(Value::as_str).map(|s| {
                        if s.len() <= MAX_MCP_PROBE_DESC_BYTES {
                            s.to_string()
                        } else {
                            let mut end = MAX_MCP_PROBE_DESC_BYTES;
                            while end > 0 && !s.is_char_boundary(end) {
                                end -= 1;
                            }
                            format!("{}...", &s[..end])
                        }
                    });
                    let input_schema = t.get("inputSchema").and_then(|s| {
                        let bytes = serde_json::to_vec(s).ok()?;
                        (bytes.len() <= MAX_MCP_PROBE_SCHEMA_BYTES).then(|| s.clone())
                    });
                    Some(McpToolInfo {
                        name,
                        description,
                        input_schema,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn new_shared_mcp_manager() -> Arc<McpManager> {
    Arc::new(McpManager::new())
}

pub fn new_shared_mcp_manager_with_oauth(
    oauth: Arc<crate::mcp_oauth::McpOAuthManager>,
) -> Arc<McpManager> {
    Arc::new(McpManager::new_with_oauth(oauth))
}

#[test]
fn gaac_oasp_obeys_oasp_host_policy() {
    let url = "wss://infer.gaac.cloud/v1/oasp/ws";
    assert!(validate_llm_base_url_static("gaac-oasp", url, true).is_ok());
    assert_eq!(
        validate_llm_base_url_static("gaac-oasp", url, false).is_ok(),
        is_allowed_oasp_wss_host("infer.gaac.cloud")
    );
    assert!(validate_llm_base_url_static("gaac-oasp", "ws://127.0.0.1/", false).is_err());
}

#[cfg(test)]
mod test_probe_tests {
    use super::*;
    use axum::{Router, extract::Json, http::StatusCode, routing::post};

    #[tokio::test]
    async fn test_transport_reports_connected_and_auth_required() {
        let app = Router::new()
            .route(
                "/ok",
                post(|Json(body): Json<Value>| async move {
                    let method = body["method"].as_str().unwrap_or("");
                    let payload = match method {
                        "initialize" => json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": { "protocolVersion": "2025-03-26", "capabilities": {} }
                        }),
                        "tools/list" => json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": { "tools": [{ "name": "ping", "description": "health check" }] }
                        }),
                        _ => json!({ "jsonrpc": "2.0", "result": {} }),
                    };
                    (StatusCode::OK, axum::Json(payload))
                }),
            )
            .route("/auth", post(|| async { StatusCode::UNAUTHORIZED }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mgr = McpManager::new();
        let ok_res = mgr
            .test_transport(
                &McpTransport::Http {
                    url: format!("http://{addr}/ok"),
                    headers: BTreeMap::new(),
                },
                true,
                false,
            )
            .await;
        assert!(ok_res.ok, "expected ok: {ok_res:?}");
        assert_eq!(ok_res.state, "connected");
        assert_eq!(ok_res.tool_count, 1);
        assert_eq!(ok_res.tools[0].name, "ping");

        let auth_res = mgr
            .test_transport(
                &McpTransport::Http {
                    url: format!("http://{addr}/auth"),
                    headers: BTreeMap::new(),
                },
                true,
                false,
            )
            .await;
        assert!(!auth_res.ok);
        assert_eq!(auth_res.state, "auth_required");
        assert_eq!(auth_res.oauth, Some(true));
        assert_eq!(auth_res.authorization.as_deref(), Some("required"));

        server.abort();
    }

    #[tokio::test]
    async fn probe_http_handles_keepalive_multiline_sse_and_rejects_jsonrpc_errors() {
        use axum::body::Body;
        use axum::http::header::CONTENT_TYPE;
        use axum::response::Response;

        let app = Router::new()
            .route(
                "/sse-keepalive",
                post(|Json(body): Json<Value>| async move {
                    let method = body["method"].as_str().unwrap_or("");
                    let id = body["id"].as_u64().unwrap_or(1);
                    let chunk = match method {
                        "initialize" => format!(
                            "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\ndata: \"result\":{{\"protocolVersion\":\"2025-03-26\"}}}}\n\n"
                        ),
                        "tools/list" => format!(
                            "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\ndata: \"result\":{{\"tools\":[{{\"name\":\"sse_tool\"}}]}}}}\n\n"
                        ),
                        _ => "event: message\ndata: {}\n\n".to_string(),
                    };
                    let stream = futures::stream::once(async move { Ok::<_, std::io::Error>(chunk) })
                        .chain(futures::stream::pending());
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }),
            )
            .route(
                "/jsonrpc-error",
                post(|Json(body): Json<Value>| async move {
                    let method = body["method"].as_str().unwrap_or("");
                    let payload = match method {
                        "initialize" => json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": { "protocolVersion": "2025-03-26" }
                        }),
                        "tools/list" => json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "error": { "code": -32001, "message": "Invalid token" }
                        }),
                        _ => json!({ "jsonrpc": "2.0", "result": {} }),
                    };
                    (StatusCode::OK, axum::Json(payload))
                }),
            )
            .route(
                "/not-mcp",
                post(|| async { (StatusCode::OK, axum::Json(json!({ "hello": "world" }))) }),
            );

        use futures::StreamExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mgr = McpManager::new();
        // Keep-alive multi-line SSE must finish promptly without waiting for EOF/10s timeout.
        let sse_res = tokio::time::timeout(
            Duration::from_secs(3),
            mgr.test_transport(
                &McpTransport::Http {
                    url: format!("http://{addr}/sse-keepalive"),
                    headers: BTreeMap::new(),
                },
                true,
                false,
            ),
        )
        .await
        .expect("keep-alive SSE probe must not hang");
        assert!(sse_res.ok, "expected SSE ok: {sse_res:?}");
        assert_eq!(sse_res.tool_count, 1);
        assert_eq!(sse_res.tools[0].name, "sse_tool");

        // JSON-RPC error payload on HTTP 200 must report error, not connected.
        let err_res = mgr
            .test_transport(
                &McpTransport::Http {
                    url: format!("http://{addr}/jsonrpc-error"),
                    headers: BTreeMap::new(),
                },
                true,
                false,
            )
            .await;
        assert!(!err_res.ok, "JSON-RPC error must fail probe: {err_res:?}");
        assert_eq!(err_res.state, "error");
        assert!(
            err_res
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Invalid token")
        );

        // Non-MCP HTTP 200 JSON without result must report error, not connected.
        let non_mcp = mgr
            .test_transport(
                &McpTransport::Http {
                    url: format!("http://{addr}/not-mcp"),
                    headers: BTreeMap::new(),
                },
                true,
                false,
            )
            .await;
        assert!(!non_mcp.ok, "non-MCP HTTP 200 must fail probe: {non_mcp:?}");
        assert_eq!(non_mcp.state, "error");

        // Multi-line SSE parser direct unit check.
        let parsed = parse_mcp_http_payload(
            "text/event-stream",
            b"data: {\"jsonrpc\":\"2.0\",\"id\":2,\ndata: \"result\":{\"tools\":[]}}\n\n",
        )
        .unwrap();
        assert!(parsed.get("result").is_some());

        server.abort();
    }
}
