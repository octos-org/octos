//! Compiled-in model limits from the workspace-root `model_catalog.json`.

use std::sync::OnceLock;

use serde::Deserialize;

const RAW_CATALOG: &str = include_str!("../../../model_catalog.json");

/// Context window and output token limits for one model deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelLimits {
    pub context_window: usize,
    pub max_output_tokens: u32,
}

impl Default for ModelLimits {
    fn default() -> Self {
        Self {
            context_window: 65_536,
            max_output_tokens: 16_384,
        }
    }
}

impl ModelLimits {
    /// Effort-aware per-turn output limit that never exceeds the model's real
    /// `max_output_tokens`, while scaling headroom with thinking effort so
    /// reasoning chains and long tool/file outputs do not collide with a
    /// hardcoded 16 KiB ceiling.
    pub fn max_output_for_effort(self, effort: Option<crate::Effort>) -> u32 {
        let ceiling = match effort {
            Some(crate::Effort::Off | crate::Effort::Low) => 16_384,
            Some(crate::Effort::Medium) => 32_768,
            Some(crate::Effort::High | crate::Effort::Max) | None => 65_536,
        };
        let window = u32::try_from(self.context_window).unwrap_or(u32::MAX);
        self.max_output_tokens.min(ceiling).min(window).max(1)
    }

    /// Default per-turn output limit when no explicit thinking effort is set.
    pub fn default_max_output_tokens(self) -> u32 {
        self.max_output_for_effort(None)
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
                let leaf_lower = full_lower
                    .rsplit('/')
                    .next()
                    .unwrap_or(&full_lower)
                    .to_string();
                let leaf_norm = leaf_lower.replace('.', "-");
                Entry {
                    full_lower,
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
/// 2. Exact leaf model ID match (ignoring leading `models/` or `<provider>/`)
/// 3. Dot/hyphen-normalized leaf match (e.g. `claude-opus-4.6` -> `claude-opus-4-6`)
/// 4. Longest boundary-delimited leaf prefix match (e.g. `claude-opus-4-6-20260501`)
pub fn model_limits(model: &str) -> Option<ModelLimits> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let query = trimmed
        .strip_prefix("models/")
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    let query_leaf = query.rsplit('/').next().unwrap_or(&query);
    let query_norm = query_leaf.replace('.', "-");

    let entries = catalog();
    if let Some(hit) = entries.iter().find(|e| e.full_lower == query) {
        return Some(hit.limits);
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
        .max_by_key(|e| e.leaf_norm.len())
        .map(|e| e.limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_exact_leaf_dot_normalized_and_dated_snapshot_limits() {
        let opus46 = model_limits("anthropic/claude-opus-4-6").unwrap();
        assert_eq!(opus46.context_window, 1_000_000);
        assert_eq!(opus46.max_output_tokens, 128_000);
        assert_eq!(opus46.default_max_output_tokens(), 65_536);
        assert_eq!(
            opus46.max_output_for_effort(Some(crate::Effort::Low)),
            16_384
        );
        assert_eq!(
            opus46.max_output_for_effort(Some(crate::Effort::Medium)),
            32_768
        );
        assert_eq!(
            opus46.max_output_for_effort(Some(crate::Effort::High)),
            65_536
        );
        assert_eq!(
            opus46.max_output_for_effort(Some(crate::Effort::Max)),
            65_536
        );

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

        // Boundary check: unrelated prefix (e.g. gpt-50) must not match gpt-5.
        assert_eq!(model_limits("gpt-50-custom"), None);
        assert_eq!(model_limits(""), None);
    }
}
