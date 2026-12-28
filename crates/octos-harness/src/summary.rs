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

/// Leave room for the transcript and scale retries with the active model budget.
fn summary_limits(window: usize, budget: usize, caller: u32) -> (u32, u32) {
    let mut ceiling = u32::try_from(window / 8).unwrap_or(u32::MAX).max(1);
    if caller > 0 {
        ceiling = ceiling.min(caller);
    }
    let initial = u32::try_from(budget / 16)
        .unwrap_or(u32::MAX)
        .max(512)
        .min(ceiling);
    (initial, ceiling)
}

/// Where the part that stays begins: the newest messages worth the kept
/// size, starting on a message of the assistant. Tool results so stay with
/// their calls, and the summary, a user message, is not followed by another
/// user message. None when less than two messages would be summarized.
pub(crate) fn cut(history: &[Message], budget: usize) -> Option<usize> {
    let keep = (budget / 4).min(20_000);
    let mut kept = 0;
    for index in (0..history.len()).rev() {
        kept += context::estimate(&history[index..=index]);
        if kept >= keep && history[index].role == Role::Assistant {
            return (index >= 2).then_some(index);
        }
    }
    None
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct WriteOptions {
    pub(crate) window: usize,
    pub(crate) budget: usize,
    pub(crate) effort: Option<Effort>,
    pub(crate) output_cap: Option<u32>,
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
    options: WriteOptions,
    spent: &Budget,
    cancel: &CancellationToken,
) -> (Option<String>, Usage) {
    use std::sync::atomic::Ordering::Relaxed;
    let WriteOptions {
        window,
        budget,
        effort: caller_effort,
        output_cap,
    } = options;
    let (mut length, ceiling) = summary_limits(window, budget, output_cap.unwrap_or_default());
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
                // One-shot compaction summaries are never reused as KV prefixes.
                ephemeral: true,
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
        let larger = length.saturating_mul(4).min(ceiling);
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

/// The user's task text from the starting message (joining all non-empty text
/// blocks while excluding any trailing internally-appended compaction summary).
pub(crate) fn first_text(message: &Message) -> String {
    let mut texts: Vec<&str> = message
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Text { text } if !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect();
    while texts.len() > 1
        && texts
            .last()
            .is_some_and(|t| t.starts_with(context::EARLIER_CONTEXT_PREFIX))
    {
        texts.pop();
    }
    texts.join("\n\n")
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
                        Block::Text { text } => {
                            let mut excerpt = text.clone();
                            context::truncate(&mut excerpt, QUOTE);
                            Some(excerpt)
                        }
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

    #[test]
    fn summary_limits_follow_caller_and_window() {
        assert_eq!(
            summary_limits(1_048_576, 800_000, 262_144),
            (50_000, 131_072)
        );
        assert_eq!(summary_limits(65_536, 40_000, 200), (200, 200));
        assert_eq!(summary_limits(2_048, 1000, 0), (256, 256));
    }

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

        let (text1, _) = write(
            &*provider,
            &older,
            WriteOptions {
                window: 65_536,
                budget: 40_000,
                effort: None,
                output_cap: None,
            },
            &budget,
            &cancel,
        )
        .await;
        assert_eq!(text1.as_deref(), Some("concise summary"));

        let (text2, _) = write(
            &*provider,
            &older,
            WriteOptions {
                window: 65_536,
                budget: 40_000,
                effort: Some(Effort::High),
                output_cap: None,
            },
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

    #[tokio::test]
    async fn summary_write_respects_small_model_output_cap_on_truncation() {
        struct TruncateProvider(Mutex<Vec<u32>>);

        impl LlmProvider for TruncateProvider {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.0
                    .lock()
                    .unwrap()
                    .push(request.options.max_output_tokens);
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::MaxTokens,
                    blocks: Vec::new(),
                })]))
            }
        }

        let provider = Arc::new(TruncateProvider(Mutex::new(Vec::new())));
        let older = vec![
            Message::text(Role::User, "hello"),
            Message::text(Role::Assistant, "world"),
        ];
        let budget = Budget::new(10);
        let cancel = CancellationToken::new();

        // Model capped at 4096 (e.g. Claude 3 Haiku): initial 4096 must not retry at 16384.
        let (text, _) = write(
            &*provider,
            &older,
            WriteOptions {
                window: 200_000,
                budget: 100_000,
                effort: None,
                output_cap: Some(4_096),
            },
            &budget,
            &cancel,
        )
        .await;
        assert_eq!(text, None);
        assert_eq!(*provider.0.lock().unwrap(), vec![4_096]);
        let _ = write(
            &*provider,
            &older,
            WriteOptions {
                window: 1_048_576,
                budget: 800_000,
                effort: None,
                output_cap: Some(100_000),
            },
            &budget,
            &cancel,
        )
        .await;
        assert_eq!(*provider.0.lock().unwrap(), vec![4096, 50_000, 100_000]);
    }

    #[test]
    fn transcript_preserves_trailing_tool_diagnostics_and_first_text_joins_blocks() {
        let long_output = format!(
            "HEADER_SETUP\n{}\nTAIL_ASSERTION_FAILURE: expected 42 got 0",
            "log line\n".repeat(1200)
        );
        let msgs = vec![Message {
            role: Role::User,
            blocks: vec![Block::ToolResult {
                id: "t1".into(),
                name: "exec_command".into(),
                is_error: true,
                content: vec![Block::Text { text: long_output }],
            }],
        }];
        let rendered = transcript(&msgs, 20_000);
        assert!(rendered.contains("HEADER_SETUP"));
        assert!(rendered.contains("TAIL_ASSERTION_FAILURE: expected 42 got 0"));

        let multi = Message {
            role: Role::User,
            blocks: vec![
                Block::Image {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                },
                Block::Text {
                    text: "Part A".into(),
                },
                Block::Text {
                    text: "Part B".into(),
                },
                Block::Text {
                    text: format!("{}old summary", context::EARLIER_CONTEXT_PREFIX),
                },
            ],
        };
        assert_eq!(first_text(&multi), "Part A\n\nPart B");
    }
}
