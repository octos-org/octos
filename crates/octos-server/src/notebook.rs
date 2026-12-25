//! Read-only `notebook_retrieve` tool, fail-closed `StrictSources` grounding,
//! and inline `[N]` citation extraction for Notebook mode (`notebook.v1`).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use octos_harness::{
    Agent, AgentConfig, Block, CancellationToken, McpManager, Output, ToolCall, ToolSpec, Tools,
};
use octos_llm::LlmProvider;
use octos_store::Store;
use octos_ui_protocol::{
    CitationRef, GroundingMode, NotebookChunkHit, RpcError, SessionSummary, WorkMode,
};
use serde_json::{Value, json};

use crate::AppState;
use crate::backend::TurnRequest;
use crate::rpc::map_store_err;

pub const NOTEBOOK_RETRIEVE_TOOL: &str = "notebook_retrieve";
const MAX_RETRIEVE_LIMIT: usize = 15;
const DEFAULT_RETRIEVE_LIMIT: usize = 6;
const MAX_QUOTE_CHARS: usize = 240;

/// Shared citation recorder populated by `NotebookRetrieveTool` during a turn.
pub type RecordedCitations = Arc<StdMutex<Vec<CitationRef>>>;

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
    requested_source_ids: &[String],
) -> Result<Option<NotebookTurnConfig>, RpcError> {
    let effective_mode = match requested_mode {
        Some(GroundingMode::Open) => return Ok(None),
        Some(mode) => mode,
        None if sess.work_mode == Some(WorkMode::Notebook) => GroundingMode::StrictSources,
        None => return Ok(None),
    };

    let source_ids = if !requested_source_ids.is_empty() {
        state
            .store
            .validate_session_source_ids(&sess.session_id, requested_source_ids)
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

/// Read-only `Tools` implementation exposed to the agent during notebook turns.
pub struct NotebookRetrieveTool {
    store: Arc<Store>,
    session_id: String,
    source_ids: Vec<String>,
    recorded: RecordedCitations,
    chunk_indices: StdMutex<HashMap<String, u32>>,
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
            chunk_indices: StdMutex::new(HashMap::new()),
        }
    }

    fn record_hit(&self, hit: &NotebookChunkHit) -> u32 {
        let mut map = self.chunk_indices.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&existing) = map.get(&hit.chunk_id) {
            return existing;
        }
        let mut recorded = self.recorded.lock().unwrap_or_else(|e| e.into_inner());
        let index = (recorded.len() + 1) as u32;
        recorded.push(CitationRef {
            index,
            source_id: hit.source_id.clone(),
            source_title: hit.source_title.clone(),
            chunk_id: hit.chunk_id.clone(),
            page: hit.page,
            line_start: hit.line_start,
            line_end: hit.line_end,
            quote: trim_quote(&hit.snippet, MAX_QUOTE_CHARS),
        });
        map.insert(hit.chunk_id.clone(), index);
        index
    }
}

#[async_trait]
impl Tools for NotebookRetrieveTool {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: NOTEBOOK_RETRIEVE_TOOL.to_string(),
            description: "Retrieve grounded passages from the active session's selected notebook sources. Always cite returned passages inline as [1], [2], etc.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query keywords or phrase. Omit or leave empty to inspect leading passages of the selected sources."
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
                    text: "No notebook sources are selected in this session. Ask the user to add or select at least one source.".to_string(),
                }],
                is_error: false,
            };
        }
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

        let hits = match self.store.search_notebook_chunks(
            &self.session_id,
            &self.source_ids,
            query,
            limit,
        ) {
            Ok(h) => h,
            Err(err) => return Output::error(format!("notebook search failed: {err}")),
        };
        if hits.is_empty() {
            return Output {
                content: vec![Block::Text {
                    text: format!(
                        "No passages matched `{query}` in the {} selected notebook source(s).",
                        self.source_ids.len()
                    ),
                }],
                is_error: false,
            };
        }

        let mut out = String::new();
        for hit in &hits {
            let idx = self.record_hit(hit);
            let mut loc_parts = Vec::new();
            if let Some(p) = hit.page {
                loc_parts.push(format!("p. {p}"));
            }
            if let (Some(ls), Some(le)) = (hit.line_start, hit.line_end) {
                loc_parts.push(format!("lines {ls}-{le}"));
            }
            if let Some(ref heading) = hit.section_heading {
                loc_parts.push(format!("section: {heading}"));
            }
            let loc = if loc_parts.is_empty() {
                String::new()
            } else {
                format!(" ({})", loc_parts.join(", "))
            };
            out.push_str(&format!(
                "[{idx}] Source: \"{}\"{loc}\n{}\n\n",
                hit.source_title, hit.text
            ));
        }
        Output {
            content: vec![Block::Text { text: out }],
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
/// `notebook_retrieve` and clears all MCP connectors so no external/shell/workspace tools exist.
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

    let source_titles = summarize_selected_sources(store, &req.session_id, &nb.source_ids);
    let recorded = Arc::new(StdMutex::new(Vec::new()));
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
            *mcp = McpManager::default();
            config.system_prompt = build_strict_grounding_prompt(&source_titles);
        }
        GroundingMode::Hybrid => {
            if let Some(ref mut allowed) = config.tools
                && !allowed.iter().any(|t| t == NOTEBOOK_RETRIEVE_TOOL)
            {
                allowed.push(NOTEBOOK_RETRIEVE_TOOL.to_string());
            }
            config.system_prompt = format!(
                "{}\n\n{}",
                config.system_prompt,
                build_hybrid_grounding_prompt(&source_titles)
            );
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
        recorded: Some(recorded),
    }
}

