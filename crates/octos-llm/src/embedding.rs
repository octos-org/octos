//! Embedding provider trait and OpenAI-compatible HTTP implementation.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use eyre::{Result, WrapErr};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use url::Url;

const DEFAULT_EMBEDDING_TIMEOUT_SECS: u64 = 30;
const DEFAULT_EMBEDDING_CONNECT_TIMEOUT_SECS: u64 = 10;
const MAX_ERROR_BODY_BYTES: usize = 512;

/// Scheduling class for an embedding request.
///
/// Remote providers can ignore this hint. In-process providers use it to keep
/// best-effort episode writes from starving user-visible recall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingPriority {
    /// A user-visible recall or an explicitly requested memory search.
    Foreground,
    /// A best-effort episode/backfill write. Implementations may shed this
    /// work with an error when their bounded queue is full.
    Background,
}

/// A [`EmbeddingPriority::Background`] request was shed because the
/// provider's bounded background queue is full. Callers can classify it
/// (`err.downcast_ref::<EmbedQueueFull>()`) for bounded retry.
#[derive(Debug)]
pub struct EmbedQueueFull {
    pub detail: String,
}

impl fmt::Display for EmbedQueueFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl std::error::Error for EmbedQueueFull {}

/// Trait for embedding providers.
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// Generate embeddings for a batch of texts.
    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;

    /// Generate embeddings with a scheduling hint.
    async fn embed_with_priority(
        &self,
        texts: &[&str],
        _priority: EmbeddingPriority,
    ) -> Result<Vec<Vec<f32>>> {
        self.embed(texts).await
    }

    /// The dimensionality of the embedding vectors.
    fn dimension(&self) -> usize;

    /// Stable identifier for provenance tracking (`provider/model`), e.g.
    /// `local/embeddinggemma-300M-Q8_0` or `openai/text-embedding-3-small`.
    fn provider_id(&self) -> String {
        format!("embed-{}", self.dimension())
    }

    /// Only in-process providers may automatically embed stored record bodies.
    fn is_in_process(&self) -> bool {
        false
    }

    /// Whether this provider can currently produce vectors immediately.
    fn is_ready(&self) -> bool {
        true
    }
}

/// OpenAI-compatible HTTP `/embeddings` provider.
pub struct OpenAIEmbedder {
    client: Client,
    api_key: String,
    model: String,
    base_url: String,
    dimensions: Option<u32>,
}

impl fmt::Debug for OpenAIEmbedder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAIEmbedder")
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("dimensions", &self.dimensions)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

impl OpenAIEmbedder {
    /// Create a new OpenAI-compatible embedder with the given API key.
    /// Default model: `text-embedding-3-small` (1536 dimensions).
    pub fn new(api_key: impl Into<String>) -> Self {
        let client = crate::build_http_client(|b| {
            b.timeout(Duration::from_secs(DEFAULT_EMBEDDING_TIMEOUT_SECS))
                .connect_timeout(Duration::from_secs(DEFAULT_EMBEDDING_CONNECT_TIMEOUT_SECS))
        })
        .unwrap_or_else(|_| Client::new());
        Self {
            client,
            api_key: api_key.into(),
            model: "text-embedding-3-small".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            dimensions: None,
        }
    }

    /// Construct an embedder from explicit environment variables when configured:
    /// - `OCTOS_EMBEDDING_API_KEY` (required to enable; or `OCTOS_EMBEDDING_BASE_URL` for local keyless endpoints)
    /// - `OCTOS_EMBEDDING_BASE_URL` (optional; default `https://api.openai.com/v1`)
    /// - `OCTOS_EMBEDDING_MODEL` (optional; default `text-embedding-3-small`)
    /// - `OCTOS_EMBEDDING_DIMENSIONS` (optional `u32`)
    pub fn from_env() -> Option<Self> {
        let api_key = std::env::var("OCTOS_EMBEDDING_API_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let base_url = std::env::var("OCTOS_EMBEDDING_BASE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        if api_key.is_none() && base_url.is_none() {
            return None;
        }
        let mut embedder = Self::new(api_key.unwrap_or_default());
        if let Some(url) = base_url {
            embedder = embedder.with_base_url(url);
        }
        if let Ok(model) = std::env::var("OCTOS_EMBEDDING_MODEL") {
            let trimmed = model.trim();
            if !trimmed.is_empty() {
                embedder = embedder.with_model(trimmed);
            }
        }
        if let Ok(raw_dim) = std::env::var("OCTOS_EMBEDDING_DIMENSIONS")
            && let Ok(dim) = raw_dim.trim().parse::<u32>()
            && dim > 0
        {
            embedder = embedder.with_dimensions(dim);
        }
        Some(embedder)
    }

    /// Request a specific output dimension (OpenAI-standard `dimensions` field).
    pub fn with_dimensions(mut self, dimensions: u32) -> Self {
        self.dimensions = Some(dimensions);
        self
    }

    /// The configured embedding model id.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Set a custom base URL.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    /// Set a custom model.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    model: &'a str,
    input: &'a [&'a str],
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<u32>,
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingData>,
}

#[derive(Deserialize)]
struct EmbeddingData {
    embedding: Vec<f32>,
}

fn truncate_error_body(body: &str) -> String {
    if body.len() <= MAX_ERROR_BODY_BYTES {
        return body.to_string();
    }
    let mut end = MAX_ERROR_BODY_BYTES;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &body[..end])
}

#[async_trait]
impl EmbeddingProvider for OpenAIEmbedder {
    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/embeddings", self.base_url.trim_end_matches('/'));
        let body = EmbeddingRequest {
            model: &self.model,
            input: texts,
            dimensions: self.dimensions,
        };

        let mut req = self.client.post(&url).json(&body);
        if !self.api_key.is_empty() {
            req = req.bearer_auth(&self.api_key);
        }
        let resp = req.send().await.wrap_err("embedding request failed")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let raw = resp.text().await.unwrap_or_default();
            let redacted = Url::parse(&url)
                .map(|parsed| crate::redact_secrets(&parsed, Some(&self.api_key), &raw))
                .unwrap_or(raw);
            eyre::bail!(
                "embedding API error ({}): {}",
                status,
                truncate_error_body(&redacted)
            );
        }

        let result: EmbeddingResponse = resp
            .json()
            .await
            .wrap_err("failed to parse embedding response")?;

        Ok(result.data.into_iter().map(|d| d.embedding).collect())
    }

    fn dimension(&self) -> usize {
        if let Some(d) = self.dimensions {
            return d as usize;
        }
        match self.model.as_str() {
            "text-embedding-3-large" => 3072,
            _ => 1536,
        }
    }

    fn provider_id(&self) -> String {
        format!("openai/{}", self.model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_embedder_redacts_api_key_in_debug_and_tracks_dimensions() {
        let embedder = OpenAIEmbedder::new("test-key-value")
            .with_base_url("https://example.invalid/v1/")
            .with_model("text-embedding-3-large");
        assert_eq!(embedder.dimension(), 3072);
        let dbg = format!("{embedder:?}");
        assert!(!dbg.contains("test-key-value"));
        assert!(dbg.contains("[redacted]"));

        let custom = embedder.with_dimensions(1024);
        assert_eq!(custom.dimension(), 1024);
    }
}
