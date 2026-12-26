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
#[cfg(feature = "oasp")]
mod oasp;
mod ollama;
mod openai;
mod openrouter;
pub(crate) mod r9s;
#[cfg(feature = "vertex")]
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
    app_headers: &'static [(&'static str, &'static str)],
    p: CreateParams,
) -> Result<Arc<dyn LlmProvider>> {
    let http_timeout = p.http_timeout();
    let key = require_key(p.api_key, missing_key_msg)?;
    let model = resolve_model(name, p.model)?;
    let url = p.base_url.unwrap_or_else(|| default_url.into());
    let hints = p
        .model_hints
        .or_else(|| default_hints.map(|detect| detect(&model)));
    let provider = build_openai_provider(Some(name), &key, &model, Some(&url), hints, http_timeout);
    Ok(Arc::new(provider.with_app_headers(app_headers)))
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
        $(, default_hints: $hints_fn:expr)?
        $(, app_headers: $app_headers:expr)? $(,)?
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
                let app_headers: Option<&'static [(&'static str, &'static str)]> =
                    None $(.or(Some($app_headers)))?;
                create_openai_compat(
                    $name,
                    $url,
                    $missing,
                    default_hints,
                    app_headers.unwrap_or_default(),
                    p,
                )
            },
        }
    };
}

/// Z.AI's Anthropic-compatible root, served only to routes that set
/// `api_type: "anthropic"` (see [`anthropic_api_type_default_root`]).
const ZAI_ANTHROPIC_ROOT: &str = "https://api.z.ai/api/anthropic";

fn nodecode_default_hints(model: &str) -> ModelHints {
    // Nodecode Cyber v1 supports standard OpenAI `reasoning_effort`
    // (`none|low|medium|high`, server default when omitted).
    let mut hints = ModelHints::detect(model);
    if model.to_lowercase().starts_with("nodecode-cyber") {
        hints.reasoning_style = crate::openai::ReasoningStyle::Effort;
    }
    hints
}

fn orcarouter_default_hints(model: &str) -> ModelHints {
    // #2219 review — hints must be derived from the UPSTREAM model name
    // (`gpt-5`), not the full provider-prefixed id (`openai/gpt-5`):
    // ModelHints::detect matches prefixes at the string start, so the full
    // id would silently lose GPT-5's request settings (max_tokens instead
    // of max_completion_tokens, forwarded temperature, dropped reasoning
    // effort). The full id is passed to OpenAIProvider::new unchanged (the
    // wire keeps `openai/gpt-5`); the detect input is only the last path
    // segment. Explicit hint overrides are applied AFTER the detected
    // defaults, so they still win.
    ModelHints::detect(model.rsplit('/').next().unwrap_or(model))
}

fn hopscotch_default_hints(model: &str) -> ModelHints {
    // Ids are pinned `provider/model` (`z-ai/glm-5.3`); detect from the
    // upstream id, since ModelHints::detect matches at the string start.
    ModelHints::detect(model.rsplit('/').next().unwrap_or(model))
}

fn martllm_default_hints(model: &str) -> ModelHints {
    // MartLLM ids carry the maker (`z-ai/glm-5.3`, `deepseek/deepseek-v4.1-flash`);
    // hints are detected from the part after the last `/`, the model's own name.
    ModelHints::detect(model.rsplit('/').next().unwrap_or(model))
}

fn trustedrouter_default_hints(model: &str) -> ModelHints {
    // Ids are `vendor/model` (`deepseek/deepseek-v4-flash`); detect from the
    // upstream id, since ModelHints::detect matches at the string start.
    ModelHints::detect(model.rsplit('/').next().unwrap_or(model))
}

