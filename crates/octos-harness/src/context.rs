use octos_llm::{Block, Message, Role};

pub(crate) fn image(message: &Message) -> bool {
    message.blocks.iter().any(|b| match b {
        Block::Image { .. } => true,
        Block::ToolResult { content, .. } => {
            content.iter().any(|b| matches!(b, Block::Image { .. }))
        }
        _ => false,
    })
}

pub(crate) fn limit_images(messages: &mut [Message], max: usize) {
    let mut left = max;
    for message in messages.iter_mut().rev() {
        limit_blocks(&mut message.blocks, &mut left);
    }
}

fn limit_blocks(blocks: &mut [Block], left: &mut usize) {
    for block in blocks.iter_mut().rev() {
        match block {
            Block::Image { .. } if *left == 0 => {
                *block = Block::Text {
                    text: "Image omitted from the model context. Inspect the file with shell tools, Python/PIL or OCR.".into(),
                };
            }
            Block::Image { .. } => *left -= 1,
            Block::ToolResult { content, .. } => limit_blocks(content, left),
            _ => {}
        }
    }
}

pub(crate) fn estimate(messages: &[Message]) -> usize {
    messages.iter().map(|m| 12 + cost(&m.blocks)).sum()
}

fn cost(blocks: &[Block]) -> usize {
    blocks
        .iter()
        .map(|b| match b {
            Block::Text { text } | Block::Reasoning { text, .. } => estimate_text(text),
            Block::Image { .. } => 1100,
            Block::RedactedReasoning { data } => data.len().div_ceil(8),
            Block::ToolCall(call) => 20 + estimate_text(&call.arguments.to_string()),
            Block::ToolResult { content, .. } => 12 + cost(content),
        })
        .sum()
}

pub(crate) fn estimate_text(text: &str) -> usize {
    text.len().div_ceil(3)
}

/// Cut a session that is over `budget` down to `keep`: the task, a few lines
/// about what is dropped, and the newest messages. With `keep` well under
/// `budget` the session can grow for a while before it is cut again, and the
/// requests in between share a prefix.
pub(crate) fn compact(
    messages: &mut Vec<Message>,
    task_index: &mut usize,
    budget: usize,
    keep: usize,
) -> bool {
    if messages.len() < 3 || estimate(messages) <= budget {
        return false;
    }
    let mut task = messages[*task_index].clone();
    task.blocks.truncate(1);
    let reserved = 12 + cost(&task.blocks) + (keep / 8).min(1500);
    let mut tail = messages.len();
    let mut used = 0;
    while tail > *task_index + 1 {
        let next = 12 + cost(&messages[tail - 1].blocks);
        if used + next + reserved > keep && tail < messages.len() - 1 {
            break;
        }
        used += next;
        tail -= 1;
    }
    // A retained result must have its preceding assistant call, even if
    // that last pair itself needs shortened tool output.
    if tail > *task_index + 1 && is_results(&messages[tail]) {
        tail -= 1;
    }
    // Avoid starting the retained tail on a plain user message when an assistant
    // message immediately precedes it inside the current task.
    if tail > *task_index + 1
        && tail < messages.len()
        && messages[tail].role == Role::User
        && !is_results(&messages[tail])
        && messages[tail - 1].role == Role::Assistant
        && !has_tool_calls(&messages[tail - 1])
    {
        tail -= 1;
    }
    if tail == *task_index + 1 && *task_index == 0 && messages.len() <= 3 {
        return shorten_outputs(messages);
    }
    // In multi-turn sessions where the entire current task fits in `keep`, preserve
    // the immediately preceding assistant reply verbatim (provided it is not an
    // unpaired tool-call message and summarizing earlier turns still drops history).
    let preserve_prev_assistant = tail == *task_index + 1
        && *task_index >= 2
        && messages[*task_index - 1].role == Role::Assistant
        && !has_tool_calls(&messages[*task_index - 1])
        && used + reserved + 12 + cost(&messages[*task_index - 1].blocks) <= keep;
    let summarize_end = if preserve_prev_assistant {
        *task_index - 1
    } else {
        tail
    };
    let mut summary = String::new();
    let summary_limit = (keep / 3).clamp(128, 3600);
    for previous in messages[..summarize_end].iter().rev() {
        if std::ptr::eq(previous, &messages[*task_index]) {
            continue;
        }
        let line = previous
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } if !text.is_empty() => Some(shorten(text, 380).to_owned()),
                Block::ToolCall(call) => Some(format!(
                    "{} {}",
                    call.name,
                    shorten(&call.arguments.to_string(), 220)
                )),
                Block::ToolResult { name, content, .. } => content.first().and_then(|b| match b {
                    Block::Text { text } => Some(format!("{name} returned {}", shorten(text, 250))),
                    _ => None,
                }),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ");
        if !line.is_empty() && summary.len() < summary_limit {
            summary.push_str(shorten(&line, summary_limit - summary.len()));
            summary.push('\n');
        }
    }
    let mut kept = Vec::new();
    let new_task_index = if preserve_prev_assistant && !summary.is_empty() {
        let prev_assistant = messages[*task_index - 1].clone();
        kept.push(Message::text(
            Role::User,
            format!("Earlier context, most recent first:\n{summary}"),
        ));
        kept.push(prev_assistant);
        let idx = kept.len();
        kept.push(task);
        idx
    } else {
        if !summary.is_empty() {
            task.blocks.push(Block::Text {
                text: format!("Earlier context, most recent first:\n{summary}"),
            });
        }
        kept.push(task);
        0
    };
    for msg in messages.drain(tail..) {
        if let Some(last) = kept.last_mut()
            && last.role == Role::User
            && msg.role == Role::User
            && !is_results(&msg)
        {
            last.blocks.extend(msg.blocks);
        } else {
            kept.push(msg);
        }
    }
    *messages = kept;
    *task_index = new_task_index;
    if estimate(messages) > budget {
        shorten_outputs(messages);
    }
    true
}

