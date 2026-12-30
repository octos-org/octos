//! Read-only `notebook_retrieve` tool, fail-closed `StrictSources` grounding,
//! KV-cache-preserving static prompts, and multi-turn inline `[N]` citation tracking.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use octos_harness::{
    Agent, AgentConfig, Block, CancellationToken, McpManager, Output, ToolCall, ToolSpec, Tools,
};
use octos_llm::LlmProvider;
use octos_store::Store;
use octos_ui_protocol::{
    CitationRef, GroundingMode, MessageRecord, NotebookChunkHit, RpcError, SessionSummary,
    WorkMode, events,
};
use serde_json::{Value, json};

use crate::AppState;
use crate::backend::{TurnEvent, TurnRequest};
pub use crate::notebook_citations::extract_used_citations;
use crate::notebook_citations::{looks_like_source_refusal, sanitize_and_extract_citations};
use crate::rpc::map_store_err;

pub const NOTEBOOK_RETRIEVE_TOOL: &str = "notebook_retrieve";
const MAX_RETRIEVE_LIMIT: usize = 15;
const DEFAULT_RETRIEVE_LIMIT: usize = 6;
const MAX_QUOTE_CHARS: usize = 240;

const EMPTY_STRICT_SOURCES_REPLY: &str = "No notebook sources are currently selected. Add or select at least one source in the Sources panel to ask grounded questions in Sources-only mode.";

/// Shared citation table populated across history + `NotebookRetrieveTool` calls during a turn.
#[derive(Debug, Default)]
pub struct TurnCitations {
    by_index: HashMap<u32, CitationRef>,
    by_chunk: HashMap<String, u32>,
    next_index: u32,
    strict_with_sources: bool,
    retrieved_in_turn: bool,
}

impl TurnCitations {
    /// Reserve every previous index, but only re-use citations within the current selection.
    pub fn from_history(history: &[MessageRecord], notebook: &NotebookTurnConfig) -> Self {
        let mut by_index = HashMap::new();
        let mut by_chunk = HashMap::new();
        let mut max_idx = 0u32;
        for msg in history {
            for cite in &msg.citations {
                max_idx = max_idx.max(cite.index);
                if !notebook.source_ids.contains(&cite.source_id) {
                    continue;
                }
                by_index.entry(cite.index).or_insert_with(|| cite.clone());
                by_chunk.entry(cite.chunk_id.clone()).or_insert(cite.index);
            }
            for tc in &msg.tool_calls {
                if tc.name == NOTEBOOK_RETRIEVE_TOOL
                    && let Some(out) = tc.output.as_deref()
                {
                    for line in out.lines() {
                        if let Some(rest) = line.strip_prefix('[')
                            && let Some(end) = rest.find("] Source:")
                            && let Ok(num) = rest[..end].parse::<u32>()
                        {
                            max_idx = max_idx.max(num);
                        }
                    }
                }
            }
        }
        Self {
            by_index,
            by_chunk,
            next_index: max_idx + 1,
            strict_with_sources: notebook.grounding_mode == GroundingMode::StrictSources
                && !notebook.source_ids.is_empty(),
            retrieved_in_turn: false,
        }
    }

    fn record_hit(&mut self, hit: &NotebookChunkHit) -> u32 {
        self.retrieved_in_turn = true;
        if let Some(&existing) = self.by_chunk.get(&hit.chunk_id) {
            return existing;
        }
        let index = self.next_index.max(1);
        self.next_index = index + 1;
        let cite = CitationRef {
            index,
            source_id: hit.source_id.clone(),
            source_title: hit.source_title.clone(),
            chunk_id: hit.chunk_id.clone(),
            page: hit.page,
            line_start: hit.line_start,
            line_end: hit.line_end,
            quote: trim_quote(&hit.snippet, MAX_QUOTE_CHARS),
        };
        self.by_index.insert(index, cite);
        self.by_chunk.insert(hit.chunk_id.clone(), index);
        index
    }

    fn all_citations(&self) -> Vec<CitationRef> {
        self.by_index.values().cloned().collect()
    }
}

/// Shared citation recorder populated by `NotebookRetrieveTool` during a turn.
pub type RecordedCitations = Arc<StdMutex<TurnCitations>>;

