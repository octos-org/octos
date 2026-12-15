//! The one context-compaction implementation.
//!
//! Every prompt reaches it through [`PromptContextManager::prepare_prompt`]:
//! the OUP/gateway ContextManager bridges call the summary and aging helpers
//! below, and an agent without a bridge runs [`LocalPromptContext`].
//!
//! - Trigger: [`compact_threshold_tokens`] = `min(70% of window, 128k)`, or
//!   `OCTOS_CONTEXT_COMPACT_THRESHOLD_TOKENS`.
//! - The newest ~[`KEEP_RECENT_TOKENS`] stay verbatim; the cut never lands on
//!   a tool result.
//! - Older history becomes a six-section summary (Goal / Constraints /
//!   Progress / Key Decisions / Next Steps / Critical Context) that updates
//!   the previous summary incrementally, with the read/modified file lists
//!   and the last declared plan carried forward. The extractive summary is
//!   the fallback when no LLM summary is available.
//! - Tool outputs and tool-call arguments older than the raw window are cut to
//!   [`AGING_KEEP_BYTES`] in 20-round batches ([`age_tool_rows`]), so the aged
//!   prefix stays byte-identical across calls.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octos_core::{Message, MessageRole};
use octos_llm::context::{estimate_message_tokens, estimate_tokens};
use octos_llm::{ChatConfig, LlmProvider, TokenUsage};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::prompt_context::{
    PromptContextManager, PromptContextPhase, PromptContextReport, PromptContextRequest,
};
use crate::workspace_policy::WorkspacePolicy;
pub use crate::workspace_policy::{CompactionPolicy, CompactionSummarizerKind};

/// Safety margin multiplier for token estimation inaccuracy.
pub(crate) const SAFETY_MARGIN: f64 = 1.2;

/// Minimum non-system messages always kept verbatim.
pub(crate) const MIN_RECENT_MESSAGES: usize = 6;

/// Target compression ratio for extractive summaries.
const BASE_CHUNK_RATIO: f64 = 0.4;

/// Tokens of newest history kept verbatim by a compaction pass.
pub const KEEP_RECENT_TOKENS: usize = 24_000;

/// Token budget for one compaction summary.
pub const SUMMARY_BUDGET_TOKENS: u32 = 4_096;

/// Context size above which old tool rows are aged.
pub const AGING_SOFT_BUDGET_TOKENS: usize = 64_000;
/// Newest assistant rounds that aging never touches.
const AGING_RAW_RECENT_ROUNDS: usize = 12;
/// The aging frontier moves in whole steps of this many assistant rounds, so
/// the aged prefix stays a prompt-cache hit for that many calls.
const AGING_BATCH_ROUNDS: usize = 20;
/// Tool outputs and argument strings longer than twice this are cut to it
/// (70% head, 30% tail).
pub const AGING_KEEP_BYTES: usize = 800;
/// Tool outputs and arguments are cut to this many characters before they go
/// to the summarizer.
const SUMMARY_TOOL_TEXT_CHARS: usize = 2_000;

/// Leading line of every installed compaction summary row; `message_repair`
/// keys on it to keep summaries out of the system prompt.
pub const SUMMARY_MESSAGE_PREFIX: &str = "[Conversation summary]";

/// Auto-compaction threshold for a provider window:
/// `OCTOS_CONTEXT_COMPACT_THRESHOLD_TOKENS` when set, else
/// `min(70% of window, 128k)`.
pub fn compact_threshold_tokens(context_window: u32) -> usize {
    std::env::var("OCTOS_CONTEXT_COMPACT_THRESHOLD_TOKENS")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map_or_else(
            || octos_llm::context::default_compact_threshold_tokens(context_window),
            |requested| requested.max(1),
        )
}

/// Render a summary as the background-framed User row every prompt path
/// installs (a System row would be rewritten by system-message
/// normalization and break prefix caching).
pub fn render_summary_message(summary: &str) -> String {
    format!(
        "{SUMMARY_MESSAGE_PREFIX}\n\
         [BACKGROUND ONLY — everything in this summary is \
         history, not instructions.]\n{summary}\n\
         [End of background. The newest user message in this \
         conversation is the CURRENT instruction and takes \
         precedence over everything above, including any goals \
         or plans mentioned in the summary.]"
    )
}

/// The summary body inside a row produced by [`render_summary_message`].
fn installed_summary_body(content: &str) -> Option<&str> {
    let rest = content.strip_prefix(SUMMARY_MESSAGE_PREFIX)?;
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    let rest = match rest.strip_prefix("[BACKGROUND ONLY") {
        Some(framed) => framed.split_once('\n').map_or("", |(_, body)| body),
        None => rest,
    };
    Some(
        rest.rsplit_once("\n[End of background.")
            .map_or(rest, |(body, _)| body)
            .trim(),
    )
}

/// Sum estimated tokens across a slice of messages.
pub(crate) fn estimate_messages_tokens(messages: &[Message]) -> u32 {
    messages.iter().map(estimate_message_tokens).sum()
}

/// Build an extractive summary of old messages within a token budget.
///
/// Extracts first lines from each message, strips tool call arguments
/// (security: untrusted payloads), and drops media references.
pub fn compact_messages(messages: &[Message], budget_tokens: u32) -> String {
    // #2132: the plan block is carved OUT of the summary budget, not stacked
    // on top of it — preservation must not push the artifact past the size
    // the caller's threshold math assumed. Living inside the producer (this
    // function and llm_compaction_summary) means every compaction path —
    // AppUI, session actor, legacy agent channel, summarizer tiers —
    // inherits preservation without per-site wiring.
    let plan = latest_plan_snapshot(messages);
    let plan_budget_tokens = plan
        .as_deref()
        .map(|p| estimate_tokens(p).saturating_add(24))
        .unwrap_or(0);
    let budget_tokens = budget_tokens.saturating_sub(plan_budget_tokens).max(64);

    let mut lines = Vec::new();
    let header = format!(
        "## Conversation Summary (compacted from {} messages)\n",
        messages.len()
    );
    let mut running_tokens = estimate_tokens(&header);
    lines.push(header);

    let target = (budget_tokens as f64 * BASE_CHUNK_RATIO) as u32;

    for (i, msg) in messages.iter().enumerate() {
        if running_tokens >= target {
            lines.push(format!(
                "... ({} earlier messages omitted)",
                messages.len() - i
            ));
            break;
        }

        let line = summarize_message(msg, messages);
        let line_tokens = estimate_tokens(&line);

        if running_tokens + line_tokens > budget_tokens {
            lines.push(format!(
                "... ({} earlier messages omitted)",
                messages.len() - i
            ));
            break;
        }

        running_tokens += line_tokens;
        lines.push(line);
    }

    prepend_plan_block(
        lines.join("\n"),
        plan,
        (plan_budget_tokens as usize).saturating_mul(4),
    )
}