fn has_tool_calls(message: &Message) -> bool {
    message
        .blocks
        .iter()
        .any(|b| matches!(b, Block::ToolCall(_)))
}

/// Takes the reasoning out of these replies: those of the tasks before the
/// one at hand. The model does not need it back to go on, so it goes before
/// anything of the session is cut; that of the task at hand some providers
/// want back as it was. A reply that is nothing but reasoning is left as it is.
pub(crate) fn drop_reasoning(messages: &mut [Message]) -> bool {
    let reasoning = |block: &Block| {
        matches!(
            block,
            Block::Reasoning { .. } | Block::RedactedReasoning { .. }
        )
    };
    let mut dropped = false;
    for message in messages {
        if message.blocks.iter().any(reasoning) && !message.blocks.iter().all(reasoning) {
            message.blocks.retain(|block| !reasoning(block));
            dropped = true;
        }
    }
    dropped
}

/// Drops reasoning from all replies in `messages` except the newest assistant
/// reply, used as a first step during single-turn overflow recovery.
pub(crate) fn drop_older_reasoning(messages: &mut [Message]) -> bool {
    let Some(last_assistant) = messages.iter().rposition(|m| m.role == Role::Assistant) else {
        return false;
    };
    drop_reasoning(&mut messages[..last_assistant])
}

pub(crate) fn is_results(message: &Message) -> bool {
    message.role == Role::User && matches!(message.blocks.first(), Some(Block::ToolResult { .. }))
}

pub(crate) fn shorten_outputs(messages: &mut [Message]) -> bool {
    let mut changed = false;
    for block in messages.iter_mut().flat_map(|m| &mut m.blocks) {
        if let Block::ToolResult { content, .. } = block {
            for segment in content {
                if let Block::Text { text } = segment
                    && text.len() > 3000
                {
                    truncate(text, 3000);
                    changed = true;
                }
            }
        }
    }
    changed
}

pub(crate) fn shorten(text: &str, len: usize) -> &str {
    &text[..text.floor_char_boundary(len.min(text.len()))]
}

