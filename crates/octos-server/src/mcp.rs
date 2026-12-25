//! External MCP connector manager (stdio + HTTP JSON-RPC probe) and minimal local SKILL.md scanner.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use octos_store::{Store, mask_secret};
use octos_ui_protocol::{
    McpConnectorConfig, McpConnectorStatus, McpToolInfo, McpTransport, SkillSummary,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::RwLock;

/// Check whether outbound HTTP requests are permitted to reach loopback/private/link-local IPs.
pub fn allow_private_urls(solo_mode: bool) -> bool {
    if solo_mode {
        return true;
    }
    std::env::var("OCTOS_ALLOW_PRIVATE_URLS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Return `true` when `ip` is loopback, private, link-local, CGNAT, multicast, unspecified, or reserved.
pub fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (b & 0xc0) == 64) // 100.64.0.0/10 CGNAT
                || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmark
                || a >= 240 // 240.0.0.0/4 reserved
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_disallowed_ip(IpAddr::V4(v4));
            }
            if !v6.is_loopback()
                && !v6.is_unspecified()
                && let Some(v4) = v6.to_ipv4()
            {
                return is_disallowed_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0] {
                let embedded = std::net::Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    seg[6] as u8,
                    (seg[7] >> 8) as u8,
                    seg[7] as u8,
                );
                return is_disallowed_ip(IpAddr::V4(embedded));
            }
            let seg0 = seg[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 ULA
                || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
                || (seg0 & 0xffc0) == 0xfec0 // fec0::/10 site-local
        }
    }
}

fn is_disallowed_hostname(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower == "metadata"
        || lower == "metadata.google.internal"
        || lower == "metadata.goog"
}

/// Synchronously validate a parsed URL's host against private literal IPs and local hostnames.
pub fn validate_url_host_static(parsed: &url::Url, allow_private: bool) -> Result<(), String> {
    let Some(host) = parsed.host() else {
        return Err("URL must include a host".into());
    };
    if allow_private {
        return Ok(());
    }
    match host {
        url::Host::Ipv4(ip) => {
            if is_disallowed_ip(IpAddr::V4(ip)) {
                return Err(
                    "outbound requests to loopback, private, or link-local IP addresses are not allowed"
                        .into(),
                );
            }
        }
        url::Host::Ipv6(ip) => {
            if is_disallowed_ip(IpAddr::V6(ip)) {
                return Err(
                    "outbound requests to loopback, private, or link-local IP addresses are not allowed"
                        .into(),
                );
            }
        }
        url::Host::Domain(domain) => {
            if is_disallowed_hostname(domain) {
                return Err(
                    "outbound requests to localhost or internal hostnames are not allowed".into(),
                );
            }
        }
    }
    Ok(())
}

/// Synchronously validate an outbound HTTP(S) URL against non-HTTP schemes and private literal IPs/local hostnames.
pub fn validate_http_url_static(raw_url: &str, allow_private: bool) -> Result<url::Url, String> {
    let parsed = url::Url::parse(raw_url.trim()).map_err(|e| format!("invalid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("only http:// and https:// URLs are allowed".into());
    }
    validate_url_host_static(&parsed, allow_private)?;
    Ok(parsed)
}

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
    if provider.trim().eq_ignore_ascii_case("oasp") {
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
        if addrs.is_empty() {
            return Err(format!("host `{domain}` resolved to no addresses"));
        }
        for addr in &addrs {
            if is_disallowed_ip(addr.ip()) {
                return Err(
                    "outbound requests to loopback, private, or link-local IP addresses are not allowed"
                        .into(),
                );
            }
        }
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

/// Stream at most `max_bytes` from a `reqwest::Response`, rejecting oversized bodies before OOM.
pub(crate) async fn read_bounded_response_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> eyre::Result<Vec<u8>> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        eyre::bail!("remote HTTP response exceeds size limit ({len} > {max_bytes} bytes)");
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            eyre::bail!("remote HTTP response exceeds size limit ({max_bytes} bytes)");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn resolve_and_pin_http_client(
    mut builder: reqwest::ClientBuilder,
    parsed: &url::Url,
    allow_private: bool,
) -> Result<reqwest::Client, String> {
    if !allow_private && let Some(url::Host::Domain(domain)) = parsed.host() {
        let port = parsed.port_or_known_default().unwrap_or(80);
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((domain, port))
            .await
            .map_err(|e| format!("failed to resolve host `{domain}`: {e}"))?
            .collect();
        if addrs.is_empty() {
            return Err(format!("host `{domain}` resolved to no addresses"));
        }
        for addr in &addrs {
            if is_disallowed_ip(addr.ip()) {
                return Err(
                    "outbound requests to loopback, private, or link-local IP addresses are not allowed"
                        .into(),
                );
            }
        }
        builder = builder.resolve_to_addrs(domain, &addrs);
    }

    builder
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))
}