/// Per-turn notebook grounding settings attached to [`TurnRequest`].
#[derive(Debug, Clone)]
pub struct NotebookTurnConfig {
    pub grounding_mode: GroundingMode,
    pub source_ids: Vec<String>,
}

/// Prepared notebook tool and citation recorder attached to a turn.
pub struct PreparedNotebookTurn {
    pub tool: Option<Arc<dyn Tools>>,
    pub recorded: Option<RecordedCitations>,
}

/// Resolve and validate notebook grounding settings for `turn/start`.
///
/// Fails closed if any explicitly requested source ID does not belong to `sess.session_id`.
pub fn build_turn_context(
    state: &AppState,
    sess: &SessionSummary,
    requested_mode: Option<GroundingMode>,
    requested_source_ids: Option<&[String]>,
) -> Result<Option<NotebookTurnConfig>, RpcError> {
    let effective_mode = match requested_mode {
        Some(GroundingMode::Open) => return Ok(None),
        Some(mode) => mode,
        None if sess.work_mode == Some(WorkMode::Notebook) => GroundingMode::StrictSources,
        None => return Ok(None),
    };

    let source_ids = if let Some(ids) = requested_source_ids {
        state
            .store
            .validate_session_source_ids(&sess.session_id, ids)
            .map_err(|e| RpcError::permission_denied(e.to_string()))?
    } else {
        state
            .store
            .list_selected_source_ids(&sess.session_id)
            .map_err(map_store_err)?
    };

    Ok(Some(NotebookTurnConfig {
        grounding_mode: effective_mode,
        source_ids,
    }))
}

/// Deterministic fail-closed refusal when `StrictSources` runs with zero selected sources:
/// avoids invoking the LLM at all so parametric hallucinations cannot occur.
pub fn maybe_short_circuit_empty_strict(
    state: &AppState,
    session_id: &str,
    turn_id: &str,
    notebook: Option<&NotebookTurnConfig>,
) -> Result<bool, RpcError> {
    let Some(nb) = notebook else {
        return Ok(false);
    };
    if nb.grounding_mode != GroundingMode::StrictSources || !nb.source_ids.is_empty() {
        return Ok(false);
    }
    state
        .store
        .append_message(
            session_id,
            Some(turn_id),
            "assistant",
            EMPTY_STRICT_SOURCES_REPLY,
            None,
            &[],
            &[],
            None,
        )
        .map_err(map_store_err)?;
    state
        .hub
        .emit_session_event(session_id, Some(turn_id), events::TURN_STARTED, json!({}));
    state.hub.emit_session_event(
        session_id,
        Some(turn_id),
        events::MESSAGE_DELTA,
        json!({ "delta": EMPTY_STRICT_SOURCES_REPLY }),
    );
    state.hub.emit_session_event(
        session_id,
        Some(turn_id),
        events::TURN_COMPLETED,
        json!({ "usage": null, "citations": [] }),
    );
    Ok(true)
}

/// Read-only `Tools` implementation exposed to the agent during notebook turns.
pub struct NotebookRetrieveTool {
    store: Arc<Store>,
    session_id: String,
    source_ids: Vec<String>,
    recorded: RecordedCitations,
}

impl NotebookRetrieveTool {
    pub fn new(
        store: Arc<Store>,
        session_id: String,
        source_ids: Vec<String>,
        recorded: RecordedCitations,
    ) -> Self {
        Self {
            store,
            session_id,
            source_ids,
            recorded,
        }
    }

    fn record_hit(&self, hit: &NotebookChunkHit) -> u32 {
        self.recorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_hit(hit)
    }

    fn format_hits(&self, hits: &[NotebookChunkHit]) -> String {
        let mut out = String::new();
        for hit in hits {
            let idx = self.record_hit(hit);
            let mut loc_parts = vec![
                format!("source_id: {}", hit.source_id),
                format!("chunk_id: {}", hit.chunk_id),
            ];
            if let Some(p) = hit.page {
                loc_parts.push(format!("p. {p}"));
            }
            if let (Some(ls), Some(le)) = (hit.line_start, hit.line_end) {
                loc_parts.push(format!("lines {ls}-{le}"));
            }
            if let Some(ref heading) = hit.section_heading {
                loc_parts.push(format!("section: {heading}"));
            }
            out.push_str(&format!(
                "[{idx}] Source: \"{}\" ({})\n{}\n\n",
                hit.source_title,
                loc_parts.join(", "),
                hit.text
            ));
        }
        out
    }
}

