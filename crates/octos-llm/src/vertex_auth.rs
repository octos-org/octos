//! Vertex AI service-account auth.
//!
//! Google Vertex AI does not accept a plain API key like AI Studio. It uses
//! OAuth2 Bearer tokens minted from a service-account JSON key:
//!
//! 1. Parse the SA JSON (`client_email`, `private_key`, `project_id`, `token_uri`).
//! 2. Sign a short-lived JWT assertion (RS256) with the SA private key.
//! 3. Exchange the assertion at `token_uri` for an `access_token` (~1h TTL).
//! 4. Cache the token and refresh shortly before expiry.
//!
//! [`GeminiProvider`](crate::gemini::GeminiProvider) holds a
//! [`TokenSource`] (typically a [`VertexTokenProvider`]) and attaches
//! `Authorization: Bearer <token>` to each request when in Vertex mode.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use eyre::{Result, WrapErr};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;

/// OAuth2 scope required for Vertex AI generateContent.
const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
/// JWT assertion lifetime (Google caps this at 1h).
const ASSERTION_TTL_SECS: u64 = 3600;
/// Refresh this long before actual expiry so a token is never used right as it
/// lapses (clock skew + in-flight request slack).
const EXPIRY_SKEW: Duration = Duration::from_secs(60);
/// Google's default token endpoint, used when the SA JSON omits `token_uri`.
fn default_token_uri() -> String {
    "https://oauth2.googleapis.com/token".to_string()
}

/// A Google service account, parsed from its JSON key file.
#[derive(Clone)]
pub struct ServiceAccount {
    pub client_email: String,
    pub private_key: SecretString,
    pub project_id: String,
    pub token_uri: String,
}

#[derive(Deserialize)]
struct RawServiceAccount {
    client_email: Option<String>,
    private_key: Option<String>,
    project_id: Option<String>,
    #[serde(default = "default_token_uri")]
    token_uri: String,
}

impl ServiceAccount {
    /// Parse a service account from its JSON contents.
    pub fn from_json(s: &str) -> Result<Self> {
        let raw: RawServiceAccount =
            serde_json::from_str(s).wrap_err("invalid service account JSON")?;
        Ok(Self {
            client_email: raw
                .client_email
                .ok_or_else(|| eyre::eyre!("service account JSON missing 'client_email'"))?,
            private_key: SecretString::from(
                raw.private_key
                    .ok_or_else(|| eyre::eyre!("service account JSON missing 'private_key'"))?,
            ),
            project_id: raw
                .project_id
                .ok_or_else(|| eyre::eyre!("service account JSON missing 'project_id'"))?,
            token_uri: raw.token_uri,
        })
    }

    /// Read and parse a service account from a JSON file on disk.
    pub fn from_path(path: &std::path::Path) -> Result<Self> {
        let data = std::fs::read_to_string(path)
            .wrap_err_with(|| format!("failed to read service account JSON: {}", path.display()))?;
        Self::from_json(&data)
    }
}

/// Current unix time in seconds (wall clock).
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Build the JWT claim set for a service-account token exchange.
///
/// Split out from signing so the claim shape is unit-testable without a real
/// RSA key.
fn build_claims(sa: &ServiceAccount, now_unix: u64) -> serde_json::Value {
    serde_json::json!({
        "iss": sa.client_email,
        "scope": SCOPE,
        "aud": sa.token_uri,
        "iat": now_unix,
        "exp": now_unix + ASSERTION_TTL_SECS,
    })
}

/// Sign a JWT assertion (RS256) for the service account.
fn build_assertion(sa: &ServiceAccount, now_unix: u64) -> Result<String> {
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};

    let claims = build_claims(sa, now_unix);
    let key = EncodingKey::from_rsa_pem(sa.private_key.expose_secret().as_bytes())
        .wrap_err("invalid RSA private_key in service account")?;
    encode(&Header::new(Algorithm::RS256), &claims, &key).wrap_err("failed to sign JWT assertion")
}

/// Something that yields a Vertex AI bearer token (cached + auto-refreshing).

#[async_trait]
pub trait TokenSource: Send + Sync {
    /// Return a currently-valid access token.
    async fn token(&self) -> Result<String>;
}

/// Fetches a fresh `(token, ttl)` from the token endpoint. Split from caching so
/// the cache logic can be tested with a fake fetcher (no network, no signing).

#[async_trait]
trait TokenFetch: Send + Sync {
    async fn fetch(&self) -> Result<(String, Duration)>;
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

/// Real fetcher: sign an assertion and exchange it at Google's token endpoint.
struct GoogleJwtFetch {
    sa: ServiceAccount,
    client: reqwest::Client,
}

#[async_trait]
impl TokenFetch for GoogleJwtFetch {
    async fn fetch(&self) -> Result<(String, Duration)> {
        let assertion = build_assertion(&self.sa, now_unix())?;
        let params = [
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", assertion.as_str()),
        ];
        let resp = self
            .client
            .post(&self.sa.token_uri)
            .form(&params)
            .send()
            .await
            .wrap_err("failed to request Vertex access token")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            eyre::bail!("Vertex token endpoint returned {status}: {body}");
        }
        let tr: TokenResponse = resp
            .json()
            .await
            .wrap_err("invalid Vertex token response body")?;
        Ok((tr.access_token, Duration::from_secs(tr.expires_in)))
    }
}

struct Cached {
    value: String,
    expires_at: Instant,
}

/// Caching, auto-refreshing Vertex token provider.
pub struct VertexTokenProvider {
    fetcher: Box<dyn TokenFetch>,
    cache: Mutex<Option<Cached>>,
    skew: Duration,
}

impl VertexTokenProvider {
    /// Build a provider that signs + exchanges tokens for the given service
    /// account, using the default LLM HTTP timeouts for the token-exchange call.
    pub fn from_service_account(sa: ServiceAccount) -> Self {
        Self::from_service_account_with_timeout(
            sa,
            crate::provider::DEFAULT_LLM_TIMEOUT_SECS,
            crate::provider::DEFAULT_LLM_CONNECT_TIMEOUT_SECS,
        )
    }

    /// Like [`from_service_account`], but bounds the token-exchange HTTP client
    /// with the given timeouts so a stalled OAuth endpoint can't hang a chat
    /// past the configured LLM timeout before `generateContent` is reached.
    pub fn from_service_account_with_timeout(
        sa: ServiceAccount,
        timeout_secs: u64,
        connect_timeout_secs: u64,
    ) -> Self {
        Self {
            fetcher: Box::new(GoogleJwtFetch {
                sa,
                client: crate::provider::build_http_client(timeout_secs, connect_timeout_secs),
            }),
            cache: Mutex::new(None),
            skew: EXPIRY_SKEW,
        }
    }
}

#[async_trait]
impl TokenSource for VertexTokenProvider {
    async fn token(&self) -> Result<String> {
        // Fast path: a cached token with comfortable remaining lifetime.
        {
            let guard = self.cache.lock().expect("token cache poisoned");
            if let Some(c) = guard.as_ref() {
                if c.expires_at.saturating_duration_since(Instant::now()) > self.skew {
                    return Ok(c.value.clone());
                }
            }
        }
        // Slow path: refresh. (A rare concurrent double-fetch is harmless.)
        let (value, ttl) = self.fetcher.fetch().await?;
        let expires_at = Instant::now() + ttl;
        let mut guard = self.cache.lock().expect("token cache poisoned");
        *guard = Some(Cached {
            value: value.clone(),
            expires_at,
        });
        Ok(value)
    }
}
