//! Profile environment variable, search key, and research synthesis helpers.
//!
//! Extracted out of `commands/gateway/profile_factory.rs` so `runtime/` and
//! `api/` never import upward from `crate::commands::`.

use std::collections::HashMap;

use tracing::info;

use crate::config::{Config, detect_provider};

const FIRST_PARTY_SKILL_ENV_VARS: &[&str] = &[
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "GEMINI_API_KEY",
    "GEMINI_BASE_URL",
    "GOOGLE_API_KEY",
    "GOOGLE_BASE_URL",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "VERTEX_BASE_URL",
    "DASHSCOPE_API_KEY",
    "DASHSCOPE_BASE_URL",
    "ARK_API_KEY",
    "ARK_BASE_URL",
    // Research tool operator settings (deep-search / deep-crawl):
    // self-hosted SearXNG base URL, robots.txt (default off) and the
    // search-results scrape opt-in (default off).
    "SEARXNG_URL",
    "OCTOS_RESPECT_ROBOTS",
    "OCTOS_ALLOW_SERP_SCRAPE",
];

/// Google / Vertex credential material: the raw service-account JSON, the
/// application-default-credentials path, and OAuth access tokens. Unlike
/// [`FIRST_PARTY_SKILL_ENV_VARS`], these are forwarded to skill processes
/// ONLY when the profile's own provider chain (primary or a fallback)
/// resolves to a Google-family provider — a profile that merely has Vertex
/// credentials configured but routes through a different provider must not
/// hand its SA JSON to every skill subprocess.
///
/// The names are also force-registered via
/// [`octos_agent::register_secret_env_names`]: `VERTEX_SA_JSON` in
/// particular does not look secret to the `is_secret_env_name` heuristic,
/// and the provider-build-time registration in `Config::resolve_api_key`
/// only fires when Vertex is the ACTIVE provider.
const GOOGLE_VERTEX_CREDENTIAL_ENV_VARS: &[&str] = &[
    "GOOGLE_APPLICATION_CREDENTIALS",
    "VERTEX_SA_JSON",
    "VERTEX_ACCESS_TOKEN",
    "GOOGLE_OAUTH_ACCESS_TOKEN",
];

/// Provider families that authenticate against Google Cloud credentials.
/// Mirrors the provider-name spellings `build_plugin_env` special-cases.
fn is_google_family_provider(provider: &str) -> bool {
    matches!(
        provider,
        "gemini" | "google" | "vertex" | "vertex-ai" | "vertexai"
    )
}

/// True when the profile's provider chain (primary or any fallback)
/// resolves to a Google-family provider. Mirrors the runtime provider
/// resolution: explicit `family_id` first, else `detect_provider` on the
/// selection's model id.
fn profile_uses_google_family_provider(profile: &crate::profiles::UserProfile) -> bool {
    profile.config.llm.as_ref().is_some_and(|llm| {
        llm.primary
            .iter()
            .chain(llm.fallbacks.iter())
            .any(|selection| {
                selection
                    .family_id
                    .as_deref()
                    .or_else(|| selection.model_id.as_deref().and_then(detect_provider))
                    .is_some_and(is_google_family_provider)
            })
    })
}

pub(crate) fn canonical_search_env(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "tavily" => Some("TAVILY_API_KEY"),
        "perplexity" => Some("PERPLEXITY_API_KEY"),
        "brave" => Some("BRAVE_API_KEY"),
        "you" => Some("YDC_API_KEY"),
        "serper" => Some("SERPER_API_KEY"),
        "keenable" => Some("KEENABLE_API_KEY"),
        // Not a secret: the base URL of a self-hosted SearXNG instance
        // (profile `search.providers.searxng.api_key_env` names the variable).
        "searxng" => Some("SEARXNG_URL"),
        _ => None,
    }
}

