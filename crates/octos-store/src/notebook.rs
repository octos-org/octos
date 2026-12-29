//! SQLite + FTS5 persistence for notebook sources, indexed chunks, and session fork cloning.

use std::collections::HashSet;

use eyre::{Result, eyre};
use octos_ui_protocol::{NotebookSourceKind, NotebookSourceRecord, NotebookSourceStatus};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::notebook_search::index_text_for_fts;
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

pub(crate) fn insert_chunks_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    source_id: &str,
    title: &str,
    chunks: &[NewNotebookChunk],
) -> Result<Vec<String>> {
    let indexed_title = index_text_for_fts(title);
    let mut ids = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let chunk_id = format!("chk_{}", Uuid::now_v7().simple());
        tx.execute(
            "INSERT INTO notebook_chunks (
                id, source_id, session_id, chunk_index, page, line_start, line_end, section_heading, text
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                chunk_id,
                source_id,
                session_id,
                i64::from(chunk.chunk_index),
                chunk.page.map(i64::from),
                chunk.line_start.map(i64::from),
                chunk.line_end.map(i64::from),
                chunk.section_heading,
                chunk.text,
            ],
        )?;
        let indexed_heading = chunk
            .section_heading
            .as_deref()
            .map(index_text_for_fts)
            .unwrap_or_default();
        let indexed_body = index_text_for_fts(&chunk.text);
        tx.execute(
            "INSERT INTO notebook_chunks_fts (
                chunk_id, source_id, session_id, title, section_heading, text
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                chunk_id,
                source_id,
                session_id,
                indexed_title,
                indexed_heading,
                indexed_body,
            ],
        )?;
        ids.push(chunk_id);
    }
    Ok(ids)
}

impl Store {
    /// Insert a notebook source and its indexed chunks (including CJK-indexed FTS5 rows) atomically.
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
        insert_chunks_tx(&tx, &input.session_id, &source_id, title, chunks)?;
        tx.execute(
            "UPDATE sessions SET updated_at_ms = ?2 WHERE id = ?1",
            params![input.session_id, now],
        )?;
        tx.commit()?;
        drop(conn);

