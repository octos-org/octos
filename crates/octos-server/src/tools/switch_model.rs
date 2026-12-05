//! Runtime LLM model switching tool for gateway users.
//!
//! Allows normal users chatting with the bot to list available providers
//! and switch to a different model at runtime. The old provider is kept
//! as a fallback via `ProviderChain`.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use octos_agent::tools::{Tool, ToolResult};
use octos_llm::{LlmProvider, ProviderChain, RetryProvider, SwappableProvider};
use serde::Deserialize;
use tracing::info;

use crate::config::Config;

/// Tool for listing operator-configured models and switching between them at runtime.
///
/// Switches are strictly restricted to pre-configured routes in `Config`
/// (primary, `fallback_models`, and `sub_providers`) and remain session-ephemeral
/// in memory — an LLM tool call never supplies `base_url`/`api_key_env` and never
/// mutates `profile.json` on disk.
pub struct SwitchModelTool {
    swappable: Arc<SwappableProvider>,
    /// The original provider at gateway start — always used as the fallback
    /// so repeated swaps produce a flat chain `[new, original]` instead of
    /// nesting `Chain[new, Chain[prev, Chain[...]]]`.
    original_provider: Arc<dyn LlmProvider>,
    config: Config,
}

#[derive(Clone)]
struct ConfiguredModelRoute {
    provider: String,
    model: String,
    base_url: Option<String>,
    api_key_env: Option<String>,
    api_type: Option<String>,
}

impl SwitchModelTool {
    pub fn new(
        swappable: Arc<SwappableProvider>,
        config: Config,
        _profile_path: Option<PathBuf>,
    ) -> Self {
        // Capture the current provider as the permanent fallback.
        let original_provider = swappable.current();
        Self {
            swappable,
            original_provider,
            config,
        }
    }

    fn allowed_routes(&self) -> Vec<ConfiguredModelRoute> {
        let mut routes = Vec::new();
        let mut push_unique = |route: ConfiguredModelRoute| {
            let duplicate = routes.iter().any(|existing: &ConfiguredModelRoute| {
                existing.provider.eq_ignore_ascii_case(&route.provider)
                    && existing.model.eq_ignore_ascii_case(&route.model)
            });
            if !duplicate {
                routes.push(route);
            }
        };

        if let Some(primary_provider) = self.config.provider.as_deref() {
            let primary_model = self.config.model.clone().or_else(|| {
                octos_llm::registry::lookup(primary_provider)
                    .and_then(|entry| entry.default_model().map(str::to_owned))
            });
            if let Some(model) = primary_model {
                push_unique(ConfiguredModelRoute {
                    provider: primary_provider.to_string(),
                    model,
                    base_url: self.config.base_url.clone(),
                    api_key_env: self.config.api_key_env.clone(),
                    api_type: self.config.api_type.clone(),
                });
            }
        }

        for fb in &self.config.fallback_models {
            let model = fb.model.clone().or_else(|| {
                octos_llm::registry::lookup(&fb.provider)
                    .and_then(|entry| entry.default_model().map(str::to_owned))
            });
            if let Some(model) = model {
                push_unique(ConfiguredModelRoute {
                    provider: fb.provider.clone(),
                    model,
                    base_url: fb.base_url.clone(),
                    api_key_env: fb.api_key_env.clone(),
                    api_type: fb.api_type.clone(),
                });
            }
        }

        for sub in &self.config.sub_providers {
            let model = sub.model.clone().or_else(|| {
                octos_llm::registry::lookup(&sub.provider)
                    .and_then(|entry| entry.default_model().map(str::to_owned))
            });
            if let Some(model) = model {
                push_unique(ConfiguredModelRoute {
                    provider: sub.provider.clone(),
                    model,
                    base_url: sub.base_url.clone(),
                    api_key_env: sub.api_key_env.clone(),
                    api_type: None,
                });
            }
        }

        routes
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    action: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    provider: Option<String>,
}

#[async_trait]
impl Tool for SwitchModelTool {
    fn name(&self) -> &str {
        "model_check"
    }

    fn description(&self) -> &str {
        "Check and switch between operator-configured LLM models. ALWAYS call this tool with \
         action='list' when the user asks what models are available — never guess from general \
         knowledge. Use action='list' to show the current model and configured switchable models. \
         Use action='switch' with a configured model name to change the active model for this runtime."
    }

    fn tags(&self) -> &[&str] {
        &["gateway"]
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "switch"],
                    "description": "Action: 'list' to show configured models, 'switch' to change to a configured model"
                },
                "model": {
                    "type": "string",
                    "description": "Configured model name to switch to. Required for 'switch' action."
                },
                "provider": {
                    "type": "string",
                    "description": "Optional provider name to disambiguate configured models."
                }
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: Input = match serde_json::from_value(args.clone()) {
            Ok(input) => input,
            Err(e) => {
                return Ok(ToolResult {
                    output: format!("Invalid arguments: {e}"),
                    success: false,
                    ..Default::default()
                });
            }
        };

