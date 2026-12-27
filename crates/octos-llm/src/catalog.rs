//! Compiled-in model limits from the workspace-root `model_catalog.json`.

use std::sync::OnceLock;

use serde::Deserialize;

const RAW_CATALOG: &str = include_str!("../../../model_catalog.json");

/// Context window and output token limits for a cataloged model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelLimits {
    pub context_window: usize,
    pub max_output_tokens: u32,
}

impl ModelLimits {
    /// Per-turn default output limit scaled to the model's own context window:
    /// respects small-output models (e.g. 4096 on Claude 3 Haiku), keeps 32K–64K
    /// windows at <= 16_384, and scales large windows proportionally (`window / 4`)
    /// up to the model's cataloged `max_output_tokens` without a fixed ceiling.
    pub fn default_max_output_tokens(self) -> u32 {
        self.default_max_output_tokens_for_window(self.context_window)
    }

    /// Same as [`Self::default_max_output_tokens`], bounded by an explicit
    /// effective context window (e.g. `OCTOS_CONTEXT_WINDOW` / `--context-window`).
    pub fn default_max_output_tokens_for_window(self, effective_context_window: usize) -> u32 {
        let window = effective_context_window.min(self.context_window);
        let floor = (window / 2).clamp(1, 16_384);
        let window_cap = u32::try_from((window / 4).max(floor)).unwrap_or(u32::MAX);
        self.max_output_tokens.clamp(1, window_cap)
    }
}

#[derive(Deserialize)]
struct CatalogFile {
    models: Vec<RawCatalogModel>,
}

#[derive(Deserialize)]
struct RawCatalogModel {
    provider: String,
    context_window: usize,
    max_output: u32,
}

struct Entry {
    full_lower: String,
    provider_lower: Option<String>,
    leaf_lower: String,
    leaf_norm: String,
    limits: ModelLimits,
}

fn catalog() -> &'static [Entry] {
    static ENTRIES: OnceLock<Vec<Entry>> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        let parsed: CatalogFile =
            serde_json::from_str(RAW_CATALOG).expect("compiled model_catalog.json must be valid");
        parsed
            .models
            .into_iter()
            .filter(|m| m.context_window > 0 && m.max_output > 0)
            .map(|m| {
                let full_lower = m.provider.trim().to_ascii_lowercase();
                let provider_lower = full_lower.split_once('/').map(|(p, _)| p.to_string());
                let leaf_lower = full_lower
                    .rsplit('/')
                    .next()
                    .unwrap_or(&full_lower)
                    .to_string();
                let leaf_norm = leaf_lower.replace('.', "-");
                Entry {
                    full_lower,
                    provider_lower,
                    leaf_lower,
                    leaf_norm,
                    limits: ModelLimits {
                        context_window: m.context_window,
                        max_output_tokens: m.max_output,
                    },
                }
            })
            .collect()
    })
}

