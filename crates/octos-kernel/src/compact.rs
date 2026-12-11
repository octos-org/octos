//! Explicit compaction: when the next request would not fit, the older part of
//! the session is replaced by a model-written summary.

use eyre::{Result, eyre};
use futures::StreamExt;
use octos_core::chat_config::ChatConfig;
use octos_core::llm_types::{StreamEvent, TokenUsage, ToolSpec};
use octos_core::{Message, MessageRole};

use crate::{CancellationToken, Model};

const SUMMARY_SYSTEM: &str = "You summarize a conversation between a user and an AI agent so the \
agent can continue the work without the original messages. Write a structured summary covering: \
the user's goal and constraints; decisions made; work completed and its results; files, commands \
and identifiers that matter; what is in progress and the next steps. Be specific. Do not address \
the user and do not continue the conversation.";
const SUMMARY_ASK: &str = "Write the summary of the conversation above now, as instructed. Do \
not continue the conversation or call tools.";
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
    pub replaced: usize,
    pub summary: Message,
    pub usage: TokenUsage,
}

impl Compaction {
    /// Whether `messages` is the request this crate sends for a compaction
    /// summary, so a [`Model`] can keep that text out of the user's reply.
    pub fn is_summary_request(messages: &[Message]) -> bool {
        let first = messages.first();
        first.is_some_and(|m| m.role == MessageRole::System && m.content == SUMMARY_SYSTEM)
    }

    /// Compact `session` in place when the next request would exceed the budget.
    ///
    /// Nothing is compacted when no cut point exists, for example when the
    /// newest tool result alone exceeds the budget: bounding tool output is the
    /// tool's job, and the request that follows may then be too long.
    pub(crate) async fn run(
        &self,
        model: &dyn Model,
        session: &mut Vec<Message>,
        tools: &[ToolSpec],
        cancel: &CancellationToken,
    ) -> Result<Option<Compacted>> {
        let limit = self.context_tokens.saturating_sub(self.reserve_tokens);
        let tokens_before = model.estimate_tokens(session, tools);
        if tokens_before <= limit {
            return Ok(None);
        }
        // The system messages and the first user message, the task, are kept
        // word for word: a summary loses the exact paths, names and formats
        // the task asks for.
        let system = session
            .iter()
            .take_while(|m| m.role == MessageRole::System)
            .count();
        let task = session
            .get(system)
            .is_some_and(|m| m.role == MessageRole::User);
        let head = system + usize::from(task);
        let Some(cut) = self.cut_point(model, session, head) else {
            return Ok(None);
        };
        // The summary request has to fit the same budget as any other request.
        let transcript = transcript(model, &session[head..cut], limit.saturating_sub(1_000));
        let config = ChatConfig {
            max_tokens: Some(self.reserve_tokens),
            ..ChatConfig::default()
        };
        // The instruction comes after the transcript as well: a model that sees
        // a transcript ending in a tool result tends to continue the work.
        let transcript = format!("<conversation>\n{transcript}\n</conversation>\n\n{SUMMARY_ASK}");
        let request = [Message::system(SUMMARY_SYSTEM), Message::user(transcript)];
        let mut stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            stream = model.stream(&request, &[], &config) => stream?,
        };
        let mut summary = String::new();
        let mut usage = TokenUsage::default();
        loop {
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                event = stream.next() => event,
            };
            match event {
                None => break,
                Some(StreamEvent::TextDelta(delta)) => summary.push_str(&delta),
                Some(StreamEvent::Usage(total)) => usage = total,
                Some(StreamEvent::Error(error)) => return Err(eyre!("compaction failed: {error}")),
                Some(_) => {}
            }
        }
        if summary.trim().is_empty() {
            return Err(eyre!(
                "compaction failed: the model returned an empty summary"
            ));
        }
        let summary = Message::user(format!("{SUMMARY_PREFIX}{}", summary.trim()));
        session.splice(head..cut, [summary.clone()]);
        Ok(Some(Compacted {
            tokens_before,
            tokens_after: model.estimate_tokens(session, tools),
            replaced: cut - head,
            summary,
            usage,
        }))
    }

    /// First index of the part that is kept. The cut may fall inside a turn,
    /// but never on a tool result, so results stay with the assistant message
    /// that asked for them.
    fn cut_point(&self, model: &dyn Model, session: &[Message], head: usize) -> Option<usize> {
        let mut kept = 0u32;
        for index in (head..session.len()).rev() {
            kept = kept.saturating_add(model.estimate_tokens(&session[index..=index], &[]));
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
fn transcript(model: &dyn Model, messages: &[Message], max_tokens: u32) -> String {
    let mut parts = Vec::with_capacity(messages.len());
    let mut tokens = 0u32;
    for message in messages.iter().rev() {
        let mut part = format!("[{}]\n{}", message.role.as_str(), clip(&message.content));
        for call in message.tool_calls.iter().flatten() {
            let arguments = call.arguments.to_string();
            part.push_str(&format!("\n-> {}({})", call.name, clip(&arguments)));
        }
        let part = [Message::user(part)];
        tokens = tokens.saturating_add(model.estimate_tokens(&part, &[]));
        if tokens > max_tokens && !parts.is_empty() {
            break;
        }
        let [part] = part;
        parts.push(part.content);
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
