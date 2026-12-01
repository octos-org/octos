//! Provider registry — one module per provider, single lookup for construction.
//!
//! Each sub-module exports a `pub const ENTRY: ProviderEntry` and a `create()`
//! factory.  Adding a new provider = add a file + one line in `ALL`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use eyre::Result;

use crate::openai::ModelHints;
use crate::provider::LlmProvider;

// ── Family defaults, from the catalog ───────────────────────────────────────

/// The canonical `model_catalog.json`, compiled in — the same SSOT the CLI
/// serves for onboarding. It is the single place a model NAME is written down;
/// no provider module hardcodes one.
const CANONICAL_MODEL_CATALOG: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../model_catalog.json"
));

/// `family -> default model`, built once from the rows flagged `"default": true`.
///
/// A family's default used to be a `&'static str` on each `ProviderEntry`, which
/// meant the same fact lived in two places and drifted: four families (deepseek,
/// minimax, openrouter, vertex) had hardcoded defaults that no catalog row even
/// mentioned. Reading it from the catalog makes drift impossible by construction.
fn family_defaults() -> &'static HashMap<String, String> {
    static DEFAULTS: OnceLock<HashMap<String, String>> = OnceLock::new();
    DEFAULTS.get_or_init(|| {
        let catalog: crate::adaptive::QosCatalog =
            match serde_json::from_str(CANONICAL_MODEL_CATALOG) {
                Ok(catalog) => catalog,
                Err(error) => {
                    // The catalog is compiled in, so this is a build-time-shaped
                    // failure surfacing at runtime. Degrade to "no defaults" rather
                    // than panicking a live process: every caller already handles
                    // `None` by demanding an explicit model.
                    tracing::error!(%error, "canonical model catalog failed to parse; \
                     provider families will report no default model");
                    return HashMap::new();
                }
            };
        catalog
            .models
            .iter()
            .filter(|entry| entry.is_family_default)
            .filter_map(|entry| {
                // `provider` is `"<family>/<model>"`, and the model half may
                // itself contain slashes (`openrouter/anthropic/claude-...`),
                // so split ONCE.
                let (family, model) = entry.provider.split_once('/')?;
                Some((family.to_string(), model.to_string()))
            })
            .collect()
    })
}

/// The catalog-declared default model for a provider family, if it has one.
///
/// `None` means the family requires an explicit model.
pub fn catalog_default_model(family: &str) -> Option<&'static str> {
    family_defaults().get(family).map(String::as_str)
}

// ── Provider sub-modules ────────────────────────────────────────────────────

mod anthropic;
mod dashscope;
mod deepseek;
mod gemini;
mod groq;
mod local;
mod minimax;
mod minimax_cn;
mod minimax_coding;
mod moonshot;
mod moonshot_coding;
mod nvidia;
mod ollama;
mod openai;
mod openrouter;
mod orcarouter;
pub(crate) mod r9s;
mod vertex;
mod vllm;
pub(crate) mod zai;
pub(crate) mod zai_coding;
mod zhipu;

// ── Public types ────────────────────────────────────────────────────────────

/// Parameters passed to a provider's `create` function.
pub struct CreateParams {
    /// Resolved API key (`None` for providers that don't need one).
    pub api_key: Option<String>,
    /// Model name override (`None` → use provider default).
    pub model: Option<String>,
    /// Base URL override (`None` → use provider default).
    pub base_url: Option<String>,
    /// Config-level hint overrides (`None` → auto-detect from model name).
    pub model_hints: Option<ModelHints>,
    /// HTTP request timeout in seconds (`None` → provider default).
    pub llm_timeout_secs: Option<u64>,
    /// HTTP connect timeout in seconds (`None` → provider default).
    pub llm_connect_timeout_secs: Option<u64>,
}

