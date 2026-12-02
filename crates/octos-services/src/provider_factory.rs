use std::sync::Arc;

use eyre::Result;
use octos_llm::LlmProvider;

use crate::config::Config;

/// Inner factory that accepts an explicit `api_type` override.
///
/// Does NOT print to stdout — callers that want a log line should print
/// after calling this function.
///
/// Exposed as `pub` (was `pub(crate)`) so the `octos-ffi` C-ABI crate can
/// reuse the exact provider-construction path (auth store → env_vars → env
/// key resolution, timeout overrides, anthropic/responses api_type bypasses)
/// instead of re-implementing a drift-prone parallel factory.
pub fn create_provider_with_api_type(
    name: &str,
    config: &Config,
    model: Option<String>,
    base_url: Option<String>,
    api_type: Option<&str>,
) -> Result<Arc<dyn LlmProvider>> {
    if name == "custom" {
        return create_custom_provider(config, model, base_url, api_type);
    }

    let entry = octos_llm::registry::lookup(name).ok_or_else(|| {
        eyre::eyre!(
            "unknown provider: {name}. Valid: {}",
            octos_llm::registry::all_names().join(", ")
        )
    })?;

    // A distinct endpoint's explicit selector must resolve even when the
    // provider also supports anonymous access; a typo is not an opt-out.
    let api_key =
        if entry.requires_api_key || (config.exact_api_key_env && config.api_key_env.is_some()) {
            Some(config.get_api_key(entry.name)?)
        } else {
            config.get_api_key(entry.name).ok()
        };

    if entry.requires_model && model.is_none() {
        eyre::bail!("{} provider requires --model to be specified", name);
    }
    if entry.requires_base_url && base_url.is_none() {
        eyre::bail!("{} provider requires --base-url to be specified", name);
    }

    // Extract timeout overrides from gateway config (if any).
    let llm_timeout_secs = config.gateway.as_ref().and_then(|g| g.llm_timeout_secs);
    let llm_connect_timeout_secs = config
        .gateway
        .as_ref()
        .and_then(|g| g.llm_connect_timeout_secs);

    // If api_type is "anthropic", bypass registry and use AnthropicProvider directly.
    // This allows any provider to use the Anthropic Messages API protocol.
    if api_type == Some("anthropic") {
        let key = api_key.ok_or_else(|| eyre::eyre!("API key required for anthropic api_type"))?;
        let m = model
            .or_else(|| entry.default_model().map(str::to_string))
            .ok_or_else(|| {
                eyre::eyre!(
                    "{}: no model given and the catalog declares no default for this family",
                    entry.name
                )
            })?;
        // Without a base_url, use the root the family serves the Anthropic
        // protocol at — for z.ai that is not the lane's (OpenAI) default.
        let url = base_url.unwrap_or_else(|| {
            octos_llm::registry::anthropic_api_type_default_root(entry)
                .unwrap_or("https://api.anthropic.com")
                .into()
        });
        let mut provider =
            octos_llm::anthropic::AnthropicProvider::new(&key, &m).with_base_url(&url);
        if let Some(t) = llm_timeout_secs {
            let c = llm_connect_timeout_secs.unwrap_or(octos_llm::DEFAULT_LLM_CONNECT_TIMEOUT_SECS);
            provider = provider.with_http_timeout(t, c);
        }
        return Ok(Arc::new(provider));
    }

    // If api_type is "responses" or "responses_ws", use OpenAI Responses API directly.
    // Supports keyless local/on-premise families (e.g., `local`, `vllm`, `ollama`)
    // as well as official OpenAI and explicit WebSocket endpoints.
    if matches!(api_type, Some("responses" | "responses_ws")) {
        let probe_key = api_key.clone();
        let key = if entry.requires_api_key {
            api_key.ok_or_else(|| eyre::eyre!("API key required for responses api_type"))?
        } else {
            api_key.unwrap_or_else(|| "no-key".into())
        };
        let m = model
            .or_else(|| entry.default_model().map(str::to_string))
            .ok_or_else(|| {
                eyre::eyre!(
                    "{}: no model given and the catalog declares no default for this family",
                    entry.name
                )
            })?;
        let effective_url = base_url.or_else(|| entry.default_base_url.map(str::to_string));
        let mut provider = octos_llm::openai_responses::OpenAIResponsesProvider::new(&key, &m)
            .with_provider_label(entry.name)
            .with_response_continuation(true)
            .with_prompt_cache_affinity(true);
        if api_type == Some("responses_ws") {
            provider = provider.with_websocket_transport(true);
        }
        if let Some(url) = effective_url.as_ref() {
            provider = provider.with_base_url(url.as_str());
        }
        if let Some(t) = llm_timeout_secs {
            let c = llm_connect_timeout_secs.unwrap_or(octos_llm::DEFAULT_LLM_CONNECT_TIMEOUT_SECS);
            provider = provider.with_http_timeout(t, c);
        }
        let provider: Arc<dyn LlmProvider> = Arc::new(provider);
        if let Some(probe_url) = effective_url
            .as_deref()
            .and_then(http_probe_url_for_responses)
        {
            let timeout = match (llm_timeout_secs, llm_connect_timeout_secs) {
                (None, None) => None,
                (t, c) => Some((
                    t.unwrap_or(octos_llm::DEFAULT_LLM_TIMEOUT_SECS),
                    c.unwrap_or(octos_llm::DEFAULT_LLM_CONNECT_TIMEOUT_SECS),
                )),
            };
            return Ok(octos_llm::LocalContextProbe::new(
                provider, &probe_url, probe_key, timeout,
            ));
        }
        return Ok(provider);
    }

    let params = octos_llm::registry::CreateParams {
        api_key,
        model,
        base_url,
        model_hints: config.model_hints.clone(),
        llm_timeout_secs,
        llm_connect_timeout_secs,
    };

    let provider = (entry.create)(params)?;
    Ok(provider)
}