/// Validate an outbound LLM HTTP(S) URL (including DNS resolution when `!allow_private`) and
/// return a streaming-capable `reqwest::Client` with redirects disabled and resolved IPs pinned.
pub async fn build_safe_llm_http_client(
    raw_url: &str,
    allow_private: bool,
) -> Result<reqwest::Client, String> {
    let parsed = validate_http_url_static(raw_url, allow_private)?;
    let builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(300))
        .redirect(reqwest::redirect::Policy::none());
    resolve_and_pin_http_client(builder, &parsed, allow_private).await
}

/// Validate an outbound HTTP(S) URL (including DNS resolution when `!allow_private`) and return a
/// `reqwest::Client` with redirects disabled and resolved addresses pinned.
pub async fn build_safe_http_client(
    raw_url: &str,
    allow_private: bool,
    timeout: Duration,
) -> Result<reqwest::Client, String> {
    let parsed = validate_http_url_static(raw_url, allow_private)?;
    let builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    resolve_and_pin_http_client(builder, &parsed, allow_private).await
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
    error: Option<String>,
}

/// Tracks live connection status and discovered tools for configured external MCP servers.
pub struct McpManager {
    cache: RwLock<HashMap<String, CachedMcpState>>,
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl McpManager {
    pub fn new() -> Self {
        Self {
            cache: RwLock::new(HashMap::new()),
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
            if !c.enabled {
                out.push(McpConnectorStatus {
                    connector: redact_connector_secrets(&c),
                    state: "disabled".into(),
                    tools: Vec::new(),
                    error: None,
                });
                continue;
            }
            if !allow_stdio && matches!(c.transport, McpTransport::Stdio { .. }) {
                out.push(McpConnectorStatus {
                    connector: redact_connector_secrets(&c),
                    state: "disabled".into(),
                    tools: Vec::new(),
                    error: Some("stdio MCP connectors require solo mode or admin authority".into()),
                });
                continue;
            }
            let cached = self.cache.read().await.get(&c.id).cloned();
            if let Some(hit) = cached {
                out.push(McpConnectorStatus {
                    connector: redact_connector_secrets(&c),
                    state: hit.state,
                    tools: hit.tools,
                    error: hit.error,
                });
            } else {
                // Lazily probe newly added enabled connectors on first status query.
                out.push(self.reconnect(c, allow_private_urls).await);
            }
        }
        Ok(out)
    }

    pub async fn reconnect(
        &self,
        connector: McpConnectorConfig,
        allow_private_urls: bool,
    ) -> McpConnectorStatus {
        if !connector.enabled {
            self.cache.write().await.remove(&connector.id);
            return McpConnectorStatus {
                connector: redact_connector_secrets(&connector),
                state: "disabled".into(),
                tools: Vec::new(),
                error: None,
            };
        }

        let probed = match &connector.transport {
            McpTransport::Http { url, headers } => {
                self.probe_http(url, headers, allow_private_urls).await
            }
            McpTransport::Stdio { command, args, env } => {
                self.probe_stdio(command, args, env).await
            }
        };

        let cached = match probed {
            Ok(tools) => CachedMcpState {
                state: "connected".into(),
                tools,
                error: None,
            },
            Err(err) => CachedMcpState {
                state: "error".into(),
                tools: Vec::new(),
                error: Some(err.to_string()),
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
            error: cached.error,
        }
    }

    pub async fn remove_cached(&self, id: &str) {
        self.cache.write().await.remove(id);
    }

    async fn probe_http(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        allow_private_urls: bool,
    ) -> eyre::Result<Vec<McpToolInfo>> {
        let http = build_safe_http_client(url, allow_private_urls, Duration::from_secs(10))
            .await
            .map_err(|msg| eyre::eyre!(msg))?;
        let init_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "octos", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        let is_reserved_probe_header = |name: &str| {
            matches!(
                name.trim().to_ascii_lowercase().as_str(),
                "host"
                    | "content-length"
                    | "transfer-encoding"
                    | "connection"
                    | "upgrade"
                    | "te"
                    | "trailer"
                    | "keep-alive"
                    | "proxy-connection"
                    | "mcp-session-id"
                    | "x-bearer-token-env"
            )
        };
        let mut req = http.post(url).json(&init_body);
        for (k, v) in headers {
            if !is_reserved_probe_header(k) {
                req = req.header(k, v);
            }
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            eyre::bail!("MCP HTTP initialize failed: {}", resp.status());
        }
        let session_hdr = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);

        let list_body = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        });
        let mut list_req = http.post(url).json(&list_body);
        for (k, v) in headers {
            if !is_reserved_probe_header(k) {
                list_req = list_req.header(k, v);
            }
        }
        if let Some(sid) = session_hdr {
            list_req = list_req.header("mcp-session-id", sid);
        }
        let list_resp = list_req.send().await?;
        if !list_resp.status().is_success() {
            eyre::bail!("MCP HTTP tools/list failed: {}", list_resp.status());
        }
        let body_bytes = read_bounded_response_bytes(list_resp, MAX_PROBE_RESPONSE_BYTES).await?;
        let val: Value = serde_json::from_slice(&body_bytes)?;
        Ok(parse_mcp_tools(&val))
    }

    async fn probe_stdio(
        &self,
        command: &str,
        args: &[String],
        env: &std::collections::BTreeMap<String, String>,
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

        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            read_bounded_line(&mut reader, MAX_STDIO_PROBE_LINE_BYTES),
        )
        .await??;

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