#[async_trait]
impl Tools for NotebookRetrieveTool {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: NOTEBOOK_RETRIEVE_TOOL.to_string(),
            description: "Retrieve grounded passages from the active session's selected notebook sources. Supports targeted per-source filtering (`source_ids`) and neighbor chunk expansion (`around_chunk_id`). Always cite returned passages inline using their exact `[N]` index.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query keywords or phrase. Omit or leave empty to inspect leading passages across all selected sources."
                    },
                    "source_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional subset of active source_ids to restrict retrieval (useful for comparing specific documents)."
                    },
                    "around_chunk_id": {
                        "type": "string",
                        "description": "Optional chunk_id returned by a previous call to read adjacent neighbor chunks in reading order."
                    },
                    "window": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 3,
                        "description": "Number of chunks before and after `around_chunk_id` to read (default 1)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 15,
                        "description": "Maximum number of passages to return (default 6)."
                    }
                }
            }),
        }]
    }

    fn read_only(&self, _call: &ToolCall) -> bool {
        true
    }

    async fn run(&self, call: &ToolCall, _cancel: &CancellationToken) -> Output {
        if call.name != NOTEBOOK_RETRIEVE_TOOL {
            return Output::error(format!("unknown notebook tool `{}`", call.name));
        }
        if self.source_ids.is_empty() {
            return Output {
                content: vec![Block::Text {
                    text: EMPTY_STRICT_SOURCES_REPLY.to_string(),
                }],
                is_error: false,
            };
        }

        // Neighbor-chunk expansion for paragraphs or tables spanning a chunk boundary.
        if let Some(chunk_id) = call
            .arguments
            .get("around_chunk_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let window = call
                .arguments
                .get("window")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(1, 3))
                .unwrap_or(1);
            match self.store.read_notebook_source_chunks(
                &self.session_id,
                None,
                Some(chunk_id),
                window,
                0,
                10,
            ) {
                Ok(Some(res)) if self.source_ids.iter().any(|id| id == &res.source_id) => {
                    return Output {
                        content: vec![Block::Text {
                            text: self.format_hits(&res.chunks),
                        }],
                        is_error: false,
                    };
                }
                Ok(_) => {
                    return Output::error(format!(
                        "chunk `{chunk_id}` is not in the active selected sources"
                    ));
                }
                Err(err) => return Output::error(format!("notebook chunk read failed: {err}")),
            }
        }

        // Intersect optional `source_ids` filter fail-closed with the turn's authorized `source_ids`.
        let scoped_ids: Vec<String> = if let Some(arr) = call
            .arguments
            .get("source_ids")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            let filtered: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|id| self.source_ids.iter().any(|allowed| allowed == id))
                .map(ToOwned::to_owned)
                .collect();
            if filtered.is_empty() {
                return Output::error(
                    "none of the requested source_ids are active in this notebook turn",
                );
            }
            filtered
        } else {
            self.source_ids.clone()
        };

        let query = call
            .arguments
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let limit = call
            .arguments
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, MAX_RETRIEVE_LIMIT))
            .unwrap_or(DEFAULT_RETRIEVE_LIMIT);

        let hits =
            match self
                .store
                .search_notebook_chunks(&self.session_id, &scoped_ids, query, limit)
            {
                Ok(h) => h,
                Err(err) => return Output::error(format!("notebook search failed: {err}")),
            };
        if hits.is_empty() {
            return Output {
                content: vec![Block::Text {
                    text: format!(
                        "No passages matched `{query}` in the {} scoped notebook source(s).",
                        scoped_ids.len()
                    ),
                }],
                is_error: false,
            };
        }

        Output {
            content: vec![Block::Text {
                text: self.format_hits(&hits),
            }],
            is_error: false,
        }
    }
}

/// Return `true` when this turn runs in fail-closed `StrictSources` mode (no MCP/shell tools).
pub fn is_strict_notebook_turn(req: &TurnRequest) -> bool {
    req.notebook
        .as_ref()
        .is_some_and(|n| n.grounding_mode == GroundingMode::StrictSources)
}