fn create_custom_provider(
    config: &Config,
    model: Option<String>,
    base_url: Option<String>,
    api_type: Option<&str>,
) -> Result<Arc<dyn LlmProvider>> {
    let key = config.get_api_key("custom")?;
    let model = model.ok_or_else(|| eyre::eyre!("custom provider requires model"))?;
    let base_url = base_url.ok_or_else(|| eyre::eyre!("custom provider requires base_url"))?;

    // Extract timeout overrides from gateway config (if any).
    let llm_timeout_secs = config.gateway.as_ref().and_then(|g| g.llm_timeout_secs);
    let llm_connect_timeout_secs = config
        .gateway
        .as_ref()
        .and_then(|g| g.llm_connect_timeout_secs);

    match api_type.unwrap_or("openai") {
        "openai" => {
            let mut provider = octos_llm::openai::OpenAIProvider::new(&key, model)
                .with_base_url(&base_url)
                .with_provider_label("custom");
            let http_timeout = llm_timeout_secs.map(|t| {
                (
                    t,
                    llm_connect_timeout_secs.unwrap_or(octos_llm::DEFAULT_LLM_CONNECT_TIMEOUT_SECS),
                )
            });
            if let Some((t, c)) = http_timeout {
                provider = provider.with_http_timeout(t, c);
            }
            // This factory bypasses the registry. Preserve the same runtime
            // context discovery as the openai/local registry paths.
            Ok(octos_llm::LocalContextProbe::new(
                Arc::new(provider),
                &base_url,
                Some(key),
                http_timeout,
            ))
        }
        "anthropic" => {
            let mut provider = octos_llm::anthropic::AnthropicProvider::new(key, model)
                .with_base_url(&base_url)
                // #2194: label stays "custom" (its logical identity for
                // adaptive-lane / QoS matching); the Anthropic cache rate is
                // carried by ProviderMetadata::cache_lane, set from the provider
                // TYPE in AnthropicProvider::provider_metadata().
                .with_provider_label("custom");
            if let Some(t) = llm_timeout_secs {
                let c =
                    llm_connect_timeout_secs.unwrap_or(octos_llm::DEFAULT_LLM_CONNECT_TIMEOUT_SECS);
                provider = provider.with_http_timeout(t, c);
            }
            Ok(Arc::new(provider))
        }
        "responses" | "responses_ws" => {
            let mut provider =
                octos_llm::openai_responses::OpenAIResponsesProvider::new(&key, model)
                    .with_provider_label("custom")
                    .with_response_continuation(true)
                    .with_prompt_cache_affinity(true)
                    .with_base_url(&base_url);
            if api_type == Some("responses_ws") {
                provider = provider.with_websocket_transport(true);
            }
            let http_timeout = llm_timeout_secs.map(|t| {
                (
                    t,
                    llm_connect_timeout_secs.unwrap_or(octos_llm::DEFAULT_LLM_CONNECT_TIMEOUT_SECS),
                )
            });
            if let Some((t, c)) = http_timeout {
                provider = provider.with_http_timeout(t, c);
            }
            let provider: Arc<dyn LlmProvider> = Arc::new(provider);
            if let Some(probe_url) = http_probe_url_for_responses(&base_url) {
                return Ok(octos_llm::LocalContextProbe::new(
                    provider,
                    &probe_url,
                    Some(key),
                    http_timeout,
                ));
            }
            Ok(provider)
        }
        other => Err(eyre::eyre!(
            "unsupported custom api_type '{other}'; use openai, anthropic, responses, or responses_ws"
        )),
    }
}

/// Convert a Responses endpoint URL (HTTP or WebSocket) into an HTTP base URL
/// suitable for `LocalContextProbe` (`GET {base}/models`), returning `None` for
/// official OpenAI endpoints.
fn http_probe_url_for_responses(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.eq_ignore_ascii_case("https://api.openai.com/v1")
        || trimmed.eq_ignore_ascii_case("wss://api.openai.com/v1")
        || trimmed.eq_ignore_ascii_case("wss://api.openai.com/v1/responses")
    {
        return None;
    }
    let http = if let Some(rest) = trimmed.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        trimmed.to_string()
    };
    let root = http
        .strip_suffix("/responses")
        .or_else(|| http.strip_suffix("/ws"))
        .unwrap_or(&http);
    Some(root.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_and_custom_responses_and_ws_routes_construct_cleanly() {
        let cfg = Config::default();

        // Keyless local provider with api_type = "responses" and "responses_ws"
        let local_http = create_provider_with_api_type(
            "local",
            &cfg,
            Some("deepseek-v4.1-flash".into()),
            Some("http://127.0.0.1:8000/v1".into()),
            Some("responses"),
        )
        .expect("keyless local responses provider");
        assert_eq!(local_http.provider_name(), "local");
        assert_eq!(
            local_http.api_style(),
            Some(octos_llm::ApiStyle::OpenAiResponses)
        );

        let local_ws = create_provider_with_api_type(
            "local",
            &cfg,
            Some("deepseek-v4.1-flash".into()),
            Some("ws://127.0.0.1:8000/v1/responses".into()),
            Some("responses_ws"),
        )
        .expect("keyless local responses_ws provider");
        assert_eq!(local_ws.provider_name(), "local");

        assert_eq!(
            http_probe_url_for_responses("ws://127.0.0.1:8000/v1/responses"),
            Some("http://127.0.0.1:8000/v1".into())
        );
        assert_eq!(
            http_probe_url_for_responses("wss://api.openai.com/v1/responses"),
            None
        );
    }
}
