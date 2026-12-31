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
        self.save_notebook_note(
            session_id,
            note_id,
            title,
            content_markdown,
            citations,
            None,
        )?
        .ok_or_else(|| eyre!("note not found in session `{session_id}`"))
    }

    /// Return None when the requested note or edit version no longer exists.
    pub fn save_notebook_note(
        &self,
        session_id: &str,
        note_id: Option<&str>,
        title: &str,
        content_markdown: &str,
        citations: &[CitationRef],
        if_updated_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Option<NotebookNoteRecord>> {
        let title = match title.trim() {
            "" => "Untitled Note",
            title => title,
        };
        let citations = serde_json::to_string(citations)?;
        let conn = self.lock_conn();
        if let Some(id) = note_id.map(str::trim).filter(|s| !s.is_empty()) {
            // Successive writes in the same millisecond need distinct versions.
            return Ok(conn
                .query_row(
                    "UPDATE notebook_notes
                     SET title = ?3, content_markdown = ?4, citations_json = ?5,
                         updated_at_ms = MAX(updated_at_ms + 1, ?6)
                     WHERE session_id = ?1 AND id = ?2
                       AND (?7 IS NULL OR updated_at_ms = ?7)
                     RETURNING id, session_id, title, content_markdown, citations_json, promoted_source_id,
                               created_at_ms, updated_at_ms",
                    params![
                        session_id,
                        id,
                        title,
                        content_markdown,
                        citations,
                        now_ms(),
                        if_updated_at.map(|at| at.timestamp_millis())
                    ],
                    row_to_note,
                )
                .optional()?);
        }
        if if_updated_at.is_some() {
            return Ok(None);
        }
        let id = format!("note_{}", Uuid::now_v7().simple());
        let note = conn.query_row(
            "INSERT INTO notebook_notes (
                id, session_id, title, content_markdown, citations_json,
                promoted_source_id, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?6)
             RETURNING id, session_id, title, content_markdown, citations_json, promoted_source_id,
                       created_at_ms, updated_at_ms",
            params![id, session_id, title, content_markdown, citations, now_ms()],
            row_to_note,
        )?;
        Ok(Some(note))
    }

    /// Only the server-created note ID is reserved for automatic voice entries.
    /// Append against the current row, preserving edits, the title and citations.
    pub fn append_voice_note(
        &self,
        session_id: &str,
        title: &str,
        section: &str,
    ) -> Result<NotebookNoteRecord> {
        let id = format!("note_voice_{session_id}");
        let conn = self.lock_conn();
        let note = conn.query_row(
            "INSERT INTO notebook_notes
                (id, session_id, title, content_markdown, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(id) DO UPDATE SET
                content_markdown = notebook_notes.content_markdown || ?6 || excluded.content_markdown,
                updated_at_ms = MAX(notebook_notes.updated_at_ms + 1, excluded.updated_at_ms)
             WHERE notebook_notes.session_id = excluded.session_id
             RETURNING id, session_id, title, content_markdown, citations_json, promoted_source_id,
                       created_at_ms, updated_at_ms",
            params![id, session_id, title, section, now_ms(), "\n\n---\n\n"],
            row_to_note,
        )?;
        Ok(note)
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
             SET promoted_source_id = ?3
             WHERE session_id = ?1 AND id = ?2",
            params![session_id, note_id, source_id],
        )?;
        drop(conn);
        self.get_notebook_note(session_id, note_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_archive_appends_to_current_note_and_leaves_matching_titles_alone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let (session, _) =
            store.open_or_create_session(None, "alice", "alice", "/lake", None, Some("Voice"))?;
        let sid = &session.session_id;
        let user_note = store.upsert_notebook_note(sid, None, "Voice", "my notebook", &[])?;
        let voice = store.append_voice_note(sid, "Voice", "first turn")?;
        assert_ne!(user_note.id, voice.id);
        let citations = [CitationRef {
            index: 1,
            source_id: "src".into(),
            source_title: "Night".into(),
            chunk_id: "page".into(),
            page: Some(1),
            line_start: None,
            line_end: None,
            quote: "stars".into(),
        }];
        let edited =
            store.upsert_notebook_note(sid, Some(&voice.id), "Ideas", "my edit", &citations)?;
        let updated = store.append_voice_note(sid, "Voice", "second turn")?;
        assert!(updated.updated_at > edited.updated_at);
        let stale = store.save_notebook_note(
            sid,
            Some(&voice.id),
            "Ideas",
            "draft without the second turn",
            &[],
            Some(edited.updated_at),
        )?;
        assert!(stale.is_none());
        assert_eq!(
            store
                .get_notebook_note(sid, &voice.id)?
                .unwrap()
                .content_markdown,
            updated.content_markdown
        );
        assert_eq!(updated.title, "Ideas");
        assert_eq!(updated.content_markdown, "my edit\n\n---\n\nsecond turn");
        assert_eq!(updated.citations, citations);
        assert_eq!(
            store.get_notebook_note(sid, &user_note.id)?,
            Some(user_note)
        );
        assert_eq!(store.list_notebook_notes(sid)?.len(), 2);
        Ok(())
    }
}