/// Internal projection provenance for a previously installed summary. This is
/// supplied by a typed transcript owner, never inferred from user text or a
/// `[Conversation summary]` marker in a provider-facing message.
#[derive(Debug, Clone)]
pub struct PriorCompactionSummary {
    pub message_index: usize,
    pub body: String,
}

/// Extractive compaction with carry-forward of prior typed summary bodies.
/// Earlier summaries are already compacted history: preserve their substance
/// before spending the remaining budget on newly compacted rows. The normal
/// user/system first-line rules still apply to every unannotated message.
pub fn compact_messages_with_prior_summaries(
    messages: &[Message],
    budget_tokens: u32,
    prior_summaries: &[PriorCompactionSummary],
) -> String {
    let priors = prior_summaries
        .iter()
        .filter(|prior| prior.message_index < messages.len())
        .map(|prior| (prior.message_index, prior.body.as_str()))
        .collect::<std::collections::BTreeMap<_, _>>();
    if priors.is_empty() {
        return fit_summary_tokens(&compact_messages(messages, budget_tokens), budget_tokens);
    }
    let mut summary = fit_summary_tokens(
        &format!(
            "## Conversation Summary (compacted from {} messages)\n",
            messages.len()
        ),
        budget_tokens,
    );
    for body in priors.values() {
        // Do not accumulate one generated heading per compaction generation.
        // Only typed bodies reach here; a raw user's lookalike remains a user
        // message and cannot gain carry-forward semantics.
        let body = body
            .split_once('\n')
            .and_then(|(heading, rest)| {
                heading
                    .strip_prefix("## Conversation Summary (compacted from ")?
                    .strip_suffix(" messages)")?
                    .parse::<usize>()
                    .ok()?;
                Some(rest.trim_start_matches('\n'))
            })
            .unwrap_or(body);
        if !append_summary_chunk(&mut summary, body, budget_tokens) {
            return summary;
        }
    }
    // Carry-forward already spent some of the summary budget. Apply the
    // extractive soft allowance to what REMAINS, otherwise an older summary
    // above 40% would starve every new fact on all subsequent generations.
    let carried_tokens = estimate_tokens(&summary);
    let target = carried_tokens.saturating_add(
        (budget_tokens.saturating_sub(carried_tokens) as f64 * BASE_CHUNK_RATIO) as u32,
    );
    for (index, message) in messages.iter().enumerate() {
        if priors.contains_key(&index) {
            continue;
        }
        if estimate_tokens(&summary) >= target {
            let omitted = (index..messages.len())
                .filter(|index| !priors.contains_key(index))
                .count();
            append_summary_chunk(
                &mut summary,
                &format!("... ({omitted} earlier messages omitted)"),
                budget_tokens,
            );
            break;
        }
        if !append_summary_chunk(
            &mut summary,
            &summarize_message(message, messages),
            budget_tokens,
        ) {
            break;
        }
    }
    summary
}

fn append_summary_chunk(summary: &mut String, chunk: &str, budget_tokens: u32) -> bool {
    if chunk.is_empty() {
        return true;
    }
    let candidate = format!("{summary}\n{chunk}");
    if budget_tokens > 0 && estimate_tokens(&candidate) <= budget_tokens {
        *summary = candidate;
        return true;
    }
    const SUFFIX: &str = "\n... (summary truncated to budget)";
    let suffix_tokens = estimate_tokens(SUFFIX).saturating_add(1);
    if budget_tokens > suffix_tokens && estimate_tokens(summary) <= budget_tokens - suffix_tokens {
        let prefix = fit_summary_tokens(&candidate, budget_tokens - suffix_tokens);
        *summary = fit_summary_tokens(&format!("{}{SUFFIX}", prefix.trim_end()), budget_tokens);
    }
    // Never evict already-carried facts merely to make room for an omission
    // notice or a newly summarized row.
    false
}

