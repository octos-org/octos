use std::sync::Arc;
use std::time::Duration;

use eyre::Result;

use crate::local_context_probe::LocalContextProbe;
use crate::oasp::OaspProvider;
use crate::provider::LlmProvider;

use super::{CreateParams, ProviderEntry};

const DEFAULT_OASP_URL: &str = "http://127.0.0.1:8000/v1";

pub const ENTRY: ProviderEntry = ProviderEntry {
    name: "oasp",
    aliases: &["ominix-oasp"],
    api_key_env: Some("OMINIX_API_KEY"),
    key_env_aliases: &["OASP_API_KEY", "OPENAI_API_KEY"],
    default_base_url: Some(DEFAULT_OASP_URL),
    requires_api_key: false,
    requires_base_url: false,
    requires_model: false,
    detect_patterns: &[],
    model_discovery: crate::discovery::OPENAI_MODELS,
    model_discovery_for_model: None,
    create,
};

fn create(p: CreateParams) -> Result<Arc<dyn LlmProvider>> {
    let http_timeout = p.http_timeout();
    let model = p
        .model
        .or_else(|| ENTRY.default_model().map(str::to_string))
        .unwrap_or_else(|| "default".to_string());
    let url = p.base_url.unwrap_or_else(|| DEFAULT_OASP_URL.to_string());
    let probe_key = p.api_key.clone();
    let mut provider = OaspProvider::from_url(&url, p.api_key, model)?
        .with_provider_label("oasp")
        .with_env_overrides();
    if let Some((t, _)) = http_timeout {
        provider = provider.with_rpc_timeout(Duration::from_secs(t));
    }
    let http_origin = provider.endpoint().http_origin();
    let arc: Arc<dyn LlmProvider> = Arc::new(provider);
    if let Some(origin) = http_origin {
        let probe_url = format!("{origin}/v1");
        return Ok(LocalContextProbe::new(
            arc,
            &probe_url,
            probe_key,
            http_timeout,
        ));
    }
    Ok(arc)
}
