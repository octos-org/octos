use std::collections::{HashMap, HashSet};

use octos_llm::{Block, Message, Role, SemanticBoundaryHint, SemanticBoundaryKindHint, ToolCall};

/// Minimum text size (bytes) of a successful read-only repo/file tool batch to mark
/// it as a persistent `ImmutablePrefix` (`tier = "l2"`).
const REPO_PREFIX_MIN_BYTES: usize = 512;

/// Minimum text size (bytes) of a non-read-only command output (`exec_command` / `bash` / `shell`)
/// to mark it as `Ephemeral` (`tier = "none"`, skipped on L2/L3 KV spillover).
const EPHEMERAL_CMD_MIN_BYTES: usize = 1024;

/// Maximum explicit boundaries emitted per request (stays comfortably inside engine
/// SWA/recurrent anchor budgets while covering fixed prefix + branch + ephemeral spans).
const MAX_SEMANTIC_BOUNDARIES: usize = 24;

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

fn count_images_in_blocks(blocks: &[Block]) -> (usize, usize) {
    let mut count = 0usize;
    let mut bytes = 0usize;
    for block in blocks {
        match block {
            Block::Image { data, .. } => {
                count += 1;
                bytes = bytes.saturating_add(decoded_base64_bytes(data));
            }
            Block::ToolResult { content, .. } => {
                let (c, b) = count_images_in_blocks(content);
                count += c;
                bytes = bytes.saturating_add(b);
            }
            _ => {}
        }
    }
    (count, bytes)
}