        self.get_notebook_source(&input.session_id, &source_id)?
            .ok_or_else(|| eyre!("created notebook source vanished"))
    }

    /// Replace title, chunks, and word count of an existing source (e.g. re-syncing a promoted note).
    pub fn replace_notebook_source_content(
        &self,
        session_id: &str,
        source_id: &str,
        title: &str,
        word_count: usize,
        chunks: &[NewNotebookChunk],
    ) -> Result<Option<NotebookSourceRecord>> {
        let title = title.trim();
        if title.is_empty() {
            eyre::bail!("source title cannot be empty");
        }
        let now = now_ms();
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE notebook_sources
             SET title = ?3, status = 'ready', chunk_count = ?4, word_count = ?5,
                 error_message = NULL, updated_at_ms = ?6
             WHERE session_id = ?1 AND id = ?2",
            params![
                session_id,
                source_id,
                title,
                chunks.len() as i64,
                word_count as i64,
                now,
            ],
        )?;
        if updated == 0 {
            return Ok(None);
        }
        tx.execute(
            "DELETE FROM notebook_chunks_fts WHERE session_id = ?1 AND source_id = ?2",
            params![session_id, source_id],
        )?;
        tx.execute(
            "DELETE FROM notebook_chunks WHERE session_id = ?1 AND source_id = ?2",
            params![session_id, source_id],
        )?;
        insert_chunks_tx(&tx, session_id, source_id, title, chunks)?;
        tx.commit()?;
        drop(conn);
        self.get_notebook_source(session_id, source_id)
    }

    /// List all notebook sources belonging to `session_id` in deterministic creation order.
    pub fn list_notebook_sources(&self, session_id: &str) -> Result<Vec<NotebookSourceRecord>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, title, kind, status, selected, mime_type,
                    file_handle, workspace_path, source_url, sensitivity_label,
                    page_count, chunk_count, word_count, error_message,
                    created_at_ms, updated_at_ms
             FROM notebook_sources
             WHERE session_id = ?1
             ORDER BY created_at_ms ASC, id ASC",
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

    /// Return `true` if `session_id` references `file_handle` in `notebook_sources`.
    pub fn session_has_notebook_file_handle(
        &self,
        session_id: &str,
        file_handle: &str,
    ) -> Result<bool> {
        let conn = self.read_conn();
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM notebook_sources
                 WHERE session_id = ?1 AND file_handle = ?2
                 LIMIT 1",
                params![session_id, file_handle],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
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
            let indexed_title = index_text_for_fts(&next_title);
            tx.execute(
                "UPDATE notebook_chunks_fts SET title = ?3 WHERE session_id = ?1 AND source_id = ?2",
                params![session_id, source_id, indexed_title],
            )?;
        }
        tx.commit()?;
        drop(conn);
        self.get_notebook_source(session_id, source_id)
    }

    /// Remove a notebook source, its FTS5 rows, and clear any dangling `promoted_source_id`.
    pub fn remove_notebook_source(&self, session_id: &str, source_id: &str) -> Result<bool> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM notebook_chunks_fts WHERE session_id = ?1 AND source_id = ?2",
            params![session_id, source_id],
        )?;
        tx.execute(
            "UPDATE notebook_notes SET promoted_source_id = NULL
             WHERE session_id = ?1 AND promoted_source_id = ?2",
            params![session_id, source_id],
        )?;
        let changed = tx.execute(
            "DELETE FROM notebook_sources WHERE session_id = ?1 AND id = ?2",
            params![session_id, source_id],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Return IDs of all ready & selected sources in `session_id`.
    pub fn list_selected_source_ids(&self, session_id: &str) -> Result<Vec<String>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id FROM notebook_sources
             WHERE session_id = ?1 AND selected = 1 AND status = 'ready'
             ORDER BY created_at_ms ASC, id ASC",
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use octos_ui_protocol::{CitationRef, WorkMode};

    #[test]
    fn notebook_store_fts5_cjk_bigrams_diversity_chunks_and_fork() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let (s1, _) = store
            .open_or_create_session(None, "u1", "p1", "/tmp", None, Some("NB 1"))
            .unwrap();
        store
            .update_session_work_mode(&s1.session_id, WorkMode::Notebook)
            .unwrap();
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
                        text: "Enterprise annual recurring revenue reached $48.5M in Q3-2026."
                            .into(),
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

        let src_b = store
            .create_notebook_source(
                NewNotebookSource {
                    session_id: s1.session_id.clone(),
                    title: "Security Appendix.md".into(),
                    kind: NotebookSourceKind::Note,
                    status: NotebookSourceStatus::Ready,
                    selected: true,
                    mime_type: Some("text/markdown".into()),
                    file_handle: None,
                    workspace_path: None,
                    source_url: None,
                    sensitivity_label: None,
                    page_count: None,
                    word_count: 15,
                    error_message: None,
                },
                &[NewNotebookChunk {
                    chunk_index: 0,
                    page: None,
                    line_start: Some(1),
                    line_end: Some(2),
                    section_heading: Some("Audit".into()),
                    text: "SOC2 Type II controls cover annual recurring revenue systems.".into(),
                }],
            )
            .unwrap();

        let src_other = store
            .create_notebook_source(
                NewNotebookSource {
                    session_id: s2.session_id.clone(),
                    title: "Secret Tenant Doc".into(),
                    kind: NotebookSourceKind::Note,
                    status: NotebookSourceStatus::Ready,
                    selected: true,
                    mime_type: None,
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

        // FTS5 English retrieval + syntax injection resilience + punctuation identifier ($48.5M)
        let hits = store
            .search_notebook_chunks(
                &s1.session_id,
                &[src_a.id.clone(), src_b.id.clone()],
                "what is revenue\" OR (nonexistent*) $48.5M",
                5,
            )
            .unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].source_id, src_a.id);
        assert_eq!(hits[0].page, Some(1));

        // CJK bigram recall: "本地部署" MUST match "本地化部署" via FTS5 bigrams!
        let cjk_hits = store
            .search_notebook_chunks(
                &s1.session_id,
                std::slice::from_ref(&src_a.id),
                "本地部署",
                5,
            )
            .unwrap();
        assert_eq!(cjk_hits.len(), 1);
        assert_eq!(cjk_hits[0].page, Some(2));

        // Round-robin overview includes BOTH src_a and src_b (no starvation)
        let overview = store
            .search_notebook_chunks(&s1.session_id, &[src_a.id.clone(), src_b.id.clone()], "", 2)
            .unwrap();
        let overview_sources: HashSet<&str> =
            overview.iter().map(|h| h.source_id.as_str()).collect();
        assert_eq!(overview_sources.len(), 2);

        // Chunk neighborhood read for Source Verifier
        let window = store
            .read_notebook_source_chunks(
                &s1.session_id,
                None,
                Some(&cjk_hits[0].chunk_id),
                1,
                0,
                10,
            )
            .unwrap()
            .unwrap();
        assert_eq!(window.total_chunks, 2);
        assert_eq!(window.chunks.len(), 2);
        assert_eq!(
            window.highlight_chunk_id.as_deref(),
            Some(cjk_hits[0].chunk_id.as_str())
        );

        // Cross-session validation fails closed
        assert!(
            store
                .validate_session_source_ids(&s1.session_id, std::slice::from_ref(&src_other.id))
                .is_err()
        );

        // Atomic message+citations + note + fork preserves sources, notes, and remapped citations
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
        let _msg = store
            .append_message_with_citations(crate::NewMessage {
                session_id: &s1.session_id,
                turn_id: Some("t1"),
                role: "assistant",
                content: "Q3 ARR reached $48.5M [1].",
                reasoning: None,
                tool_calls: &[],
                media: &[],
                usage: None,
                citations: std::slice::from_ref(&cite),
            })
            .unwrap();
        let note = store
            .upsert_notebook_note(
                &s1.session_id,
                None,
                "Key Finding",
                "ARR $48.5M [1]",
                &[cite],
            )
            .unwrap();
        let _ = store
            .set_notebook_note_promoted_source(&s1.session_id, &note.id, &src_a.id)
            .unwrap();

        let forked = store
            .fork_session(&s1.session_id, "u1", "p1", None, Some("Forked NB"))
            .unwrap();
        let forked_sources = store.list_notebook_sources(&forked.session_id).unwrap();
        assert_eq!(forked_sources.len(), 2);
        let forked_notes = store.list_notebook_notes(&forked.session_id).unwrap();
        assert_eq!(forked_notes.len(), 1);
        assert_ne!(
            forked_notes[0].promoted_source_id.as_deref(),
            Some(src_a.id.as_str())
        );
        assert!(forked_notes[0].promoted_source_id.is_some());
        let forked_msgs = store.list_messages_after(&forked.session_id, 0).unwrap();
        assert_eq!(forked_msgs[0].citations.len(), 1);
        assert_ne!(forked_msgs[0].citations[0].source_id, src_a.id);

        // Removing source clears dangling promoted_source_id and cleans FTS5
        assert!(
            store
                .remove_notebook_source(&s1.session_id, &src_a.id)
                .unwrap()
        );
        let note_after = store
            .get_notebook_note(&s1.session_id, &note.id)
            .unwrap()
            .unwrap();
        assert_eq!(note_after.promoted_source_id, None);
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