/// Scan a workspace and optional data directory for `SKILL.md` / `AGENTS.md` files (read-only).
pub fn list_local_skills(roots: &[&Path]) -> Vec<SkillSummary> {
    let bundled = octos_harness::bundled_skills_dir();
    list_local_skills_with_bundled(roots, bundled.as_deref())
}

/// Verify that `candidate` is a regular non-symlink file with no symlink components under `root`
/// and whose canonical path stays strictly inside `root.canonicalize()`.
pub(crate) fn confined_skill_file(root: &Path, candidate: &Path) -> Option<std::path::PathBuf> {
    let canon_root = root.canonicalize().ok()?;
    let rel = candidate.strip_prefix(root).ok()?;
    let mut cur = root.to_path_buf();
    let mut comps = rel.components().peekable();
    while let Some(comp) = comps.next() {
        let std::path::Component::Normal(part) = comp else {
            return None;
        };
        cur.push(part);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        if comps.peek().is_some() {
            if !meta.is_dir() {
                return None;
            }
        } else if !meta.is_file() {
            return None;
        }
    }
    let canon = cur.canonicalize().ok()?;
    if !canon.starts_with(&canon_root) {
        return None;
    }
    Some(canon)
}

/// Read a bounded UTF-8 text file after verifying it is a non-symlink regular file under `root`.
pub(crate) fn read_confined_skill_file(roots: &[&Path], raw_path: &str) -> eyre::Result<String> {
    use std::io::Read as _;

    let candidate = Path::new(raw_path);
    let mut matched: Option<std::path::PathBuf> = None;
    for root in roots {
        if let Some(canon) = confined_skill_file(root, candidate) {
            matched = Some(canon);
            break;
        }
    }
    let Some(canon) = matched else {
        eyre::bail!("skill path is not a regular file inside allowed roots");
    };
    let file = std::fs::File::open(&canon)?;
    let mut buf = Vec::new();
    file.take((MAX_SKILL_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_SKILL_BYTES {
        eyre::bail!("skill file exceeds maximum size of {MAX_SKILL_BYTES} bytes");
    }
    Ok(String::from_utf8_lossy(&buf).to_string())
}

fn list_local_skills_with_bundled(
    roots: &[&Path],
    bundled_dir: Option<&Path>,
) -> Vec<SkillSummary> {
    let mut out = Vec::new();
    let mut seen_named = std::collections::HashSet::new();
    for root in roots {
        if !root.exists() {
            continue;
        }
        for filename in ["AGENTS.md", "SKILL.md"] {
            let candidate = root.join(filename);
            if let Some(canon) = confined_skill_file(root, &candidate) {
                out.push(SkillSummary {
                    name: filename.to_string(),
                    path: candidate.to_string_lossy().to_string(),
                    description: first_non_empty_line(&canon),
                });
            }
        }
        let skills_dir = root.join("skills");
        if std::fs::symlink_metadata(&skills_dir)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            && let Ok(rd) = std::fs::read_dir(&skills_dir)
        {
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                if !entry
                    .file_type()
                    .is_ok_and(|ft| !ft.is_symlink() && ft.is_dir())
                {
                    continue;
                }
                let p = entry.path().join("SKILL.md");
                if let Some(canon) = confined_skill_file(root, &p) {
                    let name = entry.file_name().to_string_lossy().to_string();
                    seen_named.insert(name.clone());
                    out.push(SkillSummary {
                        name,
                        path: p.to_string_lossy().to_string(),
                        description: first_non_empty_line(&canon),
                    });
                }
            }
        }
    }
    if let Some(bundled) = bundled_dir
        && std::fs::symlink_metadata(bundled)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
        && let Ok(rd) = std::fs::read_dir(bundled)
    {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if !entry
                .file_type()
                .is_ok_and(|ft| !ft.is_symlink() && ft.is_dir())
            {
                continue;
            }
            let p = entry.path().join("SKILL.md");
            if let Some(canon) = confined_skill_file(bundled, &p) {
                let name = entry.file_name().to_string_lossy().to_string();
                if seen_named.insert(name.clone()) {
                    out.push(SkillSummary {
                        name,
                        path: p.to_string_lossy().to_string(),
                        description: first_non_empty_line(&canon),
                    });
                }
            }
        }
    }
    out
}