fn limit_images_with_cap(messages: &mut [Message], max: usize, max_bytes: usize) {
    let (mut total_count, mut total_bytes) = (0usize, 0usize);
    for message in messages.iter() {
        let (c, b) = count_images_in_blocks(&message.blocks);
        total_count += c;
        total_bytes = total_bytes.saturating_add(b);
    }
    if total_count <= max && total_bytes <= max_bytes {
        return;
    }
    // Bulk-evict to half capacity when over budget so subsequent images do not
    // rewrite history and break prompt cache on every single turn.
    let target_count = if max >= 8 { max / 2 } else { max };
    let target_bytes = max_bytes;
    let mut kept_count = 0usize;
    let mut kept_bytes = 0usize;
    for message in messages.iter_mut().rev() {
        limit_blocks(
            &mut message.blocks,
            &mut kept_count,
            &mut kept_bytes,
            target_count,
            target_bytes,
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

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn blocks_text_bytes(blocks: &[Block]) -> usize {
    blocks
        .iter()
        .map(|b| match b {
            Block::Text { text } => text.len(),
            Block::ToolResult { content, .. } => blocks_text_bytes(content),
            _ => 0,
        })
        .sum()
}

fn blocks_contain_transient_marker(blocks: &[Block]) -> bool {
    blocks.iter().any(|b| match b {
        Block::Text { text } => {
            text.contains(TRUNCATE_MARKER.trim())
                || text.contains("command timed out")
                || text.contains("Command timed out")
                || text.contains("exit status:")
                || text.contains("exit code:")
        }
        Block::ToolResult { content, .. } => blocks_contain_transient_marker(content),
        _ => false,
    })
}

fn is_static_read_tool_name(name: &str) -> bool {
    matches!(
        name,
        "read_file"
            | "search"
            | "list_dir"
            | "glob"
            | "grep"
            | "find_files"
            | "view_file"
            | "codebase_search"
    )
}

fn is_shell_tool_name(name: &str) -> bool {
    matches!(name, "exec_command" | "bash" | "shell" | "run_command")
}

fn is_read_only_repo_call(call: &ToolCall) -> bool {
    if is_static_read_tool_name(&call.name) {
        return true;
    }
    if is_shell_tool_name(&call.name)
        && let Some(cmd) = call
            .arguments
            .get("cmd")
            .or_else(|| call.arguments.get("command"))
            .and_then(serde_json::Value::as_str)
    {
        return crate::agent::is_read_only_shell_prefix(cmd.trim());
    }
    false
}

/// Classify a conversation into model-agnostic OASP message-level semantic boundaries:
/// - **Fixed codebase / system prefix** (`ImmutablePrefix`, `tier = "l2"`, `keep_state = true`):
///   system prompt + tool schemas and non-error read-only repo/file inspection outputs.
/// - **Branch / planning checkpoints** (`BranchPoint`, `tier = "l1.5"`, `keep_state = true`):
///   user turns, explicit [`Session::fork`] checkpoints, successful edit/subagent milestones,
///   and surgical pre-ephemeral isolation checkpoints.
/// - **Transient command outputs** (`Ephemeral`, `tier = "none"`, `keep_state = false`):
///   failed tool calls (`is_error == true`) and large/truncated non-read-only command logs.
///
/// Purely observational: never mutates `history`, preserving 100% append-only KV prefix stability.
pub fn classify_semantic_boundaries(
    system: &str,
    history: &[Message],
    fork_points: &[usize],
) -> Vec<SemanticBoundaryHint> {
    let mut out: Vec<SemanticBoundaryHint> = Vec::new();

    if !system.trim().is_empty() {
        out.push(SemanticBoundaryHint {
            boundary_id: format!("sys_prefix_{:016x}", fnv1a64(system.as_bytes())),
            message_index: None,
            kind: SemanticBoundaryKindHint::ImmutablePrefix,
            tier: Some("l2".into()),
            keep_state: Some(true),
            pin_ttl_ms: None,
        });
    }

    let fork_set: HashSet<usize> = fork_points.iter().copied().collect();
    let mut call_meta: HashMap<String, (String, bool)> = HashMap::new();
    let mut prev_was_ephemeral = false;

    for (idx, msg) in history.iter().enumerate() {
        if msg.role == Role::Assistant {
            for block in &msg.blocks {
                if let Block::ToolCall(call) = block {
                    call_meta.insert(
                        call.id.clone(),
                        (call.name.clone(), is_read_only_repo_call(call)),
                    );
                }
            }
        }

        let explicit_fork = fork_set.contains(&idx);
        let mut candidate: Option<SemanticBoundaryHint> = None;

        if explicit_fork {
            candidate = Some(SemanticBoundaryHint {
                boundary_id: format!("session_fork_{idx}"),
                message_index: Some(idx),
                kind: SemanticBoundaryKindHint::BranchPoint,
                tier: Some("l1.5".into()),
                keep_state: Some(true),
                pin_ttl_ms: Some(120_000),
            });
        } else if msg.role == Role::User && !is_results(msg) {
            let has_content = msg.blocks.iter().any(|b| match b {
                Block::Text { text } => !text.trim().is_empty(),
                Block::Image { .. } => true,
                _ => false,
            });
            if has_content {
                candidate = Some(SemanticBoundaryHint {
                    boundary_id: format!("turn_branch_{idx}"),
                    message_index: Some(idx),
                    kind: SemanticBoundaryKindHint::BranchPoint,
                    tier: Some("l1.5".into()),
                    keep_state: Some(true),
                    pin_ttl_ms: None,
                });
            }
        } else if is_results(msg) {
            let mut total_bytes = 0usize;
            let mut any_error = false;
            let mut all_repo_reads = true;
            let mut any_ephemeral_cmd = false;
            let mut result_count = 0usize;

            for block in &msg.blocks {
                if let Block::ToolResult {
                    id,
                    name,
                    content,
                    is_error,
                } = block
                {
                    result_count += 1;
                    let bytes = blocks_text_bytes(content);
                    total_bytes = total_bytes.saturating_add(bytes);
                    if *is_error {
                        any_error = true;
                        all_repo_reads = false;
                        continue;
                    }
                    let is_repo_read = call_meta
                        .get(id)
                        .map(|(_, ro)| *ro)
                        .unwrap_or_else(|| is_static_read_tool_name(name));
                    if !is_repo_read {
                        all_repo_reads = false;
                    }
                    let is_shell = is_shell_tool_name(name)
                        || call_meta
                            .get(id)
                            .is_some_and(|(cname, _)| is_shell_tool_name(cname));
                    if is_shell
                        && !is_repo_read
                        && (bytes >= EPHEMERAL_CMD_MIN_BYTES
                            || blocks_contain_transient_marker(content))
                    {
                        any_ephemeral_cmd = true;
                    }
                }
            }

            if result_count > 0 {
                if all_repo_reads && total_bytes >= REPO_PREFIX_MIN_BYTES {
                    candidate = Some(SemanticBoundaryHint {
                        boundary_id: format!("repo_prefix_{idx}"),
                        message_index: Some(idx),
                        kind: SemanticBoundaryKindHint::ImmutablePrefix,
                        tier: Some("l2".into()),
                        keep_state: Some(true),
                        pin_ttl_ms: None,
                    });
                } else if any_error || any_ephemeral_cmd {
                    // Isolate ephemeral span `[idx-1 .. idx]` so the preceding assistant plan/call
                    // remains cached in L1.5 RAM with live SWA while ONLY this transient output skips spill.
                    if idx > 0
                        && out
                            .last()
                            .is_none_or(|prev| prev.message_index != Some(idx - 1))
                    {
                        out.push(SemanticBoundaryHint {
                            boundary_id: format!("pre_ephemeral_{}", idx - 1),
                            message_index: Some(idx - 1),
                            kind: SemanticBoundaryKindHint::BranchPoint,
                            tier: Some("l1.5".into()),
                            keep_state: Some(true),
                            pin_ttl_ms: None,
                        });
                    }
                    let prefix = if any_error {
                        "ephemeral_err"
                    } else {
                        "ephemeral_cmd"
                    };
                    candidate = Some(SemanticBoundaryHint {
                        boundary_id: format!("{prefix}_{idx}"),
                        message_index: Some(idx),
                        kind: SemanticBoundaryKindHint::Ephemeral,
                        tier: Some("none".into()),
                        keep_state: Some(false),
                        pin_ttl_ms: None,
                    });
                } else {
                    candidate = Some(SemanticBoundaryHint {
                        boundary_id: format!("tool_branch_{idx}"),
                        message_index: Some(idx),
                        kind: SemanticBoundaryKindHint::BranchPoint,
                        tier: Some("l1.5".into()),
                        keep_state: Some(true),
                        pin_ttl_ms: None,
                    });
                }
            }
        } else if msg.role == Role::Assistant {
            let has_visible_text = msg
                .blocks
                .iter()
                .any(|b| matches!(b, Block::Text { text } if !text.trim().is_empty()));
            let has_calls = has_tool_calls(msg);
            // Completed multi-turn assistant reply or first recovery step after an ephemeral output.
            if (has_visible_text && !has_calls && idx + 1 < history.len())
                || (prev_was_ephemeral && (has_visible_text || has_calls))
            {
                candidate = Some(SemanticBoundaryHint {
                    boundary_id: format!("reply_branch_{idx}"),
                    message_index: Some(idx),
                    kind: SemanticBoundaryKindHint::BranchPoint,
                    tier: Some("l1.5".into()),
                    keep_state: Some(true),
                    pin_ttl_ms: None,
                });
            }
        }

        if let Some(hint) = candidate {
            prev_was_ephemeral = hint.kind == SemanticBoundaryKindHint::Ephemeral;
            out.push(hint);
        }
    }

    if out.len() <= MAX_SEMANTIC_BOUNDARIES {
        return out;
    }

    // Budgeted retention: always preserve system prefix, explicit fork points,
    // deepest repo prefix, and the most recent conversation frontier.
    let mut keep = vec![false; out.len()];
    if out.first().is_some_and(|b| b.message_index.is_none()) {
        keep[0] = true;
    }
    if let Some(last_repo) = out.iter().rposition(|b| {
        b.message_index.is_some() && b.kind == SemanticBoundaryKindHint::ImmutablePrefix
    }) {
        keep[last_repo] = true;
    }
    for (i, b) in out.iter().enumerate() {
        if b.boundary_id.starts_with("session_fork_") {
            keep[i] = true;
        }
    }
    let mut kept_count = keep.iter().filter(|&&k| k).count();
    for i in (0..out.len()).rev() {
        if kept_count >= MAX_SEMANTIC_BOUNDARIES {
            break;
        }
        if !keep[i] {
            keep[i] = true;
            kept_count += 1;
        }
    }
    out.into_iter()
        .enumerate()
        .filter_map(|(i, b)| keep[i].then_some(b))
        .collect()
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

    #[test]
    fn bulk_image_eviction_halves_when_over_budget() {
        let mut messages: Vec<Message> = (0..11)
            .map(|_| Message {
                role: Role::User,
                blocks: vec![Block::Image {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                }],
            })
            .collect();
        limit_images(&mut messages, 10);
        let kept = messages.iter().filter(|m| image(m)).count();
        assert_eq!(kept, 5);
        assert!(messages[6..].iter().all(image));
    }

    #[test]
    fn classify_semantic_boundaries_marks_codebase_branches_and_ephemeral_outputs() {
        let history = vec![
            Message::text(Role::User, "Fix the parser bug in src/lib.rs"),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall(ToolCall {
                    id: "c_read".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "src/lib.rs"}),
                    signature: None,
                    invalid_arguments: false,
                })],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: "c_read".into(),
                    name: "read_file".into(),
                    content: vec![Block::Text {
                        text: "pub fn parse() {}\n".repeat(60),
                    }],
                    is_error: false,
                }],
            },
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall(ToolCall {
                    id: "c_cat".into(),
                    name: "exec_command".into(),
                    arguments: serde_json::json!({"cmd": "cat src/ast.rs | head -n 100"}),
                    signature: None,
                    invalid_arguments: false,
                })],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: "c_cat".into(),
                    name: "exec_command".into(),
                    content: vec![Block::Text {
                        text: "struct Node { id: usize }\n".repeat(40),
                    }],
                    is_error: false,
                }],
            },
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall(ToolCall {
                    id: "c_test_fail".into(),
                    name: "exec_command".into(),
                    arguments: serde_json::json!({"cmd": "cargo test"}),
                    signature: None,
                    invalid_arguments: false,
                })],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: "c_test_fail".into(),
                    name: "exec_command".into(),
                    content: vec![Block::Text {
                        text: "error[E0308]: mismatched types\n".repeat(50),
                    }],
                    is_error: true,
                }],
            },
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall(ToolCall {
                    id: "c_test_log".into(),
                    name: "exec_command".into(),
                    arguments: serde_json::json!({"cmd": "pytest -vv"}),
                    signature: None,
                    invalid_arguments: false,
                })],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: "c_test_log".into(),
                    name: "exec_command".into(),
                    content: vec![Block::Text {
                        text: "PASSED test_case_verbose_log_line\n".repeat(80),
                    }],
                    is_error: false,
                }],
            },
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall(ToolCall {
                    id: "c_edit".into(),
                    name: "edit_file".into(),
                    arguments: serde_json::json!({"path": "src/lib.rs"}),
                    signature: None,
                    invalid_arguments: false,
                })],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: "c_edit".into(),
                    name: "edit_file".into(),
                    content: vec![Block::Text {
                        text: "applied patch".into(),
                    }],
                    is_error: false,
                }],
            },
        ];

        let bounds = classify_semantic_boundaries("You are a coding agent.", &history, &[10]);
        let by_idx = |idx: Option<usize>| bounds.iter().find(|b| b.message_index == idx);

        // System prompt -> immutable_prefix (L2)
        let sys = by_idx(None).expect("system boundary");
        assert_eq!(sys.kind, SemanticBoundaryKindHint::ImmutablePrefix);
        assert_eq!(sys.tier.as_deref(), Some("l2"));
        assert_eq!(sys.keep_state, Some(true));

        // Initial user prompt -> branch_point (L1.5)
        let turn0 = by_idx(Some(0)).expect("turn 0 branch");
        assert_eq!(turn0.kind, SemanticBoundaryKindHint::BranchPoint);
        assert_eq!(turn0.tier.as_deref(), Some("l1.5"));

        // read_file + read-only `cat | head` -> immutable_prefix (L2)
        let repo2 = by_idx(Some(2)).expect("read_file repo prefix");
        assert_eq!(repo2.kind, SemanticBoundaryKindHint::ImmutablePrefix);
        assert_eq!(repo2.tier.as_deref(), Some("l2"));
        let repo4 = by_idx(Some(4)).expect("read-only shell repo prefix");
        assert_eq!(repo4.kind, SemanticBoundaryKindHint::ImmutablePrefix);
        assert_eq!(repo4.tier.as_deref(), Some("l2"));

        // Pre-ephemeral isolation boundary at idx 5 + failed cargo test at idx 6 -> ephemeral (none)
        let pre5 = by_idx(Some(5)).expect("pre-ephemeral isolation branch");
        assert_eq!(pre5.kind, SemanticBoundaryKindHint::BranchPoint);
        assert_eq!(pre5.tier.as_deref(), Some("l1.5"));
        let err6 = by_idx(Some(6)).expect("failed command ephemeral");
        assert_eq!(err6.kind, SemanticBoundaryKindHint::Ephemeral);
        assert_eq!(err6.tier.as_deref(), Some("none"));
        assert_eq!(err6.keep_state, Some(false));

        // Recovery assistant call at idx 7 isolates large pytest log at idx 8 -> ephemeral (none)
        let rec7 = by_idx(Some(7)).expect("recovery branch after ephemeral");
        assert_eq!(rec7.kind, SemanticBoundaryKindHint::BranchPoint);
        let log8 = by_idx(Some(8)).expect("large mutating command dump ephemeral");
        assert_eq!(log8.kind, SemanticBoundaryKindHint::Ephemeral);
        assert_eq!(log8.tier.as_deref(), Some("none"));
        assert_eq!(log8.keep_state, Some(false));

        // Explicit Session::fork checkpoint at idx 10 -> session_fork branch_point (L1.5 + pin)
        let fork10 = by_idx(Some(10)).expect("session fork branch");
        assert_eq!(fork10.boundary_id, "session_fork_10");
        assert_eq!(fork10.kind, SemanticBoundaryKindHint::BranchPoint);
        assert_eq!(fork10.tier.as_deref(), Some("l1.5"));
        assert_eq!(fork10.pin_ttl_ms, Some(120_000));
    }
}
