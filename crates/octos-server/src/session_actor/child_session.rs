//! The lifecycle of child sessions as their parent gateway session records
//! it: the notes written into the parent's history when a child is spawned or
//! ends, and the counters that go with them.

use super::*;

pub(super) const CHILD_SESSION_HISTORY_COPY: usize = 6;

pub(super) fn child_session_lifecycle_kind_label(kind: ChildSessionLifecycleKind) -> &'static str {
    match kind {
        ChildSessionLifecycleKind::Spawned => "spawned",
        ChildSessionLifecycleKind::Completed => "completed",
        ChildSessionLifecycleKind::RetryableFailed => "retryable_failed",
        ChildSessionLifecycleKind::TerminalFailed => "terminal_failed",
    }
}

pub(super) fn record_child_session_lifecycle(
    kind: ChildSessionLifecycleKind,
    outcome: &'static str,
) {
    counter!(
        "octos_child_session_lifecycle_total",
        "kind" => child_session_lifecycle_kind_label(kind).to_string(),
        "outcome" => outcome.to_string()
    )
    .increment(1);
}

pub(super) fn child_session_spawn_note(payload: &ChildSessionLifecyclePayload) -> String {
    let mut lines = vec![
        format!(
            "[Background child session created for \"{}\"]",
            payload.task_label
        ),
        format!("Parent session: {}", payload.parent_session_key),
        format!("Child session: {}", payload.child_session_key),
    ];
    if let Some(ref workflow_kind) = payload.workflow_kind {
        lines.push(format!("Workflow: {workflow_kind}"));
    }
    if let Some(ref phase) = payload.current_phase {
        lines.push(format!("Phase: {phase}"));
    }
    lines.push(format!("Instruction: {}", payload.instruction));
    lines.join("\n")
}

pub(super) fn child_session_terminal_state(
    kind: ChildSessionLifecycleKind,
) -> Option<ChildSessionTerminalState> {
    match kind {
        ChildSessionLifecycleKind::Completed => Some(ChildSessionTerminalState::Completed),
        ChildSessionLifecycleKind::RetryableFailed => {
            Some(ChildSessionTerminalState::RetryableFailure)
        }
        ChildSessionLifecycleKind::TerminalFailed => {
            Some(ChildSessionTerminalState::TerminalFailure)
        }
        ChildSessionLifecycleKind::Spawned => None,
    }
}

pub(super) fn child_session_failure_action_label(
    action: ChildSessionFailureAction,
) -> &'static str {
    match action {
        ChildSessionFailureAction::Retry => "retry",
        ChildSessionFailureAction::Escalate => "escalate",
    }
}

pub(super) fn persisted_child_session_failure_action(
    action: ChildSessionFailureAction,
) -> PersistedChildSessionFailureAction {
    match action {
        ChildSessionFailureAction::Retry => PersistedChildSessionFailureAction::Retry,
        ChildSessionFailureAction::Escalate => PersistedChildSessionFailureAction::Escalate,
    }
}

pub(super) fn child_session_terminal_note(
    payload: &ChildSessionLifecyclePayload,
    join_state: ChildSessionJoinState,
) -> String {
    let mut lines = vec![match payload.kind {
        ChildSessionLifecycleKind::Completed => {
            format!("Background task \"{}\" completed.", payload.task_label)
        }
        ChildSessionLifecycleKind::RetryableFailed => {
            format!(
                "Background task \"{}\" failed and may be retried.",
                payload.task_label
            )
        }
        ChildSessionLifecycleKind::TerminalFailed => {
            format!("Background task \"{}\" failed.", payload.task_label)
        }
        ChildSessionLifecycleKind::Spawned => {
            format!("Background task \"{}\" spawned.", payload.task_label)
        }
    }];
    if let Some(ref workflow_kind) = payload.workflow_kind {
        lines.push(format!("Workflow: {workflow_kind}"));
    }
    if let Some(ref phase) = payload.current_phase {
        lines.push(format!("Phase: {phase}"));
    }
    lines.push(format!(
        "Join state: {}",
        match join_state {
            ChildSessionJoinState::Joined => "joined",
            ChildSessionJoinState::Orphaned => "orphaned",
        }
    ));
    if let Some(action) = payload.failure_action {
        lines.push(format!(
            "Failure action: {}",
            child_session_failure_action_label(action)
        ));
        lines.push(
            match action {
                ChildSessionFailureAction::Retry => {
                    "Next step: retry from the parent session when prerequisites recover."
                }
                ChildSessionFailureAction::Escalate => {
                    "Next step: escalate to the parent session or user; do not blindly retry."
                }
            }
            .to_string(),
        );
    }
    if !payload.output_files.is_empty() {
        lines.push("Output files:".to_string());
        lines.extend(payload.output_files.iter().map(|path| format!("- {path}")));
    }
    if let Some(ref error) = payload.error {
        lines.push(format!("Error: {error}"));
    }
    lines.join("\n")
}

