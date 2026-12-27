//! Google Vertex AI service-account authentication and endpoint construction.
//!
//! Supports both Gemini on Vertex (`Protocol::VertexGemini`) and Claude on
//! Vertex (`Protocol::VertexAnthropic`) using pure-Rust RS256 JWT assertions
//! exchanged for short-lived OAuth2 Bearer tokens.

use std::{
    fmt,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use reqwest::{Client, Url, header::CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{Error, Protocol};

const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const JWT_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const ASSERTION_TTL_SECS: u64 = 3600;
const EXPIRY_SKEW: Duration = Duration::from_secs(60);
const MAX_TOKEN_ERROR_BYTES: usize = 8192;
const MAX_TOKEN_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_SA_FILE_BYTES: u64 = 256 * 1024;

/// A Google Cloud service account parsed from JSON content or a JSON key file.
#[derive(Clone)]
pub struct ServiceAccount {
    pub client_email: String,
    pub private_key: String,
    pub project_id: String,
    pub token_uri: String,
}

impl fmt::Debug for ServiceAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceAccount")
            .field("client_email", &self.client_email)
            .field("private_key", &"[redacted]")
            .field("project_id", &self.project_id)
            .field("token_uri", &self.token_uri)
            .finish()
    }
}

#[derive(Deserialize)]
struct RawServiceAccount {
    client_email: Option<String>,
    private_key: Option<String>,
    project_id: Option<String>,
    token_uri: Option<String>,
}

impl ServiceAccount {
    /// Parse a service account strictly from raw JSON content (never reads the
    /// filesystem) and require an official HTTPS Google OAuth `token_uri`.
    ///
    /// Use this for untrusted/multi-tenant server credentials stored in a
    /// database or supplied over RPC.
    pub fn from_json(raw: &str) -> Result<Self, Error> {
        Self::parse_json_inner(raw, false)
    }

    /// Parse a service account from either raw JSON content (starting with `'{'`)
    /// or a local filesystem path (expanding a leading `~/` via `HOME`), capped
    /// at 256 KiB and restricted to regular files.
    ///
    /// Only invoke this for trusted local CLI arguments or host environment
    /// variables (`GOOGLE_APPLICATION_CREDENTIALS` / `VERTEX_SA_JSON`).
    pub fn from_json_or_path(raw_or_path: &str) -> Result<Self, Error> {
        let json = load_credential_json(raw_or_path)?;
        Self::from_json(&json)
    }

    #[cfg(test)]
    pub(crate) fn from_json_allow_custom_token_uri(raw: &str) -> Result<Self, Error> {
        Self::parse_json_inner(raw, true)
    }

    fn parse_json_inner(raw: &str, allow_custom_token_uri: bool) -> Result<Self, Error> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Error::Protocol(
                "Vertex AI service account credential is empty".into(),
            ));
        }
        if !trimmed.starts_with('{') {
            return Err(Error::Protocol(
                "Vertex AI service account credential must be a JSON object".into(),
            ));
        }
        let parsed: RawServiceAccount = serde_json::from_str(trimmed)
            .map_err(|_| Error::Protocol("invalid Vertex AI service account JSON".into()))?;
        let client_email = required_field(parsed.client_email, "client_email")?;
        let private_key = parsed
            .private_key
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                Error::Protocol("Vertex AI service account JSON missing 'private_key'".into())
            })?;
        let project_id = required_field(parsed.project_id, "project_id")?;
        let token_uri = parsed
            .token_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_TOKEN_URI)
            .to_owned();
        validate_token_uri(&token_uri, allow_custom_token_uri)?;
        Ok(Self {
            client_email,
            private_key,
            project_id,
            token_uri,
        })
    }
}

/// Resolve a trusted local CLI or host environment Vertex AI credential value
/// into raw JSON text. If `raw_or_path` starts with `'{'`, it is returned as-is;
/// otherwise it is read from disk (regular files only, bounded at 256 KiB).
pub fn load_credential_json(raw_or_path: &str) -> Result<String, Error> {
    let trimmed = raw_or_path.trim();
    if trimmed.is_empty() {
        return Err(Error::Protocol(
            "Vertex AI service account credential is empty".into(),
        ));
    }
    if trimmed.starts_with('{') {
        return Ok(trimmed.to_owned());
    }
    let path = expand_tilde(trimmed);
    read_bounded_sa_file(&path)
}

