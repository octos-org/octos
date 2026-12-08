use std::sync::Arc;

use eyre::Result;

use crate::openai::OpenAIProvider;
use crate::provider::LlmProvider;

use super::{CreateParams, ProviderEntry};

/// Z.AI's general (pay-as-you-go) API. Speaks the OpenAI Chat Completions
/// protocol against `https://api.z.ai/api/paas/v4`.
///
/// This lane used to target Z.AI's Anthropic-compatible root with explicit
/// `cache_control` breakpoints. Z.AI's prompt cache is implicit only: the
/// Anthropic-compatible root accepts the breakpoints and ignores them (every
/// request answers `cache_read_input_tokens: 0`), while the OpenAI-compatible
/// root caches the repeated prefix automatically and reports the hit in
/// `usage.prompt_tokens_details.cached_tokens`. See `zai_coding.rs` for the
/// measurement; the same applies to this root per Z.AI's context-caching docs.
pub const ENTRY: ProviderEntry = ProviderEntry {
    name: "zai",
    aliases: &["z.ai"],
    api_key_env: Some("ZAI_API_KEY"),
    key_env_aliases: &[],
    default_base_url: Some(DEFAULT_BASE_URL),
    requires_api_key: true,
    requires_base_url: false,
    requires_model: false,
    // Z.AI hosts multiple model families — no simple detect pattern.
    detect_patterns: &[],
    model_discovery: crate::discovery::OPENAI_MODELS,
    model_discovery_for_model: None,
    create,
};

/// Z.AI's OpenAI-compatible root (versioned: `.../v4`).
pub(crate) const DEFAULT_BASE_URL: &str = "https://api.z.ai/api/paas/v4";

/// Z.AI's Anthropic-compatible root, served only to routes that set
/// `api_type: "anthropic"` (see `registry::anthropic_api_type_default_root`).
pub(crate) const ANTHROPIC_ROOT: &str = "https://api.z.ai/api/anthropic";

fn create(p: CreateParams) -> Result<Arc<dyn LlmProvider>> {
    let http_timeout = p.http_timeout();
    let key = p
        .api_key
        .ok_or_else(|| eyre::eyre!("ZAI_API_KEY not set"))?;
    let model = p
        .model
        .or_else(|| ENTRY.default_model().map(str::to_string))
        .ok_or_else(|| {
            eyre::eyre!(
                "{}: no model given and the catalog declares no default for this family",
                ENTRY.name
            )
        })?;
    let url = p.base_url.unwrap_or_else(|| DEFAULT_BASE_URL.into());
    // Plain OpenAI chat shape: no `cache_control` (Z.AI's OpenAI root rejects
    // the field) and no `prompt_cache_key` affinity (not implemented by
    // Z.AI); caching is server-side and automatic.
    let mut provider = OpenAIProvider::new(&key, &model)
        .with_provider_label("zai")
        .with_base_url(&url);
    if let Some(hints) = p.model_hints {
        provider = provider.with_hints(hints);
    }
    if let Some((t, c)) = http_timeout {
        provider = provider.with_http_timeout(t, c);
    }
    Ok(Arc::new(provider))
}
