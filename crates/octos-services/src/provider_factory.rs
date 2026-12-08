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
    let provider = build_provider(name, config, model, base_url, api_type)?;
    if let Some((profile, dir)) = config.spend_profile.clone() {
        let db = octos_store::usage_ledger::PersistentUsageLedger::open_sync(dir)?;
        let priced = provider.api_style() == Some(octos_llm::ApiStyle::OpenAiChatCompletions)
            && config
                .spend_limits
                .as_ref()
                .and_then(|limits| limits.model_pricing.get(provider.model_id()))
                .and_then(|price| price.rates())
                .is_some();
        return Ok(Arc::new(
            octos_llm::middleware::MiddlewareStack::new(provider).with_profile_billing(
                move |origin, text_only| {
                    if let Some((id, _)) = &origin {
                        eyre::ensure!(
                            id == &profile,
                            "Model provider belongs to another spend profile"
                        );
                    }
                    db.unmetered_model_call(
                        &profile,
                        origin.as_ref().map(|(_, session)| session.as_str()),
                        priced && text_only,
                    )
                    .map(|call| call.map(|start| Box::new(start) as _))
                },
            ),
        ));
    }
    if config
        .spend_limits
        .as_ref()
        .is_some_and(|limits| limits.capped())
    {
        return Ok(Arc::new(
            octos_llm::middleware::MiddlewareStack::new(provider).require_turn_billing(),
        ));
    }
    Ok(Arc::new(octos_llm::middleware::MiddlewareStack::new(
        provider,
    )))
}

fn gateway_timeouts(config: &Config) -> (Option<u64>, Option<u64>) {
    let gw = config.gateway.as_ref();
    (
        gw.and_then(|g| g.llm_timeout_secs),
        gw.and_then(|g| g.llm_connect_timeout_secs),
    )
}

fn http_timeout_pair((timeout, connect): (Option<u64>, Option<u64>)) -> Option<(u64, u64)> {
    timeout.map(|t| {
        (
            t,
            connect.unwrap_or(octos_llm::DEFAULT_LLM_CONNECT_TIMEOUT_SECS),
        )
    })
}

fn probe_timeout_pair((timeout, connect): (Option<u64>, Option<u64>)) -> Option<(u64, u64)> {
    match (timeout, connect) {
        (None, None) => None,
        (t, c) => Some((
            t.unwrap_or(octos_llm::DEFAULT_LLM_TIMEOUT_SECS),
            c.unwrap_or(octos_llm::DEFAULT_LLM_CONNECT_TIMEOUT_SECS),
        )),
    }
}

fn build_anthropic_provider(
    key: &str,
    model: &str,
    base_url: &str,
    label: Option<&str>,
    timeouts: (Option<u64>, Option<u64>),
) -> Arc<dyn LlmProvider> {
    let mut provider =
        octos_llm::anthropic::AnthropicProvider::new(key, model).with_base_url(base_url);
    if let Some(label) = label {
        provider = provider.with_provider_label(label);
    }
    if let Some((t, c)) = http_timeout_pair(timeouts) {
        provider = provider.with_http_timeout(t, c);
    }
    Arc::new(provider)
}

fn build_oasp_provider(
    label: &str,
    base_url: &str,
    api_key: Option<String>,
    model: String,
    timeouts: (Option<u64>, Option<u64>),
    probe_timeout: Option<(u64, u64)>,
) -> Result<Arc<dyn LlmProvider>> {
    let probe_key = api_key.clone();
    let mut provider = octos_llm::oasp::OaspProvider::from_url(base_url, api_key, model)?
        .with_provider_label(label);
    if let Some(t) = timeouts.0 {
        provider = provider.with_rpc_timeout(std::time::Duration::from_secs(t));
    }
    let http_origin = provider.endpoint().http_origin();
    let arc: Arc<dyn LlmProvider> = Arc::new(provider);
    if let Some(origin) = http_origin {
        return Ok(octos_llm::LocalContextProbe::new(
            arc,
            &format!("{origin}/v1"),
            probe_key,
            probe_timeout,
        ));
    }
    Ok(arc)
}