fn read_bounded_sa_file(path: &Path) -> Result<String, Error> {
    let file = std::fs::File::open(path).map_err(|err| {
        Error::Protocol(format!(
            "failed to read Vertex AI service account file {}: {err}",
            path.display()
        ))
    })?;
    let meta = file.metadata().map_err(|err| {
        Error::Protocol(format!(
            "failed to inspect Vertex AI service account file {}: {err}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(Error::Protocol(format!(
            "Vertex AI service account path {} must be a regular file",
            path.display()
        )));
    }
    let mut buf = Vec::new();
    file.take(MAX_SA_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| {
            Error::Protocol(format!(
                "failed to read Vertex AI service account file {}: {err}",
                path.display()
            ))
        })?;
    if buf.len() as u64 > MAX_SA_FILE_BYTES {
        return Err(Error::Protocol(format!(
            "Vertex AI service account file {} exceeds {} byte limit",
            path.display(),
            MAX_SA_FILE_BYTES
        )));
    }
    String::from_utf8(buf).map_err(|_| {
        Error::Protocol(format!(
            "Vertex AI service account file {} is not valid UTF-8",
            path.display()
        ))
    })
}

fn validate_token_uri(token_uri: &str, allow_custom: bool) -> Result<(), Error> {
    let parsed_uri = Url::parse(token_uri)
        .map_err(|err| Error::Protocol(format!("invalid Vertex AI token_uri: {err}")))?;
    if allow_custom {
        if !matches!(parsed_uri.scheme(), "http" | "https") {
            return Err(Error::Protocol(
                "Vertex AI token_uri must use HTTP or HTTPS".into(),
            ));
        }
        return Ok(());
    }
    let is_official_google_oauth = parsed_uri.scheme() == "https"
        && parsed_uri.username().is_empty()
        && parsed_uri.password().is_none()
        && parsed_uri.port().is_none()
        && parsed_uri.query().is_none()
        && parsed_uri.fragment().is_none()
        && matches!(
            (
                parsed_uri
                    .host_str()
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                parsed_uri.path(),
            ),
            (Some("oauth2.googleapis.com"), "/token")
                | (Some("accounts.google.com"), "/o/oauth2/token")
        );
    if !is_official_google_oauth {
        return Err(Error::Protocol(
            "Vertex AI token_uri must be an official HTTPS Google OAuth endpoint (https://oauth2.googleapis.com/token or https://accounts.google.com/o/oauth2/token)".into(),
        ));
    }
    Ok(())
}

fn required_field(value: Option<String>, name: &str) -> Result<String, Error> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| Error::Protocol(format!("Vertex AI service account JSON missing '{name}'")))
}

fn expand_tilde(raw: &str) -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var("USERPROFILE")
        .ok()
        .or_else(|| std::env::var("HOME").ok());
    #[cfg(not(windows))]
    let home = std::env::var("HOME").ok();
    expand_tilde_with_home(raw, home.as_deref())
}

fn expand_tilde_with_home(raw: &str, home: Option<&str>) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = home.filter(|h| !h.is_empty())
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

#[derive(Serialize)]
struct JwtClaims<'a> {
    iss: &'a str,
    sub: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: u64,
    exp: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
}

fn default_expires_in() -> u64 {
    ASSERTION_TTL_SECS
}

struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

/// Async OAuth2 token cache for Vertex AI service-account JWT exchange.
pub struct VertexAuth {
    client: Client,
    sa: ServiceAccount,
    cache: Mutex<Option<CachedToken>>,
    expiry_skew: Duration,
}

impl VertexAuth {
    pub fn new(client: Client, sa: ServiceAccount) -> Self {
        Self {
            client,
            sa,
            cache: Mutex::new(None),
            expiry_skew: EXPIRY_SKEW,
        }
    }

