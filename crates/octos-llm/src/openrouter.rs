//! OpenRouter provider implementation (OpenAI-compatible API).

use crate::config::ChatConfig;
use crate::discovery::{DiscoveryProtocol, ModelOutputDiscovery, OutputProbe};
use crate::openai::{
    FunctionCall, OpenAIContent, OpenAIContentPart, OpenAIImageUrl, OpenAIResponse, OpenAITool,
    OpenAIToolCall, build_openai_tools, default_function_type, openai_response_to_chat_response,
    parse_openai_sse_events,
};
use crate::provider::{
    ApiStyle, LlmProvider, OperationalStage, build_http_clients, default_http_clients,
    endpoint_label_from_base_url, operational_error_message, response_http_error,
    transport_error_message,
};
use crate::types::{ChatResponse, ChatStream, ProviderMetadata, ToolSpec};
use crate::vision;
use async_trait::async_trait;
use eyre::{Result, WrapErr};
use futures::StreamExt;
use octos_core::{Message, MessageRole};
use reqwest::Client;
use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;

const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// OpenRouter provider (routes to many LLM providers).
pub struct OpenRouterProvider {
    output_probe: OutputProbe,
    client: Client,
    /// Separate client for streaming requests, built without a total request
    /// timeout so a healthy long generation is never cut off mid-stream. See
    /// [`crate::provider::build_streaming_http_client`].
    stream_client: Client,
    api_key: SecretString,
    model: String,
    base_url: String,
}

impl OpenRouterProvider {
    /// Create a new OpenRouter provider.
    pub fn new(api_key: impl Into<String>, model: impl Into<String>) -> Self {
        let (client, stream_client) = default_http_clients();
        Self {
            output_probe: Default::default(),
            client,
            stream_client,
            api_key: SecretString::from(api_key.into()),
            model: model.into(),
            base_url: DEFAULT_BASE_URL.to_string(),
        }
    }

    /// Create a provider using the OPENROUTER_API_KEY environment variable.
    pub fn from_env() -> Result<Self> {
        let api_key = std::env::var("OPENROUTER_API_KEY")
            .wrap_err("OPENROUTER_API_KEY environment variable not set")?;
        Ok(Self::new(api_key, "anthropic/claude-sonnet-4-20250514"))
    }

    /// Set a custom base URL.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.output_probe = Default::default();
        self.base_url = base_url.into();
        self
    }

    /// Replace the HTTP client with one using custom timeouts (in seconds).
    ///
    /// `timeout_secs` is the **total** request timeout for non-streaming
    /// requests. The streaming client is rebuilt only with the connect timeout —
    /// it never takes a total timeout, so a long streamed generation is not
    /// capped regardless of this value.
    pub fn with_http_timeout(mut self, timeout_secs: u64, connect_timeout_secs: u64) -> Self {
        (self.client, self.stream_client) = build_http_clients(timeout_secs, connect_timeout_secs);
        self
    }

    /// Lane-attributed wording for operational failures (see
    /// [`crate::provider::operational_error_message`]).
    fn operational_message(&self, stage: OperationalStage) -> String {
        operational_error_message(
            stage,
            self.provider_name(),
            &self.model,
            ApiStyle::OpenRouterChatCompletions,
        )
    }

    async fn send_request(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
        streaming: bool,
    ) -> Result<reqwest::Response> {
        let config = &self.output_config(config, messages, tools).await;
        let scope_root = config.media_scope_root.as_deref();
        let api_tools = build_openai_tools(tools);
        let request = ApiRequest {
            model: &self.model,
            messages: messages
                .iter()
                .map(|m| build_api_message(m, scope_root))
                .collect(),
            max_tokens: self.request_output_tokens(config, messages, tools),
            temperature: config.temperature,
            tool_choice: config.tool_choice.openai_chat_wire(api_tools.is_some()),
            tools: api_tools,
        };
        let url = format!("{}/chat/completions", self.base_url);
        // Stream client: no total timeout, so a long healthy generation is not
        // cut off. Stalls are bounded by the client's per-read timeout and the
        // agent's stream-timeout guards (see build_streaming_http_client).
        let client = if streaming {
            &self.stream_client
        } else {
            &self.client
        };
        let req = client
            .post(url)
            .header(
                "Authorization",
                format!("Bearer {}", self.api_key.expose_secret()),
            )
            .header("Content-Type", "application/json")
            .header("HTTP-Referer", "https://github.com/heyong4725/octos")
            .header("X-Title", "octos");
        let req = if streaming {
            let mut body = serde_json::to_value(&request)
                .wrap_err_with(|| self.operational_message(OperationalStage::SerializeRequest))?;
            let obj = body.as_object_mut().ok_or_else(|| {
                eyre::Report::msg(self.operational_message(OperationalStage::BuildRequestBody))
            })?;
            obj.insert("stream".into(), true.into());
            obj.insert(
                "stream_options".into(),
                serde_json::json!({"include_usage": true}),
            );
            req.json(&body)
        } else {
            req.json(&request)
        };
        let response = req.send().await.wrap_err_with(|| {
            transport_error_message(
                streaming,
                self.provider_name(),
                &self.model,
                ApiStyle::OpenRouterChatCompletions,
            )
        })?;
        if !response.status().is_success() {
            // Route through LlmError so the harness classifier can pick the
            // user-facing variant rather than falling through to Internal/Bug.
            return Err(response_http_error(
                response,
                self.provider_name(),
                &self.model,
                ApiStyle::OpenRouterChatCompletions,
            )
            .await);
        }
        Ok(response)
    }
}

