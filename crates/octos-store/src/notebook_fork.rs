//! Session-fork cloning for notebook sources, chunks, FTS5 entries, and notes.

use std::collections::HashMap;

use eyre::Result;
use octos_ui_protocol::{CitationRef, NotebookSourceRecord};
use rusqlite::{TransactionBehavior, params};
use uuid::Uuid;

use crate::notebook::{NewNotebookChunk, insert_chunks_tx};
use crate::{Store, now_ms};

/// ID remap tables returned when cloning a notebook session during `fork_session`.
pub(crate) struct ClonedNotebookMaps {
    pub source_ids: HashMap<String, String>,
    pub chunk_ids: HashMap<String, String>,
}

impl Store {
    /// Clone all notebook sources, chunks, FTS5 entries, and notes into a forked session.
    pub(crate) fn clone_notebook_data_for_fork(
        &self,
        source_session_id: &str,
        target_session_id: &str,
    ) -> Result<ClonedNotebookMaps> {
        let sources = self.list_notebook_sources(source_session_id)?;
        let notes = self.list_notebook_notes(source_session_id)?;
        let mut source_ids = HashMap::new();
        let mut chunk_ids = HashMap::new();
        if sources.is_empty() && notes.is_empty() {
            return Ok(ClonedNotebookMaps {
                source_ids,
                chunk_ids,
            });
        }

        let mut source_chunks: Vec<(NotebookSourceRecord, Vec<(String, NewNotebookChunk)>)> =
            Vec::with_capacity(sources.len());
        {
            let conn = self.read_conn();
            let mut stmt = conn.prepare(
                "SELECT id, chunk_index, page, line_start, line_end, section_heading, text
                 FROM notebook_chunks
                 WHERE session_id = ?1 AND source_id = ?2
                 ORDER BY chunk_index ASC",
            )?;
            for src in sources {
                let rows = stmt
                    .query_map(params![source_session_id, src.id], |r| {
                        let cidx: i64 = r.get(1)?;
                        let page: Option<i64> = r.get(2)?;
                        let ls: Option<i64> = r.get(3)?;
                        let le: Option<i64> = r.get(4)?;
                        Ok((
                            r.get::<_, String>(0)?,
                            NewNotebookChunk {
                                chunk_index: cidx.max(0) as u32,
                                page: page.and_then(|v| u32::try_from(v).ok()),
                                line_start: ls.and_then(|v| u32::try_from(v).ok()),
                                line_end: le.and_then(|v| u32::try_from(v).ok()),
                                section_heading: r.get(5)?,
                                text: r.get(6)?,
                            },
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                source_chunks.push((src, rows));
            }
        }

        let now = now_ms();
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (src, old_chunks) in source_chunks {
            let new_sid = format!("src_{}", Uuid::now_v7().simple());
            tx.execute(
                "INSERT INTO notebook_sources (
                    id, session_id, title, kind, status, selected, mime_type,
                    file_handle, workspace_path, source_url, sensitivity_label,
                    page_count, chunk_count, word_count, error_message,
                    created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16)",
                params![
                    new_sid,
                    target_session_id,
                    src.title,
                    src.kind.as_str(),
                    src.status.as_str(),
                    i64::from(src.selected),
                    src.mime_type,
                    src.file_handle,
                    src.workspace_path,
                    src.source_url,
                    src.sensitivity_label,
                    src.page_count.map(i64::from),
                    old_chunks.len() as i64,
                    src.word_count as i64,
                    src.error_message,
                    now,
                ],
            )?;
            let plain_chunks: Vec<NewNotebookChunk> =
                old_chunks.iter().map(|(_, c)| c.clone()).collect();
            let new_cids =
                insert_chunks_tx(&tx, target_session_id, &new_sid, &src.title, &plain_chunks)?;
            for ((old_cid, _), new_cid) in old_chunks.into_iter().zip(new_cids) {
                chunk_ids.insert(old_cid, new_cid);
            }
            source_ids.insert(src.id, new_sid);
        }

        for note in notes {
            let new_nid = format!("note_{}", Uuid::now_v7().simple());
            let remapped_cites = remap_citations(&note.citations, &source_ids, &chunk_ids);
            let cites_json = serde_json::to_string(&remapped_cites)?;
            let promoted = note
                .promoted_source_id
                .as_deref()
                .and_then(|old| source_ids.get(old))
                .cloned();
            tx.execute(
                "INSERT INTO notebook_notes (
                    id, session_id, title, content_markdown, citations_json,
                    promoted_source_id, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    new_nid,
                    target_session_id,
                    note.title,
                    note.content_markdown,
                    cites_json,
                    promoted,
                    now,
                ],
            )?;
        }
        tx.commit()?;
        Ok(ClonedNotebookMaps {
            source_ids,
            chunk_ids,
        })
    }
}

pub(crate) fn remap_citations(
    citations: &[CitationRef],
    source_ids: &HashMap<String, String>,
    chunk_ids: &HashMap<String, String>,
) -> Vec<CitationRef> {
    citations
        .iter()
        .map(|c| {
            let mut next = c.clone();
            if let Some(sid) = source_ids.get(&c.source_id) {
                next.source_id = sid.clone();
            }
            if let Some(cid) = chunk_ids.get(&c.chunk_id) {
                next.chunk_id = cid.clone();
            }
            next
        })
        .collect()
}
