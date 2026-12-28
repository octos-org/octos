use octos_llm::{Block, Message, Role};

/// Cumulative decoded image-byte cap retained in model context (12 MiB raw ≈ 16 MiB base64).
pub const MAX_RETAINED_IMAGE_BYTES: usize = 12 * 1024 * 1024;
// Providers can concatenate text blocks without inserting a separator.
pub(crate) const EARLIER_CONTEXT_PREFIX: &str = "\n\nEarlier context, most recent first:\n";
const TRUNCATE_MARKER: &str = "\n[… output shortened …]\n";

pub(crate) fn image(message: &Message) -> bool {
    message.blocks.iter().any(|b| match b {
        Block::Image { .. } => true,
        Block::ToolResult { content, .. } => {
            content.iter().any(|b| matches!(b, Block::Image { .. }))
        }
        _ => false,
    })
}

fn decoded_base64_bytes(data: &str) -> usize {
    let trimmed = data.trim_end_matches('=');
    (trimmed.len() / 4) * 3 + ((trimmed.len() % 4) * 3) / 4
}

pub(crate) fn limit_images(messages: &mut [Message], max: usize) {
    limit_images_with_cap(messages, max, MAX_RETAINED_IMAGE_BYTES);
}

fn limit_images_with_cap(messages: &mut [Message], max: usize, max_bytes: usize) {
    let mut kept_count = 0usize;
    let mut kept_bytes = 0usize;
    for message in messages.iter_mut().rev() {
        limit_blocks(
            &mut message.blocks,
            &mut kept_count,
            &mut kept_bytes,
            max,
            max_bytes,
        );
    }
}

fn limit_blocks(
    blocks: &mut [Block],
    kept_count: &mut usize,
    kept_bytes: &mut usize,
    max_count: usize,
    max_bytes: usize,
) {
    for block in blocks.iter_mut().rev() {
        match block {
            Block::Image { data, .. } => {
                let img_bytes = decoded_base64_bytes(data);
                if *kept_count < max_count && kept_bytes.saturating_add(img_bytes) <= max_bytes {
                    *kept_count += 1;
                    *kept_bytes += img_bytes;
                } else {
                    let text = if max_count == 0 {
                        "Image omitted from the model context. Inspect the file with shell tools, Python/PIL or OCR."
                    } else if img_bytes > max_bytes {
                        "Image omitted from the model context because it exceeds the 12 MiB inline size limit. Inspect the file with shell tools, Python/PIL or OCR."
                    } else {
                        "[older image omitted] Inspect the file with shell tools, Python/PIL or OCR."
                    };
                    *block = Block::Text { text: text.into() };
                }
            }
            Block::ToolResult { content, .. } => {
                limit_blocks(content, kept_count, kept_bytes, max_count, max_bytes);
            }
            _ => {}
        }
    }
}

fn replace_images_in_blocks(blocks: &mut [Block], replacement: &str) -> usize {
    let mut removed = 0;
    for block in blocks {
        match block {
            Block::Image { .. } => {
                *block = Block::Text {
                    text: replacement.into(),
                };
                removed += 1;
            }
            Block::ToolResult { content, .. } => {
                removed += replace_images_in_blocks(content, replacement);
            }
            _ => {}
        }
    }
    removed
}

/// Replaces all `Block::Image` blocks except those in the last message containing an image,
/// returning the number of image blocks removed while preserving tool-call pairing.
pub fn drop_older_images(messages: &mut [Message]) -> usize {
    let Some(last_with_image) = messages.iter().rposition(image) else {
        return 0;
    };
    let mut removed = 0;
    for message in &mut messages[..last_with_image] {
        removed += replace_images_in_blocks(&mut message.blocks, "[older image omitted]");
    }
    removed
}

/// Replaces every `Block::Image` block with a placeholder text note, returning the count removed.
pub fn drop_all_images(messages: &mut [Message]) -> usize {
    let mut removed = 0;
    for message in messages {
        removed += replace_images_in_blocks(
            &mut message.blocks,
            "[image omitted after payload-too-large]",
        );
    }
    removed
}

pub(crate) fn estimate(messages: &[Message]) -> usize {
    messages.iter().map(|m| 12 + cost(&m.blocks)).sum()
}

