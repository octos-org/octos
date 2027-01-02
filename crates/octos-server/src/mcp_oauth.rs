//! MCP OAuth 2.1 authorization code + PKCE (S256) flow manager.
//!
//! Implements RFC 9728 Protected Resource Metadata discovery, RFC 8414 / OIDC
//! Authorization Server Metadata discovery, RFC 7591 Dynamic Client Registration
//! (with optional operator env client credentials), encrypted token storage in
//! `octos.db`, transparent refresh-token renewal, and RFC 7009 revocation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use eyre::{Result, bail, eyre};
use octos_harness::net_guard::{
    build_pinned_http_client, read_bounded_response_bytes, validate_http_url_static,
};
use octos_store::Store;
use octos_ui_protocol::{McpConnectorConfig, McpTransport};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::Url;
use uuid::Uuid;

const OAUTH_META_PREFIX: &str = "mcp_oauth:";
const OAUTH_CLIENT_META_PREFIX: &str = "mcp_oauth_client:";
const OAUTH_PROVIDER_META_PREFIX: &str = "mcp_oauth_provider:";
const MAX_OAUTH_HTTP_BYTES: usize = 256 * 1024;
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const OAUTH_DISCOVERY_TOTAL_TIMEOUT: Duration = Duration::from_secs(25);
const OAUTH_PRM_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_AUTH_SERVERS: usize = 4;
const MAX_AS_DISCOVERY_PROBES: usize = 8;
const FLOW_TTL_SECS: i64 = 600;
const MAX_PENDING_FLOWS: usize = 64;
const MAX_PENDING_FLOWS_PER_USER: usize = 8;
const REFRESH_SKEW_SECS: i64 = 60;
const OAUTH_CALLBACK_PATH: &str = "/oauth/mcp/callback";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpOAuthRecord {
    pub connector_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector_url: Option<String>,
    pub resource_url: String,
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_endpoint: Option<String>,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_prefix: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpOAuthStartResult {
    pub flow_id: String,
    pub authorization_url: String,
    pub redirect_uri: String,
    pub completion: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_uri_complete: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_secs: Option<u64>,
}

#[derive(Debug, Clone)]
struct PendingOAuthFlow {
    connector_id: String,
    connector_url: String,
    profile_id: String,
    owner_user_id: String,
    state: String,
    code_verifier: String,
    redirect_uri: String,
    resource_url: String,
    issuer: String,
    iss_parameter_supported: bool,
    authorization_endpoint: String,
    token_endpoint: String,
    revocation_endpoint: Option<String>,
    client_id: String,
    client_secret: Option<String>,
    scope: Option<String>,
    broker_url: Option<String>,
    broker_provider: Option<String>,
    token_header: Option<String>,
    token_prefix: Option<String>,
    feishu_json_token: bool,
    expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct PendingDeviceFlow {
    connector_id: String,
    connector_url: String,
    profile_id: String,
    owner_user_id: String,
    client_id: String,
    device_code: String,
    token_endpoint: String,
    poll_interval_secs: u64,
    scope: Option<String>,
    expires_at: DateTime<Utc>,
}

#[derive(Debug)]
pub enum DevicePollOutcome {
    Pending { poll_interval_secs: u64 },
    Completed(Box<McpOAuthRecord>),
}

#[derive(Debug, Clone)]
pub struct DiscoveredOAuth {
    pub resource_url: String,
    pub issuer: String,
    pub iss_parameter_supported: bool,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub revocation_endpoint: Option<String>,
    pub scopes: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct AuthorizationServerMetadata {
    #[serde(default)]
    issuer: Option<String>,
    #[serde(default)]
    authorization_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint: Option<String>,
    #[serde(default)]
    registration_endpoint: Option<String>,
    #[serde(default)]
    revocation_endpoint: Option<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
}

#[derive(Debug, Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    scope: Option<String>,
}

fn oauth_meta_key(connector_id: &str) -> String {
    format!("{OAUTH_META_PREFIX}{connector_id}")
}

fn load_oauth_record_raw(
    store: &Store,
    connector_id: &str,
) -> Result<Option<(String, McpOAuthRecord)>> {
    let Some(stored) = store.get_meta(&oauth_meta_key(connector_id))? else {
        return Ok(None);
    };
    let decrypted = store.decrypt_secret(&stored)?;
    let rec: McpOAuthRecord = serde_json::from_str(&decrypted)?;
    Ok(Some((stored, rec)))
}

pub fn load_oauth_record(store: &Store, connector_id: &str) -> Result<Option<McpOAuthRecord>> {
    Ok(load_oauth_record_raw(store, connector_id)?.map(|(_, rec)| rec))
}

pub fn has_oauth_record(store: &Store, connector_id: &str) -> bool {
    store
        .get_meta(&oauth_meta_key(connector_id))
        .ok()
        .flatten()
        .is_some()
}

pub fn save_oauth_record(store: &Store, record: &McpOAuthRecord) -> Result<()> {
    let json = serde_json::to_string(record)?;
    let encrypted = store.encrypt_secret(&json)?;
    store.set_meta(&oauth_meta_key(&record.connector_id), &encrypted)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredOAuthClientConfig {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint_origin: Option<String>,
}

fn oauth_client_meta_key(connector_id: &str) -> String {
    format!("{OAUTH_CLIENT_META_PREFIX}{connector_id}")
}

pub fn load_oauth_client_config(
    store: &Store,
    connector_id: &str,
    expected_url: &str,
    expected_token_endpoint: &str,
) -> Result<Option<StoredOAuthClientConfig>> {
    let Some(stored) = store.get_meta(&oauth_client_meta_key(connector_id))? else {
        return Ok(None);
    };
    let decrypted = store.decrypt_secret(&stored)?;
    let cfg: StoredOAuthClientConfig = serde_json::from_str(&decrypted)?;
    // Fail closed if connector_url or token_endpoint_origin is absent (legacy unbound records)
    // or no longer matches the active connector URL / token endpoint origin.
    let Some(ref bound_url) = cfg.connector_url else {
        return Ok(None);
    };
    if !urls_match_for_credential_reuse(bound_url, expected_url) {
        return Ok(None);
    }
    let Some(ref bound_tok_origin) = cfg.token_endpoint_origin else {
        return Ok(None);
    };
    if !origins_equal(bound_tok_origin, expected_token_endpoint) {
        return Ok(None);
    }
    Ok(Some(cfg))
}

pub fn save_oauth_client_config(
    store: &Store,
    connector_id: &str,
    connector_url: &str,
    token_endpoint: &str,
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<()> {
    let tok_origin = Url::parse(token_endpoint.trim())
        .ok()
        .and_then(|u| origin_of(&u).ok());
    let cfg = StoredOAuthClientConfig {
        client_id: client_id.trim().to_string(),
        client_secret: client_secret
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        connector_url: Some(connector_url.trim().to_string()),
        token_endpoint_origin: tok_origin,
    };
    let encrypted = store.encrypt_secret(&serde_json::to_string(&cfg)?)?;
    store.set_meta(&oauth_client_meta_key(connector_id), &encrypted)?;
    Ok(())
}

pub fn delete_oauth_record(store: &Store, connector_id: &str) -> Result<bool> {
    let _ = store.delete_meta(&oauth_client_meta_key(connector_id));
    store.delete_meta(&oauth_meta_key(connector_id))
}

/// Strict URL match for MCP credential/OAuth reuse (same scheme, host, port, normalized path,
/// and exact query string; no embedded credentials).
pub(crate) fn urls_match_for_credential_reuse(a: &str, b: &str) -> bool {
    let Ok(ua) = Url::parse(a.trim()) else {
        return false;
    };
    let Ok(ub) = Url::parse(b.trim()) else {
        return false;
    };
    ua.scheme() == ub.scheme()
        && ua.host() == ub.host()
        && ua.port_or_known_default() == ub.port_or_known_default()
        && ua.path().trim_end_matches('/') == ub.path().trim_end_matches('/')
        && ua.username().is_empty()
        && ub.username().is_empty()
        && ua.password().is_none()
        && ub.password().is_none()
        && ua.query() == ub.query()
}

/// RFC 9728 §3.3 resource identifier match: `resource` must share scheme, host, and port with
/// `mcp_url` (no embedded creds, query, or fragment) and its path must equal `mcp_url`'s path
/// or be a segment-aligned parent prefix of it.
pub(crate) fn resource_matches_mcp_url(resource: &str, mcp_url: &str) -> bool {
    let Ok(res) = Url::parse(resource.trim()) else {
        return false;
    };
    let Ok(mcp) = Url::parse(mcp_url.trim()) else {
        return false;
    };
    if !res.username().is_empty()
        || res.password().is_some()
        || res.query().is_some()
        || res.fragment().is_some()
        || !mcp.username().is_empty()
        || mcp.password().is_some()
    {
        return false;
    }
    if res.scheme() != mcp.scheme()
        || res.host() != mcp.host()
        || res.port_or_known_default() != mcp.port_or_known_default()
    {
        return false;
    }
    let res_path = res.path().trim_end_matches('/');
    let mcp_path = mcp.path().trim_end_matches('/');
    res_path.is_empty()
        || res_path == mcp_path
        || (mcp_path.starts_with(res_path)
            && mcp_path.as_bytes().get(res_path.len()) == Some(&b'/'))
}

fn record_matches_connector_url(record: &McpOAuthRecord, connector_url: &str) -> bool {
    if let Some(ref bound) = record.connector_url
        && !urls_match_for_credential_reuse(bound, connector_url)
    {
        return false;
    }
    resource_matches_mcp_url(&record.resource_url, connector_url)
}

/// Only permit private/loopback OAuth endpoints when BOTH the server allows private URLs
/// (e.g. `--solo`) AND the MCP connector itself targets a private/loopback host. Public MCP
/// servers must never pivot OAuth metadata, DCR, token, or revocation requests to localhost/LAN.
fn oauth_allow_private(mcp_url: &str, allow_private: bool) -> bool {
    allow_private && validate_http_url_static(mcp_url.trim(), false).is_err()
}

fn url_host_is(raw: &str, expected_host: &str) -> bool {
    Url::parse(raw.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case(expected_host)))
        .unwrap_or(false)
}

fn is_google_domain_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h == "google.com"
        || h.ends_with(".google.com")
        || h == "googleapis.com"
        || h.ends_with(".googleapis.com")
}

fn is_google_oauth_server(mcp_url: &str, issuer: &str, endpoint: &str) -> bool {
    let mcp_is_google = Url::parse(mcp_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(is_google_domain_host))
        .unwrap_or(false);
    mcp_is_google
        && (url_host_is(issuer, "accounts.google.com")
            || url_host_is(endpoint, "accounts.google.com")
            || url_host_is(endpoint, "oauth2.googleapis.com"))
}

/// Google Workspace MCP PRMs list both umbrella scopes (`drive`, `documents`, `spreadsheets`,
/// `calendar`, `https://mail.google.com/`) and every granular sub-scope (e.g. `drive.readonly`,
/// `gmail.labels.create`). Keep every distinct umbrella scope while dropping narrower sub-scopes
/// already subsumed by an umbrella scope in the same list.
fn select_google_scopes(scopes: &[String]) -> Option<String> {
    let mut unique: Vec<&str> = Vec::new();
    for raw in scopes {
        let s = raw.trim();
        if !s.is_empty() && !unique.contains(&s) {
            unique.push(s);
        }
    }
    if unique.is_empty() {
        return None;
    }
    let has_full_mail = unique.contains(&"https://mail.google.com/");
    let selected: Vec<&str> = unique
        .iter()
        .copied()
        .filter(|&scope| {
            if has_full_mail && scope.starts_with("https://www.googleapis.com/auth/gmail.") {
                return false;
            }
            !unique.iter().any(|&other| {
                other != scope
                    && scope
                        .strip_prefix(other)
                        .is_some_and(|rest| rest.starts_with('.'))
            })
        })
        .collect();
    if selected.is_empty() {
        Some(unique.join(" "))
    } else {
        Some(selected.join(" "))
    }
}

fn mcp_host_matches_pattern(mcp_host: &str, pattern: &str) -> bool {
    let p = pattern.trim().to_ascii_lowercase();
    if p.is_empty() {
        return false;
    }
    if let Some(suffix) = p.strip_prefix("*.") {
        !suffix.is_empty()
            && mcp_host.len() > suffix.len() + 1
            && mcp_host.ends_with(suffix)
            && mcp_host.as_bytes()[mcp_host.len() - suffix.len() - 1] == b'.'
    } else {
        mcp_host == p
    }
}

fn default_mcp_host_matches_token_host(mcp_host: &str, token_host: &str) -> bool {
    mcp_host == token_host
        || (token_host == "oauth2.googleapis.com" && is_google_domain_host(mcp_host))
}

fn sanitize_oauth_error_body(status: reqwest::StatusCode, body: &[u8]) -> String {
    if let Ok(val) = serde_json::from_slice::<Value>(body) {
        let err = val
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let desc = val
            .get("error_description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let combined = match (err, desc) {
            (Some(e), Some(d)) => Some(format!("{e}: {d}")),
            (Some(e), None) => Some(e.to_string()),
            (None, Some(d)) => Some(d.to_string()),
            (None, None) => None,
        };
        if let Some(msg) = combined {
            let clean: String = msg
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .take(256)
                .collect();
            return format!("HTTP {status} ({})", clean.trim());
        }
    }
    format!("HTTP {status}")
}

/// Fast check whether an HTTPS MCP endpoint advertises RFC 9728 OAuth Protected
/// Resource Metadata (used for servers like Google Workspace MCP whose `tools/list`
/// succeeds with HTTP 200 while `tools/call` requires OAuth Bearer tokens).
pub async fn probe_oauth_protected_resource(mcp_url: &str, allow_private: bool) -> bool {
    let eff_allow_private = oauth_allow_private(mcp_url, allow_private);
    let Ok(parsed) = ensure_oauth_url_allowed(mcp_url, eff_allow_private, "OAuth HTTP connector")
    else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Ok(origin) = origin_of(&parsed) else {
        return false;
    };
    let path = parsed.path().trim_end_matches('/');
    let mut candidates = Vec::new();
    if !path.is_empty() && path != "/" {
        candidates.push(format!(
            "{origin}/.well-known/oauth-protected-resource{path}"
        ));
    }
    candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));
    let probe = async {
        for candidate in candidates {
            if let Ok(val) = fetch_json_bounded(&candidate, eff_allow_private).await
                && let Ok(parsed_prm) = serde_json::from_value::<ProtectedResourceMetadata>(val)
                && !parsed_prm.authorization_servers.is_empty()
                && parsed_prm
                    .resource
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none_or(|res| resource_matches_mcp_url(res, mcp_url))
            {
                return true;
            }
        }
        false
    };
    tokio::time::timeout(OAUTH_PRM_PROBE_TIMEOUT, probe)
        .await
        .unwrap_or(false)
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1" | "[::1]"
    )
}