/// Look up context-window and max-output limits for `model` from the compiled-in
/// `model_catalog.json`.
///
/// Precedence:
/// 1. Exact `provider/model` match (case-insensitive)
/// 2. Same-provider leaf match (exact, then dot/hyphen-normalized) when `model` carries `<provider>/`
/// 3. Global exact leaf model ID match (ignoring leading `models/` or `<provider>/`)
/// 4. Global dot/hyphen-normalized leaf match (e.g. `claude-opus-4.6` -> `claude-opus-4-6`)
/// 5. Longest boundary-delimited leaf prefix match (preferring same provider on equal length)
pub fn model_limits(model: &str) -> Option<ModelLimits> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let query = trimmed
        .strip_prefix("models/")
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    let query_provider = query.split_once('/').map(|(p, _)| p);
    let query_leaf = query.rsplit('/').next().unwrap_or(&query);
    let query_norm = query_leaf.replace('.', "-");

    let entries = catalog();
    if let Some(hit) = entries.iter().find(|e| e.full_lower == query) {
        return Some(hit.limits);
    }
    if let Some(prov) = query_provider {
        if let Some(hit) = entries
            .iter()
            .find(|e| e.provider_lower.as_deref() == Some(prov) && e.leaf_lower == query_leaf)
        {
            return Some(hit.limits);
        }
        if let Some(hit) = entries
            .iter()
            .find(|e| e.provider_lower.as_deref() == Some(prov) && e.leaf_norm == query_norm)
        {
            return Some(hit.limits);
        }
    }
    if let Some(hit) = entries.iter().find(|e| e.leaf_lower == query_leaf) {
        return Some(hit.limits);
    }
    if let Some(hit) = entries.iter().find(|e| e.leaf_norm == query_norm) {
        return Some(hit.limits);
    }
    entries
        .iter()
        .filter(|e| {
            query_norm.starts_with(&e.leaf_norm)
                && query_norm[e.leaf_norm.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| matches!(c, '-' | ':' | '@'))
        })
        .max_by_key(|e| {
            (
                e.leaf_norm.len(),
                usize::from(
                    query_provider.is_some() && e.provider_lower.as_deref() == query_provider,
                ),
            )
        })
        .map(|e| e.limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_model_limits_preserve_provider_specific_ids() {
        let trusted = model_limits("trustedrouter/deepseek/deepseek-v4.1-flash").unwrap();
        assert_eq!(trusted.max_output_tokens, 943_718);
        assert_eq!(trusted.default_max_output_tokens(), 262_144);
        let scrok = model_limits("scrokroad/deepseek-v4.1-flash-uncensored").unwrap();
        assert_eq!(scrok.max_output_tokens, 131_072);
        assert_eq!(scrok.default_max_output_tokens(), 131_072);
        assert_eq!(
            model_limits("deepseek-v4.1-flash")
                .unwrap()
                .max_output_tokens,
            384_000
        );
        // Provider-specific limits take precedence over colliding leaves from other providers.
        let orca_kimi = model_limits("orcarouter/kimi/kimi-k2.6").unwrap();
        assert_eq!(orca_kimi.max_output_tokens, 32_768);
        assert_eq!(orca_kimi.default_max_output_tokens(), 32_768);
        assert_eq!(
            model_limits("moonshot/kimi-k2.6")
                .unwrap()
                .max_output_tokens,
            98_304
        );
        assert_eq!(
            model_limits("nvidia/deepseek-ai/deepseek-v4-flash")
                .unwrap()
                .max_output_tokens,
            384_000
        );
        assert_eq!(
            model_limits("deepseek/deepseek-v4-flash")
                .unwrap()
                .max_output_tokens,
            393_216
        );
        assert_eq!(
            model_limits("hopscotch/z-ai/glm-5.3")
                .unwrap()
                .max_output_tokens,
            128_000
        );
        assert_eq!(
            model_limits("martllm/z-ai/glm-5.3")
                .unwrap()
                .max_output_tokens,
            131_072
        );
        // Same-provider dot/hyphen normalization matches OrcaRouter's 64K Sonnet 4.6 before r9s's 128K.
        assert_eq!(
            model_limits("orcarouter/anthropic/claude-sonnet-4-6")
                .unwrap()
                .max_output_tokens,
            64_000
        );
        // Unlisted model on a qualified provider falls back cleanly to global exact leaf.
        assert_eq!(
            model_limits("orcarouter/claude-opus-4-6")
                .unwrap()
                .max_output_tokens,
            128_000
        );
    }

    #[test]
    fn resolves_exact_leaf_dot_normalized_and_dated_snapshot_limits() {
        let opus46 = model_limits("anthropic/claude-opus-4-6").unwrap();
        assert_eq!(opus46.context_window, 1_000_000);
        assert_eq!(opus46.max_output_tokens, 128_000);
        assert_eq!(opus46.default_max_output_tokens(), 128_000);
        assert_eq!(opus46.default_max_output_tokens_for_window(16_384), 8_192);
        assert_eq!(opus46.default_max_output_tokens_for_window(32_768), 16_384);
        assert_eq!(opus46.default_max_output_tokens_for_window(49_152), 16_384);
        assert_eq!(opus46.default_max_output_tokens_for_window(65_536), 16_384);
        assert_eq!(opus46.default_max_output_tokens_for_window(131_072), 32_768);
        assert_eq!(opus46.default_max_output_tokens_for_window(262_144), 65_536);

        // Dot-separated OpenRouter ID and dated snapshot resolve to claude-opus-4-6.
        assert_eq!(model_limits("anthropic/claude-opus-4.6"), Some(opus46));
        assert_eq!(model_limits("claude-opus-4-6-20260501"), Some(opus46));

        // Small-output model preserves its actual 4096 cap instead of overshooting with 8192.
        let haiku3 = model_limits("claude-3-haiku-20240307").unwrap();
        assert_eq!(haiku3.context_window, 200_000);
        assert_eq!(haiku3.default_max_output_tokens(), 4096);

        // Gemini models/ prefix stripped cleanly.
        let gemini3 = model_limits("models/gemini-3-flash-preview").unwrap();
        assert_eq!(gemini3.context_window, 1_048_576);
        assert_eq!(gemini3.max_output_tokens, 65_536);
        assert_eq!(gemini3.default_max_output_tokens(), 65_536);

        // GAAC DeepSeek-V4.1-Flash catalog entry (1M ctx, 384K max output -> 256K window/4 default).
        let ds41 = model_limits("gaac/deepseek-v4.1-flash").unwrap();
        assert_eq!(ds41.context_window, 1_048_576);
        assert_eq!(ds41.max_output_tokens, 384_000);
        assert_eq!(ds41.default_max_output_tokens(), 262_144);
        assert_eq!(model_limits("deepseek-v4.1-flash"), Some(ds41));

        // Boundary check: unrelated prefix (e.g. gpt-50) must not match gpt-5.
        assert_eq!(model_limits("gpt-50-custom"), None);
        assert_eq!(model_limits(""), None);
    }
}