fn cost(blocks: &[Block]) -> usize {
    blocks
        .iter()
        .map(|b| match b {
            Block::Text { text } | Block::Reasoning { text, .. } => estimate_text(text),
            Block::ResponsesReasoning {
                summary,
                content,
                encrypted_content,
                ..
            } => {
                summary
                    .iter()
                    .chain(content)
                    .map(|s| estimate_text(s))
                    .sum::<usize>()
                    + encrypted_content
                        .as_ref()
                        .map_or(0, |s| s.len().div_ceil(8))
            }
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
    // Strip only trailing internally-appended compaction summary blocks (preserving
    // multimodal blocks and even a user prompt that happens to start with the prefix).
    let mut previous_summary = None;
    while task.blocks.len() > 1
        && matches!(
            task.blocks.last(),
            Some(Block::Text { text }) if text.starts_with(EARLIER_CONTEXT_PREFIX)
        )
    {
        previous_summary = task.blocks.pop();
    }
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
        if summary.len() >= summary_limit {
            break;
        }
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
        if !line.is_empty() {
            summary.push_str(shorten(&line, summary_limit - summary.len() - 1));
            summary.push('\n');
        }
    }
    // Keep the earlier excerpt in any space left after the newly removed
    // messages. Repeated cuts still produce a single bounded summary.
    if let Some(Block::Text { text }) = previous_summary
        && summary.len() < summary_limit
    {
        summary.push_str(shorten(
            &text[EARLIER_CONTEXT_PREFIX.len()..],
            summary_limit - summary.len(),
        ));
    }
    let mut kept = Vec::new();
    let new_task_index = if preserve_prev_assistant && !summary.is_empty() {
        let prev_assistant = messages[*task_index - 1].clone();
        kept.push(Message::text(
            Role::User,
            format!("{EARLIER_CONTEXT_PREFIX}{summary}"),
        ));
        kept.push(prev_assistant);
        let idx = kept.len();
        kept.push(task);
        idx
    } else {
        if !summary.is_empty() {
            task.blocks.push(Block::Text {
                text: format!("{EARLIER_CONTEXT_PREFIX}{summary}"),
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
            Block::Reasoning { .. }
                | Block::RedactedReasoning { .. }
                | Block::ResponsesReasoning { .. }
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
                    let before = text.len();
                    truncate(text, 3000);
                    changed |= text.len() < before;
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
        if len <= TRUNCATE_MARKER.len() {
            text.truncate(text.floor_char_boundary(len));
            return;
        }
        let budget = len - TRUNCATE_MARKER.len();
        let head = budget / 3;
        let tail = budget - head;
        let start = text.floor_char_boundary(head);
        let end = text.ceil_char_boundary(text.len() - tail);
        if start < end {
            text.replace_range(start..end, TRUNCATE_MARKER);
        } else {
            text.truncate(text.floor_char_boundary(len));
        }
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
                    arguments: serde_json::json!({"path":format!("notes-{id}")}),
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

        // Two cuts in the same task must leave a single, separated excerpt and
        // the most recent live tool pair in the next full OASP request.
        let mut history = vec![
            Message::text(Role::User, "原始问题"),
            call("1"),
            result("1"),
        ];
        let mut task = 0;
        for id in ["2", "3"] {
            history.extend([call(id), result(id)]);
            assert!(compact(&mut history, &mut task, 4000, 2400));
        }
        let request = octos_llm::Request {
            system: String::new(),
            messages: history,
            options: Default::default(),
            tools: vec![],
            context_id: None,
        };
        let params = octos_llm::oasp::build_submit_params("DeepSeek-V4.1-Flash", &request);
        let delta = params["delta"].as_array().unwrap();
        let prompt = delta[0]["content"].as_str().unwrap();
        assert!(prompt.starts_with("原始问题\n\n"));
        assert_eq!(prompt.matches(EARLIER_CONTEXT_PREFIX).count(), 1);
        assert!(prompt.find("notes-2").unwrap() < prompt.find("notes-1").unwrap());
        assert!(!prompt.contains("notes-3"));
        assert_eq!(delta.len(), 4);
        assert_eq!(delta[2]["type"], "function_call");
        assert_eq!(delta[2]["call_id"], "3");
        assert_eq!(delta[3]["type"], "function_call_output");
        assert_eq!(delta[3]["call_id"], "3");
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

    fn base64_of_raw_bytes(raw_bytes: usize) -> String {
        // Every 3 raw bytes encode to 4 base64 chars; round up to exact decoded size.
        let full_groups = raw_bytes / 3;
        let rem = raw_bytes % 3;
        let mut s = "A".repeat(full_groups * 4);
        match rem {
            1 => s.push_str("AA=="),
            2 => s.push_str("AAA="),
            _ => {}
        }
        assert_eq!(decoded_base64_bytes(&s), raw_bytes);
        s
    }

    #[test]
    fn limit_images_enforces_12_mib_cumulative_cap_and_preserves_tool_pairing() {
        let five_mib = base64_of_raw_bytes(5 * 1024 * 1024);
        let mut messages: Vec<Message> = (0..3)
            .map(|i| Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: format!("call_{i}"),
                    name: "read_file".into(),
                    is_error: false,
                    content: vec![Block::Image {
                        media_type: "image/png".into(),
                        data: five_mib.clone(),
                    }],
                }],
            })
            .collect();

        // 3 * 5 MiB = 15 MiB > 12 MiB cap, even though count (3) <= max (4).
        limit_images(&mut messages, 4);
        assert!(!image(&messages[0]));
        assert!(is_results(&messages[0]));
        assert!(image(&messages[1]));
        assert!(image(&messages[2]));
        match &messages[0].blocks[0] {
            Block::ToolResult { content, .. } => match &content[0] {
                Block::Text { text } => assert!(text.contains("[older image omitted]")),
                other => panic!("expected text placeholder, got {other:?}"),
            },
            other => panic!("expected ToolResult, got {other:?}"),
        }

        // Single image of exactly 12 MiB fits.
        let mut exact_12 = vec![Message {
            role: Role::User,
            blocks: vec![Block::Image {
                media_type: "image/png".into(),
                data: base64_of_raw_bytes(MAX_RETAINED_IMAGE_BYTES),
            }],
        }];
        limit_images(&mut exact_12, 4);
        assert!(image(&exact_12[0]));

        // Single image > 12 MiB is replaced with a descriptive text note.
        let mut over_12 = vec![Message {
            role: Role::User,
            blocks: vec![Block::Image {
                media_type: "image/png".into(),
                data: base64_of_raw_bytes(MAX_RETAINED_IMAGE_BYTES + 1),
            }],
        }];
        limit_images(&mut over_12, 4);
        assert!(!image(&over_12[0]));
        assert!(matches!(
            &over_12[0].blocks[0],
            Block::Text { text } if text.contains("12 MiB")
        ));
    }

    #[test]
    fn drop_older_images_and_drop_all_images_preserve_tool_results() {
        let mut messages = vec![
            Message {
                role: Role::User,
                blocks: vec![
                    Block::Text {
                        text: "first".into(),
                    },
                    Block::Image {
                        media_type: "image/png".into(),
                        data: "AAAA".into(),
                    },
                ],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: "c1".into(),
                    name: "read_file".into(),
                    is_error: false,
                    content: vec![Block::Image {
                        media_type: "image/png".into(),
                        data: "BBBB".into(),
                    }],
                }],
            },
            Message {
                role: Role::User,
                blocks: vec![
                    Block::Text {
                        text: "latest".into(),
                    },
                    Block::Image {
                        media_type: "image/png".into(),
                        data: "CCCC".into(),
                    },
                ],
            },
        ];

        assert_eq!(drop_older_images(&mut messages), 2);
        assert!(!image(&messages[0]));
        assert!(!image(&messages[1]) && is_results(&messages[1]));
        assert!(image(&messages[2]));

        // Calling drop_older_images again when only one message has images drops 0.
        assert_eq!(drop_older_images(&mut messages), 0);
        assert!(image(&messages[2]));

        // drop_all_images removes the remaining image with the 413 placeholder.
        assert_eq!(drop_all_images(&mut messages), 1);
        assert!(!image(&messages[2]));
        assert!(matches!(
            &messages[2].blocks[1],
            Block::Text { text } if text == "[image omitted after payload-too-large]"
        ));
        assert_eq!(drop_all_images(&mut messages), 0);
    }

    #[test]
    fn multimodal_task_preserves_prompt_text_after_image_and_truncate_is_idempotent() {
        // 1. Workflow-style task where image blocks precede the sole text instruction.
        let mut messages = vec![
            Message {
                role: Role::User,
                blocks: vec![
                    Block::Image {
                        media_type: "image/png".into(),
                        data: "AAAA".into(),
                    },
                    Block::Text {
                        text: "CRITICAL_TASK_INSTRUCTION".into(),
                    },
                ],
            },
            Message::text(Role::Assistant, "step 1 ".repeat(600)),
            Message::text(Role::User, "follow 1 ".repeat(600)),
            Message::text(Role::Assistant, "step 2 ".repeat(600)),
            Message::text(Role::User, "latest"),
        ];
        let mut task = 0;
        assert!(compact(&mut messages, &mut task, 2000, 1200));
        let task_texts: Vec<&str> = messages[task]
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            task_texts.contains(&"CRITICAL_TASK_INSTRUCTION"),
            "compaction dropped task text after leading image: {task_texts:?}"
        );
        // Second compaction strips prior summary block without dropping task text or stacking summaries.
        messages.push(Message::text(Role::Assistant, "step 3 ".repeat(800)));
        messages.push(Message::text(Role::User, "step 4 ".repeat(800)));
        assert!(compact(&mut messages, &mut task, 2000, 1200));
        let summary_blocks = messages[task]
            .blocks
            .iter()
            .filter(
                |b| matches!(b, Block::Text { text } if text.starts_with(EARLIER_CONTEXT_PREFIX)),
            )
            .count();
        assert!(summary_blocks <= 1);
        assert!(
            messages[task]
                .blocks
                .iter()
                .any(|b| matches!(b, Block::Text { text } if text == "CRITICAL_TASK_INSTRUCTION"))
        );

        // 2. `truncate` strictly respects byte limit and is idempotent (fixing 3028B > 3000B loop).
        let mut big = "a".repeat(9000);
        truncate(&mut big, 3000);
        assert!(big.len() <= 3000, "truncated len {} > 3000", big.len());
        let once = big.clone();
        truncate(&mut big, 3000);
        assert_eq!(big, once);

        let mut msgs = vec![Message {
            role: Role::User,
            blocks: vec![Block::ToolResult {
                id: "1".into(),
                name: "exec_command".into(),
                is_error: false,
                content: vec![Block::Text {
                    text: "x".repeat(9000),
                }],
            }],
        }];
        assert!(shorten_outputs(&mut msgs));
        assert!(
            !shorten_outputs(&mut msgs),
            "second shorten_outputs must be a no-op"
        );
    }
}