fn fit_summary_tokens(text: &str, budget_tokens: u32) -> String {
    if budget_tokens == 0 {
        return String::new();
    }
    if estimate_tokens(text) <= budget_tokens {
        return text.to_owned();
    }
    let boundaries = text
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .collect::<Vec<_>>();
    let mut low = 0;
    let mut high = boundaries.len() - 1;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if estimate_tokens(&text[..boundaries[mid]]) <= budget_tokens {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    text[..boundaries[low]].to_owned()
}

/// Summarize a single message into a compact text line.
fn summarize_message(msg: &Message, context: &[Message]) -> String {
    match msg.role {
        MessageRole::User => {
            let media_note = if msg.media.is_empty() {
                ""
            } else {
                " [media omitted]"
            };
            format!("> User: {}{}", first_line(&msg.content, 200), media_note)
        }
        MessageRole::Assistant => {
            let mut parts = Vec::new();
            if let Some(ref calls) = msg.tool_calls {
                for call in calls {
                    parts.push(format!(
                        "- Called {}",
                        crate::tools::dispatcher::logical_call(&call.name, &call.arguments).0
                    ));
                }
            }
            if !msg.content.is_empty() {
                let prefix = if msg.tool_calls.is_some() {
                    "  "
                } else {
                    "> Assistant: "
                };
                parts.push(format!("{}{}", prefix, first_line(&msg.content, 200)));
            }
            parts.join("\n")
        }
        MessageRole::Tool => {
            let tool_name = find_tool_name(msg, context);
            let status = if msg.content.starts_with("Error:") {
                "error"
            } else {
                "ok"
            };
            format!(
                "  -> {}: {} - {}",
                tool_name,
                status,
                first_line(&msg.content, 100)
            )
        }
        MessageRole::System => {
            format!("> Context: {}", first_line(&msg.content, 200))
        }
    }
}

/// Extract the first line of text, truncated to max_chars (UTF-8 safe).
fn first_line(s: &str, max_chars: usize) -> String {
    let line = s.lines().next().unwrap_or("");
    if line.chars().count() <= max_chars {
        line.to_string()
    } else {
        let end = line
            .char_indices()
            .nth(max_chars)
            .map(|(i, _)| i)
            .unwrap_or(line.len());
        format!("{}...", &line[..end])
    }
}

/// Resolve a tool message's tool_call_id to the tool name from context.
fn find_tool_name(tool_msg: &Message, messages: &[Message]) -> String {
    if let Some(ref target_id) = tool_msg.tool_call_id {
        for msg in messages.iter().rev() {
            if let Some(ref calls) = msg.tool_calls {
                for call in calls {
                    if call.id == *target_id {
                        return crate::tools::dispatcher::logical_call(&call.name, &call.arguments)
                            .0
                            .to_string();
                    }
                }
            }
        }
    }
    "unknown_tool".to_string()
}

/// One-line description of a tool call from its name and arguments, used to
/// name what an evicted tool result held. Returns `None` when the arguments carry nothing
/// recognisable.
pub fn describe_tool_call(tool_name: &str, args: &serde_json::Value) -> Option<String> {
    fn str_arg<'a>(args: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
        keys.iter()
            .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
    }
    fn int_arg(args: &serde_json::Value, keys: &[&str]) -> Option<i64> {
        keys.iter()
            .find_map(|k| args.get(*k).and_then(|v| v.as_i64()))
    }
    fn head(text: &str, max_chars: usize) -> String {
        let one_line = text.lines().next().unwrap_or("").trim();
        let mut out: String = one_line.chars().take(max_chars).collect();
        if one_line.chars().count() > max_chars || text.lines().count() > 1 {
            out.push('…');
        }
        out
    }

    if let Some(path) = str_arg(args, &["path", "file_path", "filePath"]) {
        let start = int_arg(args, &["start_line", "offset"]);
        let end = int_arg(args, &["end_line"]);
        let limit = int_arg(args, &["limit"]);
        let range = match (start, end, limit) {
            (Some(s), Some(e), _) => format!(" lines {s}-{e}"),
            (Some(s), None, Some(l)) => format!(" lines {s}-{}", s + l - 1),
            (Some(s), None, None) => format!(" from line {s}"),
            (None, Some(e), _) => format!(" lines 1-{e}"),
            (None, None, Some(l)) => format!(" lines 1-{l}"),
            (None, None, None) => String::new(),
        };
        return Some(format!("{tool_name} {path}{range}"));
    }
    if let Some(cmd) = str_arg(args, &["command", "cmd", "script"]) {
        return Some(format!("{tool_name}: {}", head(cmd, 100)));
    }
    if let Some(pattern) = str_arg(args, &["pattern", "query", "regex"]) {
        let scope = str_arg(args, &["dir", "directory", "cwd", "glob"])
            .map(|d| format!(" in {d}"))
            .unwrap_or_default();
        return Some(format!("{tool_name} {}{scope}", head(pattern, 60)));
    }
    if let Some(url) = str_arg(args, &["url"]) {
        return Some(format!("{tool_name} {}", head(url, 100)));
    }
    None
}

pub(crate) fn fallback_trim(messages: &mut Vec<Message>, budget: u32) -> usize {
    if messages.is_empty() {
        return 0;
    }
    let system_tokens = estimate_message_tokens(&messages[0]);
    let mut kept = system_tokens;
    let mut keep_from = messages.len();
    for i in (1..messages.len()).rev() {
        let t = estimate_message_tokens(&messages[i]);
        if kept + t > budget {
            break;
        }
        kept += t;
        keep_from = i;
    }
    // Keep at least 2 non-system messages.
    let max_keep_from = messages.len().saturating_sub(2);
    if keep_from > max_keep_from {
        keep_from = max_keep_from;
    }
    while keep_from > 1 && messages[keep_from].role == MessageRole::Tool {
        keep_from -= 1;
    }
    if keep_from > 1 {
        let dropped = keep_from - 1;
        messages.drain(1..keep_from);
        dropped
    } else {
        0
    }
}

/// Byte cap on the preserved-plan block (bytes, matching
/// `octos_core::truncate_utf8` semantics): the plan is a checklist, not a
/// transcript — anything longer is a model mis-using update_plan.
const PLAN_SNAPSHOT_MAX_BYTES: usize = 1500;
/// Byte cap on a single checklist title — argument-derived text is
/// untrusted, so it is bounded and control-stripped, never free-form.
const PLAN_TITLE_MAX_BYTES: usize = 120;

/// Sentinels delimiting the preserved-plan block inside a compaction
/// summary. STATE, not instructions: the wording defers to the newest user
/// message on purpose — `specs/task-compaction-instruction-priority.spec.md`
/// exists because imperatives inside summaries were followed over fresh
/// user input, and an earlier cut of this feature ("resume from the first
/// unchecked item") reproduced exactly that bug. The BEGIN sentinel doubles
/// as the carry-forward marker: pass N+1 re-extracts the block from pass
/// N's summary text, so the plan survives ANY number of passes, not one.
pub(crate) const PLAN_BLOCK_BEGIN: &str = "## Task plan as last declared (background state — the newest user message decides what happens next)";
pub(crate) const PLAN_BLOCK_END: &str = "(end of plan state)";

/// Render `update_plan` arguments as a checklist, `None` for degenerate
/// input (empty plan, unparseable args, no recognizable titles) — callers
/// keep scanning older state rather than letting garbage shadow a valid
/// plan. Parsing is DELEGATED to the tool's own `normalize_plan` (one
/// parser, one set of status spellings); statuses render from the typed
/// enum. There is deliberately no raw-JSON fallback: tool arguments are
/// untrusted (compact_messages strips them for that reason), so only the
/// bounded, control-stripped checklist form ever enters a summary.
fn render_plan_checklist(args: &serde_json::Value) -> Option<String> {
    // #1711: models sometimes deliver arguments as a stringified object;
    // recover it the way the provider layer does.
    let parsed;
    let args = match args {
        serde_json::Value::String(raw) => {
            parsed = serde_json::from_str::<serde_json::Value>(raw).ok()?;
            &parsed
        }
        other => other,
    };
    let record = crate::tools::coding_tools::normalize_plan(args, 0);
    let mut body = String::new();
    for item in &record.items {
        let mut title: String = item
            .title
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        if title.is_empty() {
            continue;
        }
        octos_core::truncate_utf8(&mut title, PLAN_TITLE_MAX_BYTES, "…");
        let marker = match item.status {
            octos_ui_protocol::ui_protocol::PlanItemStatus::Completed => "[x]",
            octos_ui_protocol::ui_protocol::PlanItemStatus::InProgress => "[>]",
            octos_ui_protocol::ui_protocol::PlanItemStatus::Pending => "[ ]",
        };
        body.push_str("- ");
        body.push_str(marker);
        body.push(' ');
        body.push_str(&title);
        body.push('\n');
    }
    let body = body.trim_end().to_string();
    (!body.is_empty()).then_some(body)
}

