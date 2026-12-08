//! Explicit compaction: when the next request would not fit, the older part of
//! the session is replaced by a model-written summary.

use eyre::{Result, eyre};
use octos_core::{Message, MessageRole};
use octos_llm::context::{estimate_message_tokens, estimate_tokens};
use octos_llm::{ChatConfig, LlmProvider, TokenUsage, ToolSpec};

use crate::CancellationToken;

const SUMMARY_SYSTEM: &str = "You summarize a conversation between a user and an AI agent so the \
agent can continue the work without the original messages. Write a structured summary covering: \
the user's goal and constraints; decisions made; work completed and its results; files, commands \
and identifiers that matter; what is in progress and the next steps. Be specific. Do not address \
the user and do not continue the conversation.";
const SUMMARY_PREFIX: &str =
    "The conversation so far was compacted. Summary of the earlier part:\n\n";
/// Longest slice of one message quoted to the summarizer, in characters.
const QUOTE_CHARS: usize = 4_000;

/// When and how much to compact.
#[derive(Debug, Clone)]
pub struct Compaction {
    /// Context budget of a request in tokens.
    pub context_tokens: u32,
    /// Room kept free for the reply.
    pub reserve_tokens: u32,
    /// Most recent tokens kept as they are.
    pub keep_recent_tokens: u32,
}

impl Default for Compaction {
    fn default() -> Self {
        Self {
            context_tokens: 128_000,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
        }
    }
}

pub(crate) struct Compacted {
    pub tokens_before: u32,
    pub tokens_after: u32,
    pub usage: TokenUsage,
}

impl Compaction {
    /// Compact `session` in place when the next request would exceed the budget.
    ///
    /// Nothing is compacted when no cut point exists, for example when the
    /// newest tool result alone exceeds the budget: bounding tool output is the
    /// tool's job, and the request that follows may then be too long.
    pub(crate) async fn run(
        &self,
        provider: &dyn LlmProvider,
        session: &mut Vec<Message>,
        tools: &[ToolSpec],
        cancel: &CancellationToken,
    ) -> Result<Option<Compacted>> {
        let limit = self.context_tokens.saturating_sub(self.reserve_tokens);
        let tokens_before = provider.estimate_request_tokens(session, tools);
        if tokens_before <= limit {
            return Ok(None);
        }
        let head = session
            .iter()
            .take_while(|m| m.role == MessageRole::System)
            .count();
        let Some(cut) = self.cut_point(session, head) else {
            return Ok(None);
        };
        // The summary request has to fit the same budget as any other request.
        let transcript = transcript(&session[head..cut], limit.saturating_sub(1_000));
        let config = ChatConfig {
            max_tokens: Some(self.reserve_tokens),
            ..ChatConfig::default()
        };
        let request = [Message::system(SUMMARY_SYSTEM), Message::user(transcript)];
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            response = provider.chat(&request, &[], &config) => response?,
        };
        let summary = response.content.unwrap_or_default();
        if summary.trim().is_empty() {
            return Err(eyre!(
                "compaction failed: the model returned an empty summary"
            ));
        }
        session.splice(
            head..cut,
            [Message::user(format!("{SUMMARY_PREFIX}{}", summary.trim()))],
        );
        Ok(Some(Compacted {
            tokens_before,
            tokens_after: provider.estimate_request_tokens(session, tools),
            usage: response.usage,
        }))
    }

    /// First index of the part that is kept. The cut may fall inside a turn,
    /// but never on a tool result, so results stay with the assistant message
    /// that asked for them.
    fn cut_point(&self, session: &[Message], head: usize) -> Option<usize> {
        let mut kept = 0u32;
        for index in (head..session.len()).rev() {
            kept = kept.saturating_add(estimate_message_tokens(&session[index]));
            if kept >= self.keep_recent_tokens && session[index].role != MessageRole::Tool {
                return (index > head).then_some(index);
            }
        }
        None
    }
}

/// Plain-text rendering of `messages` for the summarizer, at most
/// `max_tokens` long; when it is longer the oldest messages are dropped. The
/// newest message is always kept.
fn transcript(messages: &[Message], max_tokens: u32) -> String {
    let mut parts = Vec::with_capacity(messages.len());
    let mut tokens = 0u32;
    for message in messages.iter().rev() {
        let mut part = format!("[{}]\n{}", message.role.as_str(), clip(&message.content));
        for call in message.tool_calls.iter().flatten() {
            let arguments = call.arguments.to_string();
            part.push_str(&format!("\n-> {}({})", call.name, clip(&arguments)));
        }
        tokens = tokens.saturating_add(estimate_tokens(&part));
        if tokens > max_tokens && !parts.is_empty() {
            break;
        }
        parts.push(part);
    }
    parts.reverse();
    parts.join("\n\n")
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(QUOTE_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}
