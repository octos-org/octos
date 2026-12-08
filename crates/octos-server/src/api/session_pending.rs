//! Cross-session inbox index for `session/pending/list` (N192).
//!
//! Pending approvals and questions are read from their contract stores at
//! list time. Failed turns and delivered files have no store, so this index
//! records them as the ledger publishes them. It is process memory: a
//! restart forgets failures and files recorded before it. Every change bumps
//! `revision`; connections that listed the inbox are told which sessions
//! changed on their next housekeeping tick.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use chrono::Utc;
use octos_core::SessionKey;
use octos_ui_protocol::ui_protocol::{TurnId, UiNotification};

const FILES_PER_SESSION: usize = 20;
const CHANGE_LOG: usize = 1024;

#[derive(Clone)]
pub(crate) struct FailedTurn {
    pub(crate) turn_id: TurnId,
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) at_ms: i64,
}

#[derive(Clone)]
pub(crate) struct DeliveredFile {
    pub(crate) cursor: u64,
    pub(crate) turn_id: TurnId,
    pub(crate) path: String,
    pub(crate) at_ms: i64,
}

#[derive(Default)]
struct Inner {
    revision: u64,
    failed: HashMap<SessionKey, FailedTurn>,
    files: HashMap<SessionKey, VecDeque<DeliveredFile>>,
    changes: VecDeque<(u64, SessionKey)>,
}

#[derive(Default)]
pub(crate) struct PendingIndex {
    inner: Mutex<Inner>,
}

impl PendingIndex {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record one published notification.
    pub(crate) fn observe(&self, notification: &UiNotification) {
        let now = Utc::now().timestamp_millis();
        let mut inner = self.lock();
        let session = match notification {
            UiNotification::TurnError(error) if !is_interrupt(&error.code) => {
                inner.failed.insert(
                    error.session_id.clone(),
                    FailedTurn {
                        turn_id: error.turn_id.clone(),
                        code: error.code.clone(),
                        message: error.message.clone(),
                        at_ms: now,
                    },
                );
                &error.session_id
            }
            UiNotification::TurnCompleted(done) => {
                if inner.failed.remove(&done.session_id).is_none() {
                    return;
                }
                &done.session_id
            }
            UiNotification::FileAttached(file) => {
                let cursor = inner.revision + 1;
                let rows = inner.files.entry(file.session_id.clone()).or_default();
                rows.push_back(DeliveredFile {
                    cursor,
                    turn_id: file.turn_id.clone(),
                    path: file.path.clone(),
                    at_ms: now,
                });
                if rows.len() > FILES_PER_SESSION {
                    rows.pop_front();
                }
                &file.session_id
            }
            UiNotification::ApprovalRequested(event) => &event.session_id,
            UiNotification::ApprovalDecided(event) => &event.session_id,
            UiNotification::ApprovalCancelled(event) => &event.session_id,
            UiNotification::ApprovalAutoResolved(event) => &event.session_id,
            UiNotification::UserQuestionRequested(event) => &event.session_id,
            UiNotification::UserQuestionCancelled(event) => &event.session_id,
            _ => return,
        };
        let session = session.clone();
        bump(&mut inner, session);
    }

    /// A question was answered (no ledger event marks it).
    pub(crate) fn touch(&self, session: &SessionKey) {
        bump(&mut self.lock(), session.clone());
    }

    /// The session was opened: its failure and delivered files count as seen.
    pub(crate) fn mark_seen(&self, session: &SessionKey) {
        let mut inner = self.lock();
        let had_failure = inner.failed.remove(session).is_some();
        let had_files = inner.files.remove(session).is_some();
        if had_failure || had_files {
            bump(&mut inner, session.clone());
        }
    }

    pub(crate) fn revision(&self) -> u64 {
        self.lock().revision
    }

    /// Failures and files (after `since`) per session.
    pub(crate) fn snapshot(
        &self,
        since: u64,
    ) -> (
        HashMap<SessionKey, FailedTurn>,
        HashMap<SessionKey, Vec<DeliveredFile>>,
    ) {
        let inner = self.lock();
        let files = inner
            .files
            .iter()
            .map(|(session, rows)| {
                let rows: Vec<_> = rows
                    .iter()
                    .filter(|row| row.cursor > since)
                    .cloned()
                    .collect();
                (session.clone(), rows)
            })
            .filter(|(_, rows)| !rows.is_empty())
            .collect();
        (inner.failed.clone(), files)
    }

    /// Sessions changed after `revision`, or `None` when the log no longer
    /// reaches back that far (the caller should treat everything as changed).
    pub(crate) fn changed_since(&self, revision: u64) -> Option<(u64, Vec<SessionKey>)> {
        let inner = self.lock();
        if inner
            .changes
            .front()
            .is_some_and(|(first, _)| *first > revision + 1)
        {
            return None;
        }
        let mut sessions: Vec<SessionKey> = Vec::new();
        for (_, session) in inner.changes.iter().filter(|(rev, _)| *rev > revision) {
            if !sessions.contains(session) {
                sessions.push(session.clone());
            }
        }
        Some((inner.revision, sessions))
    }
}

fn bump(inner: &mut Inner, session: SessionKey) {
    inner.revision += 1;
    let revision = inner.revision;
    inner.changes.push_back((revision, session));
    if inner.changes.len() > CHANGE_LOG {
        inner.changes.pop_front();
    }
}

fn is_interrupt(code: &str) -> bool {
    matches!(
        code,
        "interrupted" | "cancelled" | "canceled" | "turn_interrupted"
    )
}
