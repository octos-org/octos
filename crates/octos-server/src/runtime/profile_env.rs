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

/// Any profile but `_main` is a tenant, isolated from the host's provider
/// credentials exactly as `config_from_profile` isolates its chat provider
/// (`bypass_auth_store`, `bypass_host_env`): its skills get only the keys the
/// profile itself holds (its own `env_vars`, defaults it inherits included),
/// never a value from the host process environment.
pub(crate) fn profile_isolated_from_host(profile_id: &str) -> bool {
    profile_id != octos_core::MAIN_PROFILE_ID
}

/// Search providers' key variables (`canonical_search_env`, less SearXNG,
/// whose variable is a URL) and Exa's, which `web_search` reads directly.
const SEARCH_KEY_ENV_VARS: &[&str] = &[
    "TAVILY_API_KEY",
    "PERPLEXITY_API_KEY",
    "BRAVE_API_KEY",
    "YDC_API_KEY",
    "SERPER_API_KEY",
    "KEENABLE_API_KEY",
    "EXA_API_KEY",
];

/// Provider keys outside the registry's key names: Gemini's second name (the
/// Gemini client reads it), Volcengine Ark's (a first-party skill setting),
/// and the route key itself, which only Octos writes for a profile.
const OTHER_CREDENTIAL_ENV_VARS: &[&str] =
    &["GOOGLE_API_KEY", "ARK_API_KEY", PROFILE_LLM_API_KEY_ENV];

/// Every environment name that carries a provider credential: each LLM
/// provider's key names in the registry, the Google / Vertex credential
/// material, the search providers' keys and the other provider keys above.
pub(crate) fn provider_credential_env_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = octos_llm::registry::all_entries()
        .iter()
        .flat_map(|entry| entry.key_env_names())
        .chain(GOOGLE_VERTEX_CREDENTIAL_ENV_VARS.iter().copied())
        .chain(SEARCH_KEY_ENV_VARS.iter().copied())
        .chain(OTHER_CREDENTIAL_ENV_VARS.iter().copied())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// The host provider credentials a profile's plugins must not inherit from
/// the host process: all of them for a tenant, none for `_main`. A tenant's
/// own keys still reach its plugins through the plugin environment template.
pub fn plugin_inherited_env_to_remove(profile_id: &str) -> Vec<String> {
    if !profile_isolated_from_host(profile_id) {
        return Vec::new();
    }
    provider_credential_env_names()
        .into_iter()
        .map(String::from)
        .collect()
}

/// Operator settings that only the host's own service environment may set.
/// A profile's `env_vars` never reach a gateway or skill under these names.
/// `OLL_ALLOW_LOCAL_LESSON_ENDPOINTS` lets Learning Coach call a loopback or
/// private-network lesson endpoint (a local Ollama or vLLM); a tenant that set
/// it would switch off Coach's check of the profile's base URL.
pub(crate) const HOST_RESERVED_SKILL_ENV_VARS: &[&str] = &["OLL_ALLOW_LOCAL_LESSON_ENDPOINTS"];