fn zai_coding_default_hints(model: &str) -> ModelHints {
    // GLM Coding Plan rejects non-text content parts with code 1210.
    // Preserve the tool result's metadata and attachment path instead of
    // turning a read_file image into a provider-fatal image_url request.
    // An explicit route override still wins for compatible custom models.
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
    #[cfg(feature = "vertex")]
    vertex::ENTRY,
    r9s::ENTRY,
    openrouter::ENTRY,
    // #2219 — OrcaRouter: an OpenAI-compatible aggregator (same category as
    // OpenRouter). Docs: <https://docs.orcarouter.ai>. Base URL and the
    // provider-prefixed model ids (`openai/gpt-4o-mini`,
    // `anthropic/claude-sonnet-4.6`, …) come from the official quickstart and
    // models pages; `/v1/models` is the standard OpenAI list endpoint, so
    // model discovery reuses OPENAI_MODELS. Only the chat-completions surface
    // is wired here — OrcaRouter-specific surfaces (image/video generation,
    // prompt caching, budgets, team access controls) are NOT claimed or
    // exposed; the generic OpenAI-compatible path remains for everything else.
    openai_compat_entry! {
        name: "orcarouter",
        aliases: &[],
        api_key_env: "ORCAROUTER_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.orcarouter.ai/v1",
        // Models are provider-prefixed (`openai/…`, `anthropic/…`, …); no
        // un-prefixed detect pattern is safe to claim.
        detect_patterns: &[],
        missing_key: "ORCAROUTER_API_KEY not set",
        default_hints: orcarouter_default_hints,
    },
    // Nodecode (Foresight Labs): OpenAI-compatible Chat Completions endpoint
    // serving Cyber v1 (`nodecode-cyber-v1`). Docs: <https://nodecode.ai/docs/cyber>.
    // `/v1/models` follows the standard OpenAI list schema, so model discovery
    // reuses OPENAI_MODELS. Only the chat-completions surface is wired here -
    // image generation (`nodecode-image-v1`) and embeddings are not exposed.
    openai_compat_entry! {
        name: "nodecode",
        aliases: &[],
        api_key_env: "NODECODE_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.nodecode.ai/v1",
        detect_patterns: &["nodecode-"],
        missing_key: "NODECODE_API_KEY not set",
        default_hints: nodecode_default_hints,
    },
    // Hopscotch: OpenAI-compatible LLM router. Docs:
    // <https://docs.hopscotchlabs.ai/integrations/overview>. Model ids are
    // pinned `provider/model` (`z-ai/glm-5.3`, `anthropic/claude-sonnet-5-5`),
    // so hints come from the upstream id. `/v1/models` is the standard
    // OpenAI list endpoint, so discovery reuses OPENAI_MODELS.
    // Only chat completions are wired here. Hopscotch also serves
    // `/v1/embeddings`; embeddings in octos come from the separate `embedding` config.
    openai_compat_entry! {
        name: "hopscotch",
        aliases: &[],
        api_key_env: "HOPSCOTCH_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.hopscotchlabs.ai/v1",
        detect_patterns: &[],
        missing_key: "HOPSCOTCH_API_KEY not set",
        default_hints: hopscotch_default_hints,
    },
    // MartLLM: OpenAI-compatible API for chat models plus image, video, music
    // and speech models under one key. Docs: <https://martllm.com/docs>.
    // `GET /v1/models` answers the standard OpenAI list (no key needed), so
    // discovery reuses OPENAI_MODELS. Only chat completions are wired here.
    openai_compat_entry! {
        name: "martllm",
        aliases: &[],
        api_key_env: "MARTLLM_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.martllm.com/v1",
        detect_patterns: &[],
        missing_key: "MARTLLM_API_KEY not set",
        default_hints: martllm_default_hints,
    },
    // TrustedRouter: OpenAI-compatible LLM router. Docs:
    // <https://trustedrouter.com/docs?utm_source=octos>. Model ids are `vendor/model`, so hints
    // come from the upstream id. `GET /v1/models` is the standard OpenAI list
    // (no key needed) and carries context and output limits, so discovery
    // reuses OPENAI_MODELS. Only chat completions are wired here.
    openai_compat_entry! {
        name: "trustedrouter",
        aliases: &[],
        api_key_env: "TRUSTEDROUTER_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.trustedrouter.com/v1",
        detect_patterns: &[],
        missing_key: "TRUSTEDROUTER_API_KEY not set",
        default_hints: trustedrouter_default_hints,
        app_headers: &[
            ("HTTP-Referer", "https://github.com/heyong4725/octos"),
            ("X-Title", "octos"),
        ],
    },
    // Scrokroad: OpenAI-compatible API for open-weight models, including
    // uncensored variants. Docs: <https://scrokroad.com/docs>. Ids carry no
    // vendor prefix (`glm-5.4-uncensored`), so the default hint detection
    // applies. `/v1/models` is the standard OpenAI list endpoint.
    openai_compat_entry! {
        name: "scrokroad",
        aliases: &[],
        api_key_env: "SCROKROAD_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://api.scrokroad.com/v1",
        detect_patterns: &[],
        missing_key: "SCROKROAD_API_KEY not set",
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
        // Groq hosts many open-source models — llama and mixtral are common.
        detect_patterns: &["llama", "mixtral"],
        missing_key: "GROQ_API_KEY not set",
    },
    // Coding-plan families FIRST so an explicit `moonshot-coding` / `zai-coding`
    // resolves to the coding endpoint before the base family's name/aliases.

    // Kimi **Coding Plan** family. Distinct from the regular `moonshot` family: it
    // targets the subscription coding endpoint `https://api.kimi.com/coding/v1`
    // (OpenAI-compatible) rather than `api.moonshot.ai`, and its keys are the
    // `sk-kimi-…` coding-plan keys, which the standard Moonshot endpoints reject.
    // The plan exposes `k3` (Kimi K3 — up to 1M context on higher tiers, low/high/
    // max thinking) plus `kimi-for-coding` / `kimi-for-coding-highspeed`.
    openai_compat_entry! {
        name: "moonshot-coding",
        aliases: &["kimi-coding"],
        api_key_env: "KIMI_CODING_API_KEY",
        key_env_aliases: &["KIMI_API_KEY", "MOONSHOT_API_KEY"],
        default_base_url: "https://api.kimi.com/coding/v1",
        // Selected explicitly by family, not auto-detected: the coding models (`k3`,
        // `kimi-for-coding`) must not be silently routed to the regular `moonshot`
        // endpoint, which would reject a coding-plan key.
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

    // MiniMax **China** family. Distinct from the regular `minimax` family: it
    // targets the China endpoint `https://api.minimaxi.com/v1` (OpenAI-compatible)
    // rather than the international `https://api.minimax.io/v1`, because MiniMax
    // Token-plan subscription keys are issued by the China platform
    // (platform.minimaxi.com) and are region-bound — the international site
    // rejects them with a 401. Mirrors the `moonshot` / `moonshot-coding` split.
    openai_compat_entry! {
        name: "minimax-cn",
        aliases: &["minimaxi"],
        api_key_env: "MINIMAX_CN_API_KEY",
        key_env_aliases: &["MINIMAX_API_KEY"],
        default_base_url: "https://api.minimaxi.com/v1",
        // Selected explicitly by family, not auto-detected: the models share the
        // base family's `MiniMax-*` names, so `detect_provider` keeps resolving
        // them to `minimax` (international) and the China endpoint is opt-in.
        detect_patterns: &[],
        // The Anthropic-protocol route (sk-cp- Coding-plan keys) is selected via
        // the `api_type` override, not by model name — the family-wide
        // declaration always rules.
        missing_key: "MINIMAX_CN_API_KEY (MiniMax China) not set",
    },
    // MiniMax's international M Plan (formerly Token/Coding Plan). It shares
    // the regular API root but requires a Subscription Key for plan-only models.
    // Keep its credential separate so a PAYG key cannot silently replace it.
    // https://platform.minimax.io/docs/guides/text-generation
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
    // Z.AI **GLM Coding Plan** family. Speaks the OpenAI Chat Completions
    // protocol against the coding-plan root `https://api.z.ai/api/coding/paas/v4`
    // and defaults to the GLM coding model, taking the coding-plan key, so the
    // plan is a first-class, pre-wired option rather than a manual base-url +
    // model override. A profile route can still override `base_url` / `model`.
    //
    // Why OpenAI and not the Anthropic-compatible `/api/anthropic` root this lane
    // used to target: Z.AI's prompt cache is implicit only. It never honours
    // Anthropic `cache_control` breakpoints (the Anthropic-compatible root accepts
    // and ignores them, answering `cache_read_input_tokens: 0` on every request),
    // and it reports hits only on the OpenAI-compatible root, in
    // `usage.prompt_tokens_details.cached_tokens`. Measured on 21 Sep 2026 with
    // the same key and the same two-request agent turn: 0 cached tokens via
    // `/api/anthropic` versus ~12.7k cached of ~12.7k prompt tokens via
    // `/api/coding/paas/v4`, with the prefix surviving across sessions. An agent
    // loop on the old root re-billed its whole context on every iteration.
    openai_compat_entry! {
        name: "zai-coding",
        aliases: &["z.ai-coding", "glm-coding"],
        api_key_env: "ZAI_CODING_API_KEY",
        key_env_aliases: &["ZAI_API_KEY"],
        // The GLM Coding Plan's OpenAI-compatible root (versioned: `.../v4`, so the
        // discovery probe must not append another version segment).
        default_base_url: "https://api.z.ai/api/coding/paas/v4",
        // Selected explicitly by family — not auto-detected from a bare `glm-*`
        // model, which the regular `zai`/`zhipu` families already handle.
        detect_patterns: &[],
        // Plain OpenAI chat shape: no `cache_control` (Z.AI's OpenAI root has
        // rejected the field outright — "Extra inputs are not permitted") and no
        // `prompt_cache_key` affinity, which Z.AI does not implement; caching is
        // server-side and automatic, and the provider already normalises
        // `prompt_tokens_details.cached_tokens` into `TokenUsage::cache_read_tokens`.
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
    // Z.AI's general (pay-as-you-go) API. Speaks the OpenAI Chat Completions
    // protocol against `https://api.z.ai/api/paas/v4`.
    //
    // This lane used to target Z.AI's Anthropic-compatible root with explicit
    // `cache_control` breakpoints. Z.AI's prompt cache is implicit only: the
    // Anthropic-compatible root accepts the breakpoints and ignores them (every
    // request answers `cache_read_input_tokens: 0`), while the OpenAI-compatible
    // root caches the repeated prefix automatically and reports the hit in
    // `usage.prompt_tokens_details.cached_tokens`. See the `zai-coding` entry for the
    // measurement; the same applies to this root per Z.AI's context-caching docs.
    openai_compat_entry! {
        name: "zai",
        aliases: &["z.ai"],
        api_key_env: "ZAI_API_KEY",
        key_env_aliases: &[],
        // Z.AI's OpenAI-compatible root (versioned: `.../v4`).
        default_base_url: "https://api.z.ai/api/paas/v4",
        // Z.AI hosts multiple model families — no simple detect pattern.
        detect_patterns: &[],
        // Plain OpenAI chat shape: no `cache_control` (Z.AI's OpenAI root rejects
        // the field) and no `prompt_cache_key` affinity (not implemented by
        // Z.AI); caching is server-side and automatic.
        missing_key: "ZAI_API_KEY not set",
    },
    openai_compat_entry! {
        name: "nvidia",
        aliases: &["nim"],
        api_key_env: "NVIDIA_API_KEY",
        key_env_aliases: &[],
        default_base_url: "https://integrate.api.nvidia.com/v1",
        // Nvidia NIM hosts many models — no simple detect pattern.
        detect_patterns: &[],
        missing_key: "NVIDIA_API_KEY not set",
    },
    ollama::ENTRY,
    vllm::ENTRY,
    #[cfg(feature = "oasp")]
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