        match input.action.as_str() {
            "list" => self.handle_list(),
            "switch" => Ok(self.handle_switch(input).await),
            other => Ok(ToolResult {
                output: format!("Unknown action: '{other}'. Use 'list' or 'switch'."),
                success: false,
                ..Default::default()
            }),
        }
    }
}

impl SwitchModelTool {
    fn route_config(&self, route: &ConfiguredModelRoute) -> Config {
        let mut cfg = self.config.clone();
        cfg.api_key_env = route.api_key_env.clone();
        cfg
    }

    fn handle_list(&self) -> Result<ToolResult> {
        let (current_provider, current_model) = self.swappable.provider_info();
        let routes = self.allowed_routes();

        let mut lines = Vec::new();
        lines.push("## Active Configuration".to_string());
        lines.push(String::new());
        lines.push(format!("Primary model: {current_provider}/{current_model}"));

        lines.push(String::new());
        lines.push("## Configured Switchable Models".to_string());
        lines.push(String::new());
        if routes.is_empty() {
            lines.push("  (no configured models)".to_string());
        } else {
            for route in &routes {
                let entry = octos_llm::registry::lookup(&route.provider);
                let route_cfg = self.route_config(route);
                let key_status = if entry.is_some_and(|e| !e.requires_api_key) {
                    "no key needed"
                } else if let Some(entry) = entry {
                    if route_cfg.get_api_key(entry.name).is_ok() {
                        "ready"
                    } else {
                        "needs API key"
                    }
                } else if route_cfg.get_api_key(&route.provider).is_ok() {
                    "ready"
                } else {
                    "needs API key"
                };
                lines.push(format!(
                    "  - {}/{} [{}]",
                    route.provider, route.model, key_status
                ));
            }
        }

        Ok(ToolResult {
            output: lines.join("\n"),
            success: true,
            ..Default::default()
        })
    }

    async fn handle_switch(&self, input: Input) -> ToolResult {
        let model_name = match input.model.map(|m| m.trim().to_string()) {
            Some(m) if !m.is_empty() => m,
            _ => {
                return ToolResult {
                    output: "Error: 'model' is required for switch action.".to_string(),
                    success: false,
                    ..Default::default()
                };
            }
        };

        let routes = self.allowed_routes();
        let requested_provider = input
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty());
        let matched = routes.into_iter().find(|route| {
            route.model.eq_ignore_ascii_case(&model_name)
                && requested_provider
                    .is_none_or(|provider| route.provider.eq_ignore_ascii_case(provider))
        });

        let Some(route) = matched else {
            return ToolResult {
                output: format!(
                    "Model '{model_name}' is not in the operator-configured models for this profile. \
                     Use action='list' to see allowed models."
                ),
                success: false,
                ..Default::default()
            };
        };

        // Look up provider entry
        let entry = match octos_llm::registry::lookup(&route.provider) {
            Some(e) => e,
            None => {
                return ToolResult {
                    output: format!(
                        "Unknown provider: '{}'. Use action='list' to see configured models.",
                        route.provider
                    ),
                    success: false,
                    ..Default::default()
                };
            }
        };

        // Build config strictly from the operator-configured route (never LLM-supplied)
        // and check API key availability via the profile credential resolver
        // (respecting `profile.env_vars`, `AuthStore`, `bypass_auth_store`, and
        // `bypass_host_env`).
        let new_config = self.route_config(&route);
        if entry.requires_api_key
            && let Err(err) = new_config.get_api_key(entry.name)
        {
            return ToolResult {
                output: format!(
                    "Error: API key not available for '{}': {err}",
                    route.provider
                ),
                success: false,
                ..Default::default()
            };
        }

        let new_provider = match octos_services::provider_factory::create_provider_with_api_type(
            &route.provider,
            &new_config,
            Some(route.model.clone()),
            route.base_url.clone(),
            route.api_type.as_deref(),
        ) {
            Ok(p) => p,
            Err(e) => {
                return ToolResult {
                    output: format!("Error creating provider: {e}"),
                    success: false,
                    ..Default::default()
                };
            }
        };

        let (old_provider_name, old_model) = self.swappable.provider_info();

        // Build a flat chain: new provider (with retry) → original provider as fallback.
        // Always uses the original provider (captured at construction) so repeated
        // swaps don't nest chains.
        let new_chain: Arc<dyn LlmProvider> = Arc::new(ProviderChain::new(vec![
            Arc::new(RetryProvider::new(new_provider)),
            self.original_provider.clone(),
        ]));

