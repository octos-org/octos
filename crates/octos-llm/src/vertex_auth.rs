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

use async_trait::async_trait;
use eyre::{Result, WrapErr};
use secrecy::SecretString;
use serde::Deserialize;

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

/// Something that yields a Vertex AI bearer token (cached + auto-refreshing).

#[async_trait]
pub trait TokenSource: Send + Sync {
    /// Return a currently-valid access token.
    async fn token(&self) -> Result<String>;
}

/// Signing and caching: needs the JWT library.
#[cfg(feature = "vertex")]
mod signing;
#[cfg(feature = "vertex")]
pub use signing::VertexTokenProvider;
