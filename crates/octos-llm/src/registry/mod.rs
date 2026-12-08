//! Provider registry — one module per provider, single lookup for construction.
//!
//! Each sub-module exports a `pub const ENTRY: ProviderEntry` and a `create()`
//! factory.  Adding a new provider = add a file + one line in `ALL`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use eyre::Result;

use crate::openai::{ModelHints, OpenAIProvider};
use crate::provider::LlmProvider;

// ── Family defaults, from the catalog ───────────────────────────────────────

/// The canonical `model_catalog.json`, compiled in — the same SSOT the CLI
/// serves for onboarding. It is the single place a model NAME is written down;
/// no provider module hardcodes one.
pub(crate) const CANONICAL_MODEL_CATALOG: &str = include_str!(concat!(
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
pub(crate) fn catalog_default_model(family: &str) -> Option<&'static str> {
    family_defaults().get(family).map(String::as_str)
}

// ── Provider sub-modules ────────────────────────────────────────────────────

mod anthropic;
mod gemini;
mod local;
mod oasp;
mod ollama;
mod openai;
mod openrouter;
pub(crate) mod r9s;
mod vertex;
mod vllm;

// ── Shared construction helpers ─────────────────────────────────────────────

pub(super) fn require_key(api_key: Option<String>, msg: &str) -> Result<String> {
    api_key.ok_or_else(|| eyre::eyre!("{msg}"))
}

pub(super) fn resolve_model(family: &str, model: Option<String>) -> Result<String> {
    model
        .or_else(|| catalog_default_model(family).map(str::to_string))
        .ok_or_else(|| {
            eyre::eyre!(
                "{family}: no model given and the catalog declares no default for this family"
            )
        })
}

pub(super) fn build_openai_provider(
    label: Option<&str>,
    key: &str,
    model: &str,
    url: Option<&str>,
    hints: Option<ModelHints>,
    http_timeout: Option<(u64, u64)>,
) -> OpenAIProvider {
    let mut provider = OpenAIProvider::new(key, model);
    if let Some(label) = label {
        provider = provider.with_provider_label(label);
    }
    if let Some(url) = url {
        provider = provider.with_base_url(url);
    }
    if let Some(hints) = hints {
        provider = provider.with_hints(hints);
    }
    if let Some((t, c)) = http_timeout {
        provider = provider.with_http_timeout(t, c);
    }
    provider
}

fn create_openai_compat(
    name: &str,
    default_url: &str,
    missing_key_msg: &str,
    default_hints: Option<fn(&str) -> ModelHints>,
    p: CreateParams,
) -> Result<Arc<dyn LlmProvider>> {
    let http_timeout = p.http_timeout();
    let key = require_key(p.api_key, missing_key_msg)?;
    let model = resolve_model(name, p.model)?;
    let url = p.base_url.unwrap_or_else(|| default_url.into());
    let hints = p
        .model_hints
        .or_else(|| default_hints.map(|detect| detect(&model)));
    Ok(Arc::new(build_openai_provider(
        Some(name),
        &key,
        &model,
        Some(&url),
        hints,
        http_timeout,
    )))
}

macro_rules! openai_compat_entry {
    (
        name: $name:expr,
        aliases: $aliases:expr,
        api_key_env: $env:expr,
        key_env_aliases: $key_aliases:expr,
        default_base_url: $url:expr,
        detect_patterns: $detect:expr,
        missing_key: $missing:expr
        $(, default_hints: $hints_fn:expr)? $(,)?
    ) => {
        ProviderEntry {
            name: $name,
            aliases: $aliases,
            api_key_env: Some($env),
            key_env_aliases: $key_aliases,
            default_base_url: Some($url),
            requires_api_key: true,
            requires_base_url: false,
            requires_model: false,
            detect_patterns: $detect,
            model_discovery: crate::discovery::OPENAI_MODELS,
            model_discovery_for_model: None,
            create: |p| {
                let default_hints: Option<fn(&str) -> ModelHints> = None $(.or(Some($hints_fn)))?;
                create_openai_compat($name, $url, $missing, default_hints, p)
            },
        }
    };
}

/// Z.AI's Anthropic-compatible root, served only to routes that set
/// `api_type: "anthropic"` (see [`anthropic_api_type_default_root`]).
const ZAI_ANTHROPIC_ROOT: &str = "https://api.z.ai/api/anthropic";

fn orcarouter_default_hints(model: &str) -> ModelHints {
    // #2219 review — hints must be derived from the UPSTREAM model name
    // (`gpt-5`), not the full provider-prefixed id (`openai/gpt-5`).
    ModelHints::detect(model.rsplit('/').next().unwrap_or(model))
}

fn zai_coding_default_hints(model: &str) -> ModelHints {
    // GLM Coding Plan rejects non-text content parts with code 1210;
    // explicit route overrides still win via `p.model_hints`.
    let mut hints = ModelHints::detect(model);
    hints.lacks_vision = true;
    hints
}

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
    // #2219 — OrcaRouter: OpenAI-compatible aggregator (`openai/…`, `anthropic/…`).
    openai_compat_entry! {
        name: "orcarouter",
        aliases: &[],
        api_key_env: "ORCAROUTER_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.orcarouter.ai/v1",
        detect_patterns: &[],
        missing_key: "ORCAROUTER_API_KEY not set",
        default_hints: orcarouter_default_hints,
    },
    openai_compat_entry! {
        name: "deepseek",
        aliases: &[],
        api_key_env: "DEEPSEEK_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.deepseek.com/v1",
        detect_patterns: &["deepseek"],
        missing_key: "DEEPSEEK_API_KEY not set",
    },
    openai_compat_entry! {
        name: "groq",
        aliases: &[],
        api_key_env: "GROQ_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.groq.com/openai/v1",
        detect_patterns: &["llama", "mixtral"],
        missing_key: "GROQ_API_KEY not set",
    },
    // Coding-plan families FIRST so an explicit `moonshot-coding` / `zai-coding`
    // resolves to the coding endpoint before the base family's name/aliases.
    openai_compat_entry! {
        name: "moonshot-coding",
        aliases: &["kimi-coding"],
        api_key_env: "KIMI_CODING_API_KEY",
        key_env_aliases: &["KIMI_API_KEY", "MOONSHOT_API_KEY"],
        default_base_url: "https://api.kimi.com/coding/v1",
        detect_patterns: &[],
        missing_key: "KIMI_CODING_API_KEY (Kimi coding plan) not set",
    },
    openai_compat_entry! {
        name: "moonshot",
        aliases: &["kimi"],
        api_key_env: "MOONSHOT_API_KEY",
        key_env_aliases: &["KIMI_API_KEY"],
        default_base_url: "https://api.moonshot.ai/v1",
        detect_patterns: &["kimi", "moonshot"],
        missing_key: "MOONSHOT_API_KEY not set",
    },
    openai_compat_entry! {
        name: "dashscope",
        aliases: &["qwen"],
        api_key_env: "DASHSCOPE_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        detect_patterns: &["qwen"],
        missing_key: "DASHSCOPE_API_KEY not set",
    },
    // Region-variant families FIRST so an explicit `minimax-cn` resolves to
    // the China endpoint before the base family's name/aliases.
    openai_compat_entry! {
        name: "minimax-cn",
        aliases: &["minimaxi"],
        api_key_env: "MINIMAX_CN_API_KEY",
        key_env_aliases: &["MINIMAX_API_KEY"],
        default_base_url: "https://api.minimaxi.com/v1",
        detect_patterns: &[],
        missing_key: "MINIMAX_CN_API_KEY (MiniMax China) not set",
    },
    openai_compat_entry! {
        name: "minimax-coding",
        aliases: &["minimax-m-plan", "minimax-token-plan"],
        api_key_env: "MINIMAX_CODING_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.minimax.io/v1",
        detect_patterns: &[],
        missing_key: "MINIMAX_CODING_API_KEY (MiniMax M Plan Subscription Key) not set",
    },
    openai_compat_entry! {
        name: "minimax",
        aliases: &[],
        api_key_env: "MINIMAX_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.minimax.io/v1",
        detect_patterns: &["minimax"],
        missing_key: "MINIMAX_API_KEY not set",
    },
    // Z.AI GLM Coding Plan (versioned `.../v4` OpenAI-compatible root for implicit caching).
    openai_compat_entry! {
        name: "zai-coding",
        aliases: &["z.ai-coding", "glm-coding"],
        api_key_env: "ZAI_CODING_API_KEY",
        key_env_aliases: &["ZAI_API_KEY"],
        default_base_url: "https://api.z.ai/api/coding/paas/v4",
        detect_patterns: &[],
        missing_key: "ZAI_CODING_API_KEY (Z.AI GLM coding plan) not set",
        default_hints: zai_coding_default_hints,
    },
    openai_compat_entry! {
        name: "zhipu",
        aliases: &["glm"],
        api_key_env: "ZHIPU_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://open.bigmodel.cn/api/paas/v4",
        detect_patterns: &["glm"],
        missing_key: "ZHIPU_API_KEY not set",
    },
    // Z.AI general pay-as-you-go OpenAI-compatible root (`.../v4`).
    openai_compat_entry! {
        name: "zai",
        aliases: &["z.ai"],
        api_key_env: "ZAI_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.z.ai/api/paas/v4",
        detect_patterns: &[],
        missing_key: "ZAI_API_KEY not set",
    },
    openai_compat_entry! {
        name: "nvidia",
        aliases: &["nim"],
        api_key_env: "NVIDIA_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://integrate.api.nvidia.com/v1",
        detect_patterns: &[],
        missing_key: "NVIDIA_API_KEY not set",
    },
    ollama::ENTRY,
    vllm::ENTRY,
    oasp::ENTRY,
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
        "zai" | "zai-coding" => Some(ZAI_ANTHROPIC_ROOT),
        _ => entry.default_base_url,
    }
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
