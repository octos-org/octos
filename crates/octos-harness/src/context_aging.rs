//! Prefix-cache-stable tool-output aging and deterministic file-access tracking.
//!
//! Two anti-amnesia safeguards that prevent long exploratory tasks from re-reading
//! the same files or thrashing KV caches:
//!
//! 1. **20-round stepped aging** ([`age_tool_outputs`]): when history exceeds 64K
//!    estimated tokens, prunes large (`> 8 KiB`) tool results older than the latest
//!    12 tool rounds only on 20-round boundaries, preserving KV prefix stability for
//!    20 turns at a time while retaining head + tail + any `.octos/spill/` locator.
//! 2. **Deterministic file ledger** ([`FileTracker`]): records every file path read
//!    or modified across the session (including nested `run_code` reads) and renders
//!    canonical `<read-files>` / `<modified-files>` blocks into compacted summaries.

use std::collections::BTreeSet;

use octos_llm::{Block, Message, Role, ToolCall};
use serde_json::Value;

use crate::context;

/// Minimum estimated history tokens before stepped aging activates.
pub(crate) const AGING_TOKEN_THRESHOLD: usize = 64_000;
/// Fire aging only once every 20 tool-result rounds so KV prefixes stay stable.
pub(crate) const AGING_STEP_ROUNDS: usize = 20;
/// Always preserve the newest 12 tool-result rounds verbatim.
pub(crate) const AGING_KEEP_RAW_ROUNDS: usize = 12;
/// Only prune individual tool-result text blocks larger than 8 KiB.
pub(crate) const AGING_MIN_BLOCK_BYTES: usize = 8 * 1024;
/// Head bytes kept when aging a large tool result.
const AGED_HEAD_BYTES: usize = 4 * 1024;
/// Tail bytes kept when aging a large tool result.
const AGED_TAIL_BYTES: usize = 1024;
/// Marker preventing re-aging an already-aged tool result.
const AGED_MARKER: &str = "\n[... aged tool output: omitted ";
/// Maximum file paths rendered per section in `<read-files>` / `<modified-files>`.
const MAX_TRACKED_PATHS_RENDERED: usize = 200;

/// Count tool-result messages in `history`.
pub(crate) fn count_tool_rounds(history: &[Message]) -> usize {
    history
        .iter()
        .filter(|m| {
            m.role == Role::User
                && m.blocks
                    .iter()
                    .any(|b| matches!(b, Block::ToolResult { .. }))
        })
        .count()
}

/// Extract an `.octos/spill/...` or `/tmp/octos-cmd-...` locator line from a tool output,
/// if present, so aging preserves the exact path to the full output on disk.
fn extract_spill_locator(text: &str) -> Option<&str> {
    text.lines().find(|line| {
        line.contains(".octos/spill/")
            || (line.contains("full output saved to ") && line.contains("octos-"))
    })
}

/// Prune one oversized tool-result text block while preserving head, tail, and
/// any spill-file locator line. Returns `true` when modified.
fn age_text_in_place(text: &mut String) -> bool {
    if text.len() <= AGING_MIN_BLOCK_BYTES || text.contains(AGED_MARKER) {
        return false;
    }
    let original_len = text.len();
    let locator = extract_spill_locator(text).map(str::to_owned);
    let head_end = text.floor_char_boundary(AGED_HEAD_BYTES.min(text.len()));
    let tail_start = text.ceil_char_boundary(text.len().saturating_sub(AGED_TAIL_BYTES));
    if head_end >= tail_start {
        return false;
    }
    let omitted = tail_start.saturating_sub(head_end);
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    let mut aged = String::with_capacity(AGED_HEAD_BYTES + AGED_TAIL_BYTES + 256);
    aged.push_str(head);
    aged.push_str(&format!(
        "{AGED_MARKER}{omitted} of {original_len} bytes to preserve context budget]\n"
    ));
    if let Some(loc) = locator
        && !head.contains(&loc)
        && !tail.contains(&loc)
    {
        aged.push_str(&loc);
        aged.push('\n');
    }
    aged.push_str(tail);
    *text = aged;
    true
}