    /// Return `(access_token, from_cache)`, refreshing when absent or within the
    /// 60-second expiry skew window.
    pub async fn bearer_token(&self) -> Result<(String, bool), Error> {
        let mut cache = self.cache.lock().await;
        if let Some(cached) = cache.as_ref()
            && cached.expires_at.saturating_duration_since(Instant::now()) > self.expiry_skew
        {
            return Ok((cached.access_token.clone(), true));
        }
        let (access_token, ttl) = self.exchange_token().await?;
        *cache = Some(CachedToken {
            access_token: access_token.clone(),
            expires_at: Instant::now() + ttl,
        });
        Ok((access_token, false))
    }

    /// Clear any cached Bearer token (e.g. after an HTTP 401 from Vertex).
    pub async fn invalidate(&self) {
        *self.cache.lock().await = None;
    }

    pub(crate) fn redact(&self, message: &str) -> String {
        redact_secret_slices(message, &[&self.sa.private_key])
    }

    fn sign_assertion(&self, now_unix: u64) -> Result<String, Error> {
        let claims = JwtClaims {
            iss: &self.sa.client_email,
            sub: &self.sa.client_email,
            scope: CLOUD_PLATFORM_SCOPE,
            aud: &self.sa.token_uri,
            iat: now_unix,
            exp: now_unix.saturating_add(ASSERTION_TTL_SECS),
        };
        let key = EncodingKey::from_rsa_pem(self.sa.private_key.as_bytes()).map_err(|_| {
            Error::Protocol("invalid RSA private_key in Vertex AI service account".into())
        })?;
        encode(&Header::new(Algorithm::RS256), &claims, &key)
            .map_err(|_| Error::Protocol("failed to sign Vertex AI JWT assertion".into()))
    }

    async fn exchange_token(&self) -> Result<(String, Duration), Error> {
        let token_url = Url::parse(&self.sa.token_uri)
            .map_err(|err| Error::Protocol(format!("invalid Vertex AI token_uri: {err}")))?;
        let assertion = self.sign_assertion(now_unix())?;
        let form_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", JWT_GRANT_TYPE)
            .append_pair("assertion", &assertion)
            .finish();

        let redact_msg = |msg: &str| {
            let step = crate::redact_secrets(&token_url, None, msg);
            redact_secret_slices(&step, &[&self.sa.private_key, &assertion])
        };

        let mut response = self
            .client
            .post(token_url.clone())
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form_body)
            .send()
            .await
            .map_err(|err| {
                let is_builder = err.is_builder();
                let raw = err.without_url().to_string();
                if is_builder {
                    Error::Protocol(redact_msg(&raw))
                } else {
                    Error::Interrupted(redact_msg(&raw))
                }
            })?;

        let status = response.status();
        if !status.is_success() {
            let mut body = Vec::new();
            while body.len() < MAX_TOKEN_ERROR_BYTES {
                let Some(chunk) = response.chunk().await.map_err(|err| {
                    Error::Interrupted(redact_msg(&err.without_url().to_string()))
                })?
                else {
                    break;
                };
                let take = chunk.len().min(MAX_TOKEN_ERROR_BYTES - body.len());
                body.extend_from_slice(&chunk[..take]);
            }
            let message = redact_msg(&String::from_utf8_lossy(&body));
            return Err(Error::Http {
                status: status.as_u16(),
                message,
            });
        }

        let mut body = Vec::new();
        while body.len() < MAX_TOKEN_RESPONSE_BYTES {
            let Some(chunk) = response
                .chunk()
                .await
                .map_err(|err| Error::Interrupted(redact_msg(&err.without_url().to_string())))?
            else {
                break;
            };
            let take = chunk.len().min(MAX_TOKEN_RESPONSE_BYTES - body.len());
            body.extend_from_slice(&chunk[..take]);
        }

        let token_response: TokenResponse = serde_json::from_slice(&body)
            .map_err(|_| Error::Protocol("invalid Vertex AI OAuth token response".into()))?;
        if token_response.access_token.trim().is_empty() {
            return Err(Error::Protocol(
                "Vertex AI OAuth token response missing access_token".into(),
            ));
        }
        Ok((
            token_response.access_token,
            Duration::from_secs(token_response.expires_in),
        ))
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn redact_secret_slices(message: &str, secrets: &[&str]) -> String {
    let mut out = message.to_owned();
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        out = out.replace(secret, "[redacted]");
        let trimmed = secret.trim();
        if !trimmed.is_empty() && trimmed != *secret {
            out = out.replace(trimmed, "[redacted]");
        }
        if secret.contains('\n') {
            let escaped = secret.replace('\n', "\\n");
            out = out.replace(&escaped, "[redacted]");
        }
    }
    out
}