pub(crate) fn profile_search_provider_keys(
    profile: &crate::profiles::UserProfile,
) -> HashMap<String, String> {
    let resolved_env_vars = crate::auth::keychain::resolve_env_vars(&profile.config.env_vars);
    profile
        .config
        .search
        .as_ref()
        .map(|search| {
            search
                .providers
                .iter()
                .filter_map(|(provider_id, provider)| {
                    let source_key = provider.api_key_env.as_deref()?;
                    let secret = resolved_env_vars
                        .get(source_key)
                        .cloned()
                        .or_else(|| std::env::var(source_key).ok())?;
                    Some((provider_id.clone(), secret))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn push_env_once(env: &mut Vec<(String, String)>, key: impl Into<String>, value: String) {
    let key = key.into();
    if value.is_empty() || env.iter().any(|(existing, _)| existing == &key) {
        return;
    }
    env.push((key, value));
}

/// Export the immutable, resolved runtime route, replacing raw profile metadata.
pub(crate) fn apply_resolved_profile_llm_env(
    env: &mut Vec<(String, String)>,
    config: &Config,
    config_revision: &str,
) {
    let values = [
        (
            "OCTOS_PROFILE_LLM_PROVIDER",
            crate::runtime::profile::configured_provider_name(config),
        ),
        ("OCTOS_PROFILE_LLM_MODEL", config.model.clone()),
        ("OCTOS_PROFILE_LLM_BASE_URL", config.base_url.clone()),
        ("OCTOS_PROFILE_LLM_API_TYPE", config.api_type.clone()),
        (
            "OCTOS_PROFILE_LLM_CONFIG_REVISION",
            Some(config_revision.to_string()),
        ),
    ];
    env.retain(|(name, _)| !values.iter().any(|(key, _)| name == key));
    env.extend(values.into_iter().filter_map(|(name, value)| {
        value
            .filter(|value| !value.trim().is_empty())
            .map(|value| (name.to_string(), value))
    }));
}

pub(crate) fn profile_plugin_env(profile: &crate::profiles::UserProfile) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = profile_search_provider_keys(profile)
        .into_iter()
        .filter_map(|(provider_id, secret)| {
            Some((
                canonical_search_env(provider_id.as_str())?.to_string(),
                secret,
            ))
        })
        .collect();

    let resolved_env_vars = crate::auth::keychain::resolve_env_vars(&profile.config.env_vars);
    for key in FIRST_PARTY_SKILL_ENV_VARS {
        if let Some(value) = resolved_env_vars
            .get(*key)
            .cloned()
            .or_else(|| std::env::var(key).ok())
        {
            push_env_once(&mut env, *key, value);
        }
    }

    // Give first-party skills the same non-secret model selection that the
    // profile runtime uses. Skills still declare these names in their manifest
    // before the strict environment gate will expose them, and an explicit
    // skill-specific override remains free to take precedence inside the
    // skill. Provider credentials continue through the existing, separately
    // allowlisted secret path above.
    if let Some(primary) = profile
        .config
        .llm
        .as_ref()
        .and_then(|llm| llm.primary.as_ref())
    {
        if let Some(provider) = primary
            .family_id
            .as_deref()
            .or_else(|| primary.model_id.as_deref().and_then(detect_provider))
        {
            push_env_once(&mut env, "OCTOS_PROFILE_LLM_PROVIDER", provider.to_string());
        }
        if let Some(model) = primary.model_id.as_deref() {
            push_env_once(&mut env, "OCTOS_PROFILE_LLM_MODEL", model.to_string());
        }
    }

    // Google / Vertex credentials: ALWAYS secret-register the names (their
    // values may sit in the process env regardless of the active provider,
    // and `VERTEX_SA_JSON` doesn't trip the secret-name heuristic), but
    // forward them ONLY to skills of a profile whose provider chain actually
    // uses a Google-family provider. This keeps the sanctioned path working —
    // a Vertex-routed profile's skills still receive the SA JSON — without
    // leaking it into every skill subprocess of unrelated profiles.
    octos_agent::register_secret_env_names(GOOGLE_VERTEX_CREDENTIAL_ENV_VARS.iter().copied());
    if profile_uses_google_family_provider(profile) {
        for key in GOOGLE_VERTEX_CREDENTIAL_ENV_VARS {
            if let Some(value) = resolved_env_vars
                .get(*key)
                .cloned()
                .or_else(|| std::env::var(key).ok())
            {
                push_env_once(&mut env, *key, value);
            }
        }
    }

    if let Some(slides) = profile
        .config
        .apps
        .as_ref()
        .and_then(|apps| apps.slides.as_ref())
    {
        if let Some(template_dir) = slides.template_dir.as_ref() {
            push_env_once(&mut env, "PPT_TEMPLATE_DIR", template_dir.clone());
        }
        if let Some(default_theme) = slides.default_theme.as_ref() {
            push_env_once(&mut env, "PPT_DEFAULT_THEME", default_theme.clone());
        }
    }

    // Smart-home bridge: forward the RESOLVED bridge config to the
    // `smart-home` skill as `SMART_HOME_BRIDGE_URL` / `SMART_HOME_BRIDGE_TOKEN`.
    // Callers pass the runtime-resolved profile (parent + defaults merged) and
    // `resolved_env_vars` is keychain-aware, so this covers two cases the
    // skill's own profile-JSON fallback cannot: a sub-account inheriting
    // `config.smart_home` from its parent, and a `token_env` whose value is a
    // keychain marker.
    if let Some(smart_home) = profile.config.smart_home.as_ref() {
        for (key, value) in smart_home.to_env_vars(&resolved_env_vars) {
            push_env_once(&mut env, key, value);
        }
    }

    env
}

/// S2 plumbing: build a synthesis-LLM provider config from the agent's
/// current `Config`.
///
/// Used to populate plugin args (e.g. `deep_search`'s `synthesis_config`) so
/// the plugin no longer needs to read `DEEPSEEK_API_KEY` / etc. from the
/// process environment. Returns `None` when:
///   1. No API key can be resolved for the active provider, OR
///   2. We can't determine an OpenAI-compatible base URL for the provider.
///
/// Tokens MUST NOT be logged. We log only the provider name on success.
pub(crate) fn build_research_synthesis_config(
    config: &Config,
) -> Option<octos_agent::SynthesisConfig> {
    // Native research has one synthesis model. Reuse the saved strong lane
    // when present, including its inherited chat-provider credentials.
    let resolved = config
        .sub_providers
        .iter()
        .find(|lane| lane.key == "strong")
        .map(|lane| config.for_sub_provider(lane))
        .unwrap_or_else(|| config.clone());
    let provider = crate::runtime::profile::configured_provider_name(&resolved)?;
    build_synthesis_config(&resolved, &provider)
}

pub(crate) fn build_synthesis_config(
    config: &Config,
    provider_name: &str,
) -> Option<octos_agent::SynthesisConfig> {
    // Resolve base URL (config override > registry default).
    let base_url = config.base_url.clone().or_else(|| {
        octos_llm::registry::lookup(provider_name)
            .and_then(|e| e.default_base_url)
            .map(String::from)
    })?;

    // Resolve API key via auth store / env.
    let api_key = config.get_api_key(provider_name).ok()?;
    if api_key.is_empty() {
        return None;
    }

    // Resolve model: default to the configured model, else fall back to a
    // sensible per-provider default that matches the registry catalog.
    let model = config
        .model
        .clone()
        .or_else(|| {
            octos_llm::registry::lookup(provider_name)
                .and_then(|e| e.default_model())
                .map(String::from)
        })
        .unwrap_or_else(|| match provider_name {
            "deepseek" => "deepseek-chat".to_string(),
            "openai" => "gpt-4o-mini".to_string(),
            "gemini" | "google" => "gemini-2.0-flash".to_string(),
            "dashscope" | "qwen" => "qwen-plus".to_string(),
            "moonshot" | "kimi" => "kimi-2.5".to_string(),
            "anthropic" => "claude-3-5-haiku-20241022".to_string(),
            _ => "gpt-4o-mini".to_string(),
        });

    info!(
        provider = %provider_name,
        endpoint = %base_url,
        model = %model,
        "built synthesis_config for plugin injection"
    );

    Some(octos_agent::SynthesisConfig {
        endpoint: base_url,
        api_key,
        model,
        provider: provider_name.to_string(),
    })
}