pub(crate) fn is_host_reserved_skill_env(name: &str) -> bool {
    HOST_RESERVED_SKILL_ENV_VARS
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

/// The host process environment as `profile_plugin_env` may read it.
fn host_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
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

pub fn profile_search_provider_keys(
    profile: &crate::profiles::UserProfile,
) -> HashMap<String, String> {
    search_provider_keys(profile, &host_env)
}

/// A search provider's `api_key_env` is chosen by the profile, so a tenant
/// never falls back to the host environment here: the name could be any
/// host secret (an LLM key included).
fn search_provider_keys(
    profile: &crate::profiles::UserProfile,
    host_env: &dyn Fn(&str) -> Option<String>,
) -> HashMap<String, String> {
    let isolated = profile_isolated_from_host(&profile.id);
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
                        .or_else(|| (!isolated).then(|| host_env(source_key)).flatten())?;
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

/// The profile's primary-model credential, as chat resolves it. A skill
/// receives it only if its manifest lists the name.
const PROFILE_LLM_API_KEY_ENV: &str = "OCTOS_PROFILE_LLM_API_KEY";

/// Whether the generic `OCTOS_PROFILE_LLM_API_KEY` may carry the primary
/// provider's credential: a bearer API key read from a name that belongs to
/// that provider (its registry key names or the route's own `api_key_env`).
/// Vertex's service-account JSON and Google application credentials are not
/// API keys, and a name that is another provider's credential (another LLM
/// provider's key, a search key) is not this route's: neither is exported.
fn profile_llm_key_is_its_own(config: &Config, provider: &str) -> bool {
    let entry = octos_llm::registry::lookup(provider);
    if entry.is_some_and(|entry| entry.name == "vertex") {
        return false;
    }
    let Some(key_env) = config
        .api_key_env
        .clone()
        .or_else(|| Config::provider_default_env_var(provider))
    else {
        return false;
    };
    if GOOGLE_VERTEX_CREDENTIAL_ENV_VARS.contains(&key_env.as_str()) {
        return false;
    }
    let known_to_provider = entry.is_some_and(|entry| {
        entry.is_known_key_env(&key_env) || (entry.name == "gemini" && key_env == "GOOGLE_API_KEY")
    });
    // Volcengine Ark is no registered family: a custom route names its key,
    // which a registered provider may not borrow.
    let ark_route = entry.is_none() && key_env == "ARK_API_KEY";
    known_to_provider || ark_route || !provider_credential_env_names().contains(&key_env.as_str())
}

/// A service-account file or a private key, whatever name it was saved
/// under: not a bearer API key, so never the route key.
fn is_private_key_material(value: &str) -> bool {
    if value.contains("PRIVATE KEY-----") {
        return true;
    }
    serde_json::from_str::<serde_json::Value>(value.trim())
        .ok()
        .and_then(|value| value.as_object().cloned())
        .is_some_and(|object| {
            object.contains_key("private_key")
                || object.get("type").and_then(|kind| kind.as_str()) == Some("service_account")
        })
}

/// Export the immutable, resolved runtime route, replacing raw profile metadata.
///
/// The base URL is the profile's own, else the provider's registry default,
/// and the key is the one chat uses ([`Config::get_api_key`]): a skill that
/// calls the profile's model (Learning Coach's lessons) reaches the same
/// endpoint with the same credential as chat, whatever the provider.
pub(crate) fn apply_resolved_profile_llm_env(
    env: &mut Vec<(String, String)>,
    config: &Config,
    config_revision: &str,
) {
    octos_agent::register_secret_env_names([PROFILE_LLM_API_KEY_ENV]);
    let provider = crate::runtime::profile::configured_provider_name(config);
    let base_url = config.base_url.clone().or_else(|| {
        provider
            .as_deref()
            .and_then(octos_llm::registry::lookup)
            .and_then(|entry| entry.default_base_url)
            .map(String::from)
    });
    let api_key = provider
        .as_deref()
        .filter(|name| profile_llm_key_is_its_own(config, name))
        .and_then(|name| config.get_api_key(name).ok())
        .filter(|key| !is_private_key_material(key));
    let values = [
        ("OCTOS_PROFILE_LLM_PROVIDER", provider),
        ("OCTOS_PROFILE_LLM_MODEL", config.model.clone()),
        ("OCTOS_PROFILE_LLM_BASE_URL", base_url),
        ("OCTOS_PROFILE_LLM_API_TYPE", config.api_type.clone()),
        (PROFILE_LLM_API_KEY_ENV, api_key),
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

pub fn profile_plugin_env(profile: &crate::profiles::UserProfile) -> Vec<(String, String)> {
    plugin_env(profile, &host_env)
}

fn plugin_env(
    profile: &crate::profiles::UserProfile,
    host_env: &dyn Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    // A tenant reads operator settings (base URLs, SearXNG) from the host, but
    // never a provider credential.
    let isolated = profile_isolated_from_host(&profile.id);
    let credentials = provider_credential_env_names();
    let host_value = |key: &str| {
        if isolated && credentials.contains(&key) {
            None
        } else {
            host_env(key)
        }
    };
    let mut env: Vec<(String, String)> = search_provider_keys(profile, host_env)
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
            .or_else(|| host_value(key))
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
                .or_else(|| host_value(key))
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
pub fn build_research_synthesis_config(config: &Config) -> Option<octos_agent::SynthesisConfig> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn route_env(config: &Config) -> HashMap<String, String> {
        let mut env = Vec::new();
        apply_resolved_profile_llm_env(&mut env, config, "rev-1");
        env.into_iter().collect()
    }

    #[test]
    fn profile_route_carries_the_default_base_url_and_the_chat_key() {
        let config = Config {
            provider: Some("dashscope".into()),
            model: Some("qwen3.8-flash".into()),
            env_vars: HashMap::from([("DASHSCOPE_API_KEY".into(), "sk-profile".into())]),
            ..Config::default()
        };
        let env = route_env(&config);
        assert_eq!(env["OCTOS_PROFILE_LLM_PROVIDER"], "dashscope");
        assert_eq!(env["OCTOS_PROFILE_LLM_MODEL"], "qwen3.8-flash");
        assert_eq!(
            env["OCTOS_PROFILE_LLM_BASE_URL"],
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(env["OCTOS_PROFILE_LLM_API_KEY"], "sk-profile");
    }

    #[test]
    fn profile_base_url_wins_over_the_registry_default() {
        let config = Config {
            provider: Some("dashscope".into()),
            model: Some("qwen3.8-flash".into()),
            base_url: Some("https://workspace.example/compatible-mode/v1".into()),
            env_vars: HashMap::from([("DASHSCOPE_API_KEY".into(), "sk-profile".into())]),
            ..Config::default()
        };
        assert_eq!(
            route_env(&config)["OCTOS_PROFILE_LLM_BASE_URL"],
            "https://workspace.example/compatible-mode/v1"
        );
    }

    #[test]
    fn gemini_profile_gets_the_native_base_url_lessons_already_use() {
        let config = Config {
            provider: Some("gemini".into()),
            model: Some("gemini-3.6-flash".into()),
            ..Config::default()
        };
        assert_eq!(
            route_env(&config)["OCTOS_PROFILE_LLM_BASE_URL"],
            "https://generativelanguage.googleapis.com/v1beta"
        );
    }

    fn key_env(config: Config) -> Option<String> {
        route_env(&config).remove("OCTOS_PROFILE_LLM_API_KEY")
    }

    #[test]
    fn the_route_key_is_never_a_service_account_or_another_providers_credential() {
        let vertex = Config {
            provider: Some("vertex".into()),
            model: Some("gemini-2.5-flash".into()),
            env_vars: HashMap::from([(
                "VERTEX_SA_JSON".into(),
                "{\"type\":\"service_account\"}".into(),
            )]),
            ..Config::default()
        };
        assert_eq!(key_env(vertex), None);
        let google_adc = Config {
            provider: Some("gemini".into()),
            model: Some("gemini-3.6-flash".into()),
            api_key_env: Some("GOOGLE_APPLICATION_CREDENTIALS".into()),
            env_vars: HashMap::from([("GOOGLE_APPLICATION_CREDENTIALS".into(), "/sa.json".into())]),
            ..Config::default()
        };
        assert_eq!(key_env(google_adc), None);
        let borrowed = |name: &str| Config {
            provider: Some("dashscope".into()),
            model: Some("qwen3.8-flash".into()),
            api_key_env: Some(name.into()),
            env_vars: HashMap::from([(name.into(), "sk-other".into())]),
            ..Config::default()
        };
        assert_eq!(key_env(borrowed("TAVILY_API_KEY")), None);
        assert_eq!(key_env(borrowed("OPENAI_API_KEY")), None);
        assert_eq!(key_env(borrowed("GOOGLE_API_KEY")), None);
        assert_eq!(key_env(borrowed("ARK_API_KEY")), None);
        // The route's own proxy key is its own credential.
        assert_eq!(
            key_env(borrowed("WORKSPACE_PROXY_KEY")).as_deref(),
            Some("sk-other")
        );
        // A service account or private key saved under the route's own name
        // is still not an API key.
        let saved = |value: &str| Config {
            provider: Some("dashscope".into()),
            model: Some("qwen3.8-flash".into()),
            api_key_env: Some("WORKSPACE_PROXY_KEY".into()),
            env_vars: HashMap::from([("WORKSPACE_PROXY_KEY".into(), value.into())]),
            ..Config::default()
        };
        let account = r#" {"type": "service_account", "project_id": "p", "private_key": "x"} "#;
        assert_eq!(key_env(saved(account)), None);
        assert_eq!(key_env(saved(r#"{"private_key": "x"}"#)), None);
        assert_eq!(key_env(saved("-----BEGIN PRIVATE KEY-----\nMII")), None);
        // Gemini's second key name is Gemini's own.
        let gemini = Config {
            provider: Some("gemini".into()),
            model: Some("gemini-3.6-flash".into()),
            api_key_env: Some("GOOGLE_API_KEY".into()),
            env_vars: HashMap::from([("GOOGLE_API_KEY".into(), "AIza-own".into())]),
            ..Config::default()
        };
        assert_eq!(key_env(gemini).as_deref(), Some("AIza-own"));
    }

    fn tenant(id: &str, config: serde_json::Value) -> crate::profiles::UserProfile {
        crate::profiles::UserProfile {
            id: id.into(),
            name: id.into(),
            public_subdomain: None,
            enabled: true,
            data_dir: None,
            parent_id: None,
            config: serde_json::from_value(config).expect("profile config"),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// The host process environment as the tests see it: every name is set.
    fn host(name: &str) -> Option<String> {
        Some(format!("host:{name}"))
    }

    fn skill_env(profile: &crate::profiles::UserProfile) -> HashMap<String, String> {
        let mut env = plugin_env(profile, &host);
        let config = crate::profiles::config_from_profile(profile, None);
        apply_resolved_profile_llm_env(&mut env, &config, "rev-1");
        env.into_iter().collect()
    }

    #[test]
    fn two_tenants_never_see_each_others_key_or_the_hosts_credentials() {
        let dashscope = serde_json::json!({"family_id": "dashscope", "model_id": "qwen3.8-flash"});
        let a = tenant(
            "tenant-a",
            serde_json::json!({
                "llm": {"primary": dashscope},
                "env_vars": {"DASHSCOPE_API_KEY": "sk-tenant-a"},
            }),
        );
        // B holds no key, names a host secret as its search key, and tries to
        // set the host-only lesson endpoint switch.
        let b = tenant(
            "tenant-b",
            serde_json::json!({
                "llm": {"primary": dashscope},
                "env_vars": {"OLL_ALLOW_LOCAL_LESSON_ENDPOINTS": "1"},
                "search": {"providers": {"tavily": {"api_key_env": "GEMINI_API_KEY"}}},
            }),
        );

        let env_a = skill_env(&a);
        assert_eq!(env_a["OCTOS_PROFILE_LLM_API_KEY"], "sk-tenant-a");
        assert_eq!(env_a["DASHSCOPE_API_KEY"], "sk-tenant-a");

        let env_b = skill_env(&b);
        assert_eq!(env_b["OCTOS_PROFILE_LLM_PROVIDER"], "dashscope");
        assert!(!env_b.contains_key("OCTOS_PROFILE_LLM_API_KEY"));
        assert!(!env_b.contains_key("TAVILY_API_KEY"));
        assert!(!env_b.contains_key("OLL_ALLOW_LOCAL_LESSON_ENDPOINTS"));
        let credentials = provider_credential_env_names();
        for (name, value) in &env_b {
            assert!(
                !value.contains("sk-tenant-a"),
                "{name} carries tenant A's key"
            );
            if let Some(host_name) = value.strip_prefix("host:") {
                // Operator settings (base URLs, SearXNG) still come from the host.
                assert!(
                    !credentials.contains(&host_name),
                    "{name} carries the host's {host_name}"
                );
            }
        }
        assert_eq!(env_b["SEARXNG_URL"], "host:SEARXNG_URL");
        // Named, not read from the list under test: every first-party key.
        for name in [
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "DASHSCOPE_API_KEY",
            "ARK_API_KEY",
        ] {
            assert!(
                !env_b.contains_key(name),
                "tenant-b receives the host's {name}"
            );
        }

        // A custom (Volcengine Ark) route keeps its own ARK_API_KEY; one
        // without its own gets nothing from the host.
        let ark = serde_json::json!({"family_id": "custom", "model_id": "doubao-seed",
            "route": {"base_url": "https://ark.cn-beijing.volces.com/api/v3", "api_key_env": "ARK_API_KEY"}});
        let own = tenant(
            "tenant-ark",
            serde_json::json!({"llm": {"primary": ark}, "env_vars": {"ARK_API_KEY": "ark-own"}}),
        );
        assert_eq!(skill_env(&own)["OCTOS_PROFILE_LLM_API_KEY"], "ark-own");
        let none = skill_env(&tenant(
            "tenant-ark-2",
            serde_json::json!({"llm": {"primary": ark}}),
        ));
        assert!(!none.contains_key("OCTOS_PROFILE_LLM_API_KEY"));
        assert!(!none.contains_key("ARK_API_KEY"));

        // A's plugins and B's plugins inherit no host credential either; the
        // host operator's own profile keeps them.
        for id in ["tenant-a", "tenant-b"] {
            let removed = plugin_inherited_env_to_remove(id);
            for name in [
                "DASHSCOPE_API_KEY",
                "GEMINI_API_KEY",
                "OPENAI_API_KEY",
                "VERTEX_SA_JSON",
                "TAVILY_API_KEY",
                "GOOGLE_API_KEY",
                "ARK_API_KEY",
                "OCTOS_PROFILE_LLM_API_KEY",
            ] {
                assert!(
                    removed.iter().any(|removed| removed == name),
                    "{id} inherits {name}"
                );
            }
            assert!(
                !removed
                    .iter()
                    .any(|removed| removed == "OLL_ALLOW_LOCAL_LESSON_ENDPOINTS")
            );
        }
        assert!(plugin_inherited_env_to_remove(octos_core::MAIN_PROFILE_ID).is_empty());
        let main = tenant(
            octos_core::MAIN_PROFILE_ID,
            serde_json::json!({"llm": {"primary": dashscope}}),
        );
        assert_eq!(
            plugin_env(&main, &host)
                .into_iter()
                .collect::<HashMap<_, _>>()["DASHSCOPE_API_KEY"],
            "host:DASHSCOPE_API_KEY"
        );
    }
}