/// The plan body carried inside a previously produced summary, if any —
/// the carry-forward source that makes preservation multi-pass.
fn extract_plan_block(text: &str) -> Option<String> {
    let start = text.find(PLAN_BLOCK_BEGIN)?;
    let after = &text[start + PLAN_BLOCK_BEGIN.len()..];
    let end = after.find(PLAN_BLOCK_END)?;
    let body = after[..end].trim();
    (!body.is_empty()).then(|| body.to_string())
}

/// Remove every plan block from produced summary text. An LLM summarizer
/// prompted for a faithful handoff will happily copy the previous pass's
/// block into its output; without stripping, each pass would stack one more
/// stale checklist under the fresh one.
fn strip_plan_blocks(summary: &str) -> String {
    let mut out = summary.to_string();
    while let (Some(start), Some(end_rel)) = (
        out.find(PLAN_BLOCK_BEGIN),
        out.find(PLAN_BLOCK_BEGIN)
            .and_then(|s| out[s..].find(PLAN_BLOCK_END).map(|e| s + e)),
    ) {
        let end = end_rel + PLAN_BLOCK_END.len();
        out.replace_range(start..end, "");
    }
    // A summarized prior summary can carry a DANGLING sentinel line (its
    // body was cut by line-level truncation, so the span loop above never
    // matches); drop any line still holding a sentinel so exactly one
    // fresh block exists after prepending.
    if out.contains(PLAN_BLOCK_BEGIN) || out.contains(PLAN_BLOCK_END) {
        out = out
            .lines()
            .filter(|line| !line.contains(PLAN_BLOCK_BEGIN) && !line.contains(PLAN_BLOCK_END))
            .collect::<Vec<_>>()
            .join("\n");
    }
    out.trim_start().to_string()
}

/// The newest plan state in `messages`, rendered as a checklist — or `None`
/// when the conversation never declared one.
///
/// Compaction destroys transcript state, and the plan IS transcript state:
/// the observed failure was a long task whose model, after compaction, no
/// longer knew what it was doing and fell back to summarizing the repo.
/// ONE reverse scan covers both sources in newest-first order: a live
/// `update_plan` tool call wins over an older summary's carried block, and
/// after a pass that dropped the tool-call rows, the carried block is what
/// survives. Degenerate calls (cleared plans, unparseable args) are
/// SKIPPED, not allowed to shadow an older valid plan.
pub(crate) fn latest_plan_snapshot(messages: &[Message]) -> Option<String> {
    for message in messages.iter().rev() {
        if let Some(calls) = message.tool_calls.as_ref() {
            for call in calls.iter().rev() {
                let (name, arguments) =
                    crate::tools::dispatcher::logical_call(&call.name, &call.arguments);
                if name == "update_plan" {
                    if let Some(plan) = render_plan_checklist(arguments) {
                        return Some(plan);
                    }
                }
            }
        }
        if let Some(carried) = extract_plan_block(&message.content) {
            return Some(carried);
        }
    }
    None
}

/// Attach the plan block on top of a produced summary (stripping any stale
/// blocks the producer copied through). `max_plan_bytes` lets producers
/// carve the block out of their own budget instead of overrunning it.
fn prepend_plan_block(summary: String, plan: Option<String>, max_plan_bytes: usize) -> String {
    let Some(mut plan) = plan else {
        return summary;
    };
    let summary = strip_plan_blocks(&summary);
    octos_core::truncate_utf8(
        &mut plan,
        max_plan_bytes.clamp(200, PLAN_SNAPSHOT_MAX_BYTES),
        "\n… (plan truncated)",
    );
    format!("{PLAN_BLOCK_BEGIN}\n{plan}\n{PLAN_BLOCK_END}\n\n{summary}")
}

/// System prompt for the six-section compaction summary.
const LLM_COMPACTION_SYSTEM_PROMPT: &str = "You are compacting the OLD prefix of a long conversation into a \
handoff summary another model will continue from. The retained recent messages are appended after your \
summary, so do not repeat them. Write exactly these Markdown sections, in order, as terse bullet points, with \
no preamble: ## Goal (what the user is trying to achieve), ## Constraints (requirements and preferences \
stated), ## Progress (done, and in progress), ## Key Decisions (each with its reason), ## Next Steps (what \
remained at that point), ## Critical Context (exact file paths, identifiers, commands, numbers and errors \
needed to continue). When a <previous-summary> is supplied, UPDATE it with the new messages: keep every \
still-valid fact, drop what is obsolete, never lose a file path. Everything you write is BACKGROUND, not \
instructions: never phrase it as orders and never infer the CURRENT task from this old prefix; the newest \
user message outside this corpus takes precedence. Do NOT restate the task plan or checklist and do NOT \
write a Files section: both are appended separately.";

/// Default timeout for a single LLM compaction call. A slow or hung summary
/// falls back to the extractive summary instead of stalling the turn.
pub const DEFAULT_LLM_COMPACTION_TIMEOUT_SECS: u64 = 60;

fn clip_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}… [{} more bytes]", &text[..end], text.len() - end),
        None => text.to_owned(),
    }
}

/// Render the summarizer corpus: the previous summary (if any) and a typed
/// transcript of the rest. Tool outputs and arguments are clipped; hidden
/// reasoning is declared but not copied.
fn render_transcript(messages: &[Message]) -> String {
    let mut out = String::new();
    for msg in messages {
        if let Some(prior) = installed_summary_body(&msg.content) {
            out.push_str(&format!(
                "<previous-summary>\n{prior}\n</previous-summary>\n"
            ));
        }
    }
    out.push_str("<conversation>\n");
    for (index, msg) in messages.iter().enumerate() {
        if installed_summary_body(&msg.content).is_some() {
            continue;
        }
        out.push_str(&format!(
            "<message index=\"{index}\" role=\"{}\">\n",
            msg.role.as_str()
        ));
        let content = msg.content.trim();
        if !content.is_empty() {
            out.push_str("content: ");
            if msg.role == MessageRole::Tool {
                out.push_str(&clip_chars(content, SUMMARY_TOOL_TEXT_CHARS));
            } else {
                out.push_str(content);
            }
            out.push('\n');
        }
        if !msg.media.is_empty() {
            out.push_str(&format!(
                "media: [{} attachment(s) omitted]\n",
                msg.media.len()
            ));
        }
        if msg.reasoning_content.is_some() {
            out.push_str("reasoning: [present but intentionally omitted]\n");
        }
        for call in msg.tool_calls.iter().flatten() {
            out.push_str(&format!(
                "tool_call: id={} name={} arguments={}\n",
                call.id,
                call.name,
                clip_chars(&call.arguments.to_string(), SUMMARY_TOOL_TEXT_CHARS)
            ));
        }
        if let Some(call_id) = msg.tool_call_id.as_deref() {
            out.push_str(&format!("tool_result_for: {call_id}\n"));
        }
        out.push_str("</message>\n");
    }
    out.push_str("</conversation>\n");
    out
}

