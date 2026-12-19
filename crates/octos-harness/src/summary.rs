//! The other way to make a session fit its context: the model writes a
//! summary of the older part, which then stands in its place. Trimming, in
//! `context`, needs no model call but fills the window again at once; this
//! frees most of the window in one step, so the requests that follow share a
//! prefix until the next summary.

use futures::StreamExt;
use octos_kernel::{Budget, CancellationToken};
use octos_llm::{
    Block, Effort, Event, LlmProvider, Message, Options, Request, Role, StopReason, Usage,
};

use crate::context;

const SYSTEM: &str = "You summarize a conversation between a user and an AI agent so the agent \
can continue the work without the original messages. Write a structured summary covering: the \
user's goal and constraints; decisions made; work completed and its results; files, commands and \
identifiers that matter; what is in progress and the next steps. Be specific. Do not address the \
user and do not continue the conversation.";
const PREFIX: &str = "The conversation so far was compacted. Summary of the earlier part:\n\n";
/// Longest slice of one text, call or result quoted to the summarizer, in bytes.
const QUOTE: usize = 4000;

/// How much of the session stays as it is, and how long the summary may be,
/// in tokens, for a session that may take `budget`.
fn sizes(budget: usize) -> (usize, u32) {
    (
        (budget / 4).min(20_000),
        (budget / 8).clamp(512, 4096) as u32,
    )
}

/// Where the part that stays begins: the newest messages worth the kept
/// size, starting on a message of the assistant. Tool results so stay with
/// their calls, and the summary, a user message, is not followed by another
/// user message. None when less than two messages would be summarized.
pub(crate) fn cut(history: &[Message], budget: usize) -> Option<usize> {
    let (keep, _) = sizes(budget);
    let mut kept = 0;
    for index in (0..history.len()).rev() {
        kept += context::estimate(&history[index..=index]);
        if kept >= keep && history[index].role == Role::Assistant {
            return (index >= 2).then_some(index);
        }
    }
    None
}

/// Ask the model for a summary of `older`. No summary comes back when the
/// call fails, is cancelled, returns nothing or would leave the run no
/// model call for the request it is making room for; the caller then trims
/// instead. A reply the output limit emptied, as happens where reasoning
/// cannot be turned off, is asked for once more with up to four times the
/// limit: no more than an eighth of the window, so that the older messages
/// still fit the request beside it.
/// Each call is one of the run's and its tokens count; they are returned,
/// summary or not.
pub(crate) async fn write(
    provider: &dyn LlmProvider,
    older: &[Message],
    window: usize,
    budget: usize,
    caller_effort: Option<Effort>,
    spent: &Budget,
    cancel: &CancellationToken,
) -> (Option<String>, Usage) {
    use std::sync::atomic::Ordering::Relaxed;
    let (_, mut length) = sizes(budget);
    let mut used = Usage::default();
    for last in [false, true] {
        let take = |calls: usize| (calls >= 2).then(|| calls - 1);
        if spent.calls.fetch_update(Relaxed, Relaxed, take).is_err() {
            break;
        }
        // The summary request has to fit the window like any other.
        let fixed = length as usize + context::estimate_text(SYSTEM) + 1000;
        let request = Request {
            system: SYSTEM.into(),
            messages: vec![Message::text(
                Role::User,
                transcript(older, window.saturating_sub(fixed)),
            )],
            tools: Vec::new(),
            options: Options {
                max_output_tokens: length,
                // Only disable reasoning when the caller configured an effort level;
                // non-reasoning endpoints (caller_effort == None) reject reasoning_effort.
                effort: caller_effort.map(|_| Effort::Off),
                ..Options::default()
            },
            context_id: None,
        };
        let mut stream = provider.stream(request);
        let mut usage = Usage::default();
        let mut text = String::new();
        let mut cut_off = false;
        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => break,
                next = stream.next() => next,
            };
            match next {
                Some(Ok(Event::Usage(total))) => usage = total,
                Some(Ok(Event::Reset)) => used += std::mem::take(&mut usage),
                Some(Ok(Event::Done { reason, blocks })) => {
                    let texts = blocks.iter().filter_map(|block| match block {
                        Block::Text { text } => Some(text.as_str()),
                        _ => None,
                    });
                    text = texts.collect();
                    cut_off = reason == StopReason::MaxTokens;
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            }
        }
        used += usage;
        let text = text.trim();
        if !text.is_empty() {
            spent.add(used);
            return (Some(text.to_string()), used);
        }
        let larger = length.saturating_mul(4).min(16384).min((window / 8) as u32);
        if last || !cut_off || larger <= length || cancel.is_cancelled() {
            break;
        }
        length = larger;
    }
    spent.add(used);
    (None, used)
}

