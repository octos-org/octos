//! SQLite + FTS5 persistence for notebook sources, indexed chunks, and saved notes.

use std::collections::HashSet;

use eyre::{Result, eyre};
use octos_ui_protocol::{
    NotebookChunkHit, NotebookSourceKind, NotebookSourceRecord, NotebookSourceStatus,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::{Store, ms_to_utc, now_ms};

/// Input payload for creating a new notebook source.
#[derive(Debug, Clone)]
pub struct NewNotebookSource {
    pub session_id: String,
    pub title: String,
    pub kind: NotebookSourceKind,
    pub status: NotebookSourceStatus,
    pub selected: bool,
    pub mime_type: Option<String>,
    pub file_handle: Option<String>,
    pub workspace_path: Option<String>,
    pub source_url: Option<String>,
    pub sensitivity_label: Option<String>,
    pub page_count: Option<u32>,
    pub word_count: usize,
    pub error_message: Option<String>,
}

/// Input payload for one indexed chunk belonging to a notebook source.
#[derive(Debug, Clone)]
pub struct NewNotebookChunk {
    pub chunk_index: u32,
    pub page: Option<u32>,
    pub line_start: Option<u32>,
    pub line_end: Option<u32>,
    pub section_heading: Option<String>,
    pub text: String,
}

fn row_to_source(row: &rusqlite::Row<'_>) -> rusqlite::Result<NotebookSourceRecord> {
    let kind_raw: String = row.get(3)?;
    let status_raw: String = row.get(4)?;
    let selected_int: i64 = row.get(5)?;
    let page_count: Option<i64> = row.get(11)?;
    let chunk_count: i64 = row.get(12)?;
    let word_count: i64 = row.get(13)?;
    let created_ms: i64 = row.get(15)?;
    let updated_ms: i64 = row.get(16)?;
    Ok(NotebookSourceRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        title: row.get(2)?,
        kind: NotebookSourceKind::parse(&kind_raw).unwrap_or(NotebookSourceKind::Note),
        status: NotebookSourceStatus::parse(&status_raw).unwrap_or_default(),
        selected: selected_int != 0,
        mime_type: row.get(6)?,
        file_handle: row.get(7)?,
        workspace_path: row.get(8)?,
        source_url: row.get(9)?,
        sensitivity_label: row.get(10)?,
        page_count: page_count.and_then(|v| u32::try_from(v).ok()),
        chunk_count: chunk_count.max(0) as usize,
        word_count: word_count.max(0) as usize,
        error_message: row.get(14)?,
        created_at: ms_to_utc(created_ms),
        updated_at: ms_to_utc(updated_ms),
    })
}

fn row_to_chunk_hit(row: &rusqlite::Row<'_>, query: &str) -> rusqlite::Result<NotebookChunkHit> {
    let chunk_index: i64 = row.get(3)?;
    let page: Option<i64> = row.get(4)?;
    let line_start: Option<i64> = row.get(5)?;
    let line_end: Option<i64> = row.get(6)?;
    let text: String = row.get(8)?;
    let score: f64 = row.get(9)?;
    let snippet = build_excerpt(&text, query, 120);
    Ok(NotebookChunkHit {
        chunk_id: row.get(0)?,
        source_id: row.get(1)?,
        source_title: row.get(2)?,
        chunk_index: chunk_index.max(0) as u32,
        page: page.and_then(|v| u32::try_from(v).ok()),
        line_start: line_start.and_then(|v| u32::try_from(v).ok()),
        line_end: line_end.and_then(|v| u32::try_from(v).ok()),
        section_heading: row.get(7)?,
        text,
        snippet,
        score,
    })
}