/// Prepend live active source inventory to the turn prompt instead of `system_prompt` so
/// OASP server-side KV contexts (`ctx_id`) stay warm when sources are added,
/// renamed or promoted. Narrowing the strict selection retires the old context.
pub fn decorate_turn_input(store: Option<&Arc<Store>>, req: &TurnRequest) -> String {
    let (Some(store), Some(nb)) = (store, req.notebook.as_ref()) else {
        return req.input.clone();
    };
    if nb.grounding_mode == GroundingMode::Open {
        return req.input.clone();
    }
    let lines = summarize_selected_sources(store, &req.session_id, &nb.source_ids);
    if lines.is_empty() {
        return req.input.clone();
    }
    format!(
        "[Active notebook sources]\n{}\n[/Active notebook sources]\n\n{}",
        lines.join("\n"),
        req.input
    )
}

/// Build the `Agent` for a turn, applying notebook grounding and attaching `notebook_retrieve` when active.
pub fn build_turn_agent(
    store: Option<&Arc<Store>>,
    req: &TurnRequest,
    provider: Arc<dyn LlmProvider>,
    mut config: AgentConfig,
    mut mcp: McpManager,
) -> (Agent, Option<RecordedCitations>) {
    let prepared = prepare_notebook_turn(store, req, &mut config, &mut mcp);
    let mut agent = Agent::new(provider, config).with_mcp(mcp);
    if let Some(tool) = prepared.tool {
        agent = agent.with_tools(tool);
    }
    (agent, prepared.recorded)
}

/// Apply notebook grounding policy to `AgentConfig` and `McpManager` before running a turn.
///
/// In `GroundingMode::StrictSources`, physically restricts `config.tools` to ONLY
/// `notebook_retrieve`, disables `include_session_instructions` (blocking `AGENTS.md`/`MEMORY.md`
/// leakage), clears all MCP connectors, and installs a 100% static KV-cache-friendly system prompt.
pub fn prepare_notebook_turn(
    store: Option<&Arc<Store>>,
    req: &TurnRequest,
    config: &mut AgentConfig,
    mcp: &mut McpManager,
) -> PreparedNotebookTurn {
    let (Some(store), Some(nb)) = (store, req.notebook.as_ref()) else {
        return PreparedNotebookTurn {
            tool: None,
            recorded: None,
        };
    };

    let recorded = Arc::new(StdMutex::new(TurnCitations::from_history(&req.history, nb)));
    let tool: Arc<dyn Tools> = Arc::new(NotebookRetrieveTool::new(
        store.clone(),
        req.session_id.clone(),
        nb.source_ids.clone(),
        recorded.clone(),
    ));

    match nb.grounding_mode {
        GroundingMode::StrictSources => {
            config.tools = Some(vec![NOTEBOOK_RETRIEVE_TOOL.to_string()]);
            config.require_approval = false;
            config.include_session_instructions = false;
            *mcp = McpManager::default();
            config.system_prompt = STRICT_GROUNDING_PROMPT.to_string();
        }
        GroundingMode::Hybrid => {
            if let Some(ref mut allowed) = config.tools
                && !allowed.iter().any(|t| t == NOTEBOOK_RETRIEVE_TOOL)
            {
                allowed.push(NOTEBOOK_RETRIEVE_TOOL.to_string());
            }
            config.system_prompt = format!("{}\n\n{HYBRID_GROUNDING_PROMPT}", config.system_prompt);
        }
        GroundingMode::Open => {
            return PreparedNotebookTurn {
                tool: None,
                recorded: None,
            };
        }
    }

    PreparedNotebookTurn {
        tool: Some(tool),
        // An empty Hybrid selection has no Notebook passage numbers. A web
        // report can have its own bibliography, which stays plain text.
        recorded: (nb.grounding_mode == GroundingMode::StrictSources || !nb.source_ids.is_empty())
            .then_some(recorded),
    }
}