fn first_non_empty_line(path: &Path) -> Option<String> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(64 * 1024).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines().map(str::trim);
    if lines.next() == Some("---") {
        let mut frontmatter_desc = None;
        for line in lines.by_ref() {
            if line == "---" {
                break;
            }
            if let Some(rest) = line.strip_prefix("description:") {
                let v = rest.trim().trim_matches('"').trim_matches('\'');
                if !v.is_empty() {
                    frontmatter_desc = Some(v.chars().take(120).collect());
                }
            }
        }
        if frontmatter_desc.is_some() {
            return frontmatter_desc;
        }
        return lines
            .find(|l| !l.is_empty())
            .map(|l| l.trim_start_matches('#').trim().chars().take(120).collect());
    }
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("---"))
        .map(|l| l.trim_start_matches('#').trim().chars().take(120).collect())
}

const MAX_SKILL_BYTES: usize = 512 * 1024;
const MAX_SKILL_TREE_FILES: usize = 256;
const MAX_SKILL_TREE_BYTES: u64 = 16 * 1024 * 1024;
const SKILL_COMPANION_DIRS: &[&str] = &["references", "agents", "workflows"];

/// Validate a skill directory name against path traversal and invalid characters.
pub fn validate_skill_name(raw: &str) -> eyre::Result<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 64 {
        eyre::bail!("skill name must be 1..=64 characters");
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        eyre::bail!("invalid skill name `{name}`: path separators are not allowed");
    }
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if !first_ok || !rest_ok {
        eyre::bail!(
            "invalid skill name `{name}`: use ASCII letters, digits, `-`, or `_` starting with a letter/digit"
        );
    }
    Ok(name.to_string())
}

/// Infer a safe skill directory name from a git URL or local file/directory path.
pub fn infer_skill_name(source: &str) -> String {
    let trimmed = source.trim().trim_end_matches(['/', '\\']);
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let mut segment = without_git
        .rsplit(['/', '\\', ':'])
        .next()
        .unwrap_or("skill");
    if segment.eq_ignore_ascii_case("skill.md") {
        segment = without_git
            .rsplit(['/', '\\', ':'])
            .nth(1)
            .unwrap_or("skill");
    }
    let without_ext = segment
        .strip_suffix(".md")
        .or_else(|| segment.strip_suffix(".MD"))
        .unwrap_or(segment);
    let sanitized: String = without_ext
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = sanitized.trim_matches(['-', '_']);
    if cleaned.is_empty() {
        "skill".to_string()
    } else {
        cleaned.chars().take(64).collect()
    }
}

/// Install a `SKILL.md` (and companion `references/`, `agents/`, `workflows/` directories when
/// installing from a local directory or Git repository) into `<data_dir>/skills/<name>/`.
pub async fn install_skill(
    data_dir: &Path,
    source: &str,
    name_override: Option<&str>,
) -> eyre::Result<SkillSummary> {
    let source = source.trim();
    if source.is_empty() || source.contains('\0') {
        eyre::bail!("skill source cannot be empty");
    }
    let inferred = infer_skill_name(source);
    let name = validate_skill_name(name_override.unwrap_or(&inferred))?;

    let is_remote = source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("git@");
    if !is_remote {
        let p = Path::new(source);
        if p.is_dir() {
            return install_skill_dir(data_dir, p, &name);
        }
    }

    let content = fetch_skill_markdown(source).await?;
    write_single_skill_markdown(data_dir, &name, &content, source)
}

/// Install the primary skill plus any nested `skills/<subname>/SKILL.md` packages from a local
/// directory or a Git repository (optionally pinned to `rev`), preserving companion directories
/// (`references/`, `agents/`, `workflows/`).
pub async fn install_skill_bundle(
    data_dir: &Path,
    source: &str,
    rev: Option<&str>,
    primary_name: &str,
) -> eyre::Result<Vec<SkillSummary>> {
    let source = source.trim();
    if source.is_empty() || source.contains('\0') {
        eyre::bail!("skill source cannot be empty");
    }
    let primary_name = validate_skill_name(primary_name)?;
    let is_remote = source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("git@");

    if !is_remote {
        let p = Path::new(source);
        if p.is_dir() {
            return install_bundle_from_dir(data_dir, p, &primary_name);
        }
        return Ok(vec![
            install_skill(data_dir, source, Some(&primary_name)).await?,
        ]);
    }

    let tmp_dir =
        std::env::temp_dir().join(format!("octos-skill-{}", uuid::Uuid::now_v7().simple()));
    let cloned = clone_skill_repo(source, rev, &tmp_dir).await;
    let result = match cloned {
        Ok(()) => install_bundle_from_dir(data_dir, &tmp_dir, &primary_name),
        Err(err) => {
            // Fall back to single SKILL.md fetch if git clone is unavailable.
            match fetch_skill_markdown(source).await {
                Ok(content) => {
                    write_single_skill_markdown(data_dir, &primary_name, &content, source)
                        .map(|s| vec![s])
                }
                Err(_) => Err(err),
            }
        }
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);
    result
}