/// Put `summary` in place of the first `cut` messages. When the task of the
/// run is among them, it goes above the summary as it was first given.
pub(crate) fn apply(history: &mut Vec<Message>, cut: usize, task: Option<&str>, summary: &str) {
    let text = match task {
        Some(task) => format!("{task}\n\n{PREFIX}{summary}"),
        None => format!("{PREFIX}{summary}"),
    };
    history.splice(..cut, [Message::text(Role::User, text)]);
}

/// The first text of a message: of the message a task starts with, the task.
pub(crate) fn first_text(message: &Message) -> String {
    let texts = message.blocks.iter().filter_map(|block| match block {
        Block::Text { text } => Some(text.clone()),
        _ => None,
    });
    texts.take(1).collect()
}

/// `messages` as plain text for the summarizer, at most `room` tokens; when
/// it is longer the oldest messages are left out.
fn transcript(messages: &[Message], room: usize) -> String {
    let mut parts = Vec::new();
    let mut used = 0;
    for message in messages.iter().rev() {
        let mut part = format!("[{:?}]", message.role).to_lowercase();
        for block in &message.blocks {
            let line = match block {
                Block::Text { text } if !text.is_empty() => context::shorten(text, QUOTE).into(),
                Block::ToolCall(call) => {
                    let arguments = call.arguments.to_string();
                    format!("-> {}({})", call.name, context::shorten(&arguments, QUOTE))
                }
                Block::ToolResult { name, content, .. } => {
                    let texts = content.iter().filter_map(|block| match block {
                        Block::Text { text } => Some(context::shorten(text, QUOTE)),
                        _ => None,
                    });
                    format!("<- {name}: {}", texts.collect::<Vec<_>>().join("\n"))
                }
                _ => continue,
            };
            part.push('\n');
            part.push_str(&line);
        }
        used += context::estimate_text(&part);
        if used > room && !parts.is_empty() {
            break;
        }
        parts.push(part);
    }
    parts.reverse();
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    struct CaptureProvider(Mutex<Vec<Options>>);

    impl LlmProvider for CaptureProvider {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            self.0.lock().unwrap().push(request.options);
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason: StopReason::EndTurn,
                blocks: vec![Block::Text {
                    text: "concise summary".into(),
                }],
            })]))
        }
    }

    #[tokio::test]
    async fn summary_write_preserves_none_effort_for_non_reasoning_models() {
        let provider = Arc::new(CaptureProvider(Mutex::new(Vec::new())));
        let older = vec![
            Message::text(Role::User, "hello"),
            Message::text(Role::Assistant, "world"),
        ];
        let budget = Budget::new(10);
        let cancel = CancellationToken::new();

        let (text1, _) = write(&*provider, &older, 65_536, 40_000, None, &budget, &cancel).await;
        assert_eq!(text1.as_deref(), Some("concise summary"));

        let (text2, _) = write(
            &*provider,
            &older,
            65_536,
            40_000,
            Some(Effort::High),
            &budget,
            &cancel,
        )
        .await;
        assert_eq!(text2.as_deref(), Some("concise summary"));

        let seen = provider.0.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].effort, None);
        assert_eq!(seen[1].effort, Some(Effort::Off));
    }
}