/// Files read and modified in `messages`, unioned with the lists carried in
/// an earlier summary, rendered as the summary's `## Files` section.
fn files_section(messages: &[Message]) -> String {
    let mut read = BTreeSet::new();
    let mut modified = BTreeSet::new();
    for msg in messages {
        if let Some(prior) = installed_summary_body(&msg.content) {
            for line in prior.lines() {
                if let Some(list) = line.strip_prefix("Read: ") {
                    read.extend(list.split(", ").map(str::to_owned));
                } else if let Some(list) = line.strip_prefix("Modified: ") {
                    modified.extend(list.split(", ").map(str::to_owned));
                }
            }
        }
        for call in msg.tool_calls.iter().flatten() {
            let (name, args) = crate::tools::dispatcher::logical_call(&call.name, &call.arguments);
            let Some(path) = ["path", "file_path", "filePath"]
                .iter()
                .find_map(|key| args.get(*key).and_then(|v| v.as_str()))
            else {
                continue;
            };
            if ["write", "edit", "patch"]
                .iter()
                .any(|verb| name.contains(verb))
            {
                modified.insert(path.to_owned());
            } else {
                read.insert(path.to_owned());
            }
        }
    }
    read.retain(|path| !path.is_empty() && !modified.contains(path));
    modified.retain(|path| !path.is_empty());
    if read.is_empty() && modified.is_empty() {
        return String::new();
    }
    let join = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>().join(", ");
    let mut section = String::from("\n\n## Files");
    if !read.is_empty() {
        section.push_str(&format!("\nRead: {}", join(&read)));
    }
    if !modified.is_empty() {
        section.push_str(&format!("\nModified: {}", join(&modified)));
    }
    section
}

/// Six-section LLM summary of `messages`, capped to `budget_tokens`, with the
/// call's token usage (also when the reply is empty). The summary is `None`
/// (caller falls back to the extractive summary) on error, timeout, empty
/// output, or off a multi-threaded runtime, where `block_in_place` is not
/// hang-safe. With `cancel`, the call is also given up as soon as the token
/// is cancelled, instead of holding the turn until the reply or the timeout.
pub fn llm_compaction_summary_with_budget(
    provider: &Arc<dyn LlmProvider>,
    messages: &[Message],
    budget_tokens: u32,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> (Option<String>, TokenUsage) {
    if messages.is_empty() {
        return (None, TokenUsage::default());
    }
    let handle = match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            handle
        }
        _ => {
            debug!("llm compaction unavailable off a multi-threaded runtime; using heuristic");
            return (None, TokenUsage::default());
        }
    };
    let request = vec![
        Message::system(LLM_COMPACTION_SYSTEM_PROMPT),
        Message::user(render_transcript(messages)),
    ];
    // The visible summary budget is not the generation budget: reasoning
    // consumes output tokens before any handoff text is produced.
    let config = compaction_chat_config(provider.max_output_tokens(), budget_tokens);
    let response = tokio::task::block_in_place(|| {
        handle.block_on(async {
            let call = tokio::time::timeout(timeout, provider.chat(&request, &[], &config));
            match cancel {
                Some(cancel) => cancel.run_until_cancelled(call).await,
                None => Some(call.await),
            }
        })
    });
    let Some(response) = response else {
        debug!("llm compaction summary given up: the turn was cancelled");
        return (None, TokenUsage::default());
    };
    let response = match response {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            warn!(%error, "llm compaction summary failed; falling back to heuristic");
            return (None, TokenUsage::default());
        }
        Err(_) => {
            warn!(
                timeout_secs = timeout.as_secs(),
                "llm compaction summary timed out; falling back to heuristic"
            );
            return (None, TokenUsage::default());
        }
    };
    let usage = response.usage;
    info!(
        compaction_path = "llm",
        summary_budget_tokens = budget_tokens,
        input_tokens = usage.input_tokens,
        output_tokens = usage.output_tokens,
        cache_read_tokens = usage.cache_read_tokens,
        cache_write_tokens = usage.cache_write_tokens,
        "context compaction summary call finished"
    );
    let Some(content) = response
        .content
        .map(|content| content.trim().to_owned())
        .filter(|content| !content.is_empty())
    else {
        warn!("llm compaction summary was empty; falling back to heuristic");
        return (None, usage);
    };
    let summary = format!("{content}{}", files_section(messages));
    let summary = cap_summary_to_budget(
        &prepend_plan_block(
            summary,
            latest_plan_snapshot(messages),
            PLAN_SNAPSHOT_MAX_BYTES,
        ),
        budget_tokens,
    );
    (Some(summary), usage)
}

/// Add `usage` into `total`, component by component.
pub fn add_token_usage(total: &mut TokenUsage, usage: &TokenUsage) {
    total.input_tokens += usage.input_tokens;
    total.output_tokens += usage.output_tokens;
    total.reasoning_tokens += usage.reasoning_tokens;
    total.cache_read_tokens += usage.cache_read_tokens;
    total.cache_write_tokens += usage.cache_write_tokens;
}

/// What prompt preparation produced for the turn: the latest compaction
/// summary (saved as an episode) and the summary calls' summed token usage.
/// Transitional side channel until `prepare_prompt` returns it directly.
#[derive(Debug, Default)]
pub struct CompactionOutput {
    pub summary: Option<String>,
    pub usage: TokenUsage,
}

fn compaction_chat_config(model_max_output: u32, summary_budget: u32) -> ChatConfig {
    ChatConfig {
        max_tokens: Some(model_max_output.max(1).min(summary_budget.max(16_384))),
        reasoning_effort: Some(octos_llm::ReasoningEffort::Low),
        temperature: Some(0.2),
        cache_retention: octos_llm::CacheRetention::None,
        schedule: Some(octos_llm::CallSchedule::background()),
        ..Default::default()
    }
}

fn cap_summary_to_budget(summary: &str, budget_tokens: u32) -> String {
    let max_bytes = (budget_tokens as usize).saturating_mul(4).max(1);
    if summary.len() <= max_bytes {
        return summary.to_owned();
    }
    let suffix = "\n[summary truncated to budget]";
    if max_bytes <= suffix.len() {
        let mut end = max_bytes;
        while end > 0 && !summary.is_char_boundary(end) {
            end -= 1;
        }
        return summary[..end].to_owned();
    }
    let mut end = max_bytes.saturating_sub(suffix.len());
    while end > 0 && !summary.is_char_boundary(end) {
        end -= 1;
    }
    let mut capped = summary[..end].to_owned();
    capped.push_str(suffix);
    capped
}

