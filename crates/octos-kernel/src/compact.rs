//! Explicit compaction: when the next request would not fit, the older part of
//! the session is replaced by a model-written summary.

use eyre::{Result, eyre};
use octos_core::{Message, MessageRole};
use octos_llm::context::estimate_message_tokens;
use octos_llm::{ChatConfig, LlmProvider, TokenUsage, ToolSpec};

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
    pub(crate) async fn run(
        &self,
        provider: &dyn LlmProvider,
        session: &mut Vec<Message>,
        tools: &[ToolSpec],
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
        let transcript = transcript(&session[head..cut], limit as usize * 3);
        let config = ChatConfig {
            max_tokens: Some(self.reserve_tokens),
            ..ChatConfig::default()
        };
        let request = [Message::system(SUMMARY_SYSTEM), Message::user(transcript)];
        let response = provider.chat(&request, &[], &config).await?;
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

/// Plain-text rendering of `messages` for the summarizer, at most `max_chars`
/// long; when it is longer the oldest part is dropped.
fn transcript(messages: &[Message], max_chars: usize) -> String {
    let mut text = String::new();
    for message in messages {
        text.push_str(&format!("[{}]\n", message.role.as_str()));
        text.push_str(&clip(&message.content));
        for call in message.tool_calls.iter().flatten() {
            let arguments = call.arguments.to_string();
            text.push_str(&format!("\n-> {}({})", call.name, clip(&arguments)));
        }
        text.push_str("\n\n");
    }
    let total = text.chars().count();
    if total > max_chars {
        text = text.chars().skip(total - max_chars).collect();
    }
    text
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(QUOTE_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}
