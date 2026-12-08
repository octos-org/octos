//! `session/pending/list` and `session/pending/updated` (N192): what needs a
//! person across every session this connection may open.

use super::*;

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;

/// The session's profile when this connection could `session/open` it.
fn visible_profile(
    state: &AppState,
    connection_profile_id: Option<&str>,
    caller: u64,
    session: &SessionKey,
) -> Option<Option<String>> {
    let profile =
        validate_session_scope(state.server_runtime(), session, None, connection_profile_id)
            .ok()?;
    match persisted_host_session_controller(state, session, profile.as_deref()) {
        Some(Some(host)) if host != caller => None,
        _ => Some(profile),
    }
}

struct Rows<'a> {
    state: &'a AppState,
    connection_profile_id: Option<&'a str>,
    caller: u64,
    visible: HashMap<SessionKey, Option<Option<String>>>,
    rows: HashMap<SessionKey, Value>,
}

impl Rows<'_> {
    /// The session's inbox row, created on first use; `None` when hidden.
    fn row(&mut self, session: &SessionKey) -> Option<&mut Value> {
        let (state, scope, caller) = (self.state, self.connection_profile_id, self.caller);
        let profile = self
            .visible
            .entry(session.clone())
            .or_insert_with(|| visible_profile(state, scope, caller, session))
            .clone()?;
        Some(self.rows.entry(session.clone()).or_insert_with(|| {
            let workspace_root = session_workspace_root_for_profile(
                state.server_runtime(),
                profile.as_deref(),
                session,
            );
            json!({
                "session_id": session.0,
                "profile_id": profile,
                "workspace_root": workspace_root,
                "latest_ms": 0,
                "approvals": [],
                "questions": [],
                "failed": null,
                "files": [],
            })
        }))
    }
}

pub(super) fn handle_session_pending_list(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    contracts: &UiProtocolContractStores,
    connection_profile_id: Option<&str>,
    id: String,
    params: octos_ui_protocol::ui_protocol::SessionPendingListParams,
) {
    let caller = ws.connection_id().0;
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let revision = ledger.pending.revision();
    let (failed, files) = ledger.pending.snapshot(params.since_cursor.unwrap_or(0));
    let mut rows = Rows {
        state,
        connection_profile_id,
        caller,
        visible: HashMap::new(),
        rows: HashMap::new(),
    };
    for approval in contracts.approvals.pending_all() {
        if !pending_approval_visible_to_connection(&contracts.approvals, &approval, caller) {
            continue;
        }
        if let Some(entry) = rows.row(&approval.session_id) {
            entry["approvals"]
                .as_array_mut()
                .into_iter()
                .for_each(|list| {
                    list.push(json!({
                        "approval_id": approval.approval_id,
                        "turn_id": approval.turn_id,
                        "tool_name": approval.tool_name,
                        "title": approval.title,
                    }))
                });
        }
    }
    for question in contracts.user_questions.pending_all() {
        if !pending_question_visible_to_connection(&contracts.user_questions, &question, caller) {
            continue;
        }
        if let Some(entry) = rows.row(&question.session_id) {
            entry["questions"]
                .as_array_mut()
                .into_iter()
                .for_each(|list| {
                    list.push(json!({
                        "question_id": question.question_id,
                        "turn_id": question.turn_id,
                        "title": question.title,
                    }))
                });
        }
    }
    for (session, turn) in failed {
        if let Some(entry) = rows.row(&session) {
            entry["failed"] = json!({
                "turn_id": turn.turn_id,
                "code": turn.code,
                "message": turn.message,
                "at_ms": turn.at_ms,
            });
            entry["latest_ms"] = json!(turn.at_ms);
        }
    }
    for (session, delivered) in files {
        if let Some(entry) = rows.row(&session) {
            let latest = delivered.iter().map(|file| file.at_ms).max().unwrap_or(0);
            entry["files"] = delivered
                .into_iter()
                .map(
                    |file| json!({"turn_id": file.turn_id, "path": file.path, "at_ms": file.at_ms}),
                )
                .collect();
            let current = entry["latest_ms"].as_i64().unwrap_or(0);
            entry["latest_ms"] = json!(current.max(latest));
        }
    }
    let mut sessions: Vec<Value> = rows.rows.into_values().collect();
    sessions.sort_by(|a, b| {
        b["latest_ms"]
            .as_i64()
            .cmp(&a["latest_ms"].as_i64())
            .then_with(|| a["session_id"].as_str().cmp(&b["session_id"].as_str()))
    });
    sessions.truncate(limit);
    *ws.pending_watch.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((revision, connection_profile_id.map(str::to_owned)));
    send_aux_rpc_result(
        ws,
        id,
        octos_ui_protocol::ui_protocol::methods::SESSION_PENDING_LIST,
        json!({ "sessions": sessions, "next_cursor": revision }),
    );
}

/// Housekeeping tick: tell a connection that listed the inbox which of its
/// visible sessions changed since. `session_ids: null` means "re-list
/// everything" (the change log no longer reaches back far enough).
pub(super) fn emit_pending_updates(ws: &WsConnection, state: &AppState, ledger: &UiProtocolLedger) {
    let mut watch = ws.pending_watch.lock().unwrap_or_else(|e| e.into_inner());
    let Some((seen, profile)) = watch.clone() else {
        return;
    };
    if ledger.pending.revision() == seen {
        return;
    }
    let caller = ws.connection_id().0;
    let (revision, sessions) = match ledger.pending.changed_since(seen) {
        Some((revision, changed)) => {
            let visible: Vec<String> = changed
                .into_iter()
                .filter(|session| {
                    visible_profile(state, profile.as_deref(), caller, session).is_some()
                })
                .map(|session| session.0)
                .collect();
            (revision, Some(visible))
        }
        None => (ledger.pending.revision(), None),
    };
    *watch = Some((revision, profile));
    if sessions.as_ref().is_some_and(Vec::is_empty) {
        return;
    }
    let _ = send_raw_notification_ephemeral(
        ws,
        octos_ui_protocol::ui_protocol::methods::SESSION_PENDING_UPDATED,
        json!({ "revision": revision, "session_ids": sessions }),
    );
}
