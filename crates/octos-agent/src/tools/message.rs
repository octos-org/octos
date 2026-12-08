//! Message tool for cross-channel messaging.

use async_trait::async_trait;
use eyre::{Result, WrapErr};
use octos_core::OutboundMessage;
use serde::Deserialize;
use tokio::sync::mpsc;

use super::{Tool, ToolResult};

/// Shared mutable `(channel, chat_id)` target context used by outbound gateway tools.
pub(super) struct ChannelContext {
    channel: std::sync::Mutex<String>,
    chat_id: std::sync::Mutex<String>,
}

impl ChannelContext {
    pub(super) fn new() -> Self {
        Self::with_context(String::new(), String::new())
    }

    pub(super) fn with_context(channel: impl Into<String>, chat_id: impl Into<String>) -> Self {
        Self {
            channel: std::sync::Mutex::new(channel.into()),
            chat_id: std::sync::Mutex::new(chat_id.into()),
        }
    }

    pub(super) fn set(&self, channel: &str, chat_id: &str) {
        *self.channel.lock().unwrap_or_else(|e| e.into_inner()) = channel.to_string();
        *self.chat_id.lock().unwrap_or_else(|e| e.into_inner()) = chat_id.to_string();
    }

    pub(super) fn snapshot(&self) -> (String, String) {
        (
            self.channel
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            self.chat_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        )
    }
}

/// Tool that sends messages to channels from the agent.
pub struct MessageTool {
    out_tx: mpsc::Sender<OutboundMessage>,
    ctx: ChannelContext,
    allowed_targets: Vec<(String, String)>,
}

impl MessageTool {
    pub fn new(out_tx: mpsc::Sender<OutboundMessage>) -> Self {
        Self {
            out_tx,
            ctx: ChannelContext::new(),
            allowed_targets: Vec::new(),
        }
    }

    /// Create a new MessageTool with context pre-set (for per-session instances).
    pub fn with_context(
        out_tx: mpsc::Sender<OutboundMessage>,
        channel: impl Into<String>,
        chat_id: impl Into<String>,
    ) -> Self {
        Self {
            out_tx,
            ctx: ChannelContext::with_context(channel, chat_id),
            allowed_targets: Vec::new(),
        }
    }

    /// Explicitly authorize additional `(channel, chat_id)` targets beyond the bound conversation.
    pub fn with_allowed_targets(mut self, targets: Vec<(String, String)>) -> Self {
        self.allowed_targets = targets;
        self
    }

    /// Update the default channel/chat_id context (called per inbound message).
    /// WARNING: This mutates shared state. When using a shared Arc<MessageTool> across
    /// concurrent sessions, a race condition exists between set_context() and tool
    /// execution. Prefer with_context() for per-session instances when possible.
    pub fn set_context(&self, channel: &str, chat_id: &str) {
        self.ctx.set(channel, chat_id);
    }
}

#[derive(Deserialize)]
struct Input {
    content: String,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    chat_id: Option<String>,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
}

#[async_trait]
impl Tool for MessageTool {
    fn name(&self) -> &str {
        "message"
    }

    fn description(&self) -> &str {
        "Send a message to a channel. If channel/chat_id are omitted, sends to the current conversation."
    }

    fn tags(&self) -> &[&str] {
        &["gateway"]
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "The message content to send"
                },
                "channel": {
                    "type": "string",
                    "description": "Target channel (e.g. 'telegram', 'slack'). Defaults to current."
                },
                "chat_id": {
                    "type": "string",
                    "description": "Target chat/user ID. Defaults to current."
                },
                "metadata": {
                    "type": "object",
                    "description": "Optional metadata. Use 'inline_keyboard' for Telegram button menus: {\"inline_keyboard\": [[{\"text\": \"Label\", \"callback_data\": \"value\"}]]}. Each inner array is a row of buttons."
                }
            },
            "required": ["content"]
        })
    }

    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: Input =
            serde_json::from_value(args.clone()).wrap_err("invalid message tool input")?;

        let (bound_channel, bound_chat_id) = self.ctx.snapshot();
        let (explicit_channel, explicit_chat_id) = (input.channel, input.chat_id);
        let channel = explicit_channel
            .clone()
            .unwrap_or_else(|| bound_channel.clone());
        let chat_id = explicit_chat_id
            .clone()
            .unwrap_or_else(|| bound_chat_id.clone());

        if channel.is_empty() || chat_id.is_empty() {
            return Ok(ToolResult::fail("Error: No target channel/chat specified."));
        }

        let is_explicitly_allowed = self
            .allowed_targets
            .iter()
            .any(|(c, id)| c == &channel && id == &chat_id);
        if !is_explicitly_allowed {
            for (field, requested, bound) in [
                ("channel", &explicit_channel, &bound_channel),
                ("chat_id", &explicit_chat_id, &bound_chat_id),
            ] {
                if let Some(req) = requested
                    && !bound.is_empty()
                    && req != bound
                {
                    return Ok(ToolResult::fail(format!(
                        "Error: message {field} must match the current conversation ({bound}), not {req}"
                    )));
                }
            }
        }

        // Suppress low-value "thinking/processing" acknowledgment messages
        let normalized = input.content.trim().to_lowercase();
        if is_thinking_filler(&normalized) {
            return Ok(ToolResult::ok(
                "Skipped: don't send thinking/processing messages.",
            ));
        }

        let msg = OutboundMessage {
            channel: channel.clone(),
            chat_id: chat_id.clone(),
            content: input.content,
            reply_to: None,
            media: vec![],
            metadata: input.metadata.unwrap_or_else(|| serde_json::json!({})),
        };

        self.out_tx
            .send(msg)
            .await
            .map_err(|e| eyre::eyre!("failed to send message: {e}"))?;

        Ok(ToolResult::ok(format!(
            "Message sent to {channel}:{chat_id}"
        )))
    }
}

/// Check if a message is just a low-value "thinking/processing" filler.
fn is_thinking_filler(s: &str) -> bool {
    const FILLER_PATTERNS: &[&str] = &[
        "thinking",
        "thinking...",
        "thinking…",
        "let me think",
        "processing",
        "processing...",
        "processing…",
        "working on it",
        "请稍等",
        "稍等",
        "思考中",
        "正在思考",
        "正在处理",
        "让我想想",
        "让我看看",
    ];
    let clean = s.trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '…');
    FILLER_PATTERNS.contains(&clean)
}
