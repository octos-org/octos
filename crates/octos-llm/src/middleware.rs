//! Billing / spend-limit enforcement wrapper for LLM providers.

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use futures::StreamExt;
use octos_core::Message;
use serde_json::{Value, json};

use crate::config::ChatConfig;
use crate::openai::OpenAiBilling;
use crate::provider::{ApiStyle, LlmProvider};
use crate::types::{ChatResponse, ChatStream, StreamEvent, ToolSpec};

type StartUnmetered = Box<dyn FnOnce() -> Result<std::fs::File> + Send>;
type SpendPolicy =
    dyn Fn(Option<(String, String)>, bool) -> Result<Option<StartUnmetered>> + Send + Sync;

/// An LLM provider wrapped with turn/profile spend-limit enforcement.
pub struct MiddlewareStack {
    inner: Arc<dyn LlmProvider>,
    requires_billing: bool,
    spend_policy: Option<Arc<SpendPolicy>>,
}

impl MiddlewareStack {
    /// Create a wrapper around the given provider.
    pub fn new(provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            inner: provider,
            requires_billing: false,
            spend_policy: None,
        }
    }

    /// Require a priced physical send even if another runtime uses this provider.
    pub fn require_turn_billing(mut self) -> Self {
        self.requires_billing = true;
        self
    }

    pub fn with_profile_billing(
        mut self,
        policy: impl Fn(Option<(String, String)>, bool) -> Result<Option<StartUnmetered>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.spend_policy = Some(Arc::new(policy));
        self
    }

    fn prepare_team_request(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<(ChatConfig, reqwest::Url, Vec<u8>)> {
        let mut bounded = config.clone();
        if bounded.max_tokens.is_none() {
            bounded.max_tokens =
                self.inner
                    .resolved_output_limits()
                    .map(|(_, o)| o)
                    .or_else(|| {
                        let m = self.inner.max_output_tokens();
                        (m > 0).then_some(m)
                    });
        }
        let wire_messages: Vec<Value> = messages
            .iter()
            .map(|m| {
                if m.media.is_empty() {
                    json!({ "role": format!("{:?}", m.role), "content": m.content })
                } else {
                    json!({
                        "role": format!("{:?}", m.role),
                        "content": [
                            { "type": "text", "text": m.content },
                            { "type": "media" }
                        ]
                    })
                }
            })
            .collect();
        let mut payload = serde_json::Map::new();
        payload.insert("model".into(), json!(self.inner.model_id()));
        payload.insert("provider".into(), json!(self.inner.provider_name()));
        payload.insert("messages".into(), Value::Array(wire_messages));
        if !tools.is_empty() {
            payload.insert("tools".into(), serde_json::to_value(tools)?);
        }
        if let Some(max_tokens) = bounded.max_tokens {
            payload.insert("max_tokens".into(), json!(u64::from(max_tokens)));
        }
        let body = serde_json::to_vec(&Value::Object(payload))?;
        let provider_slug: String = self
            .inner
            .provider_name()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let endpoint = reqwest::Url::parse(&format!(
            "https://provider.local/{}",
            if provider_slug.is_empty() {
                "custom"
            } else {
                &provider_slug
            }
        ))?;
        Ok((bounded, endpoint, body))
    }

    async fn check_billing(&self, messages: &[Message]) -> Result<Option<std::fs::File>> {
        if let Some(policy) = self.spend_policy.clone() {
            let origin = crate::openai::billing_origin();
            let text_only = messages.iter().all(|message| message.media.is_empty());
            if let Some(start) =
                tokio::task::spawn_blocking(move || policy(origin, text_only)).await??
            {
                return start().map(Some);
            }
        }
        if self.requires_billing || self.spend_policy.is_some() {
            eyre::ensure!(
                crate::openai::has_turn_billing(),
                "Spend limit active: this model call has no attributed turn"
            );
            eyre::ensure!(
                self.inner.api_style() == Some(ApiStyle::OpenAiChatCompletions),
                "Spend limit active: this adapter cannot reserve priced requests; configure an OpenAI-compatible route with input and output prices"
            );
        }
        Ok(None)
    }
}

fn usage_to_billing_json(u: &crate::types::TokenUsage) -> Value {
    let prompt = u64::from(u.input_tokens)
        .saturating_add(u64::from(u.cache_read_tokens))
        .saturating_add(u64::from(u.cache_write_tokens));
    let completion = u64::from(u.output_tokens).saturating_add(u64::from(u.reasoning_tokens));
    json!({ "prompt_tokens": prompt, "completion_tokens": completion })
}