/// Extract verified `CitationRef`s referenced by `[N]` markers in the assistant's final reply.
pub fn finalize_turn_citations(
    reply_text: &str,
    recorded: Option<&RecordedCitations>,
) -> Vec<CitationRef> {
    let Some(recorded) = recorded else {
        return Vec::new();
    };
    let list = recorded.lock().unwrap_or_else(|e| e.into_inner());
    extract_used_citations(reply_text, &list)
}

/// Parse `[1]`, `[2]`, `[1, 2]` inline citation markers and keep matching recorded passages.
pub fn extract_used_citations(reply_text: &str, recorded: &[CitationRef]) -> Vec<CitationRef> {
    if recorded.is_empty() || reply_text.is_empty() {
        return Vec::new();
    }
    let by_index: HashMap<u32, &CitationRef> = recorded.iter().map(|c| (c.index, c)).collect();
    let mut matched: BTreeMap<u32, CitationRef> = BTreeMap::new();
    let bytes = reply_text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some(rel_end) = reply_text[i + 1..].find(']')
        {
            let inner = &reply_text[i + 1..i + 1 + rel_end];
            if !inner.is_empty()
                && inner.len() <= 32
                && inner
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b',' | b' '))
            {
                for part in inner.split(',') {
                    if let Ok(num) = part.trim().parse::<u32>()
                        && let Some(&citation) = by_index.get(&num)
                    {
                        matched.entry(num).or_insert_with(|| citation.clone());
                    }
                }
            }
            i += rel_end + 2;
            continue;
        }
        i += 1;
    }
    matched.into_values().collect()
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
                "- \"{}\" ({pages} pages, {} chunks)",
                s.title, s.chunk_count
            ),
            None => format!("- \"{}\" ({} chunks)", s.title, s.chunk_count),
        })
        .collect()
}

fn build_strict_grounding_prompt(source_list: &[String]) -> String {
    let sources_block = if source_list.is_empty() {
        "(No sources are currently selected.)".to_string()
    } else {
        source_list.join("\n")
    };
    format!(
        "You are an enterprise Notebook research assistant operating in STRICT SOURCES-ONLY mode.\n\
         Selected sources in this notebook:\n{sources_block}\n\n\
         Mandatory grounding rules:\n\
         1. Always call `notebook_retrieve` to inspect relevant passages before answering.\n\
         2. Answer ONLY using facts explicitly supported by passages returned by `notebook_retrieve`.\n\
         3. Cite every factual claim inline using the exact bracketed passage index returned by `notebook_retrieve`, such as [1] or [2].\n\
         4. If the selected sources do not contain enough information to answer the question, explicitly state that the information is not found in the selected sources instead of guessing or using outside knowledge.\n\
         5. Do not fabricate citations, page numbers, or quotes."
    )
}

fn build_hybrid_grounding_prompt(source_list: &[String]) -> String {
    let sources_block = if source_list.is_empty() {
        "(No sources are currently selected.)".to_string()
    } else {
        source_list.join("\n")
    };
    format!(
        "Notebook context (Hybrid mode):\n\
         Selected sources in this notebook:\n{sources_block}\n\
         Call `notebook_retrieve` when answering questions about these sources, and cite returned passages inline using [1], [2], etc."
    )
}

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