fn write_single_skill_markdown(
    data_dir: &Path,
    name: &str,
    content: &str,
    source: &str,
) -> eyre::Result<SkillSummary> {
    if content.trim().is_empty() {
        eyre::bail!("SKILL.md from `{source}` is empty");
    }
    if content.len() > MAX_SKILL_BYTES {
        eyre::bail!("SKILL.md exceeds maximum allowed size ({MAX_SKILL_BYTES} bytes)");
    }
    let skills_root = data_dir.join("skills");
    let dest_dir = skills_root.join(name);
    std::fs::create_dir_all(&dest_dir)?;
    let dest_file = dest_dir.join("SKILL.md");
    std::fs::write(&dest_file, content)?;
    Ok(SkillSummary {
        name: name.to_string(),
        path: dest_file.to_string_lossy().to_string(),
        description: first_non_empty_line(&dest_file),
    })
}

fn install_bundle_from_dir(
    data_dir: &Path,
    repo_root: &Path,
    primary_name: &str,
) -> eyre::Result<Vec<SkillSummary>> {
    let canon_repo = std::fs::canonicalize(repo_root)?;
    let mut installed = Vec::new();
    if repo_root.join("SKILL.md").is_file() {
        installed.push(install_skill_dir(data_dir, repo_root, primary_name)?);
    }
    let nested_root = repo_root.join("skills");
    if let Ok(nr_meta) = std::fs::symlink_metadata(&nested_root)
        && !nr_meta.file_type().is_symlink()
        && nr_meta.is_dir()
        && std::fs::canonicalize(&nested_root).is_ok_and(|c| c.starts_with(&canon_repo))
    {
        let mut entries: Vec<_> = std::fs::read_dir(&nested_root)?
            .flatten()
            .filter(|e| {
                let p = e.path();
                std::fs::symlink_metadata(&p)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                    && std::fs::canonicalize(&p).is_ok_and(|c| c.starts_with(&canon_repo))
                    && std::fs::symlink_metadata(p.join("SKILL.md"))
                        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
            })
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let raw_name = entry.file_name().to_string_lossy().to_string();
            let valid_name = validate_skill_name(&raw_name)?;
            if valid_name == primary_name && !installed.is_empty() {
                continue;
            }
            installed.push(install_skill_dir(data_dir, &entry.path(), &valid_name)?);
        }
    }
    if installed.is_empty() {
        eyre::bail!("no SKILL.md found in {}", repo_root.display());
    }
    Ok(installed)
}

fn install_skill_dir(data_dir: &Path, src_dir: &Path, name: &str) -> eyre::Result<SkillSummary> {
    let canon_src = std::fs::canonicalize(src_dir)?;
    let skill_md = src_dir.join("SKILL.md");
    let skill_meta = std::fs::symlink_metadata(&skill_md)
        .map_err(|_| eyre::eyre!("no SKILL.md found at {}", skill_md.display()))?;
    if skill_meta.file_type().is_symlink() || !skill_meta.is_file() {
        eyre::bail!(
            "refusing to install symlinked or non-regular SKILL.md at {}",
            skill_md.display()
        );
    }
    let content = std::fs::read_to_string(&skill_md)?;
    let summary =
        write_single_skill_markdown(data_dir, name, &content, &skill_md.to_string_lossy())?;
    let dest_dir = data_dir.join("skills").join(name);
    let mut files = 1usize;
    let mut bytes = content.len() as u64;
    for sub in SKILL_COMPANION_DIRS {
        let src_sub = src_dir.join(sub);
        let Ok(sub_meta) = std::fs::symlink_metadata(&src_sub) else {
            continue;
        };
        if sub_meta.file_type().is_symlink() || !sub_meta.is_dir() {
            continue;
        }
        let dest_sub = dest_dir.join(sub);
        if dest_sub.exists() {
            std::fs::remove_dir_all(&dest_sub)?;
        }
        copy_skill_subtree(&canon_src, &src_sub, &dest_sub, &mut files, &mut bytes)?;
    }
    Ok(summary)
}