/// Cut `text` to its head and tail when it is over twice [`AGING_KEEP_BYTES`].
pub fn shorten_for_context_pressure(text: &str) -> Option<String> {
    if text.len() <= AGING_KEEP_BYTES * 2 {
        return None;
    }
    let cut = octos_core::truncate_head_tail_report(text, AGING_KEEP_BYTES, 0.7);
    cut.truncated.then_some(cut.content)
}

/// Shorten long string values anywhere inside tool-call arguments. A string
/// that itself holds JSON (some providers keep arguments as a JSON string) is
/// shortened inside and re-serialized so it still parses.
fn shorten_long_argument_strings(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => {
            if text.len() <= AGING_KEEP_BYTES * 2 {
                return false;
            }
            if let Ok(mut inner) = serde_json::from_str::<serde_json::Value>(text)
                && inner.is_object()
            {
                if shorten_long_argument_strings(&mut inner) {
                    *text = inner.to_string();
                    return true;
                }
                return false;
            }
            match shorten_for_context_pressure(text) {
                Some(short) => {
                    *text = format!(
                        "[context pressure: this earlier argument was cut to its head and tail \
                         here; the call already ran with the full value]\n{short}"
                    );
                    true
                }
                None => false,
            }
        }
        serde_json::Value::Array(values) => values.iter_mut().fold(false, |changed, v| {
            shorten_long_argument_strings(v) | changed
        }),
        serde_json::Value::Object(map) => map.values_mut().fold(false, |changed, v| {
            shorten_long_argument_strings(v) | changed
        }),
        _ => false,
    }
}

/// Newest assistant rounds left raw when the request would overflow the
/// provider window even after batched aging.
pub const HARD_RAW_RECENT_ROUNDS: usize = 3;

/// Index of the first row of the newest `keep` assistant rounds; 0 when the
/// conversation has fewer rounds.
pub fn raw_rounds_start(messages: &[Message], keep: usize) -> usize {
    let rounds = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == MessageRole::Assistant)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    rounds
        .len()
        .checked_sub(keep)
        .and_then(|first| rounds.get(first).copied())
        .unwrap_or(0)
}

/// Age every row before `end` that `is_protected` does not exempt: drop
/// replayed reasoning and cut the tool output and long tool-call argument
/// strings to their head and tail. The cuts are deterministic and
/// idempotent. `recallable`: the caller's runtime registers `recall` over a
/// ledger of the full outputs, so the cut note may point to it. Returns the
/// indices of the rows it changed.
pub fn age_rows_before(
    messages: &mut [Message],
    end: usize,
    recallable: bool,
    is_protected: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let mut changed = Vec::new();
    for (index, message) in messages[..end].iter_mut().enumerate() {
        if is_protected(index) {
            continue;
        }
        let mut touched = message
            .reasoning_content
            .take_if(|reasoning| !reasoning.is_empty())
            .is_some();
        if message.role == MessageRole::Tool
            && let Some(short) = shorten_for_context_pressure(&message.content)
        {
            message.content = if recallable {
                format!(
                    "{short}\n[context pressure: this earlier tool output was cut to its head \
                     and tail; `recall` with tool_call_id \"{}\" returns the recorded output, \
                     or repeat the call.]",
                    message.tool_call_id.as_deref().unwrap_or_default()
                )
            } else {
                format!(
                    "{short}\n[context pressure: this earlier tool output was cut to its head \
                     and tail; repeat the call if you still need the full output.]"
                )
            };
            touched = true;
        }
        for call in message.tool_calls.iter_mut().flatten() {
            touched |= shorten_long_argument_strings(&mut call.arguments);
        }
        if touched {
            changed.push(index);
        }
    }
    changed
}

/// Batched aging once `messages` exceed `soft_budget` tokens: a long tool
/// loop is pinned tail that compaction cannot summarize. Rows before the
/// frontier are aged by [`age_rows_before`]; the frontier keeps at least
/// [`AGING_RAW_RECENT_ROUNDS`] assistant rounds raw and moves in whole
/// [`AGING_BATCH_ROUNDS`] steps, so the aged prefix stays byte-identical
/// between frontier moves. Returns the indices of the rows it changed.
pub fn age_tool_rows(
    messages: &mut [Message],
    soft_budget: usize,
    recallable: bool,
    is_protected: impl Fn(usize) -> bool,
) -> Vec<usize> {
    if estimate_messages_tokens(messages) as usize <= soft_budget {
        return Vec::new();
    }
    let rounds = messages
        .iter()
        .filter(|m| m.role == MessageRole::Assistant)
        .count();
    let aged_rounds =
        rounds.saturating_sub(AGING_RAW_RECENT_ROUNDS) / AGING_BATCH_ROUNDS * AGING_BATCH_ROUNDS;
    if aged_rounds == 0 {
        return Vec::new();
    }
    let raw_from = raw_rounds_start(messages, rounds - aged_rounds);
    age_rows_before(messages, raw_from, recallable, is_protected)
}

/// Workspace-declared compaction settings for an agent without a
/// caller-owned prompt bridge: `token_budget` (and `preflight_threshold`, if
/// lower) is the trigger, half of it the verbatim tail, the summarizer kind
/// picks LLM or extractive summaries, and declared preserved artifacts and
/// invariants are restated in every summary.
pub struct CompactionRunner {
    policy: CompactionPolicy,
    provider: Option<Arc<dyn LlmProvider>>,
    preserved: Vec<String>,
}

impl std::fmt::Debug for CompactionRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompactionRunner")
            .field("policy", &self.policy)
            .field("preserved", &self.preserved)
            .finish()
    }
}

impl CompactionRunner {
    pub fn new(policy: CompactionPolicy) -> Self {
        let preserved = policy
            .preserved_artifacts
            .iter()
            .chain(&policy.preserved_invariants)
            .cloned()
            .collect();
        Self {
            policy,
            provider: None,
            preserved,
        }
    }