pub(crate) fn truncate(text: &mut String, len: usize) {
    if text.len() > len {
        let end = text.ceil_char_boundary(text.len() - len * 2 / 3);
        let start = text.floor_char_boundary(len / 3);
        text.replace_range(start..end, "\n[… output shortened …]\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_window_keeps_the_four_newest_and_retains_tool_pairing() {
        let mut messages: Vec<_> = (0..7)
            .map(|index| Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: index.to_string(),
                    name: "read_file".into(),
                    is_error: false,
                    content: vec![Block::Image {
                        media_type: "image/png".into(),
                        data: index.to_string(),
                    }],
                }],
            })
            .collect();
        limit_images(&mut messages, 4);
        assert!(messages[..3].iter().all(|m| !image(m) && is_results(m)));
        assert!(messages[3..].iter().all(image));
        limit_images(&mut messages, 0);
        assert!(messages.iter().all(|m| !image(m) && is_results(m)));
    }

    #[test]
    fn compression_preserves_task_and_latest_call_result_pair() {
        let call = |id: &str| Message {
            role: Role::Assistant,
            blocks: vec![
                Block::ToolCall(octos_llm::ToolCall {
                    id: id.into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path":"a"}),
                    signature: None,
                    invalid_arguments: false,
                }),
                Block::Reasoning {
                    text: "why".into(),
                    signature: None,
                },
            ],
        };
        let result = |id: &str| Message {
            role: Role::User,
            blocks: vec![Block::ToolResult {
                id: id.into(),
                name: "read_file".into(),
                content: vec![Block::Text {
                    text: "data".repeat(2000),
                }],
                is_error: false,
            }],
        };
        let mut messages = vec![
            Message::text(Role::User, "original task"),
            call("1"),
            result("1"),
            call("2"),
            result("2"),
        ];
        // The reasoning of what came before a task goes, that of the task stays.
        assert!(drop_reasoning(&mut messages[..3]) && !drop_reasoning(&mut messages[..3]));
        assert_eq!([messages[1].blocks.len(), messages[3].blocks.len()], [1, 2]);
        let mut task = 0;
        assert!(compact(&mut messages, &mut task, 1200, 600));
        assert!(
            matches!(&messages[task].blocks[0], Block::Text { text } if text == "original task")
        );
        assert!(
            matches!(&messages[messages.len()-2].blocks[0], Block::ToolCall(call) if call.id == "2")
        );
        assert!(is_results(&messages[messages.len() - 1]));
    }

    #[test]
    fn multi_turn_trim_preserves_preceding_assistant_and_prevents_adjacent_user_messages() {
        let mut messages = vec![
            Message::text(Role::User, "turn 1 ".repeat(300)),
            Message::text(Role::Assistant, "reply 1 ".repeat(300)),
            Message::text(Role::User, "turn 2 ".repeat(300)),
            Message::text(Role::Assistant, "reply 2 important answer"),
            Message::text(Role::User, "turn 3 follow-up"),
        ];
        let mut task = 4;
        assert!(compact(&mut messages, &mut task, 900, 500));
        // Preceding assistant reply is preserved verbatim right before the current task.
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[1].role, Role::Assistant);
        assert!(matches!(
            &messages[1].blocks[0],
            Block::Text { text } if text == "reply 2 important answer"
        ));
        assert_eq!(task, 2);
        assert_eq!(messages[task].role, Role::User);
        assert!(matches!(
            &messages[task].blocks[0],
            Block::Text { text } if text == "turn 3 follow-up"
        ));

        // Trimming a history containing back-to-back User messages never leaves adjacent Users.
        let mut dup_users = vec![
            Message::text(Role::User, "original task"),
            Message::text(Role::Assistant, "middle ".repeat(600)),
            Message::text(Role::User, "second user"),
            Message::text(Role::User, "third user"),
        ];
        let mut task2 = 0;
        assert!(compact(&mut dup_users, &mut task2, 400, 200));
        for pair in dup_users.windows(2) {
            assert!(
                !(pair[0].role == Role::User && pair[1].role == Role::User),
                "unexpected adjacent Role::User messages after compact: {dup_users:?}"
            );
        }
    }

    #[test]
    fn drop_reasoning_also_strips_redacted_reasoning_blocks() {
        let mut messages = vec![Message {
            role: Role::Assistant,
            blocks: vec![
                Block::RedactedReasoning {
                    data: "opaque-blob".into(),
                },
                Block::Text {
                    text: "visible reply".into(),
                },
            ],
        }];
        assert!(drop_reasoning(&mut messages));
        assert_eq!(messages[0].blocks.len(), 1);
        assert!(matches!(
            &messages[0].blocks[0],
            Block::Text { text } if text == "visible reply"
        ));
    }

    #[test]
    fn multi_turn_trim_never_starts_with_assistant_when_prior_summary_is_empty() {
        let mut messages = vec![
            Message {
                role: Role::User,
                blocks: vec![Block::Image {
                    media_type: "image/png".into(),
                    data: "a".repeat(200),
                }],
            },
            Message {
                role: Role::Assistant,
                blocks: vec![Block::Reasoning {
                    text: "silent".into(),
                    signature: None,
                }],
            },
            Message::text(Role::Assistant, "short reply"),
            Message::text(Role::User, "follow up"),
        ];
        let mut task = 3;
        assert!(compact(&mut messages, &mut task, 500, 400));
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(task, 0);
    }
}