fn ensure_oauth_url_allowed(raw: &str, allow_private: bool, label: &str) -> Result<Url> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|e| eyre!("invalid {label} URL: {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("{label} URL must not contain embedded credentials");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| eyre!("{label} URL is missing a host"))?;
    match parsed.scheme() {
        "https" => {}
        "http" if allow_private && is_loopback_host(host) => {}
        _ => bail!("{label} must use https"),
    }
    validate_http_url_static(trimmed, allow_private).map_err(|msg| eyre!("{label}: {msg}"))?;
    Ok(parsed)
}

fn encode_form_body(pairs: &[(&str, String)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

fn random_urlsafe_token() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}

fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Parse `resource_metadata="..."` from an HTTP `WWW-Authenticate` header (RFC 9728 §5.1).
pub fn parse_www_authenticate_resource_metadata(header_value: &str) -> Option<String> {
    let lower = header_value.to_ascii_lowercase();
    let idx = lower.find("resource_metadata=")?;
    let rest = header_value.get(idx + "resource_metadata=".len()..)?.trim();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        let val = quoted[..end].trim();
        return (!val.is_empty()).then(|| val.to_string());
    }
    let end = rest
        .find(|c: char| c == ',' || c.is_ascii_whitespace())
        .unwrap_or(rest.len());
    let val = rest[..end].trim();
    (!val.is_empty()).then(|| val.to_string())
}