fn copy_skill_subtree(
    canon_root: &Path,
    src: &Path,
    dst: &Path,
    files: &mut usize,
    bytes: &mut u64,
) -> eyre::Result<()> {
    let src_meta = std::fs::symlink_metadata(src)?;
    if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
        return Ok(());
    }
    let canon_src = std::fs::canonicalize(src)?;
    if !canon_src.starts_with(canon_root) {
        eyre::bail!("refusing to copy skill directory outside source root");
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        // Use symlink_metadata (not entry.metadata(), which follows symlinks!) so symlinks
        // inside downloaded skill repositories are never dereferenced or copied.
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_skill_subtree(canon_root, &path, &target, files, bytes)?;
        } else if meta.is_file() {
            let canon_file = std::fs::canonicalize(&path)?;
            if !canon_file.starts_with(canon_root) {
                continue;
            }
            *files += 1;
            *bytes += meta.len();
            if *files > MAX_SKILL_TREE_FILES || *bytes > MAX_SKILL_TREE_BYTES {
                eyre::bail!("skill directory exceeds file/size safety limit");
            }
            std::fs::copy(&path, target)?;
        }
    }
    Ok(())
}

fn validate_git_clone_source_and_rev(source: &str, rev: Option<&str>) -> eyre::Result<()> {
    let trimmed = source.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        eyre::bail!("invalid git skill source `{source}`");
    }
    if let Some(r) = rev
        && (r.trim().is_empty()
            || r.starts_with('-')
            || r.chars().any(|c| c.is_control() || c.is_ascii_whitespace()))
    {
        eyre::bail!("invalid git skill rev `{r}`");
    }
    let allow_private = allow_private_urls(false);
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let _ =
            validate_http_url_static(trimmed, allow_private).map_err(|msg| eyre::eyre!("{msg}"))?;
    } else if let Some(rest) = trimmed.strip_prefix("git@") {
        let host = rest.split(':').next().unwrap_or("").trim();
        let synthetic = format!("https://{host}/");
        let _ = validate_http_url_static(&synthetic, allow_private)
            .map_err(|msg| eyre::eyre!("{msg}"))?;
    }
    Ok(())
}

fn hardened_skill_git_command() -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    } else {
        #[cfg(not(windows))]
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    }
    #[cfg(windows)]
    for key in ["SYSTEMROOT", "WINDIR"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    let null_dev = if cfg!(windows) { "NUL" } else { "/dev/null" };
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_dev)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o IdentitiesOnly=yes -o IdentityAgent=none",
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    cmd
}