fn settle_team_stream(
    stream: ChatStream,
    billing: Arc<dyn OpenAiBilling>,
    attempt: String,
) -> ChatStream {
    let state = (stream, billing, Some(attempt), None::<Value>);
    Box::pin(futures::stream::unfold(Some(state), |state| async move {
        let (mut stream, billing, mut attempt, mut usage) = state?;
        let event = stream.next().await?;
        match event {
            StreamEvent::Usage(u) => {
                usage = Some(usage_to_billing_json(&u));
                Some((
                    StreamEvent::Usage(u),
                    Some((stream, billing, attempt, usage)),
                ))
            }
            StreamEvent::Done(reason) => {
                if let (Some(att), Some(u)) = (attempt.take(), usage.as_ref())
                    && let Err(error) = billing.settle(&att, u).await
                {
                    return Some((StreamEvent::Error(error.to_string()), None));
                }
                Some((StreamEvent::Done(reason), None))
            }
            StreamEvent::Error(e) => Some((StreamEvent::Error(e), None)),
            other => Some((other, Some((stream, billing, attempt, usage)))),
        }
    }))
}

#[async_trait]
impl LlmProvider for MiddlewareStack {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatResponse> {
        if let Some(team_billing) = crate::openai::current_team_billing() {
            if self.inner.api_style() == Some(ApiStyle::OpenAiChatCompletions) {
                return self.inner.chat(messages, tools, config).await;
            }
            let (bounded, endpoint, body) = self.prepare_team_request(messages, tools, config)?;
            let attempt = team_billing.reserve(&endpoint, &body).await?;
            let response = self.inner.chat(messages, tools, &bounded).await?;
            let usage = usage_to_billing_json(&response.usage);
            team_billing.settle(&attempt, &usage).await?;
            return Ok(response);
        }
        let unmetered = self.check_billing(messages).await?;
        let call = self.inner.chat(messages, tools, config);
        let result = if unmetered.is_some() {
            crate::openai::without_turn_billing(call).await
        } else {
            call.await
        };
        drop(unmetered);
        result
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        if let Some(team_billing) = crate::openai::current_team_billing() {
            if self.inner.api_style() == Some(ApiStyle::OpenAiChatCompletions) {
                return self.inner.chat_stream(messages, tools, config).await;
            }
            let (bounded, endpoint, body) = self.prepare_team_request(messages, tools, config)?;
            let attempt = team_billing.reserve(&endpoint, &body).await?;
            let stream = self.inner.chat_stream(messages, tools, &bounded).await?;
            return Ok(settle_team_stream(stream, team_billing, attempt));
        }
        let unmetered = self.check_billing(messages).await?;
        let call = self.inner.chat_stream(messages, tools, config);
        if let Some(activity) = unmetered {
            let stream = crate::openai::without_turn_billing(call).await?;
            return Ok(Box::pin(futures::stream::unfold(
                (stream, activity),
                |(mut stream, activity)| async move {
                    let event = stream.next().await?;
                    Some((event, (stream, activity)))
                },
            )));
        }
        call.await
    }

    async fn ensure_ready(&self) {
        self.inner.ensure_ready().await
    }

    fn max_output_tokens(&self) -> u32 {
        self.inner.max_output_tokens()
    }

    fn estimate_request_tokens(&self, messages: &[Message], tools: &[ToolSpec]) -> u32 {
        self.inner.estimate_request_tokens(messages, tools)
    }

    fn accepts_image_input(&self) -> bool {
        self.inner.accepts_image_input()
    }

    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn provider_name(&self) -> &str {
        self.inner.provider_name()
    }

    fn provider_metadata(&self) -> crate::ProviderMetadata {
        // #2194 R4: transparent wrapper — carry the inner slot's cache lane
        // (and identity) through, or pricing sees the default Residual lane.
        self.inner.provider_metadata()
    }

    fn provider_metadata_for_index(
        &self,
        provider_index: Option<usize>,
    ) -> crate::types::ProviderMetadata {
        self.inner.provider_metadata_for_index(provider_index)
    }

    fn provider_lane_count(&self) -> usize {
        self.inner.provider_lane_count()
    }

    fn api_style(&self) -> Option<crate::provider::ApiStyle> {
        self.inner.api_style()
    }

    fn context_window(&self) -> u32 {
        self.inner.context_window()
    }

    fn supports_semantic_checkpoint_hints(&self) -> bool {
        self.inner.supports_semantic_checkpoint_hints()
    }

    fn report_late_failure(&self) {
        self.inner.report_late_failure();
    }
}