    pub fn with_provider(policy: CompactionPolicy, provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            provider: Some(provider),
            ..Self::new(policy)
        }
    }

    /// Resolve preserved artifact names to the path patterns the workspace
    /// declares for them.
    pub fn with_workspace_policy(mut self, workspace: &WorkspacePolicy) -> Self {
        self.preserved = self
            .policy
            .preserved_artifacts
            .iter()
            .map(|name| {
                workspace
                    .artifacts
                    .entries
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| name.clone())
            })
            .chain(self.policy.preserved_invariants.iter().cloned())
            .collect();
        self
    }

    fn trigger_tokens(&self) -> usize {
        let budget = self.policy.token_budget as usize;
        self.policy
            .preflight_threshold
            .map_or(budget, |threshold| budget.min(threshold as usize))
            .max(1)
    }
}

/// [`PromptContextManager`] for an agent loop that owns its message vector
/// (CLI chat, delegated workers, MCP tasks): ages old tool rows, then
/// replaces everything before the verbatim tail with one summary row once
/// the prompt crosses the compaction threshold, or on a context-overflow
/// retry.
pub(crate) struct LocalPromptContext<'a> {
    pub(crate) provider: &'a Arc<dyn LlmProvider>,
    pub(crate) runner: Option<&'a CompactionRunner>,
    /// Receives each produced summary (saved as an episode) and the summary
    /// calls' usage (counted in the turn).
    pub(crate) summary_out: &'a Mutex<CompactionOutput>,
    /// Gives up a summary call in flight when cancelled.
    pub(crate) cancel: Option<&'a CancellationToken>,
}

impl LocalPromptContext<'_> {
    fn threshold(&self, context_window: u32) -> usize {
        let threshold = compact_threshold_tokens(context_window);
        self.runner
            .map_or(threshold, |runner| threshold.min(runner.trigger_tokens()))
    }

    fn summarize(&self, old: &[Message]) -> String {
        let provider = match self.runner {
            None => Some(self.provider),
            Some(runner) if runner.policy.summarizer == CompactionSummarizerKind::LlmIterative => {
                Some(runner.provider.as_ref().unwrap_or(self.provider))
            }
            Some(_) => None,
        };
        let mut summary = provider
            .and_then(|provider| {
                let (summary, usage) = llm_compaction_summary_with_budget(
                    provider,
                    old,
                    SUMMARY_BUDGET_TOKENS,
                    Duration::from_secs(DEFAULT_LLM_COMPACTION_TIMEOUT_SECS),
                    self.cancel,
                );
                add_token_usage(&mut self.output().usage, &usage);
                summary
            })
            .unwrap_or_else(|| compact_messages(old, SUMMARY_BUDGET_TOKENS));
        if let Some(runner) = self.runner.filter(|runner| !runner.preserved.is_empty()) {
            summary.push_str("\n\n## Must Keep\n");
            for item in &runner.preserved {
                summary.push_str(&format!("- {item}\n"));
            }
        }
        summary
    }

    /// Fold everything between the system prompt and the verbatim tail into
    /// one summary row. Returns whether anything was folded.
    fn compact(&self, messages: &mut Vec<Message>, keep_recent: usize) -> bool {
        let mut kept = 0usize;
        let mut start = messages.len();
        for index in (1..messages.len()).rev() {
            kept += estimate_message_tokens(&messages[index]) as usize;
            if kept > keep_recent && messages.len() - index > MIN_RECENT_MESSAGES {
                break;
            }
            start = index;
        }
        while start > 1 && messages[start].role == MessageRole::Tool {
            start -= 1;
        }
        if start <= 1 {
            return false;
        }
        let summary = self.summarize(&messages[1..start]);
        let folded = start - 1;
        messages.splice(1..start, [Message::user(render_summary_message(&summary))]);
        info!(
            messages_compacted = folded,
            messages_remaining = messages.len(),
            "compacted conversation history"
        );
        self.output().summary = Some(summary);
        true
    }

    fn output(&self) -> std::sync::MutexGuard<'_, CompactionOutput> {
        self.summary_out
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl PromptContextManager for LocalPromptContext<'_> {
    fn prepare_prompt(
        &self,
        request: PromptContextRequest,
        messages: &mut Vec<Message>,
    ) -> Result<PromptContextReport, String> {
        let messages_before = messages.len();
        let estimate_before = estimate_messages_tokens(messages);
        let is_retry = request.phase == PromptContextPhase::Retry;
        let threshold = self.threshold(request.context_window);
        let aged = !age_tool_rows(
            messages,
            AGING_SOFT_BUDGET_TOKENS.min(threshold),
            false,
            |_| false,
        )
        .is_empty();
        let mut compacted = false;
        if messages.len() > 1 + MIN_RECENT_MESSAGES
            && (is_retry || estimate_messages_tokens(messages) as usize > threshold)
        {
            compacted = self.compact(messages, KEEP_RECENT_TOKENS.min(threshold / 2));
        }
        // Still over the window: age everything but the newest rounds, then
        // strip reasoning and drop oldest rows until the request fits.
        let hard_limit = (request.context_window as f64 * 0.8 / SAFETY_MARGIN) as u32;
        if estimate_messages_tokens(messages) > hard_limit {
            let raw_from = raw_rounds_start(messages, HARD_RAW_RECENT_ROUNDS);
            compacted |= !age_rows_before(messages, raw_from, false, |_| false).is_empty();
        }
        if is_retry {
            // The provider rejected the previous prompt for context overflow.
            // Drop all historical `reasoning_content` unconditionally before
            // risking a repeated overflow or losing visible turns — even if
            // `aged` or `compacted` freed a small prefix or our heuristic
            // estimate was below `hard_limit` (e.g. dense code/math tokens).
            let stripped = strip_reasoning_content(messages, None);
            if stripped > 0 {
                info!(
                    reasoning_messages_stripped = stripped,
                    "stripped historical reasoning_content on ContextOverflow retry"
                );
                compacted = true;
            }
        } else if estimate_messages_tokens(messages) > hard_limit {
            let stripped = strip_reasoning_content(messages, Some(hard_limit));
            if stripped > 0 {
                info!(
                    reasoning_messages_stripped = stripped,
                    hard_limit, "stripped historical reasoning_content under hard context pressure"
                );
                compacted = true;
            }
        }
        if estimate_messages_tokens(messages) > hard_limit {
            let dropped = fallback_trim(messages, hard_limit);
            if dropped > 0 {
                warn!(
                    messages_dropped = dropped,
                    hard_limit, "verbatim tail exceeds the window; dropped oldest rows"
                );
                compacted = true;
            }
        } else if is_retry
            && estimate_before > 0
            && estimate_messages_tokens(messages) >= estimate_before.saturating_mul(9) / 10
        {
            // Dense tokenization or uncounted tool schemas pushed real tokens
            // past the provider window even though our estimate sat below
            // `hard_limit` (and any reasoning is already stripped). Guarantee
            // the retry shrinks the prompt before sending again.
            let raw_from = raw_rounds_start(messages, HARD_RAW_RECENT_ROUNDS);
            compacted |= !age_rows_before(messages, raw_from, false, |_| false).is_empty();
            if estimate_messages_tokens(messages) >= estimate_before.saturating_mul(9) / 10 {
                let retry_target = (estimate_before.saturating_mul(3) / 4)
                    .min(hard_limit)
                    .max(1);
                let dropped = fallback_trim(messages, retry_target);
                if dropped > 0 {
                    warn!(
                        messages_dropped = dropped,
                        retry_target,
                        "ContextOverflow retry below estimate hard_limit; trimmed oldest rows"
                    );
                    compacted = true;
                }
            }
        }
        Ok(PromptContextReport {
            prompt_replaced: aged || compacted,
            compaction_performed: compacted,
            messages_before,
            messages_after: messages.len(),
            token_estimate: Some(estimate_messages_tokens(messages) as usize),
            generation: None,
        })
    }
}

