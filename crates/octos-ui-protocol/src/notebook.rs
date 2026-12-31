//! Typed OUP v2 payloads for Notebook mode (`notebook.v1`):
//! sources, chunk retrieval hits, grounded inline citations, and notes.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// Only an omitted field may use the session default. A supplied filter must
// be an array, so a malformed null cannot widen the requested scope.
pub(crate) fn deserialize_source_ids<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    Vec::<String>::deserialize(deserializer).map(Some)
}

/// Session work mode advertised to OUP clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WorkMode {
    #[default]
    Code,
    Chat,
    Notebook,
}

impl WorkMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Chat => "chat",
            Self::Notebook => "notebook",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "code" => Some(Self::Code),
            "chat" => Some(Self::Chat),
            "notebook" => Some(Self::Notebook),
            _ => None,
        }
    }
}

/// Source grounding policy requested on a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GroundingMode {
    /// Answer strictly from selected notebook sources using only `notebook_retrieve`.
    StrictSources,
    /// Prefer selected notebook sources with citations while allowing normal session tools.
    Hybrid,
    /// Standard ungrounded assistant turn.
    #[default]
    Open,
}

impl GroundingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StrictSources => "strict_sources",
            Self::Hybrid => "hybrid",
            Self::Open => "open",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "strict_sources" | "strict" => Some(Self::StrictSources),
            "hybrid" => Some(Self::Hybrid),
            "open" => Some(Self::Open),
            _ => None,
        }
    }
}

/// Origin kind of an indexed notebook source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotebookSourceKind {
    Upload,
    WorkspaceFile,
    Url,
    Note,
}

impl NotebookSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::WorkspaceFile => "workspace_file",
            Self::Url => "url",
            Self::Note => "note",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "upload" => Some(Self::Upload),
            "workspace_file" => Some(Self::WorkspaceFile),
            "url" => Some(Self::Url),
            "note" => Some(Self::Note),
            _ => None,
        }
    }
}

/// Indexing lifecycle status of a notebook source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NotebookSourceStatus {
    #[default]
    Ready,
    Indexing,
    Failed,
}

impl NotebookSourceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Indexing => "indexing",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ready" => Some(Self::Ready),
            "indexing" => Some(Self::Indexing),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Page-indexed text extracted by a client (e.g., PDF.js with CJK/OCR support).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookPageInput {
    pub page: u32,
    pub text: String,
}

/// Persisted notebook source metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookSourceRecord {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub kind: NotebookSourceKind,
    pub status: NotebookSourceStatus,
    pub selected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_count: Option<u32>,
    pub chunk_count: usize,
    pub word_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Ranked chunk match returned by `notebook/source/search` or `notebook_retrieve`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotebookChunkHit {
    pub chunk_id: String,
    pub source_id: String,
    pub source_title: String,
    pub chunk_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_start: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_end: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_heading: Option<String>,
    pub text: String,
    pub snippet: String,
    pub score: f64,
}

/// Verified inline citation `[index]` attached to an assistant reply or saved note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CitationRef {
    pub index: u32,
    pub source_id: String,
    pub source_title: String,
    pub chunk_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_start: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_end: Option<u32>,
    pub quote: String,
}

/// Saved note inside a notebook session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookNoteRecord {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub content_markdown: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<CitationRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_source_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 Method Params & Results
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceListParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceListResult {
    pub session_id: String,
    pub sources: Vec<NotebookSourceRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceAddParams {
    pub session_id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub kind: NotebookSourceKind,
    #[serde(default)]
    pub file_handle: Option<String>,
    #[serde(default)]
    pub workspace_path: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub pages: Option<Vec<NotebookPageInput>>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub sensitivity_label: Option<String>,
    #[serde(default)]
    pub selected: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceAddResult {
    pub source: NotebookSourceRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceUpdateParams {
    pub session_id: String,
    pub source_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub selected: Option<bool>,
    #[serde(default)]
    pub sensitivity_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceUpdateResult {
    pub source: NotebookSourceRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceRemoveParams {
    pub session_id: String,
    pub source_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceRemoveResult {
    pub ok: bool,
    pub source_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceSearchParams {
    pub session_id: String,
    pub query: String,
    /// Omitted searches all session sources. An empty filter matches no passages.
    #[serde(
        default,
        deserialize_with = "deserialize_source_ids",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_ids: Option<Vec<String>>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceSearchResult {
    pub session_id: String,
    pub query: String,
    pub hits: Vec<NotebookChunkHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceChunksParams {
    pub session_id: String,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub around_chunk_id: Option<String>,
    #[serde(default)]
    pub window: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookSourceChunksResult {
    pub session_id: String,
    pub source_id: String,
    pub source_title: String,
    pub total_chunks: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight_chunk_id: Option<String>,
    pub chunks: Vec<NotebookChunkHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookNoteListParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookNoteListResult {
    pub session_id: String,
    pub notes: Vec<NotebookNoteRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookNoteUpsertParams {
    pub session_id: String,
    #[serde(default)]
    pub note_id: Option<String>,
    /// Edit the version observed by the caller, including any merged voice entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_updated_at: Option<DateTime<Utc>>,
    pub title: String,
    pub content_markdown: String,
    #[serde(default)]
    pub citations: Vec<CitationRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookNoteUpsertResult {
    pub note: NotebookNoteRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookNoteDeleteParams {
    pub session_id: String,
    pub note_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookNoteDeleteResult {
    pub ok: bool,
    pub note_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookNotePromoteParams {
    pub session_id: String,
    pub note_id: String,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookNotePromoteResult {
    pub note: NotebookNoteRecord,
    pub source: NotebookSourceRecord,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TurnStartParams;
    use serde_json::json;

    #[test]
    fn notebook_source_scope_distinguishes_omission_from_an_empty_list() {
        let mut turn =
            json!({"session_id":"s", "input":"question", "grounding_mode":"strict_sources"});
        let mut search = json!({"session_id":"s", "query":"term"});
        for ids in [None, Some(vec![]), Some(vec!["a".to_string()])] {
            if let Some(selected) = &ids {
                turn["source_ids"] = json!(selected);
                search["source_ids"] = json!(selected);
            }
            let prompt: TurnStartParams = serde_json::from_value(turn.clone()).unwrap();
            let query: NotebookSourceSearchParams = serde_json::from_value(search.clone()).unwrap();
            assert_eq!(prompt.source_ids, ids);
            assert_eq!(query.source_ids, ids);
            assert_eq!(
                serde_json::to_value(prompt).unwrap().get("source_ids"),
                turn.get("source_ids")
            );
            assert_eq!(
                serde_json::to_value(query).unwrap().get("source_ids"),
                search.get("source_ids")
            );
        }
        turn["source_ids"] = json!(null);
        search["source_ids"] = json!(null);
        assert!(serde_json::from_value::<TurnStartParams>(turn).is_err());
        assert!(serde_json::from_value::<NotebookSourceSearchParams>(search).is_err());
    }
}