/// Extract verified `CitationRef`s, strip hallucinated out-of-range citation markers
/// outside code/links, and emit `TurnEvent::Warning` when strict grounding produces
/// hallucinated or uncited claims.
pub fn finalize_turn_reply(
    reply_text: &mut String,
    recorded: Option<&RecordedCitations>,
    events: &tokio::sync::mpsc::UnboundedSender<TurnEvent>,
) -> Vec<CitationRef> {
    let Some(recorded) = recorded else {
        return Vec::new();
    };
    let (all, strict_with_sources, retrieved_in_turn) = {
        let guard = recorded.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.all_citations(),
            guard.strict_with_sources,
            guard.retrieved_in_turn,
        )
    };
    if !strict_with_sources && all.is_empty() {
        return Vec::new();
    }
    let (sanitized, citations, stripped_hallucinated) =
        sanitize_and_extract_citations(reply_text, &all);
    if strict_with_sources {
        if stripped_hallucinated {
            *reply_text = sanitized;
            let _ = events.send(TurnEvent::Warning {
                message:
                    "Removed unverified citation references that did not match retrieved passages."
                        .into(),
            });
        }
        if citations.is_empty() && !looks_like_source_refusal(reply_text) {
            let _ = events.send(TurnEvent::Warning {
                message: "Strict Sources-only reply contained no verified inline citations.".into(),
            });
        }
        return citations;
    }
    // Hybrid (`Sources + tools`): preserve external web/report reference markers
    // such as `[1]`, `[2]` without stripping text or emitting false-positive warnings.
    // When this turn did not call `notebook_retrieve` and the reply contains non-notebook
    // citation indices (e.g. a web research bibliography), avoid misbinding those indices
    // to older notebook passages from earlier turns.
    if !retrieved_in_turn && stripped_hallucinated {
        return Vec::new();
    }
    citations
}

fn summarize_selected_sources(
    store: &Store,
    session_id: &str,
    source_ids: &[String],
) -> Vec<String> {
    let Ok(all) = store.list_notebook_sources(session_id) else {
        return Vec::new();
    };
    all.into_iter()
        .filter(|s| source_ids.iter().any(|id| id == &s.id))
        .map(|s| match s.page_count {
            Some(pages) => format!(
                "- id={} | \"{}\" ({pages} pages, {} chunks)",
                s.id, s.title, s.chunk_count
            ),
            None => format!("- id={} | \"{}\" ({} chunks)", s.id, s.title, s.chunk_count),
        })
        .collect()
}

const STRICT_GROUNDING_PROMPT: &str = "\
You are an enterprise Notebook research assistant operating in STRICT SOURCES-ONLY mode.\n\
The active notebook sources for each turn are listed in the `[Active notebook sources]` header.\n\n\
Mandatory grounding rules:\n\
1. Always call `notebook_retrieve` to inspect relevant passages before answering. Use `source_ids` when comparing specific documents, or `around_chunk_id` to inspect neighboring chunks. Retrieve again only for a distinct missing fact. When the relevant passages answer the question or another search returns the same evidence, stop retrieving and reply.\n\
2. Answer ONLY using facts explicitly supported by passages returned by `notebook_retrieve`.\n\
3. Cite every factual claim inline using the exact bracketed passage index returned by `notebook_retrieve`, such as [1] or [2].\n\
4. If the passages do not answer the question, reply only that the information is not found in the selected sources. Do not repeat facts from prior answers, inactive sources or outside knowledge.\n\
5. Do not fabricate citations, page numbers, or quotes.";

const HYBRID_GROUNDING_PROMPT: &str = "\
Notebook context (Hybrid mode): The active notebook sources for each turn are listed in `[Active notebook sources]`. \
Call `notebook_retrieve` when answering questions about these sources, and cite returned passages inline using [1], [2], etc. \
Use Markdown links for public web sources in your reply so they stay distinct from Notebook passage numbers.";