/// Apply 20-round stepped aging to older tool results in `history` when estimated
/// tokens exceed [`AGING_TOKEN_THRESHOLD`] and at least [`AGING_STEP_ROUNDS`] new
/// tool rounds have accumulated since `last_aged_round`.
///
/// Updates `last_aged_round` and returns the number of pruned tool-result blocks.
pub(crate) fn age_tool_outputs(history: &mut [Message], last_aged_round: &mut usize) -> usize {
    let rounds = count_tool_rounds(history);
    if rounds < AGING_STEP_ROUNDS || rounds < last_aged_round.saturating_add(AGING_STEP_ROUNDS) {
        return 0;
    }
    if context::estimate(history) < AGING_TOKEN_THRESHOLD {
        return 0;
    }
    let cutoff_rounds = rounds.saturating_sub(AGING_KEEP_RAW_ROUNDS);
    let mut seen_rounds = 0usize;
    let mut pruned = 0usize;
    for msg in history.iter_mut() {
        let is_tool_msg = msg.role == Role::User
            && msg
                .blocks
                .iter()
                .any(|b| matches!(b, Block::ToolResult { .. }));
        if !is_tool_msg {
            continue;
        }
        seen_rounds += 1;
        if seen_rounds > cutoff_rounds {
            break;
        }
        for block in &mut msg.blocks {
            if let Block::ToolResult { content, .. } = block {
                for inner in content {
                    if let Block::Text { text } = inner
                        && age_text_in_place(text)
                    {
                        pruned += 1;
                    }
                }
            }
        }
    }
    *last_aged_round = rounds;
    pruned
}

/// Deterministic cumulative ledger of files read and modified during a session.
///
/// Rendered into every compaction summary (`<read-files>` / `<modified-files>`) so
/// the model retains exact file coverage across multiple compaction cycles.
#[derive(Debug, Default, Clone)]
pub(crate) struct FileTracker {
    read_files: BTreeSet<String>,
    modified_files: BTreeSet<String>,
}

impl FileTracker {
    pub(crate) fn record_read(&mut self, path: &str) {
        let trimmed = path.trim();
        if !trimmed.is_empty() && !trimmed.contains(['\n', '\r']) {
            self.read_files.insert(trimmed.to_owned());
        }
    }

    pub(crate) fn record_modified(&mut self, path: &str) {
        let trimmed = path.trim();
        if !trimmed.is_empty() && !trimmed.contains(['\n', '\r']) {
            self.modified_files.insert(trimmed.to_owned());
            self.read_files.insert(trimmed.to_owned());
        }
    }