impl Store {
    /// Insert a notebook source and its indexed chunks (including FTS5 rows) atomically.
    pub fn create_notebook_source(
        &self,
        input: NewNotebookSource,
        chunks: &[NewNotebookChunk],
    ) -> Result<NotebookSourceRecord> {
        let source_id = format!("src_{}", Uuid::now_v7().simple());
        let title = input.title.trim();
        if title.is_empty() {
            eyre::bail!("source title cannot be empty");
        }
        let now = now_ms();
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO notebook_sources (
                id, session_id, title, kind, status, selected, mime_type,
                file_handle, workspace_path, source_url, sensitivity_label,
                page_count, chunk_count, word_count, error_message,
                created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16)",
            params![
                source_id,
                input.session_id,
                title,
                input.kind.as_str(),
                input.status.as_str(),
                i64::from(input.selected),
                input.mime_type,
                input.file_handle,
                input.workspace_path,
                input.source_url,
                input.sensitivity_label,
                input.page_count.map(i64::from),
                chunks.len() as i64,
                input.word_count as i64,
                input.error_message,
                now,
            ],
        )?;
        for chunk in chunks {
            let chunk_id = format!("chk_{}", Uuid::now_v7().simple());
            tx.execute(
                "INSERT INTO notebook_chunks (
                    id, source_id, session_id, chunk_index, page, line_start, line_end, section_heading, text
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    chunk_id,
                    source_id,
                    input.session_id,
                    i64::from(chunk.chunk_index),
                    chunk.page.map(i64::from),
                    chunk.line_start.map(i64::from),
                    chunk.line_end.map(i64::from),
                    chunk.section_heading,
                    chunk.text,
                ],
            )?;
            tx.execute(
                "INSERT INTO notebook_chunks_fts (
                    chunk_id, source_id, session_id, title, section_heading, text
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    chunk_id,
                    source_id,
                    input.session_id,
                    title,
                    chunk.section_heading.as_deref().unwrap_or(""),
                    chunk.text,
                ],
            )?;
        }
        tx.execute(
            "UPDATE sessions SET updated_at_ms = ?2 WHERE id = ?1",
            params![input.session_id, now],
        )?;
        tx.commit()?;
        drop(conn);

        self.get_notebook_source(&input.session_id, &source_id)?
            .ok_or_else(|| eyre!("created notebook source vanished"))
    }

    /// List all notebook sources belonging to `session_id` (most recently updated first).
    pub fn list_notebook_sources(&self, session_id: &str) -> Result<Vec<NotebookSourceRecord>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, title, kind, status, selected, mime_type,
                    file_handle, workspace_path, source_url, sensitivity_label,
                    page_count, chunk_count, word_count, error_message,
                    created_at_ms, updated_at_ms
             FROM notebook_sources
             WHERE session_id = ?1
             ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id], row_to_source)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Fetch a single notebook source strictly scoped to `session_id`.
    pub fn get_notebook_source(
        &self,
        session_id: &str,
        source_id: &str,
    ) -> Result<Option<NotebookSourceRecord>> {
        let conn = self.read_conn();
        let row = conn
            .query_row(
                "SELECT id, session_id, title, kind, status, selected, mime_type,
                        file_handle, workspace_path, source_url, sensitivity_label,
                        page_count, chunk_count, word_count, error_message,
                        created_at_ms, updated_at_ms
                 FROM notebook_sources
                 WHERE session_id = ?1 AND id = ?2",
                params![session_id, source_id],
                row_to_source,
            )
            .optional()?;
        Ok(row)
    }

    /// Update source title, selection flag, or sensitivity label within `session_id`.
    pub fn update_notebook_source(
        &self,
        session_id: &str,
        source_id: &str,
        title: Option<&str>,
        selected: Option<bool>,
        sensitivity_label: Option<&str>,
    ) -> Result<Option<NotebookSourceRecord>> {
        let Some(existing) = self.get_notebook_source(session_id, source_id)? else {
            return Ok(None);
        };
        let next_title = match title.map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) => t.to_string(),
            None => existing.title.clone(),
        };
        let next_selected = selected.unwrap_or(existing.selected);
        let next_label = match sensitivity_label {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            None => existing.sensitivity_label.clone(),
        };
        let now = now_ms();
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE notebook_sources
             SET title = ?3, selected = ?4, sensitivity_label = ?5, updated_at_ms = ?6
             WHERE session_id = ?1 AND id = ?2",
            params![
                session_id,
                source_id,
                next_title,
                i64::from(next_selected),
                next_label,
                now
            ],
        )?;
        if next_title != existing.title {
            tx.execute(
                "UPDATE notebook_chunks_fts SET title = ?3 WHERE session_id = ?1 AND source_id = ?2",
                params![session_id, source_id, next_title],
            )?;
        }
        tx.commit()?;
        drop(conn);
        self.get_notebook_source(session_id, source_id)
    }

    /// Remove a notebook source and its chunks (FTS5 rows cleaned automatically via trigger).
    pub fn remove_notebook_source(&self, session_id: &str, source_id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "DELETE FROM notebook_sources WHERE session_id = ?1 AND id = ?2",
            params![session_id, source_id],
        )?;
        Ok(changed > 0)
    }

    /// Return IDs of all ready & selected sources in `session_id`.
    pub fn list_selected_source_ids(&self, session_id: &str) -> Result<Vec<String>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id FROM notebook_sources
             WHERE session_id = ?1 AND selected = 1 AND status = 'ready'
             ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    /// Verify that every requested source ID belongs to `session_id` (fail-closed tenant scope).
    pub fn validate_session_source_ids(
        &self,
        session_id: &str,
        requested: &[String],
    ) -> Result<Vec<String>> {
        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for id in requested {
            let trimmed = id.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                unique.push(trimmed.to_string());
            }
        }
        if unique.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.read_conn();
        let placeholders = vec!["?"; unique.len()].join(", ");
        let sql = format!(
            "SELECT id FROM notebook_sources WHERE session_id = ? AND id IN ({placeholders})"
        );
        let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(unique.len() + 1);
        values.push(session_id.to_string().into());
        for id in &unique {
            values.push(id.clone().into());
        }
        let mut stmt = conn.prepare(&sql)?;
        let owned: HashSet<String> = stmt
            .query_map(rusqlite::params_from_iter(values), |r| r.get(0))?
            .collect::<std::result::Result<HashSet<String>, _>>()?;
        for id in &unique {
            if !owned.contains(id) {
                eyre::bail!("source `{id}` does not belong to session `{session_id}`");
            }
        }
        Ok(unique)
    }

    /// Search indexed chunks strictly within `session_id` and `allowed_source_ids`.
    ///
    /// Uses SQLite FTS5 BM25 ranking first, then falls back to scoped substring matching
    /// for CJK terms or punctuation-heavy identifiers when FTS5 yields fewer than `limit` hits.
    pub fn search_notebook_chunks(
        &self,
        session_id: &str,
        allowed_source_ids: &[String],
        query: &str,
        limit: usize,
    ) -> Result<Vec<NotebookChunkHit>> {
        if allowed_source_ids.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 50);
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.list_notebook_chunks_for_sources(session_id, allowed_source_ids, limit);
        }

        let conn = self.read_conn();
        let placeholders = vec!["?"; allowed_source_ids.len()].join(", ");
        let mut hits = Vec::new();
        let mut seen = HashSet::new();

        if let Some(fts_query) = build_fts5_query(trimmed) {
            let sql = format!(
                "SELECT c.id, c.source_id, s.title, c.chunk_index, c.page, c.line_start, c.line_end,
                        c.section_heading, c.text, -bm25(notebook_chunks_fts, 2.0, 1.5, 1.0) AS score
                 FROM notebook_chunks_fts
                 JOIN notebook_chunks c ON c.id = notebook_chunks_fts.chunk_id
                 JOIN notebook_sources s ON s.id = c.source_id
                 WHERE notebook_chunks_fts MATCH ?
                   AND c.session_id = ?
                   AND c.source_id IN ({placeholders})
                 ORDER BY score DESC, c.chunk_index ASC
                 LIMIT ?"
            );
            let mut values: Vec<rusqlite::types::Value> =
                Vec::with_capacity(allowed_source_ids.len() + 3);
            values.push(fts_query.into());
            values.push(session_id.to_string().into());
            for id in allowed_source_ids {
                values.push(id.clone().into());
            }
            values.push((limit as i64).into());
            if let Ok(mut stmt) = conn.prepare(&sql)
                && let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(values), |row| {
                    row_to_chunk_hit(row, trimmed)
                })
            {
                for hit in rows.flatten() {
                    if seen.insert(hit.chunk_id.clone()) {
                        hits.push(hit);
                    }
                }
            }
        }

        // Scoped substring match fills in CJK substrings or code/punctuation tokens missed by unicode61.
        if hits.len() < limit {
            let terms = extract_substring_terms(trimmed);
            if !terms.is_empty() {
                let remaining = limit - hits.len();
                let like_clauses =
                    vec!["LOWER(c.text) LIKE LOWER(?) ESCAPE '\\'"; terms.len()].join(" OR ");
                let sql = format!(
                    "SELECT c.id, c.source_id, s.title, c.chunk_index, c.page, c.line_start, c.line_end,
                            c.section_heading, c.text, 0.5 AS score
                     FROM notebook_chunks c
                     JOIN notebook_sources s ON s.id = c.source_id
                     WHERE c.session_id = ?
                       AND c.source_id IN ({placeholders})
                       AND ({like_clauses})
                     ORDER BY c.chunk_index ASC
                     LIMIT ?"
                );
                let mut values: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(allowed_source_ids.len() + terms.len() + 2);
                values.push(session_id.to_string().into());
                for id in allowed_source_ids {
                    values.push(id.clone().into());
                }
                for term in &terms {
                    values.push(format!("%{}%", escape_like(term)).into());
                }
                values.push(((remaining + hits.len()) as i64).into());
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
                    row_to_chunk_hit(row, trimmed)
                })?;
                for hit in rows.flatten() {
                    if seen.insert(hit.chunk_id.clone()) {
                        hits.push(hit);
                        if hits.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }

        Ok(hits)
    }

    /// Return leading chunks in reading order for broad summary/overview retrieval.
    pub fn list_notebook_chunks_for_sources(
        &self,
        session_id: &str,
        allowed_source_ids: &[String],
        limit: usize,
    ) -> Result<Vec<NotebookChunkHit>> {
        if allowed_source_ids.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 50);
        let conn = self.read_conn();
        let placeholders = vec!["?"; allowed_source_ids.len()].join(", ");
        let sql = format!(
            "SELECT c.id, c.source_id, s.title, c.chunk_index, c.page, c.line_start, c.line_end,
                    c.section_heading, c.text, 0.1 AS score
             FROM notebook_chunks c
             JOIN notebook_sources s ON s.id = c.source_id
             WHERE c.session_id = ?
               AND c.source_id IN ({placeholders})
             ORDER BY s.created_at_ms ASC, c.chunk_index ASC
             LIMIT ?"
        );
        let mut values: Vec<rusqlite::types::Value> =
            Vec::with_capacity(allowed_source_ids.len() + 2);
        values.push(session_id.to_string().into());
        for id in allowed_source_ids {
            values.push(id.clone().into());
        }
        values.push((limit as i64).into());
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), |row| {
                row_to_chunk_hit(row, "")
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

/// Convert free-text query into a safe FTS5 MATCH expression (never allowing syntax injection).
fn build_fts5_query(raw: &str) -> Option<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    if tokens.is_empty() {
        return None;
    }
    tokens.truncate(16);
    let quoted: Vec<String> = tokens
        .into_iter()
        .map(|tok| format!("\"{}\"", tok.replace('"', "\"\"")))
        .collect();
    Some(quoted.join(" OR "))
}