fn trim_quote(raw: &str, max_chars: usize) -> String {
    let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = compact.chars().collect();
    if chars.len() <= max_chars {
        compact
    } else {
        let prefix: String = chars.into_iter().take(max_chars).collect();
        format!("{prefix}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_citations_are_reserved_but_cannot_verify_a_new_claim() {
        let history: Vec<MessageRecord> = serde_json::from_value(json!([{
            "id": "m1", "session_id": "s", "seq": 1, "role": "assistant",
            "content": "Canoe [1]. Tag [2].", "created_at": "2026-12-27T00:00:00Z",
            "citations": [
                {"index":1, "source_id":"lagoon", "source_title":"Lagoon", "chunk_id":"c1", "quote":"Canoe"},
                {"index":2, "source_id":"ridge", "source_title":"Ridge", "chunk_id":"c2", "quote":"Tag"}
            ]
        }])).unwrap();
        let config = NotebookTurnConfig {
            grounding_mode: GroundingMode::StrictSources,
            source_ids: vec!["lagoon".into()],
        };
        let mut citations = TurnCitations::from_history(&history, &config);
        let hit: NotebookChunkHit = serde_json::from_value(json!({
            "source_id":"lagoon", "source_title":"Lagoon", "chunk_id":"c3", "chunk_index":1,
            "text":"Pelicans", "snippet":"Pelicans", "score":1.0
        }))
        .unwrap();
        assert_eq!(citations.record_hit(&hit), 3);
        let (cleaned, used, stripped) = sanitize_and_extract_citations(
            "Canoe [1]. Tag [2]. Pelicans [3].",
            &citations.all_citations(),
        );
        assert!(stripped);
        assert_eq!(cleaned, "Canoe [1]. Tag. Pelicans [3].");
        assert_eq!(used.iter().map(|c| c.index).collect::<Vec<_>>(), [1, 3]);
    }

    #[test]
    fn hybrid_turn_without_retrieval_preserves_web_citations_and_emits_no_warning() {
        let history: Vec<MessageRecord> = serde_json::from_value(json!([{
            "id": "m1", "session_id": "s", "seq": 1, "role": "assistant",
            "content": "Canoe [1].", "created_at": "2026-12-27T00:00:00Z",
            "citations": [
                {"index":1, "source_id":"lagoon", "source_title":"Lagoon", "chunk_id":"c1", "quote":"Canoe"}
            ]
        }])).unwrap();
        let config = NotebookTurnConfig {
            grounding_mode: GroundingMode::Hybrid,
            source_ids: vec!["lagoon".into()],
        };
        let recorded = Arc::new(StdMutex::new(TurnCitations::from_history(
            &history, &config,
        )));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut reply = "Deep research summary [1] and [2] and [12].".to_string();
        let used = finalize_turn_reply(&mut reply, Some(&recorded), &tx);
        assert_eq!(reply, "Deep research summary [1] and [2] and [12].");
        assert!(used.is_empty(), "must not misbind web [1] to prior PDF");
        assert!(rx.try_recv().is_err(), "must not emit false warning");
    }

    #[test]
    fn hybrid_turn_with_retrieval_keeps_verified_chips_without_stripping_web_refs() {
        let config = NotebookTurnConfig {
            grounding_mode: GroundingMode::Hybrid,
            source_ids: vec!["lagoon".into()],
        };
        let mut citations = TurnCitations::from_history(&[], &config);
        let hit: NotebookChunkHit = serde_json::from_value(json!({
            "source_id":"lagoon", "source_title":"Lagoon", "chunk_id":"c1", "chunk_index":0,
            "text":"Pelicans", "snippet":"Pelicans", "score":1.0
        }))
        .unwrap();
        assert_eq!(citations.record_hit(&hit), 1);
        let recorded = Arc::new(StdMutex::new(citations));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut reply = "Notebook fact [1] and web note [9].".to_string();
        let used = finalize_turn_reply(&mut reply, Some(&recorded), &tx);
        assert_eq!(reply, "Notebook fact [1] and web note [9].");
        assert_eq!(used.iter().map(|c| c.index).collect::<Vec<_>>(), [1]);
        assert!(rx.try_recv().is_err(), "must not warn in hybrid mode");
    }

    #[test]
    fn strict_sources_turn_still_strips_unverified_and_emits_warning() {
        let config = NotebookTurnConfig {
            grounding_mode: GroundingMode::StrictSources,
            source_ids: vec!["lagoon".into()],
        };
        let mut citations = TurnCitations::from_history(&[], &config);
        let hit: NotebookChunkHit = serde_json::from_value(json!({
            "source_id":"lagoon", "source_title":"Lagoon", "chunk_id":"c1", "chunk_index":0,
            "text":"Pelicans", "snippet":"Pelicans", "score":1.0
        }))
        .unwrap();
        assert_eq!(citations.record_hit(&hit), 1);
        let recorded = Arc::new(StdMutex::new(citations));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut reply = "Fact [1] and hallucinated [9].".to_string();
        let used = finalize_turn_reply(&mut reply, Some(&recorded), &tx);
        assert_eq!(reply, "Fact [1] and hallucinated.");
        assert_eq!(used.iter().map(|c| c.index).collect::<Vec<_>>(), [1]);
        match rx.try_recv().expect("expected warning") {
            TurnEvent::Warning { message } => {
                assert_eq!(
                    message,
                    "Removed unverified citation references that did not match retrieved passages."
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
