//! Global workspace-safe tool output spill and deterministic unreachable-endpoint
//! error hints.
//!
//! Any non-`read_file` tool output exceeding [`SPILL_THRESHOLD_BYTES`] (~12.5K
//! tokens) is written safely inside `<workspace>/.octos/spill/` (checked for
//! confinement via [`Workspace::locate`], available in both CLI and `octos-server`
//! without requiring `unrestricted_host`) and replaced with a 50/50 head+tail
//! preview plus an inspectable relative path locator.

use std::{
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use octos_llm::Block;

use crate::workspace::Workspace;

/// Outputs larger than 50 KB (~12.5K tokens) spill to `<workspace>/.octos/spill/`.
pub(crate) const SPILL_THRESHOLD_BYTES: usize = 50_000;
/// Head preview retained in model context when spilling (~22 KB).
const HEAD_BYTES: usize = 22_000;
/// Tail preview retained in model context when spilling (~22 KB).
const TAIL_BYTES: usize = 22_000;
/// Maximum raw bytes persisted to a single tool spill file (8 MiB).
const MAX_TOOL_SPILL_BYTES: usize = 8 * 1024 * 1024;

static TOOL_SPILL_SEQ: AtomicU64 = AtomicU64::new(1);

fn sanitize_tool_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    if clean.is_empty() {
        "tool".into()
    } else {
        clean
    }
}

/// Spill oversized text from `tool_name` into `<workspace>/.octos/spill/` and
/// return a 50/50 head+tail preview with a workspace-relative locator.
///
/// Never spills `read_file` (which already paginates via `offset`/`limit`).
pub(crate) fn spill_text_if_oversized(
    workspace: &Workspace,
    tool_name: &str,
    text: String,
) -> String {
    if tool_name == "read_file" || text.len() <= SPILL_THRESHOLD_BYTES {
        return text;
    }
    let total_bytes = text.len();
    let seq = TOOL_SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
    let safe_tool = sanitize_tool_name(tool_name);
    let rel_path = format!(".octos/spill/{safe_tool}-{}-{seq}.log", std::process::id());
    let persisted = if let Ok(loc) = workspace.locate(Path::new(&rel_path), true) {
        let slice_end = text.floor_char_boundary(MAX_TOOL_SPILL_BYTES.min(text.len()));
        loc.write(&text.as_bytes()[..slice_end], true, true).is_ok()
    } else {
        false
    };

    let head_end = text.floor_char_boundary(HEAD_BYTES.min(text.len()));
    let tail_start = text.ceil_char_boundary(text.len().saturating_sub(TAIL_BYTES));
    if head_end >= tail_start {
        return text;
    }
    let omitted = tail_start.saturating_sub(head_end);
    let header = if persisted {
        format!(
            "[output truncated ({total_bytes} bytes, omitted {omitted} middle bytes); full output saved to {rel_path} — inspect with read_file/search]\n"
        )
    } else {
        format!(
            "[output truncated ({total_bytes} bytes, omitted {omitted} middle bytes; showing head and tail)]\n"
        )
    };
    let mut out = String::with_capacity(header.len() + HEAD_BYTES + TAIL_BYTES + 64);
    out.push_str(&header);
    out.push_str(&text[..head_end]);
    out.push_str("\n\n[... middle omitted ...]\n\n");
    out.push_str(&text[tail_start..]);
    out
}

/// Apply workspace-safe spill across all text blocks in an `octos_kernel::Output`.
pub(crate) fn apply_spill_to_output(
    workspace: &Workspace,
    tool_name: &str,
    mut output: octos_kernel::Output,
) -> octos_kernel::Output {
    if tool_name != "read_file" {
        for block in &mut output.content {
            if let Block::Text { text } = block
                && text.len() > SPILL_THRESHOLD_BYTES
            {
                let owned = std::mem::take(text);
                *text = spill_text_if_oversized(workspace, tool_name, owned);
            }
        }
    }
    if output.is_error {
        for block in &mut output.content {
            if let Block::Text { text } = block {
                append_unreachable_hint(text);
            }
        }
    }
    output
}

/// Deterministic classification for unreachable external/local endpoints so the
/// model immediately stops retrying dead network/sandbox targets.
pub(crate) fn classify_unreachable_reason(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if [
        "could not resolve host",
        "failed to lookup address information",
        "temporary failure in name resolution",
        "nodename nor servname provided",
        "getaddrinfo",
        "no such host",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return Some("dns_unreachable");
    }
    if [
        "connection refused",
        "network is unreachable",
        "no route to host",
        "econnrefused",
        "enetunreach",
        "ehostunreach",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return Some("endpoint_unreachable");
    }
    if [
        "operation not permitted",
        "sandbox denied",
        "network access is disabled",
        "offline mode",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return Some("sandbox_or_offline_blocked");
    }
    None
}

/// Append a concise deterministic unreachable hint if not already present.
pub(crate) fn append_unreachable_hint(text: &mut String) {
    if text.contains("[UNREACHABLE:") {
        return;
    }
    if let Some(reason) = classify_unreachable_reason(text) {
        text.push_str(&format!(
            "\n[UNREACHABLE: {reason} — do not retry this same network/host call; proceed locally or report the limitation]"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spills_large_non_read_file_output_inside_workspace_with_head_and_tail() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let big = format!("START_MARKER\n{}\nEND_MARKER", "a".repeat(80_000));

        let spilled = spill_text_if_oversized(&ws, "search", big.clone());
        assert!(spilled.contains("START_MARKER"));
        assert!(spilled.contains("END_MARKER"));
        assert!(spilled.contains(".octos/spill/search-"));
        assert!(spilled.len() < 46_000);

        // Extract relative path and verify read_file via confined Workspace reads full file.
        let rel = spilled
            .split("saved to ")
            .nth(1)
            .unwrap()
            .split(" — ")
            .next()
            .unwrap();
        let full = ws
            .locate_read(Path::new(rel), true)
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(full, big);

        // read_file is never spilled.
        let unchanged = spill_text_if_oversized(&ws, "read_file", big.clone());
        assert_eq!(unchanged.len(), big.len());
    }

    #[test]
    fn classifies_unreachable_errors_deterministically() {
        let mut msg = "curl: (6) Could not resolve host: registry.npmjs.org".to_string();
        append_unreachable_hint(&mut msg);
        assert!(msg.contains("[UNREACHABLE: dns_unreachable"));

        let mut refused = "dial tcp 127.0.0.1:9999: connect: connection refused".to_string();
        append_unreachable_hint(&mut refused);
        assert!(refused.contains("[UNREACHABLE: endpoint_unreachable"));
    }
}
