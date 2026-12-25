//! SQLite persistence for saved notebook notes and note-to-source promotion links.

use eyre::{Result, eyre};
use octos_ui_protocol::{CitationRef, NotebookNoteRecord};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use crate::{Store, ms_to_utc, now_ms};

fn row_to_note(row: &rusqlite::Row<'_>) -> rusqlite::Result<NotebookNoteRecord> {
    let citations_json: String = row.get(4)?;
    let created_ms: i64 = row.get(6)?;
    let updated_ms: i64 = row.get(7)?;
    Ok(NotebookNoteRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        title: row.get(2)?,
        content_markdown: row.get(3)?,
        citations: serde_json::from_str(&citations_json).unwrap_or_default(),
        promoted_source_id: row.get(5)?,
        created_at: ms_to_utc(created_ms),
        updated_at: ms_to_utc(updated_ms),
    })
}

impl Store {
    pub fn list_notebook_notes(&self, session_id: &str) -> Result<Vec<NotebookNoteRecord>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, title, content_markdown, citations_json, promoted_source_id,
                    created_at_ms, updated_at_ms
             FROM notebook_notes
             WHERE session_id = ?1
             ORDER BY updated_at_ms DESC",
        )?;
        let rows = stmt
            .query_map(params![session_id], row_to_note)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_notebook_note(
        &self,
        session_id: &str,
        note_id: &str,
    ) -> Result<Option<NotebookNoteRecord>> {
        let conn = self.read_conn();
        let row = conn
            .query_row(
                "SELECT id, session_id, title, content_markdown, citations_json, promoted_source_id,
                        created_at_ms, updated_at_ms
                 FROM notebook_notes
                 WHERE session_id = ?1 AND id = ?2",
                params![session_id, note_id],
                row_to_note,
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_notebook_note(
        &self,
        session_id: &str,
        note_id: Option<&str>,
        title: &str,
        content_markdown: &str,
        citations: &[CitationRef],
    ) -> Result<NotebookNoteRecord> {
        let clean_title = title.trim();
        let final_title = if clean_title.is_empty() {
            "Untitled Note"
        } else {
            clean_title
        };
        let citations_json = serde_json::to_string(citations)?;
        let now = now_ms();
        let id = match note_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(existing_id) => {
                let conn = self.lock_conn();
                let updated = conn.execute(
                    "UPDATE notebook_notes
                     SET title = ?3, content_markdown = ?4, citations_json = ?5, updated_at_ms = ?6
                     WHERE session_id = ?1 AND id = ?2",
                    params![
                        session_id,
                        existing_id,
                        final_title,
                        content_markdown,
                        citations_json,
                        now
                    ],
                )?;
                if updated == 0 {
                    eyre::bail!("note `{existing_id}` not found in session `{session_id}`");
                }
                existing_id.to_string()
            }
            None => {
                let new_id = format!("note_{}", Uuid::now_v7().simple());
                let conn = self.lock_conn();
                conn.execute(
                    "INSERT INTO notebook_notes (
                        id, session_id, title, content_markdown, citations_json,
                        promoted_source_id, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?6)",
                    params![
                        new_id,
                        session_id,
                        final_title,
                        content_markdown,
                        citations_json,
                        now
                    ],
                )?;
                new_id
            }
        };
        self.get_notebook_note(session_id, &id)?
            .ok_or_else(|| eyre!("saved notebook note vanished"))
    }

    pub fn delete_notebook_note(&self, session_id: &str, note_id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "DELETE FROM notebook_notes WHERE session_id = ?1 AND id = ?2",
            params![session_id, note_id],
        )?;
        Ok(changed > 0)
    }

    pub fn set_notebook_note_promoted_source(
        &self,
        session_id: &str,
        note_id: &str,
        source_id: &str,
    ) -> Result<Option<NotebookNoteRecord>> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE notebook_notes
             SET promoted_source_id = ?3, updated_at_ms = ?4
             WHERE session_id = ?1 AND id = ?2",
            params![session_id, note_id, source_id, now_ms()],
        )?;
        drop(conn);
        self.get_notebook_note(session_id, note_id)
    }
}