impl CreateParams {
    /// Returns `(timeout_secs, connect_timeout_secs)` if either is overridden.
    pub fn http_timeout(&self) -> Option<(u64, u64)> {
        match (self.llm_timeout_secs, self.llm_connect_timeout_secs) {
            (Some(t), Some(c)) => Some((t, c)),
            (Some(t), None) => Some((t, crate::provider::DEFAULT_LLM_CONNECT_TIMEOUT_SECS)),
            (None, Some(c)) => Some((crate::provider::DEFAULT_LLM_TIMEOUT_SECS, c)),
            (None, None) => None,
        }
    }
}

/// Static metadata + factory for one LLM provider.
pub struct ProviderEntry {
    /// Canonical name (e.g. `"deepseek"`).
    pub name: &'static str,
    /// Alternative names that also resolve to this provider.
    pub aliases: &'static [&'static str],
    /// Environment variable holding the API key. `None` = no key required.
    pub api_key_env: Option<&'static str>,
    /// Additional accepted API-key env var names for this provider, beyond
    /// `api_key_env` (e.g. Moonshot accepts both `MOONSHOT_API_KEY` and
    /// `KIMI_API_KEY`). Only consulted when the configured key var is already
    /// one of the provider's known names — an arbitrary custom `api_key_env`
    /// override stays exclusive and never falls back to these.
    pub key_env_aliases: &'static [&'static str],
    /// Default base URL. `None` = must be provided by user.
    pub default_base_url: Option<&'static str>,
    /// Whether construction fails without an API key.
    pub requires_api_key: bool,
    /// Whether construction fails without a base URL from config.
    pub requires_base_url: bool,
    /// Whether construction fails without a model from config.
    pub requires_model: bool,
    /// Substrings in a model name that identify this provider (for auto-detection).
    pub detect_patterns: &'static [&'static str],
    /// Declared model-discovery capability: which protocol-specific listing
    /// strategy the family speaks, or that it has no model-list endpoint and
    /// only accepts manual model ids. Consumed by
    /// [`crate::discovery::resolve_model_discovery`] — the protocol is never
    /// inferred from the family id string.
    pub model_discovery: crate::discovery::ModelDiscovery,
    /// Per-model discovery resolver for families that pick the wire protocol
    /// by MODEL NAME (r9s serves `claude-*` over the Anthropic Messages API at
    /// a rewritten `{base}/anthropic` root). Consulted by
    /// [`crate::discovery::resolve_model_discovery`] ahead of the family-wide
    /// `model_discovery` when a model is selected and no `api_type` override
    /// applies; `None` means the family-wide declaration always rules.
    pub model_discovery_for_model: Option<crate::discovery::ModelDiscoveryForModel>,
    /// Factory function with full control over provider construction.
    pub create: fn(CreateParams) -> Result<Arc<dyn LlmProvider>>,
}

impl ProviderEntry {
    /// The model this family uses when a profile names none, read from the
    /// catalog row flagged `"default": true`. `None` = the user must supply one.
    ///
    /// Was a `&'static str` const on every entry until the catalog became the
    /// single place a model name is written down.
    pub fn default_model(&self) -> Option<&'static str> {
        catalog_default_model(self.name)
    }

    /// Every API-key env var name this provider accepts: the primary
    /// `api_key_env` plus any declared `key_env_aliases`.
    pub fn key_env_names(&self) -> impl Iterator<Item = &'static str> {
        self.api_key_env
            .into_iter()
            .chain(self.key_env_aliases.iter().copied())
    }

    /// Whether `name` is one of this provider's declared key env var names.
    /// Comparison is case-SENSITIVE: environment variable names are
    /// case-sensitive on Unix, so a genuinely custom `kimi_api_key` must NOT be
    /// treated as the declared `KIMI_API_KEY` (doing so would let a missing
    /// custom override fall back to an ambient sibling credential).
    pub fn is_known_key_env(&self, name: &str) -> bool {
        self.key_env_names().any(|k| k == name)
    }
}

// ── Master list ─────────────────────────────────────────────────────────────