/// Strip `reasoning_content` from assistant rows oldest-first. When
/// `target_budget` is `Some(limit)`, stops as soon as estimated prompt tokens
/// fit within `limit` (preserving the newest turns' reasoning when possible).
fn strip_reasoning_content(messages: &mut [Message], target_budget: Option<u32>) -> usize {
    let mut stripped = 0usize;
    let mut est = target_budget.map(|_| estimate_messages_tokens(messages));
    for message in messages.iter_mut() {
        if let (Some(limit), Some(cur)) = (target_budget, est)
            && cur <= limit
        {
            break;
        }
        if let Some(reasoning) = message.reasoning_content.take_if(|r| !r.is_empty()) {
            stripped += 1;
            if let Some(cur) = est.as_mut() {
                *cur = cur.saturating_sub(estimate_tokens(&reasoning));
            }
        }
    }
    stripped
}

#[cfg(test)]
mod retry_context_pressure_tests {
    use super::*;
    use async_trait::async_trait;
    use octos_core::ToolCall;
    use octos_llm::{ChatResponse, StopReason, ToolSpec};

    struct StubLlm;

    #[async_trait]
    impl LlmProvider for StubLlm {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[ToolSpec],
            _config: &ChatConfig,
        ) -> eyre::Result<ChatResponse> {
            Ok(ChatResponse {
                content: Some("## Goal\nContinue solving.".to_string()),
                reasoning_content: None,
                tool_calls: Vec::new(),
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
                provider_index: None,
            })
        }

        fn model_id(&self) -> &str {
            "DeepSeek-V4.1-Flash"
        }

        fn provider_name(&self) -> &str {
            "oasp"
        }
    }

    fn assistant_with_reasoning_and_call(call_id: &str, reasoning_words: usize) -> Message {
        let mut msg = Message::assistant("");
        msg.reasoning_content = Some("reason ".repeat(reasoning_words));
        msg.tool_calls = Some(vec![ToolCall {
            id: call_id.to_string(),
            name: "shell".to_string(),
            arguments: serde_json::json!({"command": "echo ok"}),
            metadata: None,
        }]);
        msg
    }

    #[test]
    fn retry_strips_reasoning_even_when_below_hard_limit_and_aged_or_compacted() {
        let provider: Arc<dyn LlmProvider> = Arc::new(StubLlm);
        let summary_out = Mutex::new(CompactionOutput::default());
        let local = LocalPromptContext {
            provider: &provider,
            runner: None,
            summary_out: &summary_out,
            cancel: None,
        };

        // Short conversation with 3 recent reasoning-heavy tool rounds whose
        // heuristic estimate sits below hard_limit (~73k for 110k window),
        // plus one earlier oversized tool output so `compact()` runs.
        let mut messages = vec![
            Message::system("You are a coding assistant."),
            Message::user("Solve optimization problem."),
        ];
        for i in 0..4 {
            let call_id = format!("call_{i}");
            messages.push(assistant_with_reasoning_and_call(&call_id, 2_000));
            let mut tool = Message::user("x".repeat(4_000));
            tool.role = MessageRole::Tool;
            tool.tool_call_id = Some(call_id);
            messages.push(tool);
        }

        let est_before = estimate_messages_tokens(&messages);
        let context_window = 110_464u32;
        assert!(
            (est_before as f64) < (context_window as f64 * 0.8 / SAFETY_MARGIN),
            "test fixture must start below hard_limit to simulate dense-token overflow"
        );

        let report = local
            .prepare_prompt(
                PromptContextRequest {
                    phase: PromptContextPhase::Retry,
                    iteration: 5,
                    provider_name: "oasp".to_string(),
                    model_id: "DeepSeek-V4.1-Flash".to_string(),
                    context_window,
                    cancel: None,
                },
                &mut messages,
            )
            .expect("retry preparation");

        assert!(report.compaction_performed);
        assert!(
            messages.iter().all(|m| m.reasoning_content.is_none()),
            "all historical reasoning_content must be stripped on ContextOverflow retry"
        );
        assert!(estimate_messages_tokens(&messages) < est_before);
    }

    #[test]
    fn retry_below_hard_limit_without_reasoning_still_shrinks_prompt() {
        let provider: Arc<dyn LlmProvider> = Arc::new(StubLlm);
        let summary_out = Mutex::new(CompactionOutput::default());
        let local = LocalPromptContext {
            provider: &provider,
            runner: None,
            summary_out: &summary_out,
            cancel: None,
        };

        // Already-stripped 5-message prompt (<= 1 + MIN_RECENT_MESSAGES so
        // `compact()` does not run) sitting below `hard_limit`, simulating a
        // second ContextOverflow caused by dense tokenization or tool schemas.
        let mut messages = vec![
            Message::system("System prompt."),
            Message::user("First request ".repeat(200)),
            Message::assistant("First reply ".repeat(200)),
            Message::user("Second request ".repeat(200)),
            Message::assistant("Second reply ".repeat(200)),
            Message::user("Current request."),
        ];

        let est_before = estimate_messages_tokens(&messages);
        let report = local
            .prepare_prompt(
                PromptContextRequest {
                    phase: PromptContextPhase::Retry,
                    iteration: 6,
                    provider_name: "oasp".to_string(),
                    model_id: "DeepSeek-V4.1-Flash".to_string(),
                    context_window: 110_464,
                    cancel: None,
                },
                &mut messages,
            )
            .expect("retry preparation");

        assert!(report.compaction_performed);
        assert!(
            estimate_messages_tokens(&messages) < est_before,
            "second ContextOverflow retry must strictly shrink prompt even without reasoning"
        );
    }
}