async fn clone_skill_repo(source: &str, rev: Option<&str>, tmp_dir: &Path) -> eyre::Result<()> {
    const GIT_CLONE_TIMEOUT: Duration = Duration::from_secs(30);

    validate_git_clone_source_and_rev(source, rev)?;
    let allow_private = allow_private_urls(false);
    if source.starts_with("http://") || source.starts_with("https://") {
        // Resolve & validate DNS against private/loopback IPs before invoking git.
        let _ = build_safe_http_client(source, allow_private, Duration::from_secs(10))
            .await
            .map_err(|msg| eyre::eyre!("{msg}"))?;
    } else if !allow_private && let Some(rest) = source.trim().strip_prefix("git@") {
        let host = rest.split(':').next().unwrap_or("").trim();
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, 22))
            .await
            .map_err(|e| eyre::eyre!("failed to resolve git host `{host}`: {e}"))?
            .collect();
        if addrs.is_empty() || addrs.iter().any(|a| is_disallowed_ip(a.ip())) {
            eyre::bail!("git skill host `{host}` resolves to a disallowed address");
        }
    }
    if let Some(rev) = rev {
        std::fs::create_dir_all(tmp_dir)?;
        let init = tokio::time::timeout(
            GIT_CLONE_TIMEOUT,
            hardened_skill_git_command()
                .args(["init", "-q"])
                .current_dir(tmp_dir)
                .output(),
        )
        .await
        .map_err(|_| eyre::eyre!("git init timed out for `{source}`"))??;
        if !init.status.success() {
            eyre::bail!("git init failed for `{source}`");
        }
        let fetch = tokio::time::timeout(
            GIT_CLONE_TIMEOUT,
            hardened_skill_git_command()
                .args([
                    "-c",
                    "protocol.ext.allow=never",
                    "-c",
                    "core.symlinks=false",
                    "-c",
                    "http.followRedirects=false",
                    "fetch",
                    "-q",
                    "--depth",
                    "1",
                    "--",
                    source,
                    rev,
                ])
                .current_dir(tmp_dir)
                .output(),
        )
        .await
        .map_err(|_| eyre::eyre!("git fetch timed out for `{source}` @ `{rev}`"))??;
        if !fetch.status.success() {
            eyre::bail!(
                "git fetch `{source}` @ `{rev}` failed: {}",
                String::from_utf8_lossy(&fetch.stderr).trim()
            );
        }
        let checkout = tokio::time::timeout(
            GIT_CLONE_TIMEOUT,
            hardened_skill_git_command()
                .args([
                    "-c",
                    "core.symlinks=false",
                    "checkout",
                    "-q",
                    "--detach",
                    "FETCH_HEAD",
                ])
                .current_dir(tmp_dir)
                .output(),
        )
        .await
        .map_err(|_| eyre::eyre!("git checkout timed out for `{source}` @ `{rev}`"))??;
        if !checkout.status.success() {
            eyre::bail!("git checkout failed for `{source}` @ `{rev}`");
        }
        return Ok(());
    }
    let out = tokio::time::timeout(
        GIT_CLONE_TIMEOUT,
        hardened_skill_git_command()
            .args([
                "-c",
                "protocol.ext.allow=never",
                "-c",
                "core.symlinks=false",
                "-c",
                "http.followRedirects=false",
                "clone",
                "--depth",
                "1",
                "--",
                source,
            ])
            .arg(tmp_dir)
            .output(),
    )
    .await
    .map_err(|_| eyre::eyre!("git clone timed out for `{source}`"))??;
    if !out.status.success() {
        eyre::bail!(
            "git clone failed for `{source}`: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Remove `<data_dir>/skills/<name>` with strict path-traversal protection.
pub fn remove_skill(data_dir: &Path, name: &str) -> eyre::Result<bool> {
    let name = validate_skill_name(name)?;
    let skills_root = data_dir.join("skills");
    let target = skills_root.join(&name);
    if !target.exists() {
        return Ok(false);
    }
    let canon_root = std::fs::canonicalize(&skills_root)?;
    let canon_target = std::fs::canonicalize(&target)?;
    if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
        eyre::bail!("refusing to remove path outside skills directory");
    }
    std::fs::remove_dir_all(&canon_target)?;
    Ok(true)
}

async fn fetch_skill_markdown(source: &str) -> eyre::Result<String> {
    let is_remote = source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("git@");
    if !is_remote {
        let p = Path::new(source);
        let file = if p.is_dir() {
            p.join("SKILL.md")
        } else {
            p.to_path_buf()
        };
        if !file.is_file() {
            eyre::bail!("no SKILL.md found at {}", file.display());
        }
        return Ok(std::fs::read_to_string(&file)?);
    }

    let allow_private = allow_private_urls(false);
    validate_git_clone_source_and_rev(source, None)?;

    // Fast path 1: direct markdown URL (SSRF-validated + DNS-pinned, redirects disabled, bounded read).
    if (source.starts_with("http://") || source.starts_with("https://"))
        && (source.ends_with(".md") || source.contains("raw.githubusercontent.com"))
    {
        let http = build_safe_http_client(source, allow_private, Duration::from_secs(20))
            .await
            .map_err(|msg| eyre::eyre!("{msg}"))?;
        let resp = http.get(source).send().await?;
        if resp.status().is_success() {
            let bytes = read_bounded_response_bytes(resp, MAX_SKILL_BYTES).await?;
            return Ok(String::from_utf8(bytes)?);
        }
        eyre::bail!("failed to download `{source}`: HTTP {}", resp.status());
    }

    // Fast path 2: GitHub repository -> raw SKILL.md on main/master.
    if let Some((owner, repo)) = parse_github_owner_repo(source) {
        for branch in ["main", "master"] {
            let raw_url =
                format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/SKILL.md");
            if let Ok(http) =
                build_safe_http_client(&raw_url, allow_private, Duration::from_secs(20)).await
                && let Ok(resp) = http.get(&raw_url).send().await
                && resp.status().is_success()
                && let Ok(bytes) = read_bounded_response_bytes(resp, MAX_SKILL_BYTES).await
                && let Ok(text) = String::from_utf8(bytes)
                && !text.trim().is_empty()
            {
                return Ok(text);
            }
        }
    }

    // Fallback: shallow git clone into a temporary directory and read SKILL.md.
    let tmp_dir =
        std::env::temp_dir().join(format!("octos-skill-{}", uuid::Uuid::now_v7().simple()));
    let result = match clone_skill_repo(source, None, &tmp_dir).await {
        Ok(()) => {
            let candidate = tmp_dir.join("SKILL.md");
            match std::fs::symlink_metadata(&candidate) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                    std::fs::read_to_string(&candidate).map_err(eyre::Report::from)
                }
                _ => Err(eyre::eyre!(
                    "repository `{source}` does not contain a regular SKILL.md"
                )),
            }
        }
        Err(err) => Err(err),
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);
    result
}