/// All registered providers.  Order matters for `detect_provider` — more
/// specific patterns should come before catch-all providers like groq.
static ALL: &[ProviderEntry] = &[
    anthropic::ENTRY,
    openai::ENTRY,
    gemini::ENTRY,
    vertex::ENTRY,
    r9s::ENTRY,
    openrouter::ENTRY,
    orcarouter::ENTRY,
    deepseek::ENTRY,
    groq::ENTRY,
    // Coding-plan families FIRST so an explicit `moonshot-coding` / `zai-coding`
    // resolves to the coding endpoint before the base family's name/aliases.
    moonshot_coding::ENTRY,
    moonshot::ENTRY,
    dashscope::ENTRY,
    // Region-variant families FIRST so an explicit `minimax-cn` resolves to
    // the China endpoint before the base family's name/aliases.
    minimax_cn::ENTRY,
    minimax_coding::ENTRY,
    minimax::ENTRY,
    zai_coding::ENTRY,
    zhipu::ENTRY,
    zai::ENTRY,
    nvidia::ENTRY,
    ollama::ENTRY,
    vllm::ENTRY,
    local::ENTRY,
];

// ── Public API ──────────────────────────────────────────────────────────────

/// Look up a provider by canonical name or alias (case-insensitive).
pub fn lookup(name: &str) -> Option<&'static ProviderEntry> {
    let lower = name.to_lowercase();
    ALL.iter()
        .find(|e| e.name == lower || e.aliases.iter().any(|a| a.eq_ignore_ascii_case(&lower)))
}

/// Root an explicit `api_type: "anthropic"` route on `entry`'s family targets
/// when it carries no `base_url`.
///
/// For most families this is the family's own default root. The z.ai lanes
/// moved their default root to Z.AI's OpenAI-compatible API, but the
/// Anthropic Messages protocol is only served at the Anthropic-compatible
/// root, so a saved `{"provider": "zai", "api_type": "anthropic"}` route
/// without a `base_url` (documented in the user guide) keeps working there
/// instead of posting `/v1/messages` to the OpenAI root.
pub fn anthropic_api_type_default_root(entry: &ProviderEntry) -> Option<&'static str> {
    match entry.name {
        "zai" | "zai-coding" => Some(zai::LEGACY_ANTHROPIC_ROOT),
        _ => entry.default_base_url,
    }
}

/// The root a saved `base_url` is actually served at on `entry`'s own
/// registry lane (no explicit `api_type` override), or `None` when the
/// factory uses it verbatim. The z.ai lanes migrate a saved
/// Anthropic-compatible root to their OpenAI-compatible one; surfaces that
/// probe the route outside the factory (model discovery) must follow the
/// same mapping or they probe an endpoint inference no longer uses.
pub fn migrated_lane_base_url(entry: &ProviderEntry, base_url: &str) -> Option<String> {
    let replacement = match entry.name {
        "zai" => zai::DEFAULT_BASE_URL,
        "zai-coding" => zai_coding::DEFAULT_BASE_URL,
        _ => return None,
    };
    if !zai::is_legacy_anthropic_root(base_url) {
        return None;
    }
    Some(zai::migrate_legacy_anthropic_root(
        base_url,
        replacement,
        entry.name,
    ))
}

/// All registered provider entries.
pub fn all_entries() -> &'static [ProviderEntry] {
    ALL
}

/// Whether `family` constructs a provider without an API key (`local`,
/// `ollama`, `vllm`). Connection-test and fetch-models surfaces must not
/// dead-end on "no API key" for these families.
pub fn is_keyless(family: &str) -> bool {
    lookup(family).is_some_and(|entry| !entry.requires_api_key)
}

/// All valid provider names (canonical + aliases).
pub fn all_names() -> Vec<&'static str> {
    let mut names = Vec::new();
    for e in ALL {
        names.push(e.name);
        names.extend_from_slice(e.aliases);
    }
    names
}