pub(super) async fn persist_child_session_lifecycle(
    data_dir: &Path,
    payload: &ChildSessionLifecyclePayload,
) -> eyre::Result<bool> {
    let parent_key = SessionKey(payload.parent_session_key.clone());
    let child_key = SessionKey(payload.child_session_key.clone());
    let parent_exists = SessionHandle::try_session_exists(data_dir, &parent_key)?;
    let spawned = matches!(payload.kind, ChildSessionLifecycleKind::Spawned);
    if spawned || parent_exists {
        SessionHandle::fork_from_parent_if_missing(
            data_dir,
            &parent_key,
            &child_key,
            CHILD_SESSION_HISTORY_COPY,
        )
        .await?;
    }
    let mut child = SessionHandle::try_open(data_dir, &child_key)?;
    let mut contract = ChildSessionContract {
        task_id: payload.task_id.clone(),
        task_label: payload.task_label.clone(),
        parent_session_key: payload.parent_session_key.clone(),
        child_session_key: payload.child_session_key.clone(),
        workflow_kind: payload.workflow_kind.clone(),
        current_phase: payload.current_phase.clone(),
        terminal_state: None,
        join_state: None,
        joined_at: None,
        failure_action: None,
        error: None,
        output_files: Vec::new(),
    };
    let has_note = |child: &SessionHandle, role: MessageRole, note: &str| {
        child
            .session()
            .messages
            .iter()
            .any(|message| message.role == role && message.content == note)
    };
    let outcome = if spawned {
        let note = child_session_spawn_note(payload);
        if !has_note(&child, MessageRole::System, &note) {
            child.add_message(Message::system(note)).await?;
        }
        "persisted"
    } else {
        let join_state = if parent_exists {
            ChildSessionJoinState::Joined
        } else {
            ChildSessionJoinState::Orphaned
        };
        let note = child_session_terminal_note(payload, join_state.clone());
        if !has_note(&child, MessageRole::Assistant, &note) {
            // PR F (M8.10): the child session terminal note is a
            // synthetic Assistant row injected by the lifecycle
            // helper. Use the linear-channel fallback to derive a
            // thread_id from the child's history (or synthesize
            // a UUIDv7 if the child is brand new).
            let tid = fallback_thread_id_for_assistant(&child.session().messages);
            let note_msg = Message::assistant_with_thread(note, octos_core::ThreadId::new(tid));
            child.add_message(note_msg).await?;
        }
        contract.terminal_state = Some(
            child_session_terminal_state(payload.kind)
                .expect("terminal child lifecycle should have a state"),
        );
        contract.join_state = Some(join_state);
        contract.joined_at = parent_exists.then(chrono::Utc::now);
        contract.failure_action = payload
            .failure_action
            .map(persisted_child_session_failure_action);
        contract.error = payload.error.clone();
        contract.output_files = payload.output_files.clone();
        if parent_exists { "joined" } else { "orphaned" }
    };
    // Canonical locked path: a contract write is a whole-file
    // read-modify-write, and every fanout child stamps the SHARED
    // parent session — two children terminating together with their
    // own stale handles silently erase each other's contract (the
    // stuck-un-Joined race; in the terminal case the loser's contract
    // reverted to pre-terminal). The helper holds the per-key persist
    // lock across open→mutate→rewrite.
    let _ = octos_bus::session::upsert_child_contract_through_canonical_path(
        data_dir,
        &child_key,
        contract.clone(),
    )
    .await?;
    if parent_exists {
        let _ = octos_bus::session::upsert_child_contract_through_canonical_path(
            data_dir,
            &parent_key,
            contract,
        )
        .await?;
    }
    record_child_session_lifecycle(payload.kind, outcome);
    Ok(parent_exists)
}