fn extract_substring_terms(raw: &str) -> Vec<String> {
    let mut terms: Vec<String> = raw
        .split_whitespace()
        .map(|s| s.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_'))
        .filter(|s| s.chars().count() >= 2)
        .map(ToOwned::to_owned)
        .collect();
    if terms.is_empty() && raw.chars().count() >= 2 {
        terms.push(raw.to_string());
    }
    terms.truncate(8);
    terms
}

fn escape_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn build_excerpt(text: &str, query: &str, radius: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= radius * 2 {
        return text.trim().to_string();
    }
    let lower_text: Vec<char> = chars.iter().flat_map(|c| c.to_lowercase()).collect();
    let needle = query
        .split_whitespace()
        .find(|w| w.chars().count() >= 2)
        .unwrap_or(query);
    let lower_needle: Vec<char> = needle.chars().flat_map(|c| c.to_lowercase()).collect();
    let pos = if !lower_needle.is_empty() && lower_text.len() == chars.len() {
        lower_text
            .windows(lower_needle.len())
            .position(|w| w == lower_needle.as_slice())
    } else {
        None
    };
    let Some(idx) = pos else {
        let prefix: String = chars.iter().take(radius * 2).collect();
        return format!("{}…", prefix.trim());
    };
    let start = idx.saturating_sub(radius / 2);
    let end = (idx + lower_needle.len() + radius).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use octos_ui_protocol::{CitationRef, WorkMode};

    #[test]
    fn notebook_store_fts5_cjk_scoping_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let (s1, _) = store
            .open_or_create_session(None, "u1", "p1", "/tmp", None, Some("NB 1"))
            .unwrap();
        store
            .update_session_work_mode(&s1.session_id, WorkMode::Notebook)
            .unwrap();
        assert_eq!(
            store
                .get_session(&s1.session_id)
                .unwrap()
                .unwrap()
                .work_mode,
            Some(WorkMode::Notebook)
        );

        let (s2, _) = store
            .open_or_create_session(None, "u2", "p2", "/tmp", None, Some("NB 2"))
            .unwrap();

        let src_a = store
            .create_notebook_source(
                NewNotebookSource {
                    session_id: s1.session_id.clone(),
                    title: "Q3 Report.pdf".into(),
                    kind: NotebookSourceKind::Upload,
                    status: NotebookSourceStatus::Ready,
                    selected: true,
                    mime_type: Some("application/pdf".into()),
                    file_handle: Some("up/abc/Q3_Report.pdf".into()),
                    workspace_path: None,
                    source_url: None,
                    sensitivity_label: Some("Confidential".into()),
                    page_count: Some(2),
                    word_count: 25,
                    error_message: None,
                },
                &[
                    NewNotebookChunk {
                        chunk_index: 0,
                        page: Some(1),
                        line_start: Some(1),
                        line_end: Some(4),
                        section_heading: Some("Revenue".into()),
                        text: "Enterprise annual recurring revenue reached $48M in Q3.".into(),
                    },
                    NewNotebookChunk {
                        chunk_index: 1,
                        page: Some(2),
                        line_start: Some(1),
                        line_end: Some(3),
                        section_heading: Some("本地部署".into()),
                        text: "企业知识库支持本地化部署与细粒度权限审计。".into(),
                    },
                ],
            )
            .unwrap();

        let src_other_session = store
            .create_notebook_source(
                NewNotebookSource {
                    session_id: s2.session_id.clone(),
                    title: "Secret Tenant Doc".into(),
                    kind: NotebookSourceKind::Note,
                    status: NotebookSourceStatus::Ready,
                    selected: true,
                    mime_type: Some("text/markdown".into()),
                    file_handle: None,
                    workspace_path: None,
                    source_url: None,
                    sensitivity_label: None,
                    page_count: None,
                    word_count: 10,
                    error_message: None,
                },
                &[NewNotebookChunk {
                    chunk_index: 0,
                    page: None,
                    line_start: Some(1),
                    line_end: Some(1),
                    section_heading: None,
                    text: "Enterprise annual recurring revenue secret $999M.".into(),
                }],
            )
            .unwrap();

        // FTS5 English retrieval + syntax injection resilience
        let hits = store
            .search_notebook_chunks(
                &s1.session_id,
                std::slice::from_ref(&src_a.id),
                "revenue\" OR (nonexistent*) $48M",
                5,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].page, Some(1));
        assert_eq!(hits[0].source_id, src_a.id);

        // CJK substring retrieval
        let cjk_hits = store
            .search_notebook_chunks(&s1.session_id, std::slice::from_ref(&src_a.id), "知识库", 5)
            .unwrap();
        assert_eq!(cjk_hits.len(), 1);
        assert_eq!(cjk_hits[0].page, Some(2));

        // Cross-session source_id validation fails closed
        assert!(
            store
                .validate_session_source_ids(
                    &s1.session_id,
                    std::slice::from_ref(&src_other_session.id)
                )
                .is_err()
        );

        // Message citations round-trip
        let msg = store
            .append_message(
                &s1.session_id,
                Some("t1"),
                "assistant",
                "Q3 ARR reached $48M [1].",
                None,
                &[],
                &[],
                None,
            )
            .unwrap();
        let cite = CitationRef {
            index: 1,
            source_id: src_a.id.clone(),
            source_title: src_a.title.clone(),
            chunk_id: hits[0].chunk_id.clone(),
            page: Some(1),
            line_start: Some(1),
            line_end: Some(4),
            quote: hits[0].snippet.clone(),
        };
        store
            .set_message_citations(&s1.session_id, &msg.id, std::slice::from_ref(&cite))
            .unwrap();
        let hydrated = store.list_messages_after(&s1.session_id, 0).unwrap();
        assert_eq!(hydrated[0].citations, vec![cite.clone()]);

        // Note CRUD & promotion linkage
        let note = store
            .upsert_notebook_note(
                &s1.session_id,
                None,
                "Key Finding",
                "ARR was $48M [1].",
                &[cite],
            )
            .unwrap();
        let updated_note = store
            .set_notebook_note_promoted_source(&s1.session_id, &note.id, &src_a.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            updated_note.promoted_source_id.as_deref(),
            Some(src_a.id.as_str())
        );

        // Removing source cascades chunks + cleans FTS5 rows via trigger
        assert!(
            store
                .remove_notebook_source(&s1.session_id, &src_a.id)
                .unwrap()
        );
        let after_delete = store
            .search_notebook_chunks(
                &s1.session_id,
                std::slice::from_ref(&src_a.id),
                "revenue",
                5,
            )
            .unwrap();
        assert!(after_delete.is_empty());
    }
}