fn build_provider(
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
    let timeouts = gateway_timeouts(config);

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
        return Ok(build_anthropic_provider(&key, &m, &url, None, timeouts));
    }

    // If api_type is "oasp", speak OASP/1.0-draft over WebSocket or UDS.
    if api_type == Some("oasp") {
        let m = model
            .or_else(|| entry.default_model().map(str::to_string))
            .unwrap_or_else(|| "default".to_string());
        let url = base_url
            .or_else(|| entry.default_base_url.map(str::to_string))
            .unwrap_or_else(|| "http://127.0.0.1:8000/v1".to_string());
        return build_oasp_provider(
            entry.name,
            &url,
            api_key,
            m,
            timeouts,
            probe_timeout_pair(timeouts),
        );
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
        return Ok(build_responses_provider(
            entry.name,
            &key,
            probe_key,
            m,
            effective_url.as_deref(),
            api_type == Some("responses_ws"),
            timeouts,
        ));
    }

    let params = octos_llm::registry::CreateParams {
        api_key,
        model,
        base_url,
        model_hints: config.model_hints.clone(),
        llm_timeout_secs: timeouts.0,
        llm_connect_timeout_secs: timeouts.1,
    };

    (entry.create)(params)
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
    let timeouts = gateway_timeouts(config);
    let http_timeout = http_timeout_pair(timeouts);

    match api_type.unwrap_or("openai") {
        "openai" => {
            let mut provider = octos_llm::openai::OpenAIProvider::new(&key, model)
                .with_base_url(&base_url)
                .with_provider_label("custom");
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
        // #2194: label stays "custom" (its logical identity for
        // adaptive-lane / QoS matching); the Anthropic cache rate is
        // carried by ProviderMetadata::cache_lane, set from the provider
        // TYPE in AnthropicProvider::provider_metadata().
        "anthropic" => Ok(build_anthropic_provider(
            &key,
            &model,
            &base_url,
            Some("custom"),
            timeouts,
        )),
        "responses" | "responses_ws" => Ok(build_responses_provider(
            "custom",
            &key,
            Some(key.clone()),
            model,
            Some(base_url.as_str()),
            api_type == Some("responses_ws"),
            timeouts,
        )),
        "oasp" => build_oasp_provider(
            "custom",
            &base_url,
            Some(key),
            model,
            timeouts,
            http_timeout,
        ),
        other => Err(eyre::eyre!(
            "unsupported custom api_type '{other}'; use openai, anthropic, responses, responses_ws, or oasp"
        )),
    }
}

fn build_responses_provider(
    label: &str,
    key: &str,
    probe_key: Option<String>,
    model: String,
    base_url: Option<&str>,
    use_ws: bool,
    timeouts: (Option<u64>, Option<u64>),
) -> Arc<dyn LlmProvider> {
    let mut provider = octos_llm::openai_responses::OpenAIResponsesProvider::new(key, model)
        .with_provider_label(label)
        .with_response_continuation(true)
        .with_prompt_cache_affinity(true);
    if use_ws {
        provider = provider.with_websocket_transport(true);
    }
    if let Some(url) = base_url {
        provider = provider.with_base_url(url);
    }
    if let Some((t, c)) = http_timeout_pair(timeouts) {
        provider = provider.with_http_timeout(t, c);
    }
    let provider: Arc<dyn LlmProvider> = Arc::new(provider);
    if let Some(probe_url) = base_url.and_then(octos_llm::openai_responses::http_probe_url) {
        return octos_llm::LocalContextProbe::new(
            provider,
            &probe_url,
            probe_key,
            probe_timeout_pair(timeouts),
        );
    }
    provider
}
