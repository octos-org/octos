//! MCP OAuth 2.1 authorization code + PKCE (S256) flow manager.
//!
//! Implements RFC 9728 Protected Resource Metadata discovery, RFC 8414 / OIDC
//! Authorization Server Metadata discovery, RFC 7591 Dynamic Client Registration
//! (with optional operator env client credentials), encrypted token storage in
//! `octos.db`, transparent refresh-token renewal, and RFC 7009 revocation.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use eyre::{Result, bail, eyre};
use octos_harness::net_guard::{build_pinned_http_client, read_bounded_response_bytes};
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
const MAX_OAUTH_HTTP_BYTES: usize = 256 * 1024;
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const FLOW_TTL_SECS: i64 = 600;
const MAX_PENDING_FLOWS: usize = 64;
const REFRESH_SKEW_SECS: i64 = 60;
const OAUTH_CALLBACK_PATH: &str = "/oauth/mcp/callback";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpOAuthRecord {
    pub connector_id: String,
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
}

#[derive(Debug, Clone, Serialize)]
pub struct McpOAuthStartResult {
    pub flow_id: String,
    pub authorization_url: String,
    pub redirect_uri: String,
    pub completion: String,
    pub expires_at: String,
}

#[derive(Debug, Clone)]
struct PendingOAuthFlow {
    connector_id: String,
    profile_id: String,
    owner_user_id: String,
    state: String,
    code_verifier: String,
    redirect_uri: String,
    resource_url: String,
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    revocation_endpoint: Option<String>,
    client_id: String,
    client_secret: Option<String>,
    scope: Option<String>,
    expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct DiscoveredOAuth {
    pub resource_url: String,
    pub issuer: String,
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

pub fn load_oauth_record(store: &Store, connector_id: &str) -> Result<Option<McpOAuthRecord>> {
    let Some(stored) = store.get_meta(&oauth_meta_key(connector_id))? else {
        return Ok(None);
    };
    let decrypted = store.decrypt_secret(&stored)?;
    let rec: McpOAuthRecord = serde_json::from_str(&decrypted)?;
    Ok(Some(rec))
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
}

fn oauth_client_meta_key(connector_id: &str) -> String {
    format!("{OAUTH_CLIENT_META_PREFIX}{connector_id}")
}

pub fn load_oauth_client_config(
    store: &Store,
    connector_id: &str,
) -> Result<Option<StoredOAuthClientConfig>> {
    let Some(stored) = store.get_meta(&oauth_client_meta_key(connector_id))? else {
        return Ok(None);
    };
    let decrypted = store.decrypt_secret(&stored)?;
    Ok(Some(serde_json::from_str(&decrypted)?))
}

pub fn save_oauth_client_config(
    store: &Store,
    connector_id: &str,
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<()> {
    let cfg = StoredOAuthClientConfig {
        client_id: client_id.trim().to_string(),
        client_secret: client_secret
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
    };
    let encrypted = store.encrypt_secret(&serde_json::to_string(&cfg)?)?;
    store.set_meta(&oauth_client_meta_key(connector_id), &encrypted)?;
    Ok(())
}

pub fn delete_oauth_record(store: &Store, connector_id: &str) -> Result<bool> {
    let _ = store.delete_meta(&oauth_client_meta_key(connector_id));
    store.delete_meta(&oauth_meta_key(connector_id))
}

/// Fast check whether an HTTPS MCP endpoint advertises RFC 9728 OAuth Protected
/// Resource Metadata (used for servers like Google Workspace MCP whose `tools/list`
/// succeeds with HTTP 200 while `tools/call` requires OAuth Bearer tokens).
pub async fn probe_oauth_protected_resource(mcp_url: &str, allow_private: bool) -> bool {
    let Ok(parsed) = ensure_oauth_url_allowed(mcp_url, allow_private, "OAuth HTTP connector")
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
    for candidate in candidates {
        if let Ok(val) = fetch_json_bounded(&candidate, allow_private).await
            && let Ok(parsed_prm) = serde_json::from_value::<ProtectedResourceMetadata>(val)
            && !parsed_prm.authorization_servers.is_empty()
        {
            return true;
        }
    }
    false
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1" | "[::1]"
    )
}

fn ensure_oauth_url_allowed(raw: &str, allow_private: bool, label: &str) -> Result<Url> {
    let parsed = Url::parse(raw.trim()).map_err(|e| eyre!("invalid {label} URL: {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("{label} URL must not contain embedded credentials");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| eyre!("{label} URL is missing a host"))?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if allow_private && is_loopback_host(host) => Ok(parsed),
        _ => bail!("{label} must use https"),
    }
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
    let parsed_mcp = ensure_oauth_url_allowed(mcp_url, allow_private, "OAuth HTTP connector")?;
    let mcp_origin = origin_of(&parsed_mcp)?;
    let mcp_path = parsed_mcp.path().trim_end_matches('/');

    // Step 1: Probe the MCP endpoint to pick up any RFC 9728 `WWW-Authenticate` resource_metadata hint.
    let mut prm_candidates: Vec<String> = Vec::new();
    if let Ok((client, canonical_url)) = build_pinned_http_client(
        mcp_url,
        allow_private,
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
        if let Ok(val) = fetch_json_bounded(&candidate, allow_private).await
            && let Ok(parsed) = serde_json::from_value::<ProtectedResourceMetadata>(val)
            && !parsed.authorization_servers.is_empty()
        {
            prm = Some(parsed);
            break;
        }
    }

    // Step 2: Fetch RFC 8414 / OIDC Authorization Server Metadata.
    let mut as_urls: Vec<String> = Vec::new();
    let mut fallback_issuer = mcp_origin.clone();
    let mut scopes: Vec<String> = Vec::new();
    let mut resource_url = mcp_url.trim().to_string();

    if let Some(meta) = prm {
        if let Some(res) = meta.resource.filter(|s| !s.trim().is_empty()) {
            resource_url = res;
        }
        scopes = meta.scopes_supported;
        for auth_srv in meta.authorization_servers {
            let trimmed = auth_srv.trim().trim_end_matches('/');
            if let Ok(u) = Url::parse(trimmed)
                && let Ok(as_origin) = origin_of(&u)
            {
                fallback_issuer = trimmed.to_string();
                let as_path = u.path().trim_end_matches('/');
                if !as_path.is_empty() && as_path != "/" {
                    as_urls.push(format!(
                        "{as_origin}/.well-known/oauth-authorization-server{as_path}"
                    ));
                    as_urls.push(format!(
                        "{as_origin}/.well-known/openid-configuration{as_path}"
                    ));
                    as_urls.push(format!("{trimmed}/.well-known/openid-configuration"));
                } else {
                    as_urls.push(format!(
                        "{as_origin}/.well-known/oauth-authorization-server"
                    ));
                    as_urls.push(format!("{as_origin}/.well-known/openid-configuration"));
                }
            }
        }
    } else {
        as_urls.push(format!(
            "{mcp_origin}/.well-known/oauth-authorization-server"
        ));
        as_urls.push(format!("{mcp_origin}/.well-known/openid-configuration"));
    }

    let mut discovered_as: Option<AuthorizationServerMetadata> = None;
    for candidate in as_urls {
        if let Ok(val) = fetch_json_bounded(&candidate, allow_private).await
            && let Ok(parsed) = serde_json::from_value::<AuthorizationServerMetadata>(val)
            && parsed.authorization_endpoint.is_some()
            && parsed.token_endpoint.is_some()
        {
            discovered_as = Some(parsed);
            break;
        }
    }

    let Some(as_meta) = discovered_as else {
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
        allow_private,
        "OAuth authorization_endpoint",
    )?;
    let _ = ensure_oauth_url_allowed(&token_endpoint, allow_private, "OAuth token_endpoint")?;
    if let Some(ref reg) = as_meta.registration_endpoint {
        let _ = ensure_oauth_url_allowed(reg, allow_private, "OAuth registration_endpoint")?;
    }
    if let Some(ref rev) = as_meta.revocation_endpoint {
        let _ = ensure_oauth_url_allowed(rev, allow_private, "OAuth revocation_endpoint")?;
    }

    if scopes.is_empty() {
        scopes = as_meta.scopes_supported;
    }

    Ok(DiscoveredOAuth {
        resource_url,
        issuer: as_meta.issuer.unwrap_or(fallback_issuer),
        authorization_endpoint,
        token_endpoint,
        registration_endpoint: as_meta.registration_endpoint,
        revocation_endpoint: as_meta.revocation_endpoint,
        scopes,
    })
}

fn env_client_credentials_for_host(host: &str) -> Option<(String, Option<String>)> {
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
        .filter(|s| !s.is_empty());
    if let Some(client_id) = host_id {
        let secret = std::env::var(format!("OCTOS_MCP_OAUTH_{normalized}_CLIENT_SECRET"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        return Some((client_id, secret));
    }
    let global_id = std::env::var("OCTOS_MCP_OAUTH_CLIENT_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let global_secret = std::env::var("OCTOS_MCP_OAUTH_CLIENT_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some((global_id, global_secret))
}

async fn resolve_client_credentials(
    mcp_url: &str,
    meta: &DiscoveredOAuth,
    redirect_uri: &str,
    allow_private: bool,
) -> Result<(String, Option<String>)> {
    if let Ok(parsed) = Url::parse(mcp_url)
        && let Some(host) = parsed.host_str()
        && let Some(creds) = env_client_credentials_for_host(host)
    {
        return Ok(creds);
    }

    let Some(ref reg_url) = meta.registration_endpoint else {
        bail!(
            "OAuth server does not advertise Dynamic Client Registration (registration_endpoint); configure OCTOS_MCP_OAUTH_CLIENT_ID or use a Bearer token header"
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
            "OAuth Dynamic Client Registration failed ({status}): {}",
            String::from_utf8_lossy(&body).trim()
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

fn validate_redirect_uri(raw: Option<&str>) -> Result<(String, &'static str)> {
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
    let host = parsed
        .host_str()
        .ok_or_else(|| eyre!("redirect_uri missing host"))?;
    let scheme_ok =
        parsed.scheme() == "https" || (parsed.scheme() == "http" && is_loopback_host(host));
    if !scheme_ok {
        bail!("redirect_uri origin is not allowed");
    }
    if parsed.path() != OAUTH_CALLBACK_PATH {
        bail!("redirect_uri path must be {OAUTH_CALLBACK_PATH}");
    }
    Ok((parsed.into(), "web_origin"))
}

/// Manages active MCP OAuth 2.1 authorization flows in memory.
#[derive(Default)]
pub struct McpOAuthManager {
    flows: Mutex<HashMap<String, PendingOAuthFlow>>,
}

impl McpOAuthManager {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_flow(
        &self,
        store: &Store,
        connector: &McpConnectorConfig,
        profile_id: &str,
        owner_user_id: &str,
        redirect_uri: Option<&str>,
        custom_client_id: Option<&str>,
        custom_client_secret: Option<&str>,
        allow_private: bool,
    ) -> Result<McpOAuthStartResult> {
        let McpTransport::Http { ref url, .. } = connector.transport else {
            bail!("OAuth requires an HTTP connector");
        };
        let (redirect, completion) = validate_redirect_uri(redirect_uri)?;
        let meta = discover_oauth_metadata(url, allow_private).await?;
        let explicit_id = custom_client_id.map(str::trim).filter(|s| !s.is_empty());
        let explicit_secret = custom_client_secret
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (client_id, client_secret) = if let Some(cid) = explicit_id {
            let _ = save_oauth_client_config(store, &connector.id, cid, explicit_secret);
            (cid.to_string(), explicit_secret.map(ToOwned::to_owned))
        } else if let Ok(Some(saved_cfg)) = load_oauth_client_config(store, &connector.id) {
            (saved_cfg.client_id, saved_cfg.client_secret)
        } else {
            resolve_client_credentials(url, &meta, &redirect, allow_private).await?
        };

        let state = random_urlsafe_token();
        let code_verifier = random_urlsafe_token();
        let code_challenge = pkce_s256_challenge(&code_verifier);
        let is_google_as = meta.issuer.contains("accounts.google.com")
            || meta.authorization_endpoint.contains("accounts.google.com");
        let scope = if meta.scopes.is_empty() {
            None
        } else if is_google_as && meta.scopes.len() > 3 {
            // Google's MCP PRM lists both the umbrella scope and every granular sub-scope;
            // request the primary umbrella scope to keep the consent screen clean.
            Some(meta.scopes[0].clone())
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
            profile_id: profile_id.to_string(),
            owner_user_id: owner_user_id.to_string(),
            state,
            code_verifier,
            redirect_uri: redirect.clone(),
            resource_url: meta.resource_url,
            issuer: meta.issuer,
            authorization_endpoint: meta.authorization_endpoint,
            token_endpoint: meta.token_endpoint,
            revocation_endpoint: meta.revocation_endpoint,
            client_id,
            client_secret,
            scope,
            expires_at,
        };

        {
            let mut guard = self.flows.lock().unwrap_or_else(|e| e.into_inner());
            let now = Utc::now();
            guard.retain(|_, f| f.expires_at > now);
            // Replace any earlier pending flow for the same connector/owner.
            guard.retain(|_, f| {
                !(f.connector_id == connector.id && f.owner_user_id == owner_user_id)
            });
            if guard.len() >= MAX_PENDING_FLOWS
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, f)| f.expires_at)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
            guard.insert(flow_id.clone(), flow);
        }

        Ok(McpOAuthStartResult {
            flow_id,
            authorization_url: auth_url.into(),
            redirect_uri: redirect,
            completion: completion.to_string(),
            expires_at: expires_at.to_rfc3339(),
        })
    }

    pub async fn complete_flow(
        &self,
        store: &Store,
        flow_id: &str,
        profile_id: &str,
        owner_user_id: &str,
        callback_url: &str,
        allow_private: bool,
    ) -> Result<McpOAuthRecord> {
        let flow = {
            let mut guard = self.flows.lock().unwrap_or_else(|e| e.into_inner());
            let Some(candidate) = guard.get(flow_id) else {
                bail!("oauth_flow not found");
            };
            if candidate.profile_id != profile_id || candidate.owner_user_id != owner_user_id {
                bail!("permission denied: oauth_flow belongs to another user or profile");
            }
            if candidate.expires_at <= Utc::now() {
                guard.remove(flow_id);
                bail!("oauth_flow_expired");
            }
            guard.remove(flow_id).expect("checked present")
        };

        let parsed = Url::parse(callback_url.trim())
            .map_err(|e| eyre!("callback exchange failed: invalid callback_url: {e}"))?;
        let mut code: Option<String> = None;
        let mut state: Option<String> = None;
        let mut err_code: Option<String> = None;
        let mut err_desc: Option<String> = None;
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" => state = Some(v.into_owned()),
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
        let auth_code = code
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| eyre!("callback exchange failed: missing code"))?;

        let (client, canonical_url) = build_pinned_http_client(
            &flow.token_endpoint,
            allow_private,
            OAUTH_HTTP_TIMEOUT,
            None,
            Some(OAUTH_HTTP_TIMEOUT),
        )
        .await
        .map_err(|msg| eyre!("callback exchange failed: {msg}"))?;

        let mut form: Vec<(&str, String)> = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", auth_code),
            ("redirect_uri", flow.redirect_uri.clone()),
            ("client_id", flow.client_id.clone()),
            ("code_verifier", flow.code_verifier.clone()),
            ("resource", flow.resource_url.clone()),
        ];
        if let Some(ref secret) = flow.client_secret {
            form.push(("client_secret", secret.clone()));
        }

        let resp = client
            .post(&canonical_url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(encode_form_body(&form))
            .send()
            .await
            .map_err(|e| eyre!("callback exchange failed: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = read_bounded_response_bytes(resp, 4096)
                .await
                .unwrap_or_default();
            bail!(
                "callback exchange failed ({status}): {}",
                String::from_utf8_lossy(&body).trim()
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

        let record = McpOAuthRecord {
            connector_id: flow.connector_id,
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
        };
        save_oauth_record(store, &record)?;
        Ok(record)
    }

    pub fn cancel_flow(&self, flow_id: &str, profile_id: &str, owner_user_id: &str) -> Result<()> {
        let mut guard = self.flows.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(candidate) = guard.get(flow_id)
            && (candidate.profile_id != profile_id || candidate.owner_user_id != owner_user_id)
        {
            bail!("permission denied: oauth_flow belongs to another user or profile");
        }
        guard.remove(flow_id);
        Ok(())
    }

    pub async fn revoke_connector(
        &self,
        store: &Store,
        connector_id: &str,
        allow_private: bool,
    ) -> Result<bool> {
        {
            let mut guard = self.flows.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|_, f| f.connector_id != connector_id);
        }

        if let Ok(Some(record)) = load_oauth_record(store, connector_id)
            && let Some(ref revoke_url) = record.revocation_endpoint
            && let Ok((client, canonical_url)) = build_pinned_http_client(
                revoke_url,
                allow_private,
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
            if let Some(secret) = record.client_secret {
                form.push(("client_secret", secret));
            }
            let _ = client
                .post(&canonical_url)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(encode_form_body(&form))
                .send()
                .await;
        }

        delete_oauth_record(store, connector_id)
    }
}

async fn refresh_oauth_record(
    store: &Store,
    record: &McpOAuthRecord,
    allow_private: bool,
) -> Result<McpOAuthRecord> {
    let Some(ref rt) = record.refresh_token else {
        bail!("no refresh_token stored");
    };
    let (client, canonical_url) = build_pinned_http_client(
        &record.token_endpoint,
        allow_private,
        OAUTH_HTTP_TIMEOUT,
        None,
        Some(OAUTH_HTTP_TIMEOUT),
    )
    .await
    .map_err(|msg| eyre!(msg))?;

    let mut form: Vec<(&str, String)> = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", rt.clone()),
        ("client_id", record.client_id.clone()),
        ("resource", record.resource_url.clone()),
    ];
    if let Some(ref secret) = record.client_secret {
        form.push(("client_secret", secret.clone()));
    }

    let resp = client
        .post(&canonical_url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(encode_form_body(&form))
        .send()
        .await?;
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
    save_oauth_record(store, &updated)?;
    Ok(updated)
}

/// Inject stored (and auto-refreshed) OAuth Bearer token into an HTTP MCP connector's runtime headers
/// unless an explicit `Authorization` header is already configured by the operator.
pub async fn resolve_connector_with_oauth(
    store: &Store,
    mut connector: McpConnectorConfig,
    allow_private: bool,
) -> McpConnectorConfig {
    let McpTransport::Http {
        ref mut headers, ..
    } = connector.transport
    else {
        return connector;
    };
    let has_explicit_auth = headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("authorization"));
    if has_explicit_auth {
        return connector;
    }

    let Ok(Some(mut record)) = load_oauth_record(store, &connector.id) else {
        return connector;
    };
    let needs_refresh = record
        .expires_at
        .is_some_and(|exp| Utc::now().timestamp().saturating_add(REFRESH_SKEW_SECS) >= exp);
    if needs_refresh && record.refresh_token.is_some() {
        match refresh_oauth_record(store, &record, allow_private).await {
            Ok(refreshed) => record = refreshed,
            Err(err) => {
                tracing::warn!(
                    connector_id = %connector.id,
                    error = %err,
                    "failed to refresh MCP OAuth access token"
                );
            }
        }
    }
    headers.insert(
        "Authorization".to_string(),
        format!("Bearer {}", record.access_token),
    );
    connector
}

pub async fn resolve_connectors_with_oauth(
    store: &Store,
    connectors: Vec<McpConnectorConfig>,
    allow_private: bool,
) -> Vec<McpConnectorConfig> {
    let mut out = Vec::with_capacity(connectors.len());
    for conn in connectors {
        out.push(resolve_connector_with_oauth(store, conn, allow_private).await);
    }
    out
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

        // Because expires_in=30 <= REFRESH_SKEW_SECS(60), resolving refreshes transparently!
        let resolved = resolve_connector_with_oauth(&store, conn.clone(), true).await;
        let McpTransport::Http { headers, .. } = resolved.transport else {
            panic!("expected http transport");
        };
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Bearer tok_refreshed_999")
        );
        assert_eq!(*mock.refresh_count.lock().unwrap(), 1);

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
            .start_flow(&store, &conn, "local", "usr_1", None, None, None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must use https"));
    }
}