/// Infer a provider from a model name (e.g. `"claude-sonnet-4"` → `"anthropic"`).
///
/// Returns the canonical provider name, or `None` if no match.
pub fn detect_provider(model: &str) -> Option<&'static str> {
    let m = model.to_lowercase();

    // OpenAI o-series needs prefix check, not substring match.
    if m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4") {
        return Some("openai");
    }

    for entry in ALL {
        for pat in entry.detect_patterns {
            if m.contains(pat) {
                return Some(entry.name);
            }
        }
    }
    None
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_keep_anthropic_api_type_routes_on_the_anthropic_root_for_zai_lanes() {
        // A saved `{"provider": "zai", "api_type": "anthropic"}` route with no
        // base_url (documented in the user guide) must not post Anthropic
        // Messages to the lanes' new OpenAI-compatible default root.
        for name in ["zai", "zai-coding"] {
            let entry = lookup(name).unwrap();
            assert_eq!(
                anthropic_api_type_default_root(entry),
                Some("https://api.z.ai/api/anthropic"),
                "{name}"
            );
            assert_ne!(
                entry.default_base_url,
                anthropic_api_type_default_root(entry)
            );
        }
        // Every other family keeps its own default root.
        let anthropic = lookup("anthropic").unwrap();
        assert_eq!(
            anthropic_api_type_default_root(anthropic),
            anthropic.default_base_url
        );
        // The lane migration only rewrites the legacy root.
        let zai = lookup("zai").unwrap();
        assert_eq!(
            migrated_lane_base_url(zai, "https://api.z.ai/api/anthropic/").as_deref(),
            Some(zai::DEFAULT_BASE_URL)
        );
        assert_eq!(
            migrated_lane_base_url(zai, "https://proxy.example/v4"),
            None
        );
        assert_eq!(
            migrated_lane_base_url(anthropic, "https://api.z.ai/api/anthropic"),
            None
        );
    }

    /// Every engine name a user might type for a local OpenAI-compatible
    /// server resolves to the ONE unified `local` family.
    #[test]
    fn should_resolve_local_engine_aliases_to_the_local_family() {
        for alias in [
            "local",
            "llamacpp",
            "llama.cpp",
            "llama-server",
            "llama_server",
            "lmstudio",
            "lm-studio",
            "openai-compatible",
        ] {
            let e = lookup(alias).unwrap_or_else(|| panic!("{alias} must resolve"));
            assert_eq!(e.name, "local", "{alias} must resolve to the local family");
        }
    }

    #[test]
    fn minimax_coding_uses_subscription_key_and_latest_plan_model() {
        let plan = lookup("minimax-coding").expect("MiniMax M Plan registered");
        assert_eq!(lookup("minimax-m-plan").map(|e| e.name), Some(plan.name));
        assert_eq!(
            lookup("minimax-token-plan").map(|e| e.name),
            Some(plan.name)
        );
        assert_eq!(plan.api_key_env, Some("MINIMAX_CODING_API_KEY"));
        // A pay-as-you-go key must not silently replace a subscription key.
        assert!(!plan.is_known_key_env("MINIMAX_API_KEY"));
        assert!(!plan.is_known_key_env("MINIMAX_CN_API_KEY"));
        assert!(
            (plan.create)(CreateParams {
                api_key: None,
                model: None,
                base_url: None,
                model_hints: None,
                llm_timeout_secs: None,
                llm_connect_timeout_secs: None,
            })
            .is_err(),
            "a subscription credential is required"
        );
        let provider = (plan.create)(CreateParams {
            api_key: Some("test-subscription-key".into()),
            model: None,
            base_url: None,
            model_hints: None,
            llm_timeout_secs: None,
            llm_connect_timeout_secs: None,
        })
        .expect("construct M Plan provider");
        let metadata = provider.provider_metadata();
        assert_eq!(metadata.provider, "minimax-coding");
        assert_eq!(metadata.model, "MiniMax-M3.1-Flash-Preview");
        assert_eq!(plan.default_base_url, Some("https://api.minimax.io/v1"));
        assert_eq!(detect_provider("MiniMax-M3"), Some("minimax"));
    }
}