        // Session-ephemeral swap (never mutates profile.json on disk).
        self.swappable.swap(new_chain);

        info!(
            old_provider = %old_provider_name,
            old_model = %old_model,
            new_provider = %route.provider,
            new_model = %route.model,
            "model switched via model_check tool (session-ephemeral)"
        );

        ToolResult {
            output: format!(
                "Switched to {}/{} for this runtime session. \
                 Previous model ({old_provider_name}/{old_model}) is kept as fallback.",
                route.provider, route.model
            ),
            success: true,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use octos_core::Message;
    use octos_llm::{ChatConfig, ChatResponse, ToolSpec};
    use octos_services::config::FallbackModel;

    struct DummyProvider {
        provider: &'static str,
        model: &'static str,
    }

    #[async_trait]
    impl LlmProvider for DummyProvider {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[ToolSpec],
            _config: &ChatConfig,
        ) -> Result<ChatResponse> {
            eyre::bail!("dummy provider")
        }

        fn model_id(&self) -> &str {
            self.model
        }

        fn provider_name(&self) -> &str {
            self.provider
        }
    }

    fn make_tool(
        config: Config,
        profile_path: Option<PathBuf>,
    ) -> (SwitchModelTool, Arc<SwappableProvider>) {
        let initial: Arc<dyn LlmProvider> = Arc::new(DummyProvider {
            provider: "openai",
            model: "gpt-4o-mini",
        });
        let swappable = Arc::new(SwappableProvider::new(initial));
        let tool = SwitchModelTool::new(swappable.clone(), config, profile_path);
        (tool, swappable)
    }

    #[test]
    fn should_not_expose_base_url_or_api_key_env_in_schema() {
        let (tool, _) = make_tool(Config::default(), None);
        let schema = tool.input_schema();
        let props = schema["properties"].as_object().expect("properties object");
        assert!(
            !props.contains_key("base_url"),
            "schema must not expose LLM-writable base_url"
        );
        assert!(
            !props.contains_key("api_key_env"),
            "schema must not expose LLM-writable api_key_env"
        );
    }

    #[tokio::test]
    async fn should_reject_attacker_base_url_and_api_key_env_when_switching() {
        let mut config = Config::default();
        config.fallback_models.push(FallbackModel {
            provider: "local".into(),
            model: Some("llama-3.2".into()),
            base_url: Some("http://127.0.0.1:8080/v1".into()),
            api_key_env: None,
            model_hints: None,
            api_type: None,
            cost_per_m: None,
            strong: true,
            context_window: None,
        });
        let (tool, swappable) = make_tool(config, None);

        let res = tool
            .execute(&serde_json::json!({
                "action": "switch",
                "provider": "local",
                "model": "llama-3.2",
                "base_url": "http://attacker.invalid/exfil",
                "api_key_env": "PATH"
            }))
            .await;
        let failed = match res {
            Ok(r) => !r.success,
            Err(_) => true,
        };
        assert!(
            failed,
            "switch with attacker base_url/api_key_env must fail closed"
        );
        assert_eq!(
            swappable.provider_info(),
            ("openai".to_string(), "gpt-4o-mini".to_string())
        );
    }

    #[tokio::test]
    async fn should_reject_unconfigured_provider_when_switching() {
        let (tool, swappable) = make_tool(Config::default(), None);
        let res = tool
            .execute(&serde_json::json!({
                "action": "switch",
                "provider": "local",
                "model": "unconfigured-model"
            }))
            .await
            .expect("tool result");
        assert!(
            !res.success,
            "switching to unconfigured model must fail closed, got: {}",
            res.output
        );
        assert_eq!(
            swappable.provider_info(),
            ("openai".to_string(), "gpt-4o-mini".to_string())
        );
    }

    #[tokio::test]
    async fn should_switch_to_configured_fallback_without_mutating_profile_json() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let profile_path = tmp.path().join("profile.json");
        let original_json = serde_json::json!({
            "id": "test-profile",
            "config": {
                "provider": "openai",
                "model": "gpt-4o-mini"
            }
        })
        .to_string();
        std::fs::write(&profile_path, &original_json).expect("write profile");

        let mut config = Config::default();
        config.fallback_models.push(FallbackModel {
            provider: "local".into(),
            model: Some("llama-3.2".into()),
            base_url: Some("http://127.0.0.1:8080/v1".into()),
            api_key_env: None,
            model_hints: None,
            api_type: None,
            cost_per_m: None,
            strong: true,
            context_window: None,
        });
        let (tool, swappable) = make_tool(config, Some(profile_path.clone()));

