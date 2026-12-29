//! Single-session tree branching (`parent_id` DAG + `active_leaf_id` cursor + `branch_summary`).
//!
//! Preserves 100% backward compatibility with legacy linear rows (`parent_id IS NULL`):
//! - `parent_id = Some("")` denotes an explicit root message.
//! - `parent_id = Some("msg_...")` denotes an explicit parent edge.
//! - `parent_id = None` denotes a legacy pre-tree linear row (falls back to prior `seq`).

use std::collections::{HashMap, HashSet};

use eyre::{Result, bail};
use octos_ui_protocol::{
    MessageRecord, SessionTreeGetResult, SessionTreeNode, SessionTreeSwitchResult,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::{Store, now_ms};

/// Explicit sentinel stored in `messages.parent_id` for a root message created under tree mode.
pub(crate) const EXPLICIT_ROOT_PARENT: &str = "";

struct RawTreeRow {
    record: MessageRecord,
    parent_id: Option<String>,
    branch_summary: Option<String>,
}

impl Store {
    fn load_raw_tree_rows(&self, session_id: &str) -> Result<(Option<String>, Vec<RawTreeRow>)> {
        Self::tree_rows(&self.read_conn(), session_id)
    }

    fn tree_rows(
        conn: &rusqlite::Connection,
        session_id: &str,
    ) -> Result<(Option<String>, Vec<RawTreeRow>)> {
        let active_leaf_id: Option<String> = conn
            .query_row(
                "SELECT active_leaf_id FROM sessions WHERE id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, seq, turn_id, role, content, reasoning, tool_calls_json, \
                    media_json, usage_json, created_at_ms, citations_json, parent_id, branch_summary \
             FROM messages WHERE session_id = ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id], |row| {
                let record = crate::session::row_to_message(row)?;
                let parent_id: Option<String> = row.get(12)?;
                let branch_summary: Option<String> = row.get(13)?;
                Ok(RawTreeRow {
                    record,
                    parent_id,
                    branch_summary,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok((active_leaf_id, rows))
    }

    pub fn rollback_session(&self, session_id: &str, to_seq: i64) -> Result<usize> {
        self.rollback_session_with(session_id, to_seq, |_, _| Ok(()))
    }

    /// Only prune a suffix owned exclusively by this branch. The caller may
    /// undo the files of fully removed turns before the database commits.
    pub fn rollback_session_with(
        &self,
        session_id: &str,
        to_seq: i64,
        restore: impl FnOnce(&HashSet<String>, &HashSet<&str>) -> Result<()>,
    ) -> Result<usize> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (leaf, rows) = Self::tree_rows(&tx, session_id)?;
        let Some(leaf) = leaf
            .as_deref()
            .or_else(|| rows.last().map(|r| r.record.id.as_str()))
        else {
            return Ok(0);
        };
        let active = trace_active_path(&rows, leaf);
        let mut new_leaf = None;
        let mut keep = HashSet::new();
        let mut kept_turns = HashSet::new();
        let mut removed_turns = HashSet::new();
        let mut deleted = 0;
        // Children always follow parents, including legacy implicit edges.
        // Traverse backwards so each surviving child protects its ancestry.
        for (i, row) in rows.iter().enumerate().rev() {
            let m = &row.record;
            let on_branch = active.contains(&m.id);
            if on_branch && m.seq <= to_seq && new_leaf.is_none() {
                new_leaf = Some(m.id.as_str());
            }
            if on_branch && m.seq > to_seq && !keep.contains(m.id.as_str()) {
                deleted += tx.execute(
                    "DELETE FROM messages WHERE session_id = ?1 AND id = ?2",
                    params![session_id, m.id],
                )?;
                if let Some(tid) = &m.turn_id {
                    removed_turns.insert(tid.clone());
                }
            } else {
                keep.insert(m.id.as_str());
                if let Some(parent) = row
                    .parent_id
                    .as_deref()
                    .or_else(|| i.checked_sub(1).map(|j| rows[j].record.id.as_str()))
                {
                    keep.insert(parent);
                }
                if let Some(tid) = &m.turn_id {
                    kept_turns.insert(tid.as_str());
                }
            }
        }
        let new_leaf = new_leaf.unwrap_or(EXPLICIT_ROOT_PARENT);
        if leaf == new_leaf {
            return Ok(0);
        }
        tx.execute(
            "UPDATE sessions SET updated_at_ms = ?2, active_leaf_id = ?3,
             pending_branch_summary = NULL WHERE id = ?1",
            params![session_id, now_ms(), new_leaf],
        )?;
        removed_turns.retain(|tid| !kept_turns.contains(tid.as_str()));
        if !removed_turns.is_empty() {
            restore(&removed_turns, &kept_turns)?;
        }
        tx.commit()?;
        if deleted != 0 {
            let remaining = rows
                .iter()
                .filter(|r| keep.contains(r.record.id.as_str()))
                .map(|r| r.record.clone())
                .collect::<Vec<_>>();
            self.rewrite_jsonl(session_id, &remaining);
        }
        Ok(deleted)
    }

    /// Return messages along the session's active branch from root to `active_leaf_id`,
    /// preserving full chronological order and backward compatibility with legacy linear rows.
    pub fn list_active_branch_messages(&self, session_id: &str) -> Result<Vec<MessageRecord>> {
        let (active_leaf_id, rows) = self.load_raw_tree_rows(session_id)?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        // Empty string sentinel means caller explicitly switched to a fresh root before sending.
        if active_leaf_id.as_deref() == Some(EXPLICIT_ROOT_PARENT) {
            return Ok(Vec::new());
        }
        let leaf_id = match active_leaf_id {
            Some(id) if rows.iter().any(|r| r.record.id == id) => id,
            _ => {
                // Legacy session without active_leaf_id: return full linear history.
                return Ok(rows.into_iter().map(|r| r.record).collect());
            }
        };
        let active_ids = trace_active_path(&rows, &leaf_id);
        Ok(rows
            .into_iter()
            .filter(|r| active_ids.contains(&r.record.id))
            .map(|r| r.record)
            .collect())
    }

    /// Return the full message tree for `session_id` with active-path highlights and child counts.
    pub fn get_session_tree(&self, session_id: &str) -> Result<SessionTreeGetResult> {
        let (active_leaf_raw, rows) = self.load_raw_tree_rows(session_id)?;
        let effective_leaf = match active_leaf_raw.as_deref() {
            Some(EXPLICIT_ROOT_PARENT) => None,
            Some(id) if rows.iter().any(|r| r.record.id == id) => Some(id.to_string()),
            _ => rows.last().map(|r| r.record.id.clone()),
        };
        let active_path: HashSet<String> = effective_leaf
            .as_deref()
            .map(|leaf| trace_active_path(&rows, leaf))
            .unwrap_or_default();

        // Compute normalized parent edges (resolving legacy NULL rows linearly).
        let mut resolved_parents: Vec<Option<String>> = Vec::with_capacity(rows.len());
        let mut child_counts: HashMap<String, usize> = HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            let parent = match row.parent_id.as_deref() {
                Some(EXPLICIT_ROOT_PARENT) => None,
                Some(pid) => Some(pid.to_string()),
                None => idx.checked_sub(1).map(|p| rows[p].record.id.clone()),
            };
            if let Some(pid) = parent.as_ref() {
                *child_counts.entry(pid.clone()).or_insert(0) += 1;
            }
            resolved_parents.push(parent);
        }

        let nodes = rows
            .into_iter()
            .zip(resolved_parents)
            .map(|(row, parent_id)| {
                let is_active_path = active_path.contains(&row.record.id);
                let child_count = child_counts.get(&row.record.id).copied().unwrap_or(0);
                SessionTreeNode {
                    id: row.record.id,
                    parent_id,
                    seq: row.record.seq,
                    turn_id: row.record.turn_id,
                    role: row.record.role,
                    preview: preview_text(&row.record.content, 160),
                    branch_summary: row.branch_summary,
                    is_active_path,
                    child_count,
                    created_at: row.record.created_at,
                }
            })
            .collect();

        Ok(SessionTreeGetResult {
            session_id: session_id.to_string(),
            active_leaf_id: effective_leaf,
            nodes,
        })
    }

    /// Move `sessions.active_leaf_id` to `target_message_id` (or `None` for a fresh root branch),
    /// optionally saving a `branch_summary` onto the previous active leaf before switching away.
    pub fn switch_session_branch(
        &self,
        session_id: &str,
        target_message_id: Option<&str>,
        branch_summary: Option<&str>,
    ) -> Result<SessionTreeSwitchResult> {
        self.switch_branch(session_id, target_message_id, branch_summary, false)
    }

    pub fn switch_branch(
        &self,
        session_id: &str,
        target_message_id: Option<&str>,
        branch_summary: Option<&str>,
        inject: bool,
    ) -> Result<SessionTreeSwitchResult> {
        let trimmed_target = target_message_id.map(str::trim).filter(|s| !s.is_empty());
        let trimmed_summary = branch_summary.map(str::trim).filter(|s| !s.is_empty());

        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prev_leaf: Option<String> = tx
            .query_row(
                "SELECT active_leaf_id FROM sessions WHERE id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();

        if let Some(target_id) = trimmed_target {
            let exists: Option<String> = tx
                .query_row(
                    "SELECT id FROM messages WHERE session_id = ?1 AND id = ?2",
                    params![session_id, target_id],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                bail!("message `{target_id}` does not belong to session `{session_id}`");
            }
        }

        if let Some(summary) = trimmed_summary {
            let annotate_id = prev_leaf
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    tx.query_row(
                        "SELECT id FROM messages WHERE session_id = ?1 ORDER BY seq DESC LIMIT 1",
                        params![session_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                });
            if let Some(leaf) = annotate_id {
                tx.execute(
                    "UPDATE messages SET branch_summary = ?3 WHERE session_id = ?1 AND id = ?2",
                    params![session_id, leaf, summary],
                )?;
            }
        }

        let stored_leaf = trimmed_target.unwrap_or(EXPLICIT_ROOT_PARENT);
        tx.execute(
            "UPDATE sessions SET active_leaf_id = ?2, updated_at_ms = ?3,
             pending_branch_summary = ?4 WHERE id = ?1",
            params![
                session_id,
                stored_leaf,
                now_ms(),
                trimmed_summary.filter(|_| inject)
            ],
        )?;
        tx.commit()?;
        drop(conn);

        let messages = self.list_active_branch_messages(session_id)?;
        Ok(SessionTreeSwitchResult {
            session_id: session_id.to_string(),
            active_leaf_id: trimmed_target.map(str::to_owned),
            generated_summary: trimmed_summary.map(str::to_owned),
            messages,
        })
    }

    /// Return the chronological messages on the current active branch that will be left
    /// behind when switching to `target_message_id` (i.e. `active_path \ target_ancestors`).
    pub fn abandoned_branch_messages(
        &self,
        session_id: &str,
        target_message_id: Option<&str>,
    ) -> Result<Vec<MessageRecord>> {
        let (active_leaf_raw, rows) = self.load_raw_tree_rows(session_id)?;
        if rows.is_empty() || active_leaf_raw.as_deref() == Some(EXPLICIT_ROOT_PARENT) {
            return Ok(Vec::new());
        }
        let current_leaf = match active_leaf_raw {
            Some(id) if rows.iter().any(|r| r.record.id == id) => id,
            _ => match rows.last() {
                Some(last) => last.record.id.clone(),
                None => return Ok(Vec::new()),
            },
        };
        let current_path = trace_active_path(&rows, &current_leaf);
        let target_ancestors: HashSet<String> = target_message_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|tid| trace_active_path(&rows, tid))
            .unwrap_or_default();
        Ok(rows
            .into_iter()
            .filter(|r| {
                current_path.contains(&r.record.id) && !target_ancestors.contains(&r.record.id)
            })
            .map(|r| r.record)
            .collect())
    }

    /// Persist a one-shot abandoned-branch summary to inject into the next turn on the new branch.
    pub fn set_pending_branch_summary(
        &self,
        session_id: &str,
        summary: Option<&str>,
    ) -> Result<()> {
        let clean = summary.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE sessions SET pending_branch_summary = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![session_id, clean, now_ms()],
        )?;
        Ok(())
    }

    /// Atomically read and clear any pending abandoned-branch summary for `session_id`.
    pub fn take_pending_branch_summary(&self, session_id: &str) -> Result<Option<String>> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT pending_branch_summary FROM sessions WHERE id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten()
            .map(|s: String| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if existing.is_some() {
            tx.execute(
                "UPDATE sessions SET pending_branch_summary = NULL WHERE id = ?1",
                params![session_id],
            )?;
        }
        tx.commit()?;
        Ok(existing)
    }
}

fn trace_active_path(rows: &[RawTreeRow], leaf_id: &str) -> HashSet<String> {
    let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        by_id.insert(row.record.id.as_str(), idx);
    }
    let mut active = HashSet::new();
    let mut cursor = by_id.get(leaf_id).copied();
    while let Some(idx) = cursor {
        let row = &rows[idx];
        if !active.insert(row.record.id.clone()) {
            break;
        }
        cursor = match row.parent_id.as_deref() {
            Some(EXPLICIT_ROOT_PARENT) => None,
            Some(pid) => by_id.get(pid).copied(),
            None => idx.checked_sub(1),
        };
    }
    active
}