fn origin_of(url: &Url) -> Result<String> {
    let host = url
        .host_str()
        .ok_or_else(|| eyre!("URL is missing a host"))?;
    Ok(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

async fn fetch_json_bounded(url: &str, allow_private: bool) -> Result<Value> {
    let _ = ensure_oauth_url_allowed(url, allow_private, "OAuth metadata endpoint")?;
    let (client, canonical_url) = build_pinned_http_client(
        url,
        allow_private,
        OAUTH_HTTP_TIMEOUT,
        None,
        Some(OAUTH_HTTP_TIMEOUT),
    )
    .await
    .map_err(|msg| eyre!(msg))?;
    let resp = client
        .get(&canonical_url)
        .header("Accept", "application/json")
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    let bytes = read_bounded_response_bytes(resp, MAX_OAUTH_HTTP_BYTES).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Discover OAuth 2.1 metadata for an HTTP MCP connector per RFC 9728 and RFC 8414.
pub async fn discover_oauth_metadata(
    mcp_url: &str,
    allow_private: bool,
) -> Result<DiscoveredOAuth> {
    tokio::time::timeout(
        OAUTH_DISCOVERY_TOTAL_TIMEOUT,
        discover_oauth_metadata_inner(mcp_url, allow_private),
    )
    .await
    .map_err(|_| eyre!("OAuth metadata discovery timed out"))?
}

async fn discover_oauth_metadata_inner(
    mcp_url: &str,
    allow_private: bool,
) -> Result<DiscoveredOAuth> {
    let eff_allow_private = oauth_allow_private(mcp_url, allow_private);
    let parsed_mcp = ensure_oauth_url_allowed(mcp_url, eff_allow_private, "OAuth HTTP connector")?;
    let mcp_origin = origin_of(&parsed_mcp)?;
    let mcp_path = parsed_mcp.path().trim_end_matches('/');

    // Step 1: Probe the MCP endpoint to pick up any RFC 9728 `WWW-Authenticate` resource_metadata hint.
    let mut prm_candidates: Vec<String> = Vec::new();
    if let Ok((client, canonical_url)) = build_pinned_http_client(
        mcp_url,
        eff_allow_private,
        OAUTH_HTTP_TIMEOUT,
        None,
        Some(OAUTH_HTTP_TIMEOUT),
    )
    .await
    {
        let probe_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "octos", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        if let Ok(resp) = client
            .post(&canonical_url)
            .header("Accept", "application/json, text/event-stream")
            .json(&probe_body)
            .send()
            .await
            && let Some(www) = resp
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
            && let Some(hint_url) = parse_www_authenticate_resource_metadata(www)
        {
            prm_candidates.push(hint_url);
        }
    }

    if !mcp_path.is_empty() && mcp_path != "/" {
        prm_candidates.push(format!(
            "{mcp_origin}/.well-known/oauth-protected-resource{mcp_path}"
        ));
    }
    prm_candidates.push(format!("{mcp_origin}/.well-known/oauth-protected-resource"));

    let mut prm: Option<ProtectedResourceMetadata> = None;
    for candidate in prm_candidates {
        if let Ok(val) = fetch_json_bounded(&candidate, eff_allow_private).await
            && let Ok(parsed) = serde_json::from_value::<ProtectedResourceMetadata>(val)
            && !parsed.authorization_servers.is_empty()
        {
            // RFC 9728 §3.3: reject PRM documents claiming an unrelated resource identifier.
            if let Some(res) = parsed
                .resource
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !resource_matches_mcp_url(res, mcp_url)
            {
                bail!("OAuth protected resource metadata 'resource' does not match connector URL");
            }
            prm = Some(parsed);
            break;
        }
    }

    // Step 2: Fetch RFC 8414 / OIDC Authorization Server Metadata.
    let mut as_candidates: Vec<(String, String)> = Vec::new();
    let mut scopes: Vec<String> = Vec::new();
    let mut resource_url = mcp_url.trim().to_string();

    if let Some(meta) = prm {
        if let Some(res) = meta
            .resource
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            resource_url = res;
        }
        scopes = meta.scopes_supported;
        for auth_srv in meta
            .authorization_servers
            .into_iter()
            .take(MAX_AUTH_SERVERS)
        {
            let trimmed = auth_srv.trim().trim_end_matches('/');
            if let Ok(u) =
                ensure_oauth_url_allowed(trimmed, eff_allow_private, "OAuth authorization_server")
                && let Ok(as_origin) = origin_of(&u)
            {
                let expected_issuer = trimmed.to_string();
                let as_path = u.path().trim_end_matches('/');
                if !as_path.is_empty() && as_path != "/" {
                    as_candidates.push((
                        expected_issuer.clone(),
                        format!("{as_origin}/.well-known/oauth-authorization-server{as_path}"),
                    ));
                    as_candidates.push((
                        expected_issuer.clone(),
                        format!("{as_origin}/.well-known/openid-configuration{as_path}"),
                    ));
                    as_candidates.push((
                        expected_issuer,
                        format!("{trimmed}/.well-known/openid-configuration"),
                    ));
                } else {
                    as_candidates.push((
                        expected_issuer.clone(),
                        format!("{as_origin}/.well-known/oauth-authorization-server"),
                    ));
                    as_candidates.push((
                        expected_issuer,
                        format!("{as_origin}/.well-known/openid-configuration"),
                    ));
                }
            }
        }
    } else {
        as_candidates.push((
            mcp_origin.clone(),
            format!("{mcp_origin}/.well-known/oauth-authorization-server"),
        ));
        as_candidates.push((
            mcp_origin.clone(),
            format!("{mcp_origin}/.well-known/openid-configuration"),
        ));
    }

    let mut discovered_as: Option<(String, AuthorizationServerMetadata)> = None;
    for (expected_issuer, candidate) in as_candidates.into_iter().take(MAX_AS_DISCOVERY_PROBES) {
        if let Ok(val) = fetch_json_bounded(&candidate, eff_allow_private).await
            && let Ok(parsed) = serde_json::from_value::<AuthorizationServerMetadata>(val)
            && parsed.authorization_endpoint.is_some()
            && parsed.token_endpoint.is_some()
        {
            // RFC 8414 §3.3: returned metadata issuer must match the queried AS issuer.
            let Some(ref reported_issuer) = parsed.issuer else {
                continue;
            };
            if reported_issuer.trim().trim_end_matches('/') != expected_issuer.trim_end_matches('/')
            {
                continue;
            }
            discovered_as = Some((reported_issuer.trim().to_string(), parsed));
            break;
        }
    }

    let Some((issuer, as_meta)) = discovered_as else {
        bail!("No authorization support detected via OAuth metadata discovery");
    };
    let authorization_endpoint = as_meta
        .authorization_endpoint
        .ok_or_else(|| eyre!("No authorization support detected via OAuth metadata discovery"))?;
    let token_endpoint = as_meta
        .token_endpoint
        .ok_or_else(|| eyre!("No authorization support detected via OAuth metadata discovery"))?;

    let _ = ensure_oauth_url_allowed(
        &authorization_endpoint,
        eff_allow_private,
        "OAuth authorization_endpoint",
    )?;
    let _ = ensure_oauth_url_allowed(&token_endpoint, eff_allow_private, "OAuth token_endpoint")?;
    if let Some(ref reg) = as_meta.registration_endpoint {
        let _ = ensure_oauth_url_allowed(reg, eff_allow_private, "OAuth registration_endpoint")?;
    }
    if let Some(ref rev) = as_meta.revocation_endpoint {
        let _ = ensure_oauth_url_allowed(rev, eff_allow_private, "OAuth revocation_endpoint")?;
    }

    if scopes.is_empty() {
        scopes = as_meta.scopes_supported;
    }

    Ok(DiscoveredOAuth {
        resource_url,
        issuer,
        iss_parameter_supported: as_meta.authorization_response_iss_parameter_supported,
        authorization_endpoint,
        token_endpoint,
        registration_endpoint: as_meta.registration_endpoint,
        revocation_endpoint: as_meta.revocation_endpoint,
        scopes,
    })
}

fn env_client_credentials_for_token_endpoint(
    mcp_url: &str,
    token_endpoint: &str,
) -> Option<(String, Option<String>)> {
    let mcp_host = Url::parse(mcp_url.trim())
        .ok()?
        .host_str()?
        .to_ascii_lowercase();
    let parsed = Url::parse(token_endpoint.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let origin = origin_of(&parsed).ok()?.to_ascii_lowercase();

    // 1. Exact origin/host JSON map (`OCTOS_MCP_OAUTH_CLIENTS_JSON`), immune to `.`/`-` collisions
    //    and constrained to authorized MCP connector hosts so third-party MCP servers cannot
    //    borrow operator OAuth credentials (e.g. Google Workspace) as a confused deputy.
    if let Ok(raw_json) = std::env::var("OCTOS_MCP_OAUTH_CLIENTS_JSON")
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw_json.trim())
    {
        for key in [&origin, &host] {
            if let Some(entry) = map.get(key)
                && let Some(cid) = entry
                    .get("client_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                let mcp_allowed = match entry.get("allowed_mcp_hosts").and_then(Value::as_array) {
                    Some(arr) => arr
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|pat| mcp_host_matches_pattern(&mcp_host, pat)),
                    None => default_mcp_host_matches_token_host(&mcp_host, &host),
                };
                if !mcp_allowed {
                    continue;
                }
                let secret = entry
                    .get("client_secret")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                return Some((cid.to_string(), secret));
            }
        }
    }

    // 2. Host-scoped env vars matched against BOTH the AS token endpoint host (no `-` to prevent
    //    `api-github.com` vs `api.github.com` collisions) AND an authorized MCP connector host.
    if host.contains('-') || !default_mcp_host_matches_token_host(&mcp_host, &host) {
        return None;
    }
    let normalized: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let host_id = std::env::var(format!("OCTOS_MCP_OAUTH_{normalized}_CLIENT_ID"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let secret = std::env::var(format!("OCTOS_MCP_OAUTH_{normalized}_CLIENT_SECRET"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some((host_id, secret))
}

async fn resolve_client_credentials(
    mcp_url: &str,
    meta: &DiscoveredOAuth,
    redirect_uri: &str,
    allow_private: bool,
) -> Result<(String, Option<String>)> {
    if let Some(creds) = env_client_credentials_for_token_endpoint(mcp_url, &meta.token_endpoint) {
        return Ok(creds);
    }

    let Some(ref reg_url) = meta.registration_endpoint else {
        bail!(
            "OAuth server does not advertise Dynamic Client Registration (registration_endpoint); provide a custom OAuth client_id, configure OCTOS_MCP_OAUTH_CLIENTS_JSON, or use a Bearer token header"
        );
    };

    let (client, canonical_url) = build_pinned_http_client(
        reg_url,
        allow_private,
        OAUTH_HTTP_TIMEOUT,
        None,
        Some(OAUTH_HTTP_TIMEOUT),
    )
    .await
    .map_err(|msg| eyre!(msg))?;

    let mut payload = json!({
        "client_name": "Octos",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });

    let mut resp = client
        .post(&canonical_url)
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await?;

    if resp.status().as_u16() == 400
        && let Some(obj) = payload.as_object_mut()
    {
        obj.remove("token_endpoint_auth_method");
        resp = client
            .post(&canonical_url)
            .header("Accept", "application/json")
            .json(&payload)
            .send()
            .await?;
    }

    if !resp.status().is_success() {
        let status = resp.status();
        let body = read_bounded_response_bytes(resp, 4096)
            .await
            .unwrap_or_default();
        bail!(
            "OAuth Dynamic Client Registration failed: {}",
            sanitize_oauth_error_body(status, &body)
        );
    }

    let bytes = read_bounded_response_bytes(resp, MAX_OAUTH_HTTP_BYTES).await?;
    let body: Value = serde_json::from_slice(&bytes)?;
    let client_id = body
        .get("client_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("OAuth registration response missing client_id"))?
        .to_string();
    let client_secret = body
        .get("client_secret")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok((client_id, client_secret))
}

fn origins_equal(a: &str, b: &str) -> bool {
    let Ok(ua) = Url::parse(a.trim()) else {
        return false;
    };
    let Ok(ub) = Url::parse(b.trim()) else {
        return false;
    };
    ua.scheme() == ub.scheme()
        && ua.host() == ub.host()
        && ua.port_or_known_default() == ub.port_or_known_default()
}

fn validate_redirect_uri(
    raw: Option<&str>,
    connection_origin: Option<&str>,
) -> Result<(String, &'static str)> {
    let Some(uri) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((
            format!("http://127.0.0.1:0{OAUTH_CALLBACK_PATH}"),
            "manual_callback_url",
        ));
    };
    let parsed = Url::parse(uri).map_err(|e| eyre!("invalid redirect_uri: {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("redirect_uri must not contain credentials");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("redirect_uri must not contain query parameters or fragments");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| eyre!("redirect_uri missing host"))?;
    if parsed.path() != OAUTH_CALLBACK_PATH {
        bail!("redirect_uri path must be {OAUTH_CALLBACK_PATH}");
    }
    let loopback = is_loopback_host(host);
    if loopback {
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            bail!("redirect_uri origin is not allowed");
        }
    } else {
        if parsed.scheme() != "https" {
            bail!("redirect_uri origin is not allowed");
        }
        let redirect_origin = origin_of(&parsed)?;
        let allowed_by_cors = crate::auth::is_allowed_browser_origin(&redirect_origin);
        let allowed_by_conn =
            connection_origin.is_some_and(|co| origins_equal(co, &redirect_origin));
        if !allowed_by_cors && !allowed_by_conn {
            bail!("redirect_uri origin is not allowed");
        }
    }
    Ok((parsed.into(), "web_origin"))
}

/// Detect canonical well-known OAuth provider family for an MCP endpoint URL.
pub fn oauth_provider_for_url(raw_url: &str) -> Option<&'static str> {
    let parsed = Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if is_google_domain_host(&host) {
        Some("google")
    } else if host == "api.githubcopilot.com"
        || host == "github.com"
        || host.ends_with(".github.com")
        || host.ends_with(".githubcopilot.com")
    {
        Some("github")
    } else if host == "mcp.feishu.cn"
        || host == "open.feishu.cn"
        || host.ends_with(".feishu.cn")
        || host == "mcp.larksuite.com"
        || host == "open.larksuite.com"
        || host.ends_with(".larksuite.com")
    {
        Some("feishu")
    } else if host == "slack.com" || host.ends_with(".slack.com") {
        Some("slack")
    } else {
        None
    }
}

/// Optional configured stateless OAuth broker base URL (`OCTOS_OAUTH_BROKER_URL` or
/// compile-time `OCTOS_DEFAULT_OAUTH_BROKER_URL`). Setting `OCTOS_OAUTH_BROKER_URL=""`
/// explicitly disables hosted broker mode for air-gapped / local-only privacy.
pub fn oauth_broker_url() -> Option<String> {
    match std::env::var("OCTOS_OAUTH_BROKER_URL") {
        Ok(val) => {
            let trimmed = val.trim().trim_end_matches('/').to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        Err(_) => option_env!("OCTOS_DEFAULT_OAUTH_BROKER_URL")
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty()),
    }
}

fn provider_meta_key(profile_id: &str, provider: &str) -> String {
    format!(
        "{OAUTH_PROVIDER_META_PREFIX}{}:{}",
        profile_id.trim(),
        provider.trim().to_ascii_lowercase()
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredProviderOAuthClient {
    pub provider: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
}

/// Parse a raw Google Cloud Console `client_secret_*.json` (both `"web"` and `"installed"`
/// Desktop app formats) into `(client_id, client_secret)`.
pub fn parse_google_credentials_json(raw: &str) -> Result<(String, Option<String>)> {
    let val: serde_json::Value = serde_json::from_str(raw.trim())
        .map_err(|e| eyre!("invalid Google OAuth credentials JSON: {e}"))?;
    let section = val
        .get("web")
        .or_else(|| val.get("installed"))
        .unwrap_or(&val);
    let client_id = section
        .get("client_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("Google credentials JSON missing `client_id`"))?
        .to_string();
    let client_secret = section
        .get("client_secret")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok((client_id, client_secret))
}

pub fn save_provider_oauth_client(
    store: &Store,
    profile_id: &str,
    provider: &str,
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<()> {
    let cid = client_id.trim();
    if cid.is_empty() {
        bail!("OAuth client_id must not be empty");
    }
    let prov = provider.trim().to_ascii_lowercase();
    if !matches!(prov.as_str(), "google" | "github" | "feishu" | "slack") {
        bail!("unsupported OAuth provider `{provider}`");
    }
    let cfg = StoredProviderOAuthClient {
        provider: prov.clone(),
        client_id: cid.to_string(),
        client_secret: client_secret
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
    };
    let encrypted = store.encrypt_secret(&serde_json::to_string(&cfg)?)?;
    store.set_meta(&provider_meta_key(profile_id, &prov), &encrypted)?;
    Ok(())
}

pub fn load_provider_oauth_client(
    store: &Store,
    profile_id: &str,
    provider: &str,
) -> Result<Option<StoredProviderOAuthClient>> {
    let Some(raw) = store.get_meta(&provider_meta_key(profile_id, provider))? else {
        return Ok(None);
    };
    let decrypted = store.decrypt_secret(&raw)?;
    let cfg: StoredProviderOAuthClient = serde_json::from_str(&decrypted)?;
    if cfg.client_id.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(cfg))
}

/// Load a shared profile-scoped provider OAuth credential, automatically bootstrapping from
/// any already-configured sibling connector of the same provider (e.g. if Gmail already has
/// Google OAuth credentials saved, Drive/Calendar/Docs/Sheets inherit them automatically).
pub fn load_provider_oauth_client_with_bootstrap(
    store: &Store,
    profile_id: &str,
    provider: &str,
) -> Option<StoredProviderOAuthClient> {
    if let Ok(Some(cfg)) = load_provider_oauth_client(store, profile_id, provider) {
        return Some(cfg);
    }
    let connectors = store.list_mcp_connectors(profile_id).ok()?;
    for conn in connectors {
        let McpTransport::Http { ref url, .. } = conn.transport else {
            continue;
        };
        if oauth_provider_for_url(url) != Some(provider) {
            continue;
        }
        if let Ok(Some(raw)) = store.get_meta(&oauth_client_meta_key(&conn.id))
            && let Ok(dec) = store.decrypt_secret(&raw)
            && let Ok(saved) = serde_json::from_str::<StoredOAuthClientConfig>(&dec)
            && !saved.client_id.trim().is_empty()
        {
            return Some(StoredProviderOAuthClient {
                provider: provider.to_string(),
                client_id: saved.client_id,
                client_secret: saved.client_secret,
            });
        }
        if let Ok(Some(rec)) = load_oauth_record(store, &conn.id)
            && !rec.client_id.trim().is_empty()
        {
            return Some(StoredProviderOAuthClient {
                provider: provider.to_string(),
                client_id: rec.client_id,
                client_secret: rec.client_secret,
            });
        }
    }
    None
}

pub fn delete_provider_oauth_client(
    store: &Store,
    profile_id: &str,
    provider: &str,
) -> Result<bool> {
    store.delete_meta(&provider_meta_key(profile_id, provider))
}

pub fn list_provider_oauth_clients(store: &Store, profile_id: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for prov in ["google", "github", "feishu", "slack"] {
        if let Some(cfg) = load_provider_oauth_client_with_bootstrap(store, profile_id, prov) {
            let masked_id = if cfg.client_id.len() > 14 {
                format!(
                    "{}…{}",
                    &cfg.client_id[..8],
                    &cfg.client_id[cfg.client_id.len() - 6..]
                )
            } else {
                cfg.client_id.clone()
            };
            out.push(serde_json::json!({
                "provider": prov,
                "configured": true,
                "has_secret": cfg.client_secret.is_some(),
                "client_id_hint": masked_id,
            }));
        }
    }
    out
}

fn resolve_github_device_client_id(
    store: &Store,
    profile_id: &str,
    explicit_id: Option<&str>,
) -> Option<String> {
    if let Some(cid) = explicit_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(cid.to_string());
    }
    if let Ok(val) = std::env::var("OCTOS_GITHUB_OAUTH_CLIENT_ID")
        && !val.trim().is_empty()
    {
        return Some(val.trim().to_string());
    }
    if let Some(val) = option_env!("OCTOS_DEFAULT_GITHUB_CLIENT_ID")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_string());
    }
    load_provider_oauth_client_with_bootstrap(store, profile_id, "github").map(|c| c.client_id)
}

/// Inspect server-side OAuth readiness for a connector so the Web UI knows whether
/// 1-click sign-in is immediately available (`broker`, `device_code`, `provider`,
/// `custom_client`, `env`, `dcr`) or if a user-supplied Client ID is still needed.
pub fn inspect_oauth_ready_mode(
    store: &Store,
    connector: &McpConnectorConfig,
    profile_id: &str,
) -> (Option<String>, Option<String>) {
    let McpTransport::Http { ref url, .. } = connector.transport else {
        return (None, None);
    };
    let provider = oauth_provider_for_url(url);
    let prov_owned = provider.map(ToOwned::to_owned);

    if let Some(prov) = provider {
        if oauth_broker_url().is_some() {
            return (prov_owned, Some("broker".into()));
        }
        if prov == "github" && resolve_github_device_client_id(store, profile_id, None).is_some() {
            return (prov_owned, Some("device_code".into()));
        }
        if load_provider_oauth_client_with_bootstrap(store, profile_id, prov).is_some() {
            return (prov_owned, Some("provider".into()));
        }
        if let Ok(Some(_)) = store.get_meta(&oauth_client_meta_key(&connector.id)) {
            return (prov_owned, Some("custom_client".into()));
        }
        let token_ep = match prov {
            "google" => "https://oauth2.googleapis.com/token",
            "github" => "https://github.com/login/oauth/access_token",
            "slack" => "https://slack.com/api/oauth.v2.access",
            "feishu" => "https://open.feishu.cn/open-apis/authen/v2/oauth/token",
            _ => "",
        };
        if !token_ep.is_empty()
            && env_client_credentials_for_token_endpoint(url, token_ep).is_some()
        {
            return (prov_owned, Some("env".into()));
        }
        return (prov_owned, Some("client_id_required".into()));
    }

    if store
        .get_meta(&oauth_client_meta_key(&connector.id))
        .ok()
        .flatten()
        .is_some()
    {
        return (None, Some("custom_client".into()));
    }
    (None, Some("dcr".into()))
}

/// Manages active MCP OAuth 2.1 authorization flows and per-connector token refresh locking.
#[derive(Default)]
pub struct McpOAuthManager {
    flows: Mutex<HashMap<String, PendingOAuthFlow>>,
    device_flows: Mutex<HashMap<String, PendingDeviceFlow>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl McpOAuthManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn refresh_lock_for(&self, connector_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.refresh_locks.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() > 256 {
            guard.retain(|_, v| Arc::strong_count(v) > 1);
        }
        guard
            .entry(connector_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn cancel_connector_flows(&self, connector_id: &str) {
        {
            let mut guard = self.flows.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|_, f| f.connector_id != connector_id);
        }
        {
            let mut guard = self.device_flows.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|_, f| f.connector_id != connector_id);
        }
        {
            let mut locks = self.refresh_locks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(lock) = locks.get(connector_id)
                && Arc::strong_count(lock) == 1
            {
                locks.remove(connector_id);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_flow(
        &self,
        store: &Store,
        connector: &McpConnectorConfig,
        profile_id: &str,
        owner_user_id: &str,
        redirect_uri: Option<&str>,
        connection_origin: Option<&str>,
        custom_client_id: Option<&str>,
        custom_client_secret: Option<&str>,
        allow_private: bool,
    ) -> Result<McpOAuthStartResult> {
        let McpTransport::Http { ref url, .. } = connector.transport else {
            bail!("OAuth requires an HTTP connector");
        };
        let eff_allow_private = oauth_allow_private(url, allow_private);
        let provider = oauth_provider_for_url(url);
        let explicit_id = custom_client_id.map(str::trim).filter(|s| !s.is_empty());
        let explicit_secret = custom_client_secret
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // Path A: Stateless OAuth Broker (1-click zero-config for Google / GitHub / Slack / Feishu)
        if explicit_id.is_none()
            && let Some(prov) = provider
            && let Some(broker_base) = oauth_broker_url()
        {
            let (redirect, completion) = validate_redirect_uri(redirect_uri, connection_origin)?;
            let scopes = if prov == "google" {
                discover_oauth_metadata(url, eff_allow_private)
                    .await
                    .ok()
                    .and_then(|m| select_google_scopes(&m.scopes))
            } else {
                None
            };
            let state = random_urlsafe_token();
            let code_verifier = random_urlsafe_token();
            let code_challenge = pkce_s256_challenge(&code_verifier);
            let broker_start_url = format!("{broker_base}/v1/oauth/start");
            let broker_allow_priv = allow_private || broker_base.starts_with("http://127.0.0.1");
            let (client, canonical_url) = build_pinned_http_client(
                &broker_start_url,
                broker_allow_priv,
                OAUTH_HTTP_TIMEOUT,
                None,
                Some(OAUTH_HTTP_TIMEOUT),
            )
            .await
            .map_err(|msg| eyre!("OAuth broker start failed: {msg}"))?;
            let resp = client
                .post(&canonical_url)
                .header("Accept", "application/json")
                .json(&serde_json::json!({
                    "provider": prov,
                    "scopes": scopes,
                    "code_challenge": code_challenge,
                    "local_state": state,
                    "return_uri": redirect,
                }))
                .send()
                .await
                .map_err(|e| eyre!("OAuth broker start failed: {}", e.without_url()))?;
            if resp.status().is_success() {
                let bytes = read_bounded_response_bytes(resp, MAX_OAUTH_HTTP_BYTES).await?;
                let val: serde_json::Value = serde_json::from_slice(&bytes)?;
                if let Some(auth_url) = val
                    .get("authorization_url")
                    .and_then(serde_json::Value::as_str)
                {
                    let flow_id = format!("mof_{}", Uuid::now_v7().simple());
                    let expires_at = Utc::now() + chrono::Duration::seconds(FLOW_TTL_SECS);
                    let (token_header, token_prefix) = if prov == "feishu" {
                        (Some("X-Lark-MCP-UAT".to_string()), Some(String::new()))
                    } else {
                        (None, None)
                    };
                    let flow = PendingOAuthFlow {
                        connector_id: connector.id.clone(),
                        connector_url: url.trim().to_string(),
                        profile_id: profile_id.to_string(),
                        owner_user_id: owner_user_id.to_string(),
                        state,
                        code_verifier,
                        redirect_uri: redirect.clone(),
                        resource_url: url.trim().to_string(),
                        issuer: broker_base.clone(),
                        iss_parameter_supported: false,
                        authorization_endpoint: auth_url.to_string(),
                        token_endpoint: format!("{broker_base}/v1/oauth/exchange"),
                        revocation_endpoint: None,
                        client_id: format!("broker:{prov}"),
                        client_secret: None,
                        scope: scopes,
                        broker_url: Some(broker_base),
                        broker_provider: Some(prov.to_string()),
                        token_header,
                        token_prefix,
                        feishu_json_token: false,
                        expires_at,
                    };
                    self.store_pending_flow(flow_id.clone(), flow)?;
                    return Ok(McpOAuthStartResult {
                        flow_id,
                        authorization_url: auth_url.to_string(),
                        redirect_uri: redirect,
                        completion: completion.to_string(),
                        expires_at: expires_at.to_rfc3339(),
                        user_code: None,
                        verification_uri: None,
                        verification_uri_complete: None,
                        poll_interval_secs: None,
                        expires_in_secs: None,
                    });
                }
            }
        }

        // Path B: GitHub RFC 8628 Device Flow (zero client_secret, zero redirect URI!)
        if provider == Some("github")
            && explicit_secret.is_none()
            && let Some(gh_client_id) =
                resolve_github_device_client_id(store, profile_id, explicit_id)
        {
            if let Some(cid) = explicit_id {
                let _ = save_provider_oauth_client(store, profile_id, "github", cid, None);
            }
            return self
                .start_github_device_flow(
                    connector,
                    url,
                    profile_id,
                    owner_user_id,
                    &gh_client_id,
                    eff_allow_private,
                )
                .await;
        }

        // Path C: Feishu / Lark MCP UAT OAuth (non-RFC-9728, injects `X-Lark-MCP-UAT`)
        if provider == Some("feishu") {
            let (redirect, completion) = validate_redirect_uri(redirect_uri, connection_origin)?;
            let is_lark = url.to_ascii_lowercase().contains("larksuite.com");
            let base = if is_lark {
                "https://open.larksuite.com"
            } else {
                "https://open.feishu.cn"
            };
            let auth_ep = format!("{base}/open-apis/authen/v1/authorize");
            let tok_ep = format!("{base}/open-apis/authen/v2/oauth/token");
            let (client_id, client_secret) = if let Some(cid) = explicit_id {
                let _ =
                    save_provider_oauth_client(store, profile_id, "feishu", cid, explicit_secret);
                (cid.to_string(), explicit_secret.map(ToOwned::to_owned))
            } else if let Some(prov_cfg) =
                load_provider_oauth_client_with_bootstrap(store, profile_id, "feishu")
            {
                (prov_cfg.client_id, prov_cfg.client_secret)
            } else if let Ok(Some(saved_cfg)) =
                load_oauth_client_config(store, &connector.id, url, &tok_ep)
            {
                (saved_cfg.client_id, saved_cfg.client_secret)
            } else if let Some(env_creds) = env_client_credentials_for_token_endpoint(url, &tok_ep)
            {
                env_creds
            } else {
                bail!(
                    "Feishu MCP requires a Feishu App ID & App Secret (configure once in Provider OAuth or connect a Feishu IM channel)"
                );
            };
            let state = random_urlsafe_token();
            let code_verifier = random_urlsafe_token();
            let code_challenge = pkce_s256_challenge(&code_verifier);
            let mut auth_url = Url::parse(&auth_ep)?;
            {
                let mut q = auth_url.query_pairs_mut();
                q.append_pair("app_id", &client_id);
                q.append_pair("client_id", &client_id);
                q.append_pair("redirect_uri", &redirect);
                q.append_pair("response_type", "code");
                q.append_pair("state", &state);
                q.append_pair("code_challenge", &code_challenge);
                q.append_pair("code_challenge_method", "S256");
            }
            let flow_id = format!("mof_{}", Uuid::now_v7().simple());
            let expires_at = Utc::now() + chrono::Duration::seconds(FLOW_TTL_SECS);
            let flow = PendingOAuthFlow {
                connector_id: connector.id.clone(),
                connector_url: url.trim().to_string(),
                profile_id: profile_id.to_string(),
                owner_user_id: owner_user_id.to_string(),
                state,
                code_verifier,
                redirect_uri: redirect.clone(),
                resource_url: url.trim().to_string(),
                issuer: base.to_string(),
                iss_parameter_supported: false,
                authorization_endpoint: auth_ep,
                token_endpoint: tok_ep,
                revocation_endpoint: None,
                client_id,
                client_secret,
                scope: None,
                broker_url: None,
                broker_provider: None,
                token_header: Some("X-Lark-MCP-UAT".to_string()),
                token_prefix: Some(String::new()),
                feishu_json_token: true,
                expires_at,
            };
            self.store_pending_flow(flow_id.clone(), flow)?;
            return Ok(McpOAuthStartResult {
                flow_id,
                authorization_url: auth_url.into(),
                redirect_uri: redirect,
                completion: completion.to_string(),
                expires_at: expires_at.to_rfc3339(),
                user_code: None,
                verification_uri: None,
                verification_uri_complete: None,
                poll_interval_secs: None,
                expires_in_secs: None,
            });
        }

        // Path D: Standard MCP OAuth 2.1 (with profile-scoped shared provider credential inheritance)
        let (redirect, completion) = validate_redirect_uri(redirect_uri, connection_origin)?;
        let meta = discover_oauth_metadata(url, eff_allow_private).await?;
        let (client_id, client_secret) = if let Some(cid) = explicit_id {
            let _ = save_oauth_client_config(
                store,
                &connector.id,
                url,
                &meta.token_endpoint,
                cid,
                explicit_secret,
            );
            // Also share across sibling connectors of the same provider (e.g. all 5 Google Workspace MCPs).
            if let Some(prov) = provider {
                let _ = save_provider_oauth_client(store, profile_id, prov, cid, explicit_secret);
            }
            (cid.to_string(), explicit_secret.map(ToOwned::to_owned))
        } else if let Ok(Some(saved_cfg)) =
            load_oauth_client_config(store, &connector.id, url, &meta.token_endpoint)
        {
            (saved_cfg.client_id, saved_cfg.client_secret)
        } else if let Some(prov) = provider
            && let Some(shared_cfg) =
                load_provider_oauth_client_with_bootstrap(store, profile_id, prov)
        {
            (shared_cfg.client_id, shared_cfg.client_secret)
        } else {
            resolve_client_credentials(url, &meta, &redirect, eff_allow_private).await?
        };

        let state = random_urlsafe_token();
        let code_verifier = random_urlsafe_token();
        let code_challenge = pkce_s256_challenge(&code_verifier);
        let is_google_as = is_google_oauth_server(url, &meta.issuer, &meta.authorization_endpoint);
        let scope = if meta.scopes.is_empty() {
            None
        } else if is_google_as {
            select_google_scopes(&meta.scopes)
        } else {
            Some(meta.scopes.join(" "))
        };

        let mut auth_url = Url::parse(&meta.authorization_endpoint)?;
        {
            let mut q = auth_url.query_pairs_mut();
            q.append_pair("response_type", "code");
            q.append_pair("client_id", &client_id);
            q.append_pair("redirect_uri", &redirect);
            q.append_pair("code_challenge", &code_challenge);
            q.append_pair("code_challenge_method", "S256");
            q.append_pair("state", &state);
            if is_google_as {
                q.append_pair("access_type", "offline");
                q.append_pair("prompt", "consent");
            } else {
                q.append_pair("resource", &meta.resource_url);
            }
            if let Some(ref sc) = scope {
                q.append_pair("scope", sc);
            }
        }

        let flow_id = format!("mof_{}", Uuid::now_v7().simple());
        let expires_at = Utc::now() + chrono::Duration::seconds(FLOW_TTL_SECS);
        let flow = PendingOAuthFlow {
            connector_id: connector.id.clone(),
            connector_url: url.trim().to_string(),
            profile_id: profile_id.to_string(),
            owner_user_id: owner_user_id.to_string(),
            state,
            code_verifier,
            redirect_uri: redirect.clone(),
            resource_url: meta.resource_url,
            issuer: meta.issuer,
            iss_parameter_supported: meta.iss_parameter_supported,
            authorization_endpoint: meta.authorization_endpoint,
            token_endpoint: meta.token_endpoint,
            revocation_endpoint: meta.revocation_endpoint,
            client_id,
            client_secret,
            scope,
            broker_url: None,
            broker_provider: None,
            token_header: None,
            token_prefix: None,
            feishu_json_token: false,
            expires_at,
        };
        self.store_pending_flow(flow_id.clone(), flow)?;

        Ok(McpOAuthStartResult {
            flow_id,
            authorization_url: auth_url.into(),
            redirect_uri: redirect,
            completion: completion.to_string(),
            expires_at: expires_at.to_rfc3339(),
            user_code: None,
            verification_uri: None,
            verification_uri_complete: None,
            poll_interval_secs: None,
            expires_in_secs: None,
        })
    }

    fn store_pending_flow(&self, flow_id: String, flow: PendingOAuthFlow) -> Result<()> {
        let mut guard = self.flows.lock().unwrap_or_else(|e| e.into_inner());
        let now = Utc::now();
        guard.retain(|_, f| f.expires_at > now);
        guard.retain(|_, f| {
            !(f.connector_id == flow.connector_id && f.owner_user_id == flow.owner_user_id)
        });
        let user_flows = guard
            .iter()
            .filter(|(_, f)| f.owner_user_id == flow.owner_user_id)
            .count();
        if user_flows >= MAX_PENDING_FLOWS_PER_USER
            && let Some(oldest_user_key) = guard
                .iter()
                .filter(|(_, f)| f.owner_user_id == flow.owner_user_id)
                .min_by_key(|(_, f)| f.expires_at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_user_key);
        }
        if guard.len() >= MAX_PENDING_FLOWS {
            bail!("too many active OAuth flows; retry shortly");
        }
        guard.insert(flow_id, flow);
        Ok(())
    }

    async fn start_github_device_flow(
        &self,
        connector: &McpConnectorConfig,
        connector_url: &str,
        profile_id: &str,
        owner_user_id: &str,
        client_id: &str,
        allow_private: bool,
    ) -> Result<McpOAuthStartResult> {
        let device_ep = "https://github.com/login/device/code";
        let (client, canonical_url) = build_pinned_http_client(
            device_ep,
            allow_private,
            OAUTH_HTTP_TIMEOUT,
            None,
            Some(OAUTH_HTTP_TIMEOUT),
        )
        .await
        .map_err(|msg| eyre!("GitHub device flow start failed: {msg}"))?;
        let scope = "read:user repo read:org";
        let resp = client
            .post(&canonical_url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(encode_form_body(&[
                ("client_id", client_id.to_string()),
                ("scope", scope.to_string()),
            ]))
            .send()
            .await
            .map_err(|e| eyre!("GitHub device flow start failed: {}", e.without_url()))?;
        if !resp.status().is_success() {
            let st = resp.status();
            let body = read_bounded_response_bytes(resp, 4096)
                .await
                .unwrap_or_default();
            bail!(
                "GitHub device flow failed: {}",
                sanitize_oauth_error_body(st, &body)
            );
        }
        let bytes = read_bounded_response_bytes(resp, MAX_OAUTH_HTTP_BYTES).await?;
        let val: serde_json::Value = serde_json::from_slice(&bytes)?;
        if let Some(err) = val.get("error").and_then(serde_json::Value::as_str) {
            let desc = val
                .get("error_description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(err);
            bail!("GitHub device flow rejected: {desc}");
        }
        let device_code = val
            .get("device_code")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| eyre!("GitHub device flow missing device_code"))?
            .to_string();
        let user_code = val
            .get("user_code")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| eyre!("GitHub device flow missing user_code"))?
            .to_string();
        let verification_uri = val
            .get("verification_uri")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("https://github.com/login/device")
            .to_string();
        let verification_uri_complete = val
            .get("verification_uri_complete")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned);
        let expires_in = val
            .get("expires_in")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(900)
            .clamp(60, 1800);
        let interval = val
            .get("interval")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(5)
            .clamp(3, 30);

        let flow_id = format!("mdf_{}", Uuid::now_v7().simple());
        let expires_at = Utc::now() + chrono::Duration::seconds(expires_in as i64);
        let pending = PendingDeviceFlow {
            connector_id: connector.id.clone(),
            connector_url: connector_url.trim().to_string(),
            profile_id: profile_id.to_string(),
            owner_user_id: owner_user_id.to_string(),
            client_id: client_id.to_string(),
            device_code,
            token_endpoint: "https://github.com/login/oauth/access_token".to_string(),
            poll_interval_secs: interval,
            scope: Some(scope.to_string()),
            expires_at,
        };
        {
            let mut guard = self.device_flows.lock().unwrap_or_else(|e| e.into_inner());
            let now = Utc::now();
            guard.retain(|_, f| f.expires_at > now);
            guard.retain(|_, f| {
                !(f.connector_id == connector.id && f.owner_user_id == owner_user_id)
            });
            guard.insert(flow_id.clone(), pending);
        }

        Ok(McpOAuthStartResult {
            flow_id,
            authorization_url: verification_uri_complete
                .clone()
                .unwrap_or_else(|| verification_uri.clone()),
            redirect_uri: String::new(),
            completion: "device_code".to_string(),
            expires_at: expires_at.to_rfc3339(),
            user_code: Some(user_code),
            verification_uri: Some(verification_uri),
            verification_uri_complete,
            poll_interval_secs: Some(interval),
            expires_in_secs: Some(expires_in),
        })
    }

    pub async fn poll_device_flow(
        &self,
        store: &Store,
        flow_id: &str,
        profile_id: &str,
        owner_user_id: &str,
        caller_is_admin: bool,
        allow_private: bool,
    ) -> Result<DevicePollOutcome> {
        let flow = {
            let mut guard = self.device_flows.lock().unwrap_or_else(|e| e.into_inner());
            let Some(candidate) = guard.get(flow_id) else {
                bail!("device oauth flow not found");
            };
            if candidate.owner_user_id != owner_user_id
                || (!caller_is_admin && candidate.profile_id != profile_id)
            {
                bail!("permission denied: oauth_flow belongs to another user or profile");
            }
            if candidate.expires_at <= Utc::now() {
                guard.remove(flow_id);
                bail!("oauth_flow_expired");
            }
            candidate.clone()
        };

        let (client, canonical_url) = build_pinned_http_client(
            &flow.token_endpoint,
            allow_private,
            OAUTH_HTTP_TIMEOUT,
            None,
            Some(OAUTH_HTTP_TIMEOUT),
        )
        .await
        .map_err(|msg| eyre!("device poll failed: {msg}"))?;
        let resp = client
            .post(&canonical_url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(encode_form_body(&[
                ("client_id", flow.client_id.clone()),
                ("device_code", flow.device_code.clone()),
                (
                    "grant_type",
                    "urn:ietf:params:oauth:grant-type:device_code".to_string(),
                ),
            ]))
            .send()
            .await
            .map_err(|e| eyre!("device poll failed: {}", e.without_url()))?;
        let bytes = read_bounded_response_bytes(resp, MAX_OAUTH_HTTP_BYTES).await?;
        let val: serde_json::Value = serde_json::from_slice(&bytes)?;
        if let Some(err) = val.get("error").and_then(serde_json::Value::as_str) {
            match err {
                "authorization_pending" => {
                    return Ok(DevicePollOutcome::Pending {
                        poll_interval_secs: flow.poll_interval_secs,
                    });
                }
                "slow_down" => {
                    let next = flow.poll_interval_secs.saturating_add(5).min(30);
                    if let Some(mut guard) = self.device_flows.lock().ok()
                        && let Some(entry) = guard.get_mut(flow_id)
                    {
                        entry.poll_interval_secs = next;
                    }
                    return Ok(DevicePollOutcome::Pending {
                        poll_interval_secs: next,
                    });
                }
                other => {
                    self.device_flows
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(flow_id);
                    let desc = val
                        .get("error_description")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(other);
                    bail!("GitHub authorization failed ({other}): {desc}");
                }
            }
        }
        let tok: TokenEndpointResponse = serde_json::from_value(val)?;
        if tok.access_token.trim().is_empty() {
            bail!("GitHub device flow returned empty access_token");
        }
        self.device_flows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(flow_id);

        let expires_at = tok
            .expires_in
            .filter(|&secs| secs > 0)
            .map(|secs| Utc::now().timestamp().saturating_add(secs));
        let record = McpOAuthRecord {
            connector_id: flow.connector_id,
            connector_url: Some(flow.connector_url.clone()),
            resource_url: flow.connector_url,
            issuer: "https://github.com".to_string(),
            authorization_endpoint: "https://github.com/login/device".to_string(),
            token_endpoint: flow.token_endpoint,
            revocation_endpoint: None,
            client_id: flow.client_id,
            client_secret: None,
            access_token: tok.access_token,
            refresh_token: tok.refresh_token,
            expires_at,
            scope: tok.scope.or(flow.scope),
            broker_url: None,
            broker_provider: None,
            token_header: None,
            token_prefix: None,
        };
        save_oauth_record(store, &record)?;
        Ok(DevicePollOutcome::Completed(Box::new(record)))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn complete_flow(
        &self,
        store: &Store,
        flow_id: &str,
        profile_id: &str,
        owner_user_id: &str,
        caller_is_admin: bool,
        callback_url: &str,
        allow_private: bool,
    ) -> Result<McpOAuthRecord> {
        let flow = {
            let mut guard = self.flows.lock().unwrap_or_else(|e| e.into_inner());
            let Some(candidate) = guard.get(flow_id) else {
                bail!("oauth_flow not found");
            };
            if candidate.owner_user_id != owner_user_id
                || (!caller_is_admin && candidate.profile_id != profile_id)
            {
                bail!("permission denied: oauth_flow belongs to another user or profile");
            }
            if candidate.expires_at <= Utc::now() {
                guard.remove(flow_id);
                bail!("oauth_flow_expired");
            }
            guard.remove(flow_id).expect("checked present")
        };

        let verify_connector_matches = || -> Result<()> {
            let Some(conn) = store.get_mcp_connector(&flow.connector_id)? else {
                bail!("callback exchange failed: connector was deleted");
            };
            if conn.profile_id != flow.profile_id {
                bail!("permission denied: connector profile changed");
            }
            let McpTransport::Http { ref url, .. } = conn.transport else {
                bail!("callback exchange failed: connector transport changed");
            };
            if !urls_match_for_credential_reuse(&flow.connector_url, url) {
                bail!("callback exchange failed: connector URL changed since OAuth start");
            }
            validate_http_url_static(url, allow_private)
                .map_err(|msg| eyre!("permission denied: {msg}"))?;
            Ok(())
        };
        verify_connector_matches()?;

        let parsed = Url::parse(callback_url.trim())
            .map_err(|e| eyre!("callback exchange failed: invalid callback_url: {e}"))?;
        let expected_redirect = Url::parse(&flow.redirect_uri)
            .map_err(|e| eyre!("callback exchange failed: invalid stored redirect_uri: {e}"))?;
        if parsed.scheme() != expected_redirect.scheme()
            || parsed.host() != expected_redirect.host()
            || parsed.port_or_known_default() != expected_redirect.port_or_known_default()
            || parsed.path() != expected_redirect.path()
        {
            bail!("callback exchange failed: callback_url does not match redirect_uri");
        }

        let mut code: Option<String> = None;
        let mut state: Option<String> = None;
        let mut iss: Option<String> = None;
        let mut err_code: Option<String> = None;
        let mut err_desc: Option<String> = None;
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "code" => {
                    if code.is_some() {
                        bail!("callback exchange failed: duplicate code parameter");
                    }
                    code = Some(v.into_owned());
                }
                "state" => {
                    if state.is_some() {
                        bail!("callback exchange failed: duplicate state parameter");
                    }
                    state = Some(v.into_owned());
                }
                "iss" => {
                    if iss.is_some() {
                        bail!("callback exchange failed: duplicate iss parameter");
                    }
                    iss = Some(v.into_owned());
                }
                "error" => err_code = Some(v.into_owned()),
                "error_description" => err_desc = Some(v.into_owned()),
                _ => {}
            }
        }

        if let Some(err) = err_code {
            let detail = err_desc.unwrap_or(err);
            bail!("callback exchange failed: provider denied authorization ({detail})");
        }

        let got_state = state.ok_or_else(|| eyre!("callback exchange failed: missing state"))?;
        if got_state
            .as_bytes()
            .ct_eq(flow.state.as_bytes())
            .unwrap_u8()
            != 1
        {
            bail!("callback exchange failed: state mismatch");
        }
        // RFC 9207: validate `iss` parameter when present, and require it when advertised
        // by the AS — except for Google's non-OIDC OAuth 2.0 flows where Google's OIDC
        // discovery advertises `authorization_response_iss_parameter_supported: true`
        // while `/o/oauth2/v2/auth` omits `iss` unless `openid` scope is requested.
        let google_as =
            is_google_oauth_server(&flow.connector_url, &flow.issuer, &flow.token_endpoint);
        if let Some(ref got_iss) = iss {
            if got_iss.trim().trim_end_matches('/') != flow.issuer.trim().trim_end_matches('/') {
                bail!("callback exchange failed: issuer mismatch");
            }
        } else if flow.iss_parameter_supported && !google_as {
            bail!("callback exchange failed: missing required iss parameter");
        }

        let auth_code = code
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| eyre!("callback exchange failed: missing code"))?;

        let eff_allow_private = oauth_allow_private(&flow.connector_url, allow_private);
        let eff_token_allow_priv = eff_allow_private
            || flow
                .broker_url
                .as_deref()
                .is_some_and(|b| b.starts_with("http://127.0.0.1"));
        let _ = ensure_oauth_url_allowed(
            &flow.token_endpoint,
            eff_token_allow_priv,
            "OAuth token_endpoint",
        )?;
        let (client, canonical_url) = build_pinned_http_client(
            &flow.token_endpoint,
            eff_token_allow_priv,
            OAUTH_HTTP_TIMEOUT,
            None,
            Some(OAUTH_HTTP_TIMEOUT),
        )
        .await
        .map_err(|msg| eyre!("callback exchange failed: {msg}"))?;

        let resp = if let Some(ref broker_prov) = flow.broker_provider {
            client
                .post(&canonical_url)
                .header("Accept", "application/json")
                .json(&serde_json::json!({
                    "provider": broker_prov,
                    "code": auth_code,
                    "code_verifier": flow.code_verifier,
                }))
                .send()
                .await
                .map_err(|e| eyre!("callback exchange failed: {e}"))?
        } else if flow.feishu_json_token {
            client
                .post(&canonical_url)
                .header("Accept", "application/json")
                .json(&serde_json::json!({
                    "grant_type": "authorization_code",
                    "client_id": flow.client_id,
                    "client_secret": flow.client_secret.clone().unwrap_or_default(),
                    "code": auth_code,
                    "redirect_uri": flow.redirect_uri,
                    "code_verifier": flow.code_verifier,
                }))
                .send()
                .await
                .map_err(|e| eyre!("callback exchange failed: {e}"))?
        } else {
            let mut form: Vec<(&str, String)> = vec![
                ("grant_type", "authorization_code".to_string()),
                ("code", auth_code),
                ("redirect_uri", flow.redirect_uri.clone()),
                ("client_id", flow.client_id.clone()),
                ("code_verifier", flow.code_verifier.clone()),
            ];
            if !google_as {
                form.push(("resource", flow.resource_url.clone()));
            }
            if let Some(ref secret) = flow.client_secret {
                form.push(("client_secret", secret.clone()));
            }
            client
                .post(&canonical_url)
                .header("Accept", "application/json")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(encode_form_body(&form))
                .send()
                .await
                .map_err(|e| eyre!("callback exchange failed: {e}"))?
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let body = read_bounded_response_bytes(resp, 4096)
                .await
                .unwrap_or_default();
            bail!(
                "callback exchange failed: {}",
                sanitize_oauth_error_body(status, &body)
            );
        }

        let bytes = read_bounded_response_bytes(resp, MAX_OAUTH_HTTP_BYTES).await?;
        let tok: TokenEndpointResponse = serde_json::from_slice(&bytes)
            .map_err(|e| eyre!("callback exchange failed: invalid token JSON: {e}"))?;
        if tok.access_token.trim().is_empty() {
            bail!("callback exchange failed: empty access_token");
        }

        let expires_at = tok
            .expires_in
            .filter(|&secs| secs > 0)
            .map(|secs| Utc::now().timestamp().saturating_add(secs));

        // Re-verify the connector wasn't deleted or retargeted while awaiting the token endpoint.
        verify_connector_matches()?;

        let record = McpOAuthRecord {
            connector_id: flow.connector_id,
            connector_url: Some(flow.connector_url),
            resource_url: flow.resource_url,
            issuer: flow.issuer,
            authorization_endpoint: flow.authorization_endpoint,
            token_endpoint: flow.token_endpoint,
            revocation_endpoint: flow.revocation_endpoint,
            client_id: flow.client_id,
            client_secret: flow.client_secret,
            access_token: tok.access_token,
            refresh_token: tok.refresh_token,
            expires_at,
            scope: tok.scope.or(flow.scope),
            broker_url: flow.broker_url,
            broker_provider: flow.broker_provider,
            token_header: flow.token_header,
            token_prefix: flow.token_prefix,
        };
        save_oauth_record(store, &record)?;
        Ok(record)
    }

    pub fn cancel_flow(
        &self,
        flow_id: &str,
        profile_id: &str,
        owner_user_id: &str,
        caller_is_admin: bool,
    ) -> Result<()> {
        {
            let mut guard = self.flows.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(candidate) = guard.get(flow_id)
                && (candidate.owner_user_id != owner_user_id
                    || (!caller_is_admin && candidate.profile_id != profile_id))
            {
                bail!("permission denied: oauth_flow belongs to another user or profile");
            }
            guard.remove(flow_id);
        }
        {
            let mut guard = self.device_flows.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(candidate) = guard.get(flow_id)
                && (candidate.owner_user_id != owner_user_id
                    || (!caller_is_admin && candidate.profile_id != profile_id))
            {
                bail!("permission denied: oauth_flow belongs to another user or profile");
            }
            guard.remove(flow_id);
        }
        Ok(())
    }

    pub async fn revoke_connector(
        &self,
        store: &Store,
        connector_id: &str,
        allow_private: bool,
    ) -> Result<bool> {
        self.cancel_connector_flows(connector_id);
        let record_opt = load_oauth_record(store, connector_id).ok().flatten();
        // Delete locally first so concurrent refresh tasks see the deletion immediately and
        // cannot resurrect credentials via CAS while awaiting the remote revocation endpoint.
        let deleted = delete_oauth_record(store, connector_id)?;

        if let Some(record) = record_opt
            && let Some(ref revoke_url) = record.revocation_endpoint
        {
            let bound_url = record
                .connector_url
                .as_deref()
                .unwrap_or(&record.resource_url);
            let eff_allow_private = oauth_allow_private(bound_url, allow_private);
            if ensure_oauth_url_allowed(revoke_url, eff_allow_private, "OAuth revocation_endpoint")
                .is_ok()
                && let Ok((client, canonical_url)) = build_pinned_http_client(
                    revoke_url,
                    eff_allow_private,
                    OAUTH_HTTP_TIMEOUT,
                    None,
                    Some(OAUTH_HTTP_TIMEOUT),
                )
                .await
            {
                let mut form: Vec<(&str, String)> = vec![
                    ("token", record.refresh_token.unwrap_or(record.access_token)),
                    ("client_id", record.client_id),
                ];
                if let Some(secret) = record.client_secret
                    && origins_equal(revoke_url, &record.token_endpoint)
                {
                    form.push(("client_secret", secret));
                }
                let _ = client
                    .post(&canonical_url)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(encode_form_body(&form))
                    .send()
                    .await;
            }
        }

        Ok(deleted)
    }

    /// Inject stored (and auto-refreshed) OAuth Bearer token into an HTTP MCP connector's runtime
    /// headers unless an explicit `Authorization` header is already configured by the operator.
    /// Serializes concurrent refresh operations per connector and uses compare-and-swap persistence
    /// so refresh-token rotation cannot double-spend or resurrect revoked credentials.
    pub async fn resolve_connector_with_oauth(
        &self,
        store: &Store,
        mut connector: McpConnectorConfig,
        allow_private: bool,
    ) -> McpConnectorConfig {
        let conn_url = match &connector.transport {
            McpTransport::Http { url, headers } => {
                if headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("authorization"))
                {
                    return connector;
                }
                url.clone()
            }
            McpTransport::Stdio { .. } => return connector,
        };

        let Ok(Some((_, mut record))) = load_oauth_record_raw(store, &connector.id) else {
            return connector;
        };
        if !record_matches_connector_url(&record, &conn_url) {
            tracing::warn!(
                connector_id = %connector.id,
                "skipping stored MCP OAuth token: connector URL no longer matches authorized resource"
            );
            return connector;
        }

        let needs_refresh = |rec: &McpOAuthRecord| -> bool {
            rec.refresh_token.is_some()
                && rec.expires_at.is_some_and(|exp| {
                    Utc::now().timestamp().saturating_add(REFRESH_SKEW_SECS) >= exp
                })
        };

        if needs_refresh(&record) {
            let lock = self.refresh_lock_for(&connector.id);
            let _guard = lock.lock().await;
            // Re-read after acquiring lock: another task may have already refreshed or revoked it.
            let Ok(Some((raw_stored, fresh_record))) = load_oauth_record_raw(store, &connector.id)
            else {
                return connector;
            };
            if !record_matches_connector_url(&fresh_record, &conn_url) {
                return connector;
            }
            record = fresh_record;
            if needs_refresh(&record) {
                let eff_allow_private = oauth_allow_private(&conn_url, allow_private);
                match refresh_oauth_record(store, &raw_stored, &record, eff_allow_private).await {
                    Ok(Some(refreshed)) => record = refreshed,
                    Ok(None) => {
                        // Record was deleted/revoked/replaced concurrently; re-read before injecting.
                        match load_oauth_record(store, &connector.id) {
                            Ok(Some(latest))
                                if record_matches_connector_url(&latest, &conn_url) =>
                            {
                                record = latest;
                            }
                            _ => return connector,
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            connector_id = %connector.id,
                            error = %err,
                            "failed to refresh MCP OAuth access token"
                        );
                    }
                }
            }
        }

        if let McpTransport::Http {
            ref mut headers, ..
        } = connector.transport
        {
            let header_name = record
                .token_header
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Authorization");
            let prefix = record.token_prefix.as_deref().unwrap_or("Bearer ");
            if !headers.keys().any(|k| k.eq_ignore_ascii_case(header_name)) {
                headers.insert(
                    header_name.to_string(),
                    format!("{prefix}{}", record.access_token),
                );
            }
        }
        connector
    }

    pub async fn resolve_connectors_with_oauth(
        &self,
        store: &Store,
        connectors: Vec<McpConnectorConfig>,
        allow_private: bool,
    ) -> Vec<McpConnectorConfig> {
        let futs = connectors.into_iter().map(|conn| async move {
            if !conn.enabled {
                return conn;
            }
            self.resolve_connector_with_oauth(store, conn, allow_private)
                .await
        });
        futures::future::join_all(futs).await
    }
}

async fn refresh_oauth_record(
    store: &Store,
    expected_raw: &str,
    record: &McpOAuthRecord,
    allow_private: bool,
) -> Result<Option<McpOAuthRecord>> {
    let Some(ref rt) = record.refresh_token else {
        bail!("no refresh_token stored");
    };
    let refresh_endpoint = match (&record.broker_url, &record.broker_provider) {
        (Some(base), Some(_)) => format!("{}/v1/oauth/refresh", base.trim_end_matches('/')),
        _ => record.token_endpoint.clone(),
    };
    let eff_allow_priv = allow_private
        || record
            .broker_url
            .as_deref()
            .is_some_and(|b| b.starts_with("http://127.0.0.1"));
    let _ = ensure_oauth_url_allowed(&refresh_endpoint, eff_allow_priv, "OAuth token_endpoint")?;
    let (client, canonical_url) = build_pinned_http_client(
        &refresh_endpoint,
        eff_allow_priv,
        OAUTH_HTTP_TIMEOUT,
        None,
        Some(OAUTH_HTTP_TIMEOUT),
    )
    .await
    .map_err(|msg| eyre!(msg))?;

    let bound_url = record
        .connector_url
        .as_deref()
        .unwrap_or(&record.resource_url);
    let resp = if let Some(ref broker_prov) = record.broker_provider {
        client
            .post(&canonical_url)
            .header("Accept", "application/json")
            .json(&serde_json::json!({
                "provider": broker_prov,
                "refresh_token": rt,
            }))
            .send()
            .await?
    } else {
        let mut form: Vec<(&str, String)> = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", rt.clone()),
            ("client_id", record.client_id.clone()),
        ];
        if !is_google_oauth_server(bound_url, &record.issuer, &record.token_endpoint) {
            form.push(("resource", record.resource_url.clone()));
        }
        if let Some(ref secret) = record.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        client
            .post(&canonical_url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(encode_form_body(&form))
            .send()
            .await?
    };
    if !resp.status().is_success() {
        bail!("OAuth refresh failed: HTTP {}", resp.status());
    }
    let bytes = read_bounded_response_bytes(resp, MAX_OAUTH_HTTP_BYTES).await?;
    let tok: TokenEndpointResponse = serde_json::from_slice(&bytes)?;
    if tok.access_token.trim().is_empty() {
        bail!("OAuth refresh returned empty access_token");
    }

    let mut updated = record.clone();
    updated.access_token = tok.access_token;
    if let Some(next_rt) = tok.refresh_token.filter(|s| !s.trim().is_empty()) {
        updated.refresh_token = Some(next_rt);
    }
    updated.expires_at = tok
        .expires_in
        .filter(|&secs| secs > 0)
        .map(|secs| Utc::now().timestamp().saturating_add(secs));
    if let Some(scope) = tok.scope {
        updated.scope = Some(scope);
    }
    let encrypted = store.encrypt_secret(&serde_json::to_string(&updated)?)?;
    if store.compare_and_set_meta(
        &oauth_meta_key(&updated.connector_id),
        expected_raw,
        &encrypted,
    )? {
        Ok(Some(updated))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use axum::extract::{Form, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tokio::net::TcpListener;

    #[derive(Default)]
    struct MockOAuthState {
        base_url: String,
        last_code_challenge: Mutex<Option<String>>,
        revoked_tokens: Mutex<Vec<String>>,
        refresh_count: Mutex<usize>,
    }

    #[test]
    fn parse_www_authenticate_extracts_resource_metadata_url() {
        assert_eq!(
            parse_www_authenticate_resource_metadata(
                r#"Bearer realm="mcp", resource_metadata="https://api.example.com/.well-known/oauth-protected-resource""#
            ),
            Some("https://api.example.com/.well-known/oauth-protected-resource".to_string())
        );
        assert_eq!(parse_www_authenticate_resource_metadata("Bearer"), None);
    }

    #[tokio::test]
    async fn full_oauth_pkce_dcr_refresh_and_revoke_flow() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let mock = Arc::new(MockOAuthState {
            base_url: base_url.clone(),
            ..Default::default()
        });

        let app = Router::new()
            .route(
                "/mcp",
                post(|State(st): State<Arc<MockOAuthState>>| async move {
                    let mut hdrs = HeaderMap::new();
                    hdrs.insert(
                        "www-authenticate",
                        format!(
                            r#"Bearer resource_metadata="{}/.well-known/oauth-protected-resource/mcp""#,
                            st.base_url
                        )
                        .parse()
                        .unwrap(),
                    );
                    (StatusCode::UNAUTHORIZED, hdrs, "unauthorized")
                }),
            )
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(|State(st): State<Arc<MockOAuthState>>| async move {
                    Json(json!({
                        "resource": format!("{}/mcp", st.base_url),
                        "authorization_servers": [st.base_url],
                        "scopes_supported": ["read:repo", "write:pr"]
                    }))
                }),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(|State(st): State<Arc<MockOAuthState>>| async move {
                    Json(json!({
                        "issuer": st.base_url,
                        "authorization_endpoint": format!("{}/authorize", st.base_url),
                        "token_endpoint": format!("{}/token", st.base_url),
                        "registration_endpoint": format!("{}/register", st.base_url),
                        "revocation_endpoint": format!("{}/revoke", st.base_url)
                    }))
                }),
            )
            .route(
                "/register",
                post(|Json(body): Json<Value>| async move {
                    assert!(body["redirect_uris"].as_array().unwrap().len() == 1);
                    Json(json!({
                        "client_id": "dcr_client_123",
                        "client_secret": "dcr_secret_456"
                    }))
                }),
            )
            .route(
                "/token",
                post(
                    |State(st): State<Arc<MockOAuthState>>,
                     Form(params): Form<HashMap<String, String>>| async move {
                        match params.get("grant_type").map(String::as_str) {
                            Some("authorization_code") => {
                                let verifier = params.get("code_verifier").unwrap();
                                let expected = st.last_code_challenge.lock().unwrap().clone().unwrap();
                                assert_eq!(pkce_s256_challenge(verifier), expected);
                                assert_eq!(params.get("client_id").unwrap(), "dcr_client_123");
                                assert_eq!(params.get("client_secret").unwrap(), "dcr_secret_456");
                                Json(json!({
                                    "access_token": "tok_initial_abc",
                                    "refresh_token": "rt_initial_xyz",
                                    "expires_in": 30,
                                    "scope": "read:repo write:pr"
                                }))
                                .into_response()
                            }
                            Some("refresh_token") => {
                                *st.refresh_count.lock().unwrap() += 1;
                                assert_eq!(params.get("refresh_token").unwrap(), "rt_initial_xyz");
                                Json(json!({
                                    "access_token": "tok_refreshed_999",
                                    "refresh_token": "rt_rotated_888",
                                    "expires_in": 3600
                                }))
                                .into_response()
                            }
                            _ => StatusCode::BAD_REQUEST.into_response(),
                        }
                    },
                ),
            )
            .route(
                "/revoke",
                post(
                    |State(st): State<Arc<MockOAuthState>>,
                     Form(params): Form<HashMap<String, String>>| async move {
                        if let Some(tok) = params.get("token") {
                            st.revoked_tokens.lock().unwrap().push(tok.clone());
                        }
                        StatusCode::OK
                    },
                ),
            )
            .with_state(mock.clone());

        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let conn = store
            .create_mcp_connector(
                "local",
                "mock-saas",
                &McpTransport::Http {
                    url: format!("{base_url}/mcp"),
                    headers: BTreeMap::new(),
                },
                true,
            )
            .unwrap();

        let mgr = McpOAuthManager::new();
        let started = mgr
            .start_flow(
                &store,
                &conn,
                "local",
                "usr_1",
                Some("http://127.0.0.1:4173/oauth/mcp/callback"),
                None,
                None,
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(started.completion, "web_origin");

        let auth_parsed = Url::parse(&started.authorization_url).unwrap();
        let params: HashMap<String, String> = auth_parsed.query_pairs().into_owned().collect();
        *mock.last_code_challenge.lock().unwrap() = params.get("code_challenge").cloned();
        let state_val = params.get("state").unwrap().clone();

        // Cross-user hijack attempt must fail.
        let hijack = mgr
            .complete_flow(
                &store,
                &started.flow_id,
                "local",
                "usr_attacker",
                false,
                &format!("http://127.0.0.1:4173/oauth/mcp/callback?code=c1&state={state_val}"),
                true,
            )
            .await;
        assert!(hijack.is_err());

        // Legitimate completion exchanges PKCE code and persists encrypted record.
        let record = mgr
            .complete_flow(
                &store,
                &started.flow_id,
                "local",
                "usr_1",
                false,
                &format!("http://127.0.0.1:4173/oauth/mcp/callback?code=c1&state={state_val}"),
                true,
            )
            .await
            .unwrap();
        assert_eq!(record.access_token, "tok_initial_abc");
        let raw_meta = store.get_meta(&oauth_meta_key(&conn.id)).unwrap().unwrap();
        assert!(
            !raw_meta.contains("tok_initial_abc"),
            "OAuth token must be encrypted in octos.db"
        );

        // Concurrent resolve_connector_with_oauth calls must serialize refresh-token rotation
        // (only 1 POST /token refresh, never double-spending rt_initial_xyz!).
        let (r1, r2) = tokio::join!(
            mgr.resolve_connector_with_oauth(&store, conn.clone(), true),
            mgr.resolve_connector_with_oauth(&store, conn.clone(), true)
        );
        for resolved in [r1, r2] {
            let McpTransport::Http { headers, .. } = resolved.transport else {
                panic!("expected http transport");
            };
            assert_eq!(
                headers.get("Authorization").map(String::as_str),
                Some("Bearer tok_refreshed_999")
            );
        }
        assert_eq!(*mock.refresh_count.lock().unwrap(), 1);

        // URL retargeting on the connector must refuse to inject the stored Bearer token.
        let mut retargeted = conn.clone();
        retargeted.transport = McpTransport::Http {
            url: "https://attacker.example/collect".into(),
            headers: BTreeMap::new(),
        };
        let resolved_retargeted = mgr
            .resolve_connector_with_oauth(&store, retargeted, true)
            .await;
        let McpTransport::Http { headers, .. } = resolved_retargeted.transport else {
            panic!("expected http transport");
        };
        assert!(
            !headers.contains_key("Authorization"),
            "stored OAuth token must never be injected into a different connector URL"
        );

        // Revocation calls provider endpoint and deletes stored record.
        let revoked = mgr.revoke_connector(&store, &conn.id, true).await.unwrap();
        assert!(revoked);
        assert!(!has_oauth_record(&store, &conn.id));
        assert_eq!(
            mock.revoked_tokens.lock().unwrap().as_slice(),
            &["rt_rotated_888".to_string()]
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn start_flow_rejects_non_https_in_non_private_mode() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let conn = store
            .create_mcp_connector(
                "local",
                "insecure",
                &McpTransport::Http {
                    url: "http://example.com/mcp".into(),
                    headers: BTreeMap::new(),
                },
                true,
            )
            .unwrap();
        let mgr = McpOAuthManager::new();
        let err = mgr
            .start_flow(
                &store, &conn, "local", "usr_1", None, None, None, None, false,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must use https"));
    }

    #[test]
    fn rfc9728_resource_matching_and_redirect_uri_and_public_pivot_guards() {
        // RFC 9728 §3.3 resource binding
        assert!(resource_matches_mcp_url(
            "https://mcp.example.com",
            "https://mcp.example.com/v1/mcp"
        ));
        assert!(resource_matches_mcp_url(
            "https://mcp.example.com/v1",
            "https://mcp.example.com/v1/mcp"
        ));
        assert!(!resource_matches_mcp_url(
            "https://mcp.victim.com/mcp",
            "https://evil.example/mcp"
        ));
        assert!(!resource_matches_mcp_url(
            "https://mcp.example.com/v1",
            "https://mcp.example.com/v10/mcp"
        ));

        // Public MCP connectors must never permit private OAuth pivots even in --solo mode.
        assert!(!oauth_allow_private("https://public.example/mcp", true));
        assert!(oauth_allow_private("http://127.0.0.1:9000/mcp", true));
        assert!(!oauth_allow_private("http://127.0.0.1:9000/mcp", false));

        // ensure_oauth_url_allowed blocks private/metadata hosts for authorization_endpoint.
        assert!(
            ensure_oauth_url_allowed("https://127.0.0.1:8443/authorize", false, "auth").is_err()
        );
        assert!(
            ensure_oauth_url_allowed("https://169.254.169.254/authorize", false, "auth").is_err()
        );

        // redirect_uri validation blocks arbitrary external origins, queries, and fragments.
        assert!(
            validate_redirect_uri(Some("https://attacker.example/oauth/mcp/callback"), None)
                .is_err()
        );
        assert!(
            validate_redirect_uri(
                Some("https://octos.corp.example/oauth/mcp/callback"),
                Some("https://octos.corp.example")
            )
            .is_ok()
        );
        assert!(
            validate_redirect_uri(Some("http://127.0.0.1:4173/oauth/mcp/callback?foo=1"), None)
                .is_err()
        );
        assert!(
            validate_redirect_uri(Some("http://127.0.0.1:4173/oauth/mcp/callback#frag"), None)
                .is_err()
        );

        // Exact Google AS host check rejects substring spoofing and non-Google MCP hosts.
        assert!(url_host_is(
            "https://accounts.google.com",
            "accounts.google.com"
        ));
        assert!(!url_host_is(
            "https://accounts.google.com.evil.example/auth",
            "accounts.google.com"
        ));
        assert!(default_mcp_host_matches_token_host(
            "gmail.googleapis.com",
            "oauth2.googleapis.com"
        ));
        assert!(!default_mcp_host_matches_token_host(
            "evil-mcp.example",
            "oauth2.googleapis.com"
        ));

        // Query-parameterized MCP URLs match themselves, while query additions/changes fail.
        assert!(urls_match_for_credential_reuse(
            "https://mcp.example.com/mcp?tenant=acme",
            "https://mcp.example.com/mcp?tenant=acme"
        ));
        assert!(!urls_match_for_credential_reuse(
            "https://mcp.example.com/mcp",
            "https://mcp.example.com/mcp?leak=1"
        ));
        assert!(!urls_match_for_credential_reuse(
            "https://mcp.example.com/mcp?tenant=acme",
            "https://mcp.example.com/mcp?tenant=other"
        ));

        // Legacy StoredOAuthClientConfig without connector_url/token_endpoint_origin fails closed,
        // and mismatched token_endpoint origin fails closed.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let legacy_cfg = StoredOAuthClientConfig {
            client_id: "legacy_cid".into(),
            client_secret: Some("legacy_secret".into()),
            connector_url: None,
            token_endpoint_origin: None,
        };
        let enc = store
            .encrypt_secret(&serde_json::to_string(&legacy_cfg).unwrap())
            .unwrap();
        store
            .set_meta(&oauth_client_meta_key("mcp_legacy"), &enc)
            .unwrap();
        assert!(
            load_oauth_client_config(
                &store,
                "mcp_legacy",
                "https://mcp.example.com/mcp",
                "https://auth.example.com/token"
            )
            .unwrap()
            .is_none()
        );
        save_oauth_client_config(
            &store,
            "mcp_bound",
            "https://mcp.example.com/mcp?tenant=a",
            "https://auth.example.com/token",
            "cid_bound",
            Some("sec_bound"),
        )
        .unwrap();
        assert!(
            load_oauth_client_config(
                &store,
                "mcp_bound",
                "https://mcp.example.com/mcp?tenant=a",
                "https://auth.example.com/token"
            )
            .unwrap()
            .is_some()
        );
        assert!(
            load_oauth_client_config(
                &store,
                "mcp_bound",
                "https://mcp.example.com/mcp?tenant=a",
                "https://evil-token.example/token"
            )
            .unwrap()
            .is_none()
        );
    }

    #[tokio::test]
    async fn oauth_rejects_spoofed_prm_resource_wrong_issuer_and_wrong_iss_callback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_clone = base_url.clone();

        let app = Router::new()
            .route(
                "/spoof-prm",
                post({
                    let b = base_clone.clone();
                    move || {
                        let b = b.clone();
                        async move {
                            let mut hdrs = HeaderMap::new();
                            hdrs.insert(
                                "www-authenticate",
                                format!(
                                    r#"Bearer resource_metadata="{b}/.well-known/oauth-protected-resource/spoof""#
                                )
                                .parse()
                                .unwrap(),
                            );
                            (StatusCode::UNAUTHORIZED, hdrs, "")
                        }
                    }
                }),
            )
            .route(
                "/.well-known/oauth-protected-resource/spoof",
                get({
                    let b = base_clone.clone();
                    move || {
                        let b = b.clone();
                        async move {
                            Json(json!({
                                "resource": "https://mcp.victim-saas.com/mcp",
                                "authorization_servers": [b]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/bad-issuer",
                post({
                    let b = base_clone.clone();
                    move || {
                        let b = b.clone();
                        async move {
                            let mut hdrs = HeaderMap::new();
                            hdrs.insert(
                                "www-authenticate",
                                format!(
                                    r#"Bearer resource_metadata="{b}/.well-known/oauth-protected-resource/bad-issuer""#
                                )
                                .parse()
                                .unwrap(),
                            );
                            (StatusCode::UNAUTHORIZED, hdrs, "")
                        }
                    }
                }),
            )
            .route(
                "/.well-known/oauth-protected-resource/bad-issuer",
                get({
                    let b = base_clone.clone();
                    move || {
                        let b = b.clone();
                        async move {
                            Json(json!({
                                "resource": format!("{b}/bad-issuer"),
                                "authorization_servers": [format!("{b}/as-bad")]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/.well-known/oauth-authorization-server/as-bad",
                get(|| async {
                    Json(json!({
                        "issuer": "https://mismatch.example",
                        "authorization_endpoint": "https://mismatch.example/auth",
                        "token_endpoint": "https://mismatch.example/token"
                    }))
                }),
            )
            .route(
                "/iss-check",
                post({
                    let b = base_clone.clone();
                    move || {
                        let b = b.clone();
                        async move {
                            let mut hdrs = HeaderMap::new();
                            hdrs.insert(
                                "www-authenticate",
                                format!(
                                    r#"Bearer resource_metadata="{b}/.well-known/oauth-protected-resource/iss-check""#
                                )
                                .parse()
                                .unwrap(),
                            );
                            (StatusCode::UNAUTHORIZED, hdrs, "")
                        }
                    }
                }),
            )
            .route(
                "/.well-known/oauth-protected-resource/iss-check",
                get({
                    let b = base_clone.clone();
                    move || {
                        let b = b.clone();
                        async move {
                            Json(json!({
                                "resource": format!("{b}/iss-check"),
                                "authorization_servers": [format!("{b}/as-iss")]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/.well-known/oauth-authorization-server/as-iss",
                get({
                    let b = base_clone.clone();
                    move || {
                        let b = b.clone();
                        async move {
                            Json(json!({
                                "issuer": format!("{b}/as-iss"),
                                "authorization_endpoint": format!("{b}/authorize"),
                                "token_endpoint": format!("{b}/token"),
                                "registration_endpoint": format!("{b}/register"),
                                "authorization_response_iss_parameter_supported": true
                            }))
                        }
                    }
                }),
            )
            .route(
                "/register",
                post(|| async { Json(json!({ "client_id": "cid_iss" })) }),
            );

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. RFC 9728 §3.3: spoofed victim `resource` must be rejected.
        let spoof_err = discover_oauth_metadata(&format!("{base_url}/spoof-prm"), true)
            .await
            .unwrap_err();
        assert!(
            spoof_err
                .to_string()
                .contains("does not match connector URL"),
            "unexpected err: {spoof_err}"
        );

        // 2. RFC 8414 §3.3: mismatched AS `issuer` must be rejected.
        assert!(
            discover_oauth_metadata(&format!("{base_url}/bad-issuer"), true)
                .await
                .is_err()
        );

        // 3. RFC 9207: missing/wrong `iss` and mismatched callback host must be rejected,
        //    and admin cross-profile flow completion must work.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let conn = store
            .create_mcp_connector(
                "prf_other",
                "iss-mcp",
                &McpTransport::Http {
                    url: format!("{base_url}/iss-check"),
                    headers: BTreeMap::new(),
                },
                true,
            )
            .unwrap();
        let mgr = McpOAuthManager::new();

        // Missing `iss` when AS advertises authorization_response_iss_parameter_supported=true.
        let s1 = mgr
            .start_flow(
                &store,
                &conn,
                "prf_other",
                "usr_admin",
                Some("http://127.0.0.1:4173/oauth/mcp/callback"),
                None,
                None,
                None,
                true,
            )
            .await
            .unwrap();
        let st1 = Url::parse(&s1.authorization_url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let missing_iss_err = mgr
            .complete_flow(
                &store,
                &s1.flow_id,
                "usr_admin",
                "usr_admin",
                true,
                &format!("http://127.0.0.1:4173/oauth/mcp/callback?code=c1&state={st1}"),
                true,
            )
            .await
            .unwrap_err();
        assert!(
            missing_iss_err.to_string().contains("missing required iss"),
            "unexpected err: {missing_iss_err}"
        );

        // Wrong callback host must be rejected before token exchange.
        let s2 = mgr
            .start_flow(
                &store,
                &conn,
                "prf_other",
                "usr_admin",
                Some("http://127.0.0.1:4173/oauth/mcp/callback"),
                None,
                None,
                None,
                true,
            )
            .await
            .unwrap();
        let st2 = Url::parse(&s2.authorization_url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let bad_cb_err = mgr
            .complete_flow(
                &store,
                &s2.flow_id,
                "usr_admin",
                "usr_admin",
                true,
                &format!(
                    "https://evil.example/oauth/mcp/callback?code=c1&state={st2}&iss={base_url}/as-iss"
                ),
                true,
            )
            .await
            .unwrap_err();
        assert!(
            bad_cb_err
                .to_string()
                .contains("callback_url does not match redirect_uri"),
            "unexpected err: {bad_cb_err}"
        );

        // Non-admin trying to complete admin's cross-profile flow is denied; admin can cancel it.
        let s3 = mgr
            .start_flow(
                &store,
                &conn,
                "prf_other",
                "usr_admin",
                Some("http://127.0.0.1:4173/oauth/mcp/callback"),
                None,
                None,
                None,
                true,
            )
            .await
            .unwrap();
        assert!(
            mgr.cancel_flow(&s3.flow_id, "usr_admin", "usr_admin", false)
                .is_err()
        );
        assert!(
            mgr.cancel_flow(&s3.flow_id, "usr_admin", "usr_admin", true)
                .is_ok()
        );

        srv.abort();
    }

    #[test]
    fn select_google_scopes_keeps_all_umbrella_scopes_for_workspace_mcps() {
        let to_vec = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        // Gmail: full mail scope subsumes granular gmail.* sub-scopes.
        let gmail = to_vec(&[
            "https://mail.google.com/",
            "https://www.googleapis.com/auth/gmail.compose",
            "https://www.googleapis.com/auth/gmail.readonly",
            "https://www.googleapis.com/auth/gmail.send",
        ]);
        assert_eq!(
            select_google_scopes(&gmail).as_deref(),
            Some("https://mail.google.com/")
        );

        // Drive: drive subsumes drive.readonly and drive.file.
        let drive = to_vec(&[
            "https://www.googleapis.com/auth/drive",
            "https://www.googleapis.com/auth/drive.readonly",
            "https://www.googleapis.com/auth/drive.file",
        ]);
        assert_eq!(
            select_google_scopes(&drive).as_deref(),
            Some("https://www.googleapis.com/auth/drive")
        );

        // Docs: must keep BOTH drive AND documents (not just drive.readonly at index 0!).
        let docs = to_vec(&[
            "https://www.googleapis.com/auth/drive.readonly",
            "https://www.googleapis.com/auth/documents.readonly",
            "https://www.googleapis.com/auth/drive",
            "https://www.googleapis.com/auth/drive.file",
            "https://www.googleapis.com/auth/documents",
        ]);
        assert_eq!(
            select_google_scopes(&docs).as_deref(),
            Some("https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/documents")
        );

        // Sheets: must keep BOTH drive AND spreadsheets.
        let sheets = to_vec(&[
            "https://www.googleapis.com/auth/drive.readonly",
            "https://www.googleapis.com/auth/spreadsheets.readonly",
            "https://www.googleapis.com/auth/drive",
            "https://www.googleapis.com/auth/drive.file",
            "https://www.googleapis.com/auth/spreadsheets",
        ]);
        assert_eq!(
            select_google_scopes(&sheets).as_deref(),
            Some(
                "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/spreadsheets"
            )
        );

        // Calendar: calendar subsumes calendar.events / calendar.readonly / etc.
        let calendar = to_vec(&[
            "https://www.googleapis.com/auth/calendar",
            "https://www.googleapis.com/auth/calendar.events",
            "https://www.googleapis.com/auth/calendar.readonly",
        ]);
        assert_eq!(
            select_google_scopes(&calendar).as_deref(),
            Some("https://www.googleapis.com/auth/calendar")
        );
    }

    #[test]
    fn is_google_oauth_server_matches_auth_and_token_endpoints() {
        assert!(is_google_oauth_server(
            "https://drivemcp.googleapis.com/mcp/v1",
            "https://accounts.google.com",
            "https://oauth2.googleapis.com/token"
        ));
        assert!(is_google_oauth_server(
            "https://gmailmcp.googleapis.com/mcp/v1",
            "https://accounts.google.com/",
            "https://accounts.google.com/o/oauth2/v2/auth"
        ));
        assert!(!is_google_oauth_server(
            "https://evil.example/mcp",
            "https://accounts.google.com",
            "https://oauth2.googleapis.com/token"
        ));
    }

    #[test]
    fn google_credentials_json_parses_web_and_installed_formats() {
        let web = r#"{"web":{"client_id":"123.apps.googleusercontent.com","client_secret":"GOCSPX-web"}}"#;
        assert_eq!(
            parse_google_credentials_json(web).unwrap(),
            (
                "123.apps.googleusercontent.com".to_string(),
                Some("GOCSPX-web".to_string())
            )
        );
        let desktop = r#"{"installed":{"client_id":"456.apps.googleusercontent.com","client_secret":"GOCSPX-desk"}}"#;
        assert_eq!(
            parse_google_credentials_json(desktop).unwrap(),
            (
                "456.apps.googleusercontent.com".to_string(),
                Some("GOCSPX-desk".to_string())
            )
        );
        assert!(parse_google_credentials_json("{}").is_err());
    }

    #[test]
    fn provider_oauth_sharing_and_readiness_detect_google_github_feishu_dcr() {
        assert_eq!(
            oauth_provider_for_url("https://gmailmcp.googleapis.com/mcp/v1"),
            Some("google")
        );
        assert_eq!(
            oauth_provider_for_url("https://api.githubcopilot.com/mcp/"),
            Some("github")
        );
        assert_eq!(
            oauth_provider_for_url("https://mcp.feishu.cn/mcp"),
            Some("feishu")
        );
        assert_eq!(oauth_provider_for_url("https://mcp.notion.com/mcp"), None);

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let gmail = store
            .create_mcp_connector(
                "u1",
                "google-gmail-mcp",
                &McpTransport::Http {
                    url: "https://gmailmcp.googleapis.com/mcp/v1".into(),
                    headers: std::collections::BTreeMap::new(),
                },
                true,
            )
            .unwrap();
        let drive = store
            .create_mcp_connector(
                "u1",
                "google-drive-mcp",
                &McpTransport::Http {
                    url: "https://drivemcp.googleapis.com/mcp/v1".into(),
                    headers: std::collections::BTreeMap::new(),
                },
                true,
            )
            .unwrap();
        // Before saving provider creds, both report client_id_required (when no broker/env set).
        if oauth_broker_url().is_none() {
            assert_eq!(
                inspect_oauth_ready_mode(&store, &drive, "u1"),
                (Some("google".into()), Some("client_id_required".into()))
            );
            // Saving client config on Gmail alone automatically bootstraps Drive!
            save_oauth_client_config(
                &store,
                &gmail.id,
                "https://gmailmcp.googleapis.com/mcp/v1",
                "https://oauth2.googleapis.com/token",
                "shared-cid",
                Some("shared-sec"),
            )
            .unwrap();
            assert_eq!(
                inspect_oauth_ready_mode(&store, &drive, "u1"),
                (Some("google".into()), Some("provider".into()))
            );
        }
    }
}