/// True when `host` is Google's global (`aiplatform.googleapis.com`) or regional
/// (`<location>-aiplatform.googleapis.com`) Vertex AI endpoint host.
pub fn is_vertex_host(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    host == "aiplatform.googleapis.com" || regional_host_location(&host).is_some()
}

fn regional_host_location(host: &str) -> Option<&str> {
    let loc = host.strip_suffix("-aiplatform.googleapis.com")?;
    is_valid_location(loc).then_some(loc)
}

fn is_valid_location(loc: &str) -> bool {
    !loc.is_empty()
        && !loc.starts_with('-')
        && !loc.ends_with('-')
        && loc.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn extract_location_from_path(path: &str) -> Option<String> {
    let mut segments = path.split('/');
    while let Some(seg) = segments.next() {
        if seg == "locations" {
            let candidate = segments
                .next()?
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .trim();
            if is_valid_location(candidate) {
                return Some(candidate.to_owned());
            }
        }
    }
    None
}

/// Determine the Vertex AI location from `base_url` (regional host prefix or
/// `/locations/<loc>` path segment), falling back to `VERTEX_LOCATION` and
/// finally `"global"`.
pub fn parse_vertex_location(base_url: &str) -> String {
    let env_loc = std::env::var("VERTEX_LOCATION").ok();
    parse_vertex_location_with_env(base_url, env_loc.as_deref())
}

fn parse_vertex_location_with_env(base_url: &str, env_location: Option<&str>) -> String {
    let trimmed = base_url.trim();
    if let Ok(url) = Url::parse(trimmed) {
        if let Some(host) = url.host_str() {
            let lower = host.to_ascii_lowercase();
            if let Some(loc) = regional_host_location(&lower) {
                return loc.to_owned();
            }
        }
        if let Some(loc) = extract_location_from_path(url.path()) {
            return loc;
        }
    } else if let Some(loc) = extract_location_from_path(trimmed) {
        return loc;
    }
    if let Some(loc) = env_location.map(str::trim).filter(|s| !s.is_empty()) {
        return loc.to_owned();
    }
    "global".to_owned()
}

/// Build the official Vertex AI HTTPS host for `location`.
pub fn vertex_host(location: &str) -> String {
    let loc = location.trim();
    if loc.is_empty() || loc.eq_ignore_ascii_case("global") {
        "https://aiplatform.googleapis.com".to_owned()
    } else {
        format!("https://{loc}-aiplatform.googleapis.com")
    }
}

/// Build the streaming Vertex AI inference endpoint URL for `protocol`, `base_url`,
/// `project_id`, and `model`.
///
/// Non-Vertex HTTP(S) `base_url` values (such as loopback mock servers or corporate
/// proxies) keep their scheme, host, and port while receiving the full Vertex API path.
pub fn vertex_endpoint(
    protocol: Protocol,
    base_url: &str,
    project_id: &str,
    model: &str,
) -> Result<Url, Error> {
    let location = parse_vertex_location(base_url);
    vertex_endpoint_with_location(protocol, base_url, project_id, model, &location)
}

fn vertex_endpoint_with_location(
    protocol: Protocol,
    base_url: &str,
    project_id: &str,
    model: &str,
    location: &str,
) -> Result<Url, Error> {
    let (publisher, clean_model, action) = match protocol {
        Protocol::VertexGemini => (
            "google",
            model.trim().strip_prefix("models/").unwrap_or(model.trim()),
            "streamGenerateContent",
        ),
        Protocol::VertexAnthropic => ("anthropic", model.trim(), "streamRawPredict"),
        _ => {
            return Err(Error::Protocol(
                "vertex_endpoint requires a Vertex AI protocol".into(),
            ));
        }
    };
    let project_id = project_id.trim();
    if project_id.is_empty()
        || project_id.contains('/')
        || project_id.contains('?')
        || project_id.contains('#')
    {
        return Err(Error::Protocol(
            "Vertex AI service account has invalid project_id".into(),
        ));
    }
    if clean_model.is_empty() {
        return Err(Error::Protocol(
            "Vertex AI model name cannot be empty".into(),
        ));
    }
    let location = location.trim();
    if !is_valid_location(location) {
        return Err(Error::Protocol(format!(
            "invalid Vertex AI location: {location}"
        )));
    }

    let trimmed_base = base_url.trim();
    let mut url = if trimmed_base.is_empty() {
        Url::parse(&vertex_host(location)).map_err(|err| Error::Protocol(err.to_string()))?
    } else {
        let parsed = Url::parse(trimmed_base).map_err(|err| Error::Protocol(err.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::Protocol(
                "provider URL must use HTTP or HTTPS".into(),
            ));
        }
        if parsed.host_str().is_some_and(is_vertex_host) {
            Url::parse(&vertex_host(location)).map_err(|err| Error::Protocol(err.to_string()))?
        } else {
            parsed
        }
    };

    let path = format!(
        "/v1/projects/{project_id}/locations/{location}/publishers/{publisher}/models/{clean_model}:{action}"
    );
    url.set_path(&path);
    if protocol == Protocol::VertexGemini && !url.query_pairs().any(|(k, _)| k == "alt") {
        url.query_pairs_mut().append_pair("alt", "sse");
    }
    Ok(url)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::OnceLock;

    use aws_lc_rs::{
        encoding::{AsDer, Pkcs8V1Der, PublicKeyX509Der},
        rsa::{KeyPair, KeySize},
        signature::KeyPair as _,
    };
    use base64::Engine;

    fn der_to_pem(label: &str, der: &[u8]) -> String {
        let b64 = base64::engine::general_purpose::STANDARD.encode(der);
        let mut pem = format!("-----BEGIN {label}-----\n");
        for chunk in b64.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
            pem.push('\n');
        }
        pem.push_str(&format!("-----END {label}-----\n"));
        pem
    }

    /// Ephemeral 2048-bit RSA PKCS#8 keypair generated once per test binary
    /// via workspace `aws-lc-rs` (zero committed PEM literals, zero RustCrypto).
    pub(crate) fn rsa_test_keypair() -> &'static (String, String) {
        static PAIR: OnceLock<(String, String)> = OnceLock::new();
        PAIR.get_or_init(|| {
            let pair = KeyPair::generate(KeySize::Rsa2048).expect("generate test RSA key");
            let priv_der: Pkcs8V1Der<'_> = pair.as_der().expect("encode PKCS#8 DER");
            let pub_der: PublicKeyX509Der<'_> =
                pair.public_key().as_der().expect("encode SPKI DER");
            let private_pem = der_to_pem("PRIVATE KEY", priv_der.as_ref());
            let public_pem = der_to_pem("PUBLIC KEY", pub_der.as_ref());
            (private_pem, public_pem)
        })
    }

    pub(crate) fn test_service_account_json(token_uri: &str) -> String {
        let (private_pem, _) = rsa_test_keypair();
        serde_json::json!({
            "type": "service_account",
            "project_id": "test-gcp-project",
            "client_email": "octos-bot@test-gcp-project.iam.gserviceaccount.com",
            "private_key": private_pem,
            "token_uri": token_uri,
        })
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    };

    use jsonwebtoken::{DecodingKey, Validation, decode};
    use serde_json::Value;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::{test_support::*, *};

    #[test]
    fn service_account_from_json_forbids_paths_and_non_google_token_uris() {
        let json = serde_json::json!({
            "client_email": "sa@proj.iam.gserviceaccount.com",
            "private_key": "-----BEGIN PRIVATE KEY-----\ndummy\n-----END PRIVATE KEY-----\n",
            "project_id": "my-proj"
        })
        .to_string();

        let sa = ServiceAccount::from_json(&json).unwrap();
        assert_eq!(sa.client_email, "sa@proj.iam.gserviceaccount.com");
        assert_eq!(sa.project_id, "my-proj");
        assert_eq!(sa.token_uri, DEFAULT_TOKEN_URI);
        assert!(format!("{sa:?}").contains("[redacted]"));
        assert!(!format!("{sa:?}").contains("dummy"));

        // Official legacy Google OAuth URI is also accepted.
        let legacy_json = serde_json::json!({
            "client_email": "sa@proj.iam.gserviceaccount.com",
            "private_key": "dummy",
            "project_id": "my-proj",
            "token_uri": "https://accounts.google.com/o/oauth2/token"
        })
        .to_string();
        assert_eq!(
            ServiceAccount::from_json(&legacy_json).unwrap().token_uri,
            "https://accounts.google.com/o/oauth2/token"
        );

        // Write a real SA JSON file on disk: `from_json` MUST refuse file paths,
        // while explicit trusted `from_json_or_path` loads bounded regular files.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sa.json");
        std::fs::write(&path, &json).unwrap();
        assert!(
            ServiceAccount::from_json(path.to_str().unwrap()).is_err(),
            "from_json must never read host filesystem paths"
        );
        let from_file = ServiceAccount::from_json_or_path(path.to_str().unwrap()).unwrap();
        assert_eq!(from_file.project_id, "my-proj");
        assert_eq!(from_file.client_email, sa.client_email);

        // `load_credential_json` rejects directories and files > 256 KiB.
        assert!(load_credential_json(dir.path().to_str().unwrap()).is_err());
        let big_path = dir.path().join("huge.json");
        std::fs::write(&big_path, vec![b'a'; (MAX_SA_FILE_BYTES + 16) as usize]).unwrap();
        assert!(
            load_credential_json(big_path.to_str().unwrap())
                .unwrap_err()
                .to_string()
                .contains("limit")
        );

        // Reject SSRF / non-official `token_uri` values in production `from_json`.
        for bad_uri in [
            "http://169.254.169.254/computeMetadata/v1/",
            "http://127.0.0.1:8080/token",
            "http://oauth2.googleapis.com/token",
            "https://attacker.example/token",
            "https://oauth2.googleapis.com:8443/token",
            "https://oauth2.googleapis.com/token?x=1",
            "https://user:pass@oauth2.googleapis.com/token",
            "https://oauth2.googleapis.com/other",
        ] {
            let bad_sa = serde_json::json!({
                "client_email": "sa@proj.iam.gserviceaccount.com",
                "private_key": "dummy",
                "project_id": "my-proj",
                "token_uri": bad_uri
            })
            .to_string();
            assert!(
                ServiceAccount::from_json(&bad_sa).is_err(),
                "must reject non-official token_uri {bad_uri}"
            );
        }

        // Tilde expansion helper.
        assert_eq!(
            expand_tilde_with_home("~/keys/sa.json", Some("/home/alice")),
            PathBuf::from("/home/alice/keys/sa.json")
        );

        // Reject missing required fields and empty input.
        assert!(ServiceAccount::from_json("   ").is_err());
        assert!(ServiceAccount::from_json("{not json").is_err());
        assert!(
            ServiceAccount::from_json(r#"{"private_key":"k","project_id":"p"}"#)
                .unwrap_err()
                .to_string()
                .contains("client_email")
        );
        assert!(
            ServiceAccount::from_json(r#"{"client_email":"e","project_id":"p"}"#)
                .unwrap_err()
                .to_string()
                .contains("private_key")
        );
        assert!(
            ServiceAccount::from_json(r#"{"client_email":"e","private_key":"k"}"#)
                .unwrap_err()
                .to_string()
                .contains("project_id")
        );
    }

    #[test]
    fn location_host_and_endpoint_building_for_global_regional_and_custom_urls() {
        assert_eq!(
            parse_vertex_location_with_env("https://aiplatform.googleapis.com", None),
            "global"
        );
        assert_eq!(
            parse_vertex_location_with_env("https://aiplatform.googleapis.com", Some("us-east5")),
            "us-east5"
        );
        assert_eq!(
            parse_vertex_location_with_env(
                "https://europe-west1-aiplatform.googleapis.com",
                Some("us-east5")
            ),
            "europe-west1"
        );
        assert_eq!(
            parse_vertex_location_with_env(
                "https://aiplatform.googleapis.com/v1/projects/p/locations/us-central1",
                None
            ),
            "us-central1"
        );
        assert_eq!(vertex_host("global"), "https://aiplatform.googleapis.com");
        assert_eq!(
            vertex_host("us-east5"),
            "https://us-east5-aiplatform.googleapis.com"
        );

        // Global Gemini on Vertex (strips models/ prefix and appends ?alt=sse).
        let gemini_global = vertex_endpoint_with_location(
            Protocol::VertexGemini,
            "https://aiplatform.googleapis.com",
            "proj-1",
            "models/gemini-2.5-pro",
            "global",
        )
        .unwrap();
        assert_eq!(
            gemini_global.as_str(),
            "https://aiplatform.googleapis.com/v1/projects/proj-1/locations/global/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );

        // Regional Claude on Vertex.
        let claude_regional = vertex_endpoint(
            Protocol::VertexAnthropic,
            "https://us-east5-aiplatform.googleapis.com",
            "proj-2",
            "claude-sonnet-4-5@20250929",
        )
        .unwrap();
        assert_eq!(
            claude_regional.as_str(),
            "https://us-east5-aiplatform.googleapis.com/v1/projects/proj-2/locations/us-east5/publishers/anthropic/models/claude-sonnet-4-5@20250929:streamRawPredict"
        );

        // Custom loopback test server preserves scheme+host+port.
        let loopback = vertex_endpoint_with_location(
            Protocol::VertexGemini,
            "http://127.0.0.1:18080",
            "proj-test",
            "gemini-3-flash-preview",
            "global",
        )
        .unwrap();
        assert_eq!(
            loopback.as_str(),
            "http://127.0.0.1:18080/v1/projects/proj-test/locations/global/publishers/google/models/gemini-3-flash-preview:streamGenerateContent?alt=sse"
        );

        // Corporate HTTPS proxy preserves host and port.
        let proxy = vertex_endpoint_with_location(
            Protocol::VertexAnthropic,
            "https://vertex-proxy.internal:8443",
            "proj-corp",
            "claude-opus-4-6",
            "europe-west1",
        )
        .unwrap();
        assert_eq!(
            proxy.as_str(),
            "https://vertex-proxy.internal:8443/v1/projects/proj-corp/locations/europe-west1/publishers/anthropic/models/claude-opus-4-6:streamRawPredict"
        );

        // Host validation rejects spoofed suffixes.
        assert!(is_vertex_host("aiplatform.googleapis.com"));
        assert!(is_vertex_host("us-east5-aiplatform.googleapis.com"));
        assert!(!is_vertex_host("aiplatform.googleapis.com.evil.com"));
        assert!(!is_vertex_host("evil.com-aiplatform.googleapis.com"));
        assert!(!is_vertex_host("127.0.0.1"));
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = socket.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let header_end = pos + 4;
                let headers = String::from_utf8_lossy(&buf[..header_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= header_end + content_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn oauth_jwt_exchange_verifies_rs256_caches_and_refreshes_on_expiry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token_uri = format!("http://{addr}/token");
        let hits = Arc::new(AtomicUsize::new(0));
        let captured_requests = Arc::new(StdMutex::new(Vec::<String>::new()));

        let hits_srv = hits.clone();
        let captured_srv = captured_requests.clone();
        let server = tokio::spawn(async move {
            // Response 1: long-lived token (3600s) -> cached across back-to-back calls.
            // Response 2: short-lived token (30s <= 60s skew) -> triggers immediate refresh on next call.
            // Response 3: refreshed token (3600s).
            let payloads = [
                r#"{"access_token":"ya29.tok-1","expires_in":3600,"token_type":"Bearer"}"#, // gitleaks:allow
                r#"{"access_token":"ya29.tok-short","expires_in":30,"token_type":"Bearer"}"#, // gitleaks:allow
                r#"{"access_token":"ya29.tok-3","expires_in":3600,"token_type":"Bearer"}"#, // gitleaks:allow
            ];
            for body in payloads {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let req = read_http_request(&mut socket).await;
                captured_srv.lock().unwrap().push(req);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let sa = ServiceAccount::from_json_allow_custom_token_uri(&test_service_account_json(
            &token_uri,
        ))
        .unwrap();
        let auth = VertexAuth::new(crate::build_http_client(|b| b).unwrap(), sa);

        // Call 1: fetches tok-1 (fresh). Call 2: hits cache without contacting server.
        assert_eq!(
            auth.bearer_token().await.unwrap(),
            ("ya29.tok-1".into(), false)
        );
        assert_eq!(
            auth.bearer_token().await.unwrap(),
            ("ya29.tok-1".into(), true)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Simulate expiry by clearing / expiring cached entry.
        {
            let mut guard = auth.cache.lock().await;
            guard.as_mut().unwrap().expires_at = Instant::now();
        }
        // Call 3: refreshes and gets tok-short (ttl 30s <= 60s skew).
        assert_eq!(
            auth.bearer_token().await.unwrap(),
            ("ya29.tok-short".into(), false)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // Call 4: tok-short is within the 60s expiry skew, so it refreshes immediately to tok-3.
        assert_eq!(
            auth.bearer_token().await.unwrap(),
            ("ya29.tok-3".into(), false)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        // Call 5: tok-3 is cached (3600s > 60s skew).
        assert_eq!(
            auth.bearer_token().await.unwrap(),
            ("ya29.tok-3".into(), true)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        server.await.unwrap();

        // Inspect first HTTP request and cryptographically verify its RS256 JWT assertion.
        let first_req = captured_requests.lock().unwrap()[0].clone();
        let (headers, body) = first_req.split_once("\r\n\r\n").unwrap();
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("content-type: application/x-www-form-urlencoded"),
            "missing form content-type: {headers}"
        );
        let params: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(body.as_bytes())
                .into_owned()
                .collect();
        assert_eq!(
            params.get("grant_type").map(String::as_str),
            Some(JWT_GRANT_TYPE)
        );
        let assertion = params.get("assertion").expect("missing JWT assertion");
        let (_, public_pem) = rsa_test_keypair();
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[&token_uri]);
        let decoded = decode::<Value>(
            assertion,
            &DecodingKey::from_rsa_pem(public_pem.as_bytes()).unwrap(),
            &validation,
        )
        .expect("JWT assertion must verify with RSA public key");
        assert_eq!(decoded.header.alg, Algorithm::RS256);
        assert_eq!(
            decoded.claims["iss"],
            "octos-bot@test-gcp-project.iam.gserviceaccount.com"
        );
        assert_eq!(
            decoded.claims["sub"],
            "octos-bot@test-gcp-project.iam.gserviceaccount.com"
        );
        assert_eq!(decoded.claims["scope"], CLOUD_PLATFORM_SCOPE);
        assert_eq!(decoded.claims["aud"], token_uri);
        let iat = decoded.claims["iat"].as_u64().unwrap();
        let exp = decoded.claims["exp"].as_u64().unwrap();
        assert_eq!(exp - iat, ASSERTION_TTL_SECS);
    }

    #[tokio::test]
    async fn oauth_error_redacts_assertion_and_private_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token_uri = format!("http://{addr}/token");

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let req = read_http_request(&mut socket).await;
            let (_, body) = req.split_once("\r\n\r\n").unwrap();
            let params: std::collections::HashMap<String, String> =
                url::form_urlencoded::parse(body.as_bytes())
                    .into_owned()
                    .collect();
            let echoed_assertion = params.get("assertion").cloned().unwrap_or_default();
            let err_body = format!("invalid_grant for assertion={echoed_assertion}");
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                err_body.len(),
                err_body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });

        let sa = ServiceAccount::from_json_allow_custom_token_uri(&test_service_account_json(
            &token_uri,
        ))
        .unwrap();
        let private_key_copy = sa.private_key.clone();
        let auth = VertexAuth::new(crate::build_http_client(|b| b).unwrap(), sa);
        let err = auth.bearer_token().await.unwrap_err();
        server.await.unwrap();

        let msg = err.to_string();
        assert!(matches!(err, Error::Http { status: 401, .. }), "{msg}");
        assert!(
            msg.contains("[redacted]"),
            "assertion must be redacted: {msg}"
        );
        assert!(
            !msg.contains("eyJ"),
            "JWT assertion leaked in error message: {msg}"
        );
        assert!(
            !msg.contains(&private_key_copy),
            "private key leaked in error message: {msg}"
        );
    }
}