fn preview_text(content: &str, max_chars: usize) -> String {
    let compact: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut iter = compact.char_indices();
    if let Some((byte_idx, _)) = iter.nth(max_chars) {
        format!("{}…", &compact[..byte_idx])
    } else {
        compact
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_session_tree_branches_preserve_sibling_paths_and_summaries() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let (sess, _) = store
            .open_or_create_session(Some("ses_tree"), "u1", "p1", "/tmp", None, Some("Tree"))
            .unwrap();

        let m1 = store
            .append_message(
                &sess.session_id,
                Some("t1"),
                "user",
                "root q",
                None,
                &[],
                &[],
                None,
            )
            .unwrap();
        let m2 = store
            .append_message(
                &sess.session_id,
                Some("t1"),
                "assistant",
                "branch A ans",
                None,
                &[],
                &[],
                None,
            )
            .unwrap();

        // Switch back to m1 with a summary note on branch A (m2).
        let abandoned = store
            .abandoned_branch_messages(&sess.session_id, Some(&m1.id))
            .unwrap();
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].id, m2.id);

        let sw = store
            .switch_session_branch(&sess.session_id, Some(&m1.id), Some("Explored approach A"))
            .unwrap();
        assert_eq!(sw.generated_summary.as_deref(), Some("Explored approach A"));
        store
            .set_pending_branch_summary(&sess.session_id, Some("Explored approach A"))
            .unwrap();
        assert_eq!(
            store
                .take_pending_branch_summary(&sess.session_id)
                .unwrap()
                .as_deref(),
            Some("Explored approach A")
        );
        assert!(
            store
                .take_pending_branch_summary(&sess.session_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(sw.active_leaf_id.as_deref(), Some(m1.id.as_str()));
        assert_eq!(sw.messages.len(), 1);
        assert_eq!(sw.messages[0].id, m1.id);

        // Append branch B off m1.
        let m3 = store
            .append_message(
                &sess.session_id,
                Some("t2"),
                "assistant",
                "branch B ans",
                None,
                &[],
                &[],
                None,
            )
            .unwrap();
        let active_b = store.list_active_branch_messages(&sess.session_id).unwrap();
        assert_eq!(active_b.len(), 2);
        assert_eq!(active_b[0].id, m1.id);
        assert_eq!(active_b[1].id, m3.id);

        // Hydrate pagination (`list_messages_page`) and `fork_session` while on branch B
        // MUST contain ONLY `[m1, m3]` and NEVER mix in abandoned branch A (`m2`)!
        let (paged_b, _, _) = store
            .list_messages_page(&sess.session_id, None, 50)
            .unwrap();
        assert_eq!(
            paged_b
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            vec!["root q", "branch B ans"]
        );
        let forked_b = store
            .fork_session(&sess.session_id, "u1", "p1", None, Some("Forked B"))
            .unwrap();
        let forked_msgs = store
            .list_active_branch_messages(&forked_b.session_id)
            .unwrap();
        assert_eq!(
            forked_msgs
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            vec!["root q", "branch B ans"],
            "fork_session must copy only the active branch and never leak sibling branches"
        );

        let tree = store.get_session_tree(&sess.session_id).unwrap();
        assert_eq!(tree.nodes.len(), 3);
        assert_eq!(tree.active_leaf_id.as_deref(), Some(m3.id.as_str()));
        let n1 = tree.nodes.iter().find(|n| n.id == m1.id).unwrap();
        assert_eq!(n1.child_count, 2);
        assert!(n1.is_active_path);
        let n2 = tree.nodes.iter().find(|n| n.id == m2.id).unwrap();
        assert!(!n2.is_active_path);
        assert_eq!(n2.branch_summary.as_deref(), Some("Explored approach A"));

        // Switch back to branch A (m2).
        let sw_a = store
            .switch_session_branch(&sess.session_id, Some(&m2.id), None)
            .unwrap();
        assert_eq!(sw_a.messages.len(), 2);
        assert_eq!(sw_a.messages[1].id, m2.id);

        // Cross-session message target is rejected.
        let (other, _) = store
            .open_or_create_session(Some("ses_other"), "u1", "p1", "/tmp", None, None)
            .unwrap();
        assert!(
            store
                .switch_session_branch(&other.session_id, Some(&m1.id), None)
                .is_err()
        );
    }
}