    /// Observe a completed tool call and record any paths read or modified.
    pub(crate) fn observe_tool(&mut self, call: &ToolCall, is_error: bool) {
        if is_error {
            return;
        }
        let path_arg = call
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .or_else(|| call.arguments.get("file_path").and_then(Value::as_str));
        match call.name.as_str() {
            "read_file" => {
                if let Some(p) = path_arg {
                    self.record_read(p);
                }
            }
            "search" => {
                if let Some(p) = path_arg
                    && p != "."
                {
                    self.record_read(p);
                }
            }
            "write_file" | "edit_file" => {
                if let Some(p) = path_arg {
                    self.record_modified(p);
                }
            }
            "apply_patch" => {
                if let Some(p) = path_arg {
                    self.record_modified(p);
                }
                if let Some(patch) = call
                    .arguments
                    .get("patch")
                    .and_then(Value::as_str)
                    .or_else(|| call.arguments.get("diff").and_then(Value::as_str))
                {
                    for line in patch.lines() {
                        for prefix in [
                            "*** Add File: ",
                            "*** Update File: ",
                            "*** Delete File: ",
                            "+++ b/",
                        ] {
                            if let Some(rest) = line.strip_prefix(prefix) {
                                self.record_modified(rest);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Seed the tracker by scanning existing messages (e.g. hydrated history).
    pub(crate) fn scan_history(&mut self, history: &[Message]) {
        for msg in history {
            if msg.role != Role::Assistant {
                continue;
            }
            for block in &msg.blocks {
                if let Block::ToolCall(call) = block {
                    self.observe_tool(call, false);
                }
            }
        }
    }

    /// Render deterministic XML blocks appended verbatim to compacted summaries.
    pub(crate) fn render_tags(&self) -> String {
        let mut out = String::new();
        if !self.read_files.is_empty() {
            out.push_str("\n<read-files>\n");
            for path in self.read_files.iter().take(MAX_TRACKED_PATHS_RENDERED) {
                out.push_str(path);
                out.push('\n');
            }
            if self.read_files.len() > MAX_TRACKED_PATHS_RENDERED {
                out.push_str(&format!(
                    "... ({} more read paths omitted)\n",
                    self.read_files.len() - MAX_TRACKED_PATHS_RENDERED
                ));
            }
            out.push_str("</read-files>");
        }
        if !self.modified_files.is_empty() {
            out.push_str("\n<modified-files>\n");
            for path in self.modified_files.iter().take(MAX_TRACKED_PATHS_RENDERED) {
                out.push_str(path);
                out.push('\n');
            }
            if self.modified_files.len() > MAX_TRACKED_PATHS_RENDERED {
                out.push_str(&format!(
                    "... ({} more modified paths omitted)\n",
                    self.modified_files.len() - MAX_TRACKED_PATHS_RENDERED
                ));
            }
            out.push_str("</modified-files>");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_tool_round(idx: usize, payload_bytes: usize) -> (Message, Message) {
        let call = ToolCall {
            id: format!("c{idx}"),
            name: "read_file".into(),
            arguments: json!({"path": format!("src/file_{idx}.rs")}),
            signature: None,
            invalid_arguments: false,
        };
        let mut text = format!(
            "[full output saved to .octos/spill/tool-{idx}.log]\nHEAD_{idx}\n{}\nTAIL_{idx}",
            "x".repeat(payload_bytes)
        );
        if payload_bytes == 0 {
            text = format!("small_{idx}");
        }
        (
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall(call)],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: format!("c{idx}"),
                    name: "read_file".into(),
                    content: vec![Block::Text { text }],
                    is_error: false,
                }],
            },
        )
    }

    #[test]
    fn stepped_aging_fires_only_on_20_round_steps_and_preserves_newest_12_and_locators() {
        let mut history = vec![Message::text(Role::User, "audit repo")];
        let mut last_aged = 0usize;
        // 19 rounds -> does not fire yet even if > 64K tokens.
        for i in 0..19 {
            let (a, u) = make_tool_round(i, 12_000);
            history.push(a);
            history.push(u);
        }
        assert_eq!(age_tool_outputs(&mut history, &mut last_aged), 0);
        assert_eq!(last_aged, 0);

        // 20th round -> fires, pruning rounds 0..8 while keeping 8..20 raw.
        let (a, u) = make_tool_round(19, 12_000);
        history.push(a);
        history.push(u);
        let pruned = age_tool_outputs(&mut history, &mut last_aged);
        assert_eq!(pruned, 8);
        assert_eq!(last_aged, 20);

        // First tool result was pruned and preserved its spill locator + head + tail.
        let Block::ToolResult { content, .. } = &history[2].blocks[0] else {
            panic!()
        };
        let Block::Text { text } = &content[0] else {
            panic!()
        };
        assert!(text.contains(AGED_MARKER));
        assert!(text.contains(".octos/spill/tool-0.log"));
        assert!(text.contains("HEAD_0"));
        assert!(text.contains("TAIL_0"));

        // 12th from end (round 8, index 1 + 8*2 + 1 = 18) stays completely raw.
        let Block::ToolResult { content, .. } = &history[18].blocks[0] else {
            panic!()
        };
        let Block::Text { text } = &content[0] else {
            panic!()
        };
        assert!(!text.contains(AGED_MARKER));

        // Round 21..39 must NOT trigger aging (preserves prefix stability).
        let (a, u) = make_tool_round(20, 12_000);
        history.push(a);
        history.push(u);
        assert_eq!(age_tool_outputs(&mut history, &mut last_aged), 0);
    }

    #[test]
    fn file_tracker_renders_deterministic_read_and_modified_tags() {
        let mut tracker = FileTracker::default();
        tracker.record_read("src/b.rs");
        tracker.record_read("src/a.rs");
        tracker.record_modified("src/c.rs");
        tracker.observe_tool(
            &ToolCall {
                id: "p1".into(),
                name: "apply_patch".into(),
                arguments: json!({"patch": "*** Begin Patch\n*** Update File: src/d.rs\n*** End Patch"}),
                signature: None,
                invalid_arguments: false,
            },
            false,
        );
        let rendered = tracker.render_tags();
        assert!(
            rendered
                .contains("<read-files>\nsrc/a.rs\nsrc/b.rs\nsrc/c.rs\nsrc/d.rs\n</read-files>")
        );
        assert!(rendered.contains("<modified-files>\nsrc/c.rs\nsrc/d.rs\n</modified-files>"));
    }
}