fn parse_github_owner_repo(raw: &str) -> Option<(String, String)> {
    let url = url::Url::parse(raw).ok()?;
    if url.host_str()? != "github.com" {
        return None;
    }
    let mut segs = url.path_segments()?;
    let owner = segs.next()?.trim();
    let repo = segs.next()?.trim().trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() || segs.next().is_some_and(|s| !s.is_empty()) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

pub fn new_shared_mcp_manager() -> Arc<McpManager> {
    Arc::new(McpManager::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn install_skill_bundle_copies_primary_nested_skills_and_references() {
        let src = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();

        std::fs::write(src.path().join("SKILL.md"), "# Office\nRoot skill").unwrap();
        let nested = src.path().join("skills/pptx/references");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(src.path().join("skills/pptx/SKILL.md"), "# PPTX\nNested").unwrap();
        std::fs::write(nested.join("guide.md"), "Detailed guide").unwrap();

        let installed =
            install_skill_bundle(data.path(), src.path().to_str().unwrap(), None, "office")
                .await
                .unwrap();
        let names: Vec<_> = installed.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["office", "pptx"]);
        assert!(data.path().join("skills/office/SKILL.md").is_file());
        assert!(data.path().join("skills/pptx/SKILL.md").is_file());
        assert_eq!(
            std::fs::read_to_string(data.path().join("skills/pptx/references/guide.md")).unwrap(),
            "Detailed guide"
        );
    }

    #[test]
    fn list_local_skills_includes_bundled_skills_without_shadowing_user_skills() {
        let data = tempfile::tempdir().unwrap();
        let bundled = tempfile::tempdir().unwrap();

        std::fs::create_dir_all(data.path().join("skills/pptx")).unwrap();
        std::fs::write(data.path().join("skills/pptx/SKILL.md"), "# User PPTX").unwrap();

        std::fs::create_dir_all(bundled.path().join("pptx")).unwrap();
        std::fs::write(bundled.path().join("pptx/SKILL.md"), "# Bundled PPTX").unwrap();
        std::fs::create_dir_all(bundled.path().join("designcraft-editorial")).unwrap();
        std::fs::write(
            bundled.path().join("designcraft-editorial/SKILL.md"),
            "# DesignCraft Editorial",
        )
        .unwrap();

        let listed = list_local_skills_with_bundled(&[data.path()], Some(bundled.path()));
        let names: Vec<_> = listed.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["pptx", "designcraft-editorial"]);
        assert_eq!(listed[0].description.as_deref(), Some("User PPTX"));
        assert_eq!(
            listed[1].description.as_deref(),
            Some("DesignCraft Editorial")
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_and_read_local_skills_skip_and_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "TOP_SECRET_CREDENTIAL").unwrap();

        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("skills/good")).unwrap();
        std::fs::create_dir_all(ws.path().join("skills/evil")).unwrap();
        let good_skill = ws.path().join("skills/good/SKILL.md");
        std::fs::write(&good_skill, "# Good Skill\nSafe content").unwrap();

        let evil_agents = ws.path().join("AGENTS.md");
        let evil_root_skill = ws.path().join("SKILL.md");
        let evil_nested_skill = ws.path().join("skills/evil/SKILL.md");
        symlink(&secret, &evil_agents).unwrap();
        symlink(&secret, &evil_root_skill).unwrap();
        symlink(&secret, &evil_nested_skill).unwrap();

        let listed = list_local_skills_with_bundled(&[ws.path()], None);
        let names: Vec<_> = listed.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["good"]);
        assert!(!listed.iter().any(|s| {
            s.description
                .as_deref()
                .unwrap_or_default()
                .contains("TOP_SECRET")
        }));

        let ok = read_confined_skill_file(&[ws.path()], good_skill.to_str().unwrap()).unwrap();
        assert!(ok.contains("Safe content"));
        for bad in [&evil_agents, &evil_root_skill, &evil_nested_skill, &secret] {
            assert!(
                read_confined_skill_file(&[ws.path()], bad.to_str().unwrap()).is_err(),
                "must reject symlink or out-of-root skill read: {}",
                bad.display()
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn install_skill_bundle_skips_symlinks_and_blocks_ssrf_and_option_injection() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "HOST_SECRET_EXFIL").unwrap();

        let src = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("SKILL.md"), "# Safe Skill\nBody").unwrap();
        let refs = src.path().join("references");
        std::fs::create_dir_all(&refs).unwrap();
        std::fs::write(refs.join("ok.md"), "ok").unwrap();
        symlink(&secret, refs.join("evil.md")).unwrap();
        symlink(outside.path(), src.path().join("scripts")).unwrap();

        let installed =
            install_skill_bundle(data.path(), src.path().to_str().unwrap(), None, "safe")
                .await
                .unwrap();
        assert_eq!(installed.len(), 1);
        assert!(data.path().join("skills/safe/references/ok.md").is_file());
        assert!(
            !data.path().join("skills/safe/references/evil.md").exists(),
            "symlinked companion file must never be copied into skills dir"
        );
        assert!(
            !data.path().join("skills/safe/scripts").exists(),
            "symlinked companion dir must never be copied into skills dir"
        );

        assert!(
            fetch_skill_markdown("http://169.254.169.254/latest/meta-data/SKILL.md")
                .await
                .is_err()
        );
        assert!(validate_git_clone_source_and_rev("--upload-pack=touch /tmp/pwn", None).is_err());
        assert!(
            validate_git_clone_source_and_rev("https://github.com/a/b", Some("--upload-pack=id"))
                .is_err()
        );
    }
}