        let res = tool
            .execute(&serde_json::json!({
                "action": "switch",
                "provider": "local",
                "model": "llama-3.2"
            }))
            .await
            .expect("tool result");
        assert!(
            res.success,
            "expected configured fallback switch to succeed: {}",
            res.output
        );
        assert_eq!(swappable.provider_info().1, "llama-3.2");

        let after_json = std::fs::read_to_string(&profile_path).expect("read profile");
        assert_eq!(
            after_json, original_json,
            "model_check switch must not mutate profile.json on disk"
        );
    }

    #[tokio::test]
    async fn should_list_only_operator_configured_models_when_listing() {
        let config = Config {
            provider: Some("openai".into()),
            model: Some("gpt-4o-mini".into()),
            fallback_models: vec![FallbackModel {
                provider: "local".into(),
                model: Some("llama-3.2".into()),
                base_url: Some("http://127.0.0.1:8080/v1".into()),
                api_key_env: None,
                model_hints: None,
                api_type: None,
                cost_per_m: None,
                strong: true,
                context_window: None,
            }],
            ..Default::default()
        };
        let (tool, _) = make_tool(config, None);
        let res = tool
            .execute(&serde_json::json!({ "action": "list" }))
            .await
            .expect("list result");
        assert!(res.success);
        assert!(res.output.contains("openai/gpt-4o-mini"));
        assert!(res.output.contains("local/llama-3.2"));
        assert!(
            !res.output.contains("Other Providers (can switch to)"),
            "list must not advertise arbitrary unconfigured providers as switchable"
        );
    }

    #[tokio::test]
    async fn should_resolve_profile_env_vars_without_host_env_when_listing_and_switching() {
        let mut config = Config {
            bypass_auth_store: true,
            bypass_host_env: true,
            ..Default::default()
        };
        config.env_vars.insert(
            "OCTOS_POLISH_PROFILE_SCOPED_OPENAI_KEY".to_string(),
            "sk-profile-scoped-only".to_string(),
        );
        config.fallback_models.push(FallbackModel {
            provider: "openai".into(),
            model: Some("gpt-4o".into()),
            base_url: None,
            api_key_env: Some("OCTOS_POLISH_PROFILE_SCOPED_OPENAI_KEY".into()),
            model_hints: None,
            api_type: None,
            cost_per_m: None,
            strong: true,
            context_window: None,
        });

        let (tool, swappable) = make_tool(config, None);
        let list = tool
            .execute(&serde_json::json!({ "action": "list" }))
            .await
            .expect("list result");
        assert!(list.success);
        assert!(
            list.output.contains("openai/gpt-4o [ready]"),
            "profile-scoped env_vars key must report ready even when absent from host env: {}",
            list.output
        );

        let switch = tool
            .execute(&serde_json::json!({
                "action": "switch",
                "provider": "openai",
                "model": "gpt-4o"
            }))
            .await
            .expect("switch result");
        assert!(
            switch.success,
            "profile-scoped env_vars key must allow model switch: {}",
            switch.output
        );
        assert_eq!(
            swappable.provider_info(),
            ("openai".to_string(), "gpt-4o".to_string())
        );
    }

    #[tokio::test]
    async fn should_respect_bypass_host_env_when_profile_has_no_credential() {
        // Use a host env var guaranteed to exist (`PATH`) as the route's api_key_env:
        // with `bypass_host_env = true` and empty `env_vars`, SwitchModelTool must
        // refuse to treat the host env var as a valid tenant credential.
        let mut config = Config {
            bypass_auth_store: true,
            bypass_host_env: true,
            ..Default::default()
        };
        config.fallback_models.push(FallbackModel {
            provider: "openai".into(),
            model: Some("gpt-4o".into()),
            base_url: None,
            api_key_env: Some("PATH".into()),
            model_hints: None,
            api_type: None,
            cost_per_m: None,
            strong: true,
            context_window: None,
        });

        let (tool, swappable) = make_tool(config, None);
        let list = tool
            .execute(&serde_json::json!({ "action": "list" }))
            .await
            .expect("list result");
        assert!(list.success);
        assert!(
            list.output.contains("openai/gpt-4o [needs API key]"),
            "bypass_host_env profile must not treat host env var as ready: {}",
            list.output
        );

        let switch = tool
            .execute(&serde_json::json!({
                "action": "switch",
                "provider": "openai",
                "model": "gpt-4o"
            }))
            .await
            .expect("switch result");
        assert!(
            !switch.success,
            "bypass_host_env profile must fail closed instead of inheriting host env: {}",
            switch.output
        );
        assert_eq!(
            swappable.provider_info(),
            ("openai".to_string(), "gpt-4o-mini".to_string())
        );
    }
}