impl ModelOutputDiscovery for OpenRouterProvider {
    fn output_endpoint(&self) -> Option<(&OutputProbe, DiscoveryProtocol, &str, &str)> {
        Some((
            &self.output_probe,
            DiscoveryProtocol::OpenAICompatible,
            &self.base_url,
            self.api_key.expose_secret(),
        ))
    }
}

#[async_trait]
impl LlmProvider for OpenRouterProvider {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatResponse> {
        let response = self.send_request(messages, tools, config, false).await?;
        let api_response: OpenAIResponse = response
            .json()
            .await
            .wrap_err_with(|| self.operational_message(OperationalStage::ParseResponse))?;
        openai_response_to_chat_response(
            api_response,
            "openrouter",
            &self.model,
            ApiStyle::OpenRouterChatCompletions,
            false,
        )
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        let response = self.send_request(messages, tools, config, true).await?;
        let sse_stream = crate::sse::parse_sse_response(response);
        Ok(Box::pin(sse_stream.flat_map(|event| {
            futures::stream::iter(parse_openai_sse_events(&event))
        })))
    }

    fn probed_model_limits(&self) -> (Option<u32>, Option<u32>) {
        self.output_probe.cached()
    }

    async fn ensure_ready(&self) {
        self.probe_output_limits_once().await;
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn provider_name(&self) -> &str {
        "openrouter"
    }

    fn api_style(&self) -> Option<ApiStyle> {
        Some(ApiStyle::OpenRouterChatCompletions)
    }

    fn provider_metadata(&self) -> ProviderMetadata {
        let endpoint = (self.base_url != DEFAULT_BASE_URL)
            .then(|| endpoint_label_from_base_url(&self.base_url))
            .flatten();
        ProviderMetadata::new("openrouter", self.model.clone(), endpoint)
    }
}

#[derive(Serialize)]
struct ApiRequest<'a> {
    model: &'a str,
    messages: Vec<ApiMessage<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<OpenAITool<'a>>>,
    /// `ChatConfig.tool_choice` on the wire (OpenAI chat form); absent for
    /// the default `auto`.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct ApiMessage<'a> {
    role: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<OpenAIContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OpenAIToolCall>>,
}

fn build_api_message<'a>(msg: &'a Message, scope_root: Option<&std::path::Path>) -> ApiMessage<'a> {
    let tool_calls = msg.tool_calls.as_ref().map(|tcs| {
        tcs.iter()
            .map(|tc| OpenAIToolCall {
                id: tc.id.clone(),
                call_type: default_function_type(),
                function: FunctionCall {
                    name: tc.name.clone(),
                    arguments: tc.arguments.to_string(),
                },
            })
            .collect()
    });
    ApiMessage {
        role: msg.role.as_str(),
        content: build_api_content(msg, scope_root),
        tool_call_id: msg.tool_call_id.as_deref(),
        tool_calls,
    }
}

fn build_api_content(msg: &Message, scope_root: Option<&std::path::Path>) -> Option<OpenAIContent> {
    let images: Vec<_> = msg.media.iter().filter(|p| vision::is_image(p)).collect();
    if images.is_empty() {
        if msg.content.is_empty() {
            return (msg.role == MessageRole::User)
                .then(|| OpenAIContent::Text("[empty message]".to_string()));
        }
        return Some(OpenAIContent::Text(msg.content.clone()));
    }
    let mut parts: Vec<_> = images
        .into_iter()
        .filter_map(|path| vision::encode_image(path, scope_root).ok())
        .map(|(mime, data)| OpenAIContentPart::ImageUrl {
            image_url: OpenAIImageUrl {
                url: format!("data:{mime};base64,{data}"),
            },
        })
        .collect();
    if !msg.content.is_empty() {
        parts.push(OpenAIContentPart::Text {
            text: msg.content.clone(),
        });
    }
    Some(OpenAIContent::Parts(parts))
}
