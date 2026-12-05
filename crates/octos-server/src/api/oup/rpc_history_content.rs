//! Session rollback/fork/append/btw, thread graphs, and REST-to-WS memory/content/cron/router handlers.

use super::*;

pub(super) fn hydrate_replays_tool_payload(envelope: &EnvelopeV2) -> bool {
    matches!(
        envelope.payload,
        PayloadV2::ToolStart { .. } | PayloadV2::ToolProgress { .. } | PayloadV2::ToolEnd { .. }
    )
}

/// `session/rollback` — conversation-only rewind. Drops the last `num_turns`
/// user turns from the session (persisted + in-memory), persists an idempotent
/// append-only marker, and returns the trimmed thread projected exactly like
/// `session/hydrate` (messages + threads + turns + cursor).
///
/// Scoped / resolved identically to [`handle_session_hydrate`]. Rejected when a
/// turn is in progress for the session (rewinding under an active turn would
/// race the writer). NOTHING outside the conversation transcript is touched —
/// no git, worktree, or workspace file state.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_session_rollback(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    active_turns: &SharedActiveTurns,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    id: String,
    params: SessionRollbackParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::SESSION_ROLLBACK;
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }
    // `num_turns` must be >= 1 — a zero-turn rollback is a no-op the client
    // should never send.
    if params.num_turns < 1 {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!("{method}: num_turns must be >= 1"))
                .with_data(json!({ "kind": "invalid_num_turns" })),
        );
        return;
    }

    // Snapshot the ledger once for the trimmed-thread projection's cursor +
    // turn overlay (mirrors the hydrate handler).
    let Some(sessions) = resolve_sessions_for_lookup(
        state,
        connection_profile_id,
        routed_profile_id,
        &params.session_id,
    )
    .await
    else {
        let _ = send_rpc_error(
            ws,
            Some(id),
            runtime_unavailable_error("Sessions not available"),
        );
        return;
    };
    let (replayed, head_cursor) = match ledger.snapshot_with_cursor(&params.session_id, None) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    };


    // Guard: refuse to rewind while a turn is in flight for this session.
    // Detected via the same process-global active-turn registry the
    // turn/hydrate handlers consult. Checked before taking the sessions lock so
    // we never hold two locks at once.
    if active_turn_sessions(active_turns)
        .await
        .contains(&params.session_id)
    {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!(
                "{method}: a turn is in progress; interrupt it before rolling back"
            ))
            .with_data(json!({ "kind": "turn_in_progress" })),
        );
        return;
    }

    // Apply the rollback (marker + in-memory trim) and project the trimmed
    // thread while holding the sessions lock, so the projection reflects the
    // post-trim snapshot.
    let (dropped_turns, messages, threads, orphans) = {
        let mut sessions_guard = sessions.lock().await;
        // Reject unknown sessions per the hydrate error model — we do NOT
        // auto-create on rollback.
        if !sessions_guard.session_known(&params.session_id) {
            drop(sessions_guard);
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::unknown_session(params.session_id.0.clone()),
            );
            return;
        }
        let dropped_turns = match sessions_guard
            .rollback_last_n_user_turns(&params.session_id, params.num_turns)
            .await
        {
            Ok(dropped) => dropped,
            Err(error) => {
                drop(sessions_guard);
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::internal_error(format!("{method}: {error}")),
                );
                return;
            }
        };
        let data_dir = sessions_guard.data_dir();
        let session = sessions_guard.get_or_create(&params.session_id).await;
        // Rebuild context after the canonical rollback marker commits. Exact
        // history coverage also rejects the old future if this reset is
        // interrupted, but the explicit reset immediately retires its
        // summaries, cache epoch and transition lineage. Mirrors the actor's
        // reset_context_manager_from_history path.
        let mut rebuilt_context = crate::context_manager::ContextManager::from_session_history(
            params.session_id.to_string(),
            None,
            &session.messages,
        );
        rebuilt_context.set_recovery_state(crate::context_manager::ContextRecoveryState::Rebuilt);
        rebuilt_context.mark_ledger_rebuilt();
        if let Err(error) = persist_appui_context_snapshot(
            state.server_runtime(),
            &data_dir,
            &params.session_id,
            &rebuilt_context,
        ) {
            warn!(
                session = %params.session_id,
                %error,
                "session/rollback: failed to persist rebuilt context ledger"
            );
        }
        publish_appui_context_status(state.server_runtime(), &params.session_id, &rebuilt_context);
        // Same message projection as `handle_session_hydrate` for a
        // non-negotiated client: seqs are the trimmed transcript's indices.
        let record_features = ws.snapshot_live_features();
        let messages = session
            .messages
            .iter()
            .zip(hydrated_tool_names(&session.messages))
            .enumerate()
            // UPCR-2026-RF506E103: same visibility rule as `session/hydrate`.
            .filter(|(_, (msg, _))| hydrate_shows_row(msg, record_features))
            .map(|(seq, (msg, tool_name))| HydratedMessage {
                seq: seq as u64,
                role: msg.role.as_str().to_owned(),
                content: msg.content.clone(),
                turn_id: None,
                thread_id: msg.thread_id.clone(),
                client_message_id: msg.client_message_id.clone(),
                persisted_at: msg.timestamp,
                message_id: None,
                source: None,
                reasoning_content: None,
                media: msg.media.clone(),
                tool_call_id: msg.tool_call_id.clone(),
                tool_name: tool_name.map(str::to_owned),
                tool_calls: hydrated_tool_calls(msg),
                peer_message: workspace_team::message_record(msg),
                // UPCR-2026-086: rollback's thread rows share the hydrate
                // shape; the rollback path scans no retained references, so
                // the outcome stays unknown rather than guessed.
                is_error: None,
            })
            .collect::<Vec<_>>();
        let (threads, orphans) = build_thread_graph_entries(session);
        (dropped_turns, messages, threads, orphans)
    };
    let _ = orphans;

    // Turn projection reuses the exact hydrate helper over the trimmed threads.
    // The `replayed` snapshot was taken PRE-trim, so it still carries lifecycle
    // + canonical projection events for the just-rolled-back turns. Scope the
    // projected turns to the SURVIVING threads (codex P2): a turn belongs to the
    // trimmed thread iff its `thread_id` — surfaced from the ledger's
    // projection envelope rows — is still present among the trimmed threads.
    // Without this, `thread.turns` would leak lifecycle state for dropped turns
    // even though `messages`/`threads` are trimmed.
    let surviving_thread_ids: std::collections::HashSet<&str> = threads
        .iter()
        .map(|entry| entry.thread_id.as_str())
        .collect();
    let turns = collect_session_turns(&params.session_id, None, active_turns, &replayed, &threads)
        .await
        .into_iter()
        .filter(|turn| {
            turn.thread_id
                .as_deref()
                .is_some_and(|thread_id| surviving_thread_ids.contains(thread_id))
        })
        .collect::<Vec<_>>();

    let thread = SessionHydrateResult {
        message_chunk: None,
        file_mutations: None,
        session_id: params.session_id.clone(),
        cursor: head_cursor,
        context: None,
        context_state: None,
        messages: Some(messages),
        threads: Some(threads),
        turns: Some(turns),
        pending_approvals: None,
        pending_questions: None,
        replayed_envelopes: None,
        replayed_tool_envelopes: None,
        replayed_projection_envelopes: None,
        projection_thread_sequences: None,
        work_mode: None,
    };
    let result = SessionRollbackResult {
        dropped_turns,
        thread,
    };
    send_serialized_rpc_result(ws, id, method, result);
}

/// RAII reservation on a fork child key — released on every exit path.
pub(super) struct ForkReservation {
    pub(super) reservations: Arc<StdMutex<HashSet<(PathBuf, String)>>>,
    pub(super) key: (PathBuf, String),
}

impl ForkReservation {
    /// `None` when another fork to the same child key in the same
    /// sessions dir is in flight.
    pub(super) fn try_acquire(
        runtime: &ServerRuntime,
        sessions_dir: &Path,
        child_key: &SessionKey,
    ) -> Option<Self> {
        // Canonicalized: two managers can reach one on-disk dir through
        // different spellings (`..` segments, symlinked data_dir
        // overrides) — distinct PathBufs would defeat the reservation
        // (codex #1613 r3). The dir exists (the manager created it), so
        // canonicalize only fails on races — fall back to the raw path.
        let dir =
            std::fs::canonicalize(sessions_dir).unwrap_or_else(|_| sessions_dir.to_path_buf());
        let key = (dir, child_key.0.clone());
        let reservations = Arc::clone(&runtime.fork_reservations);
        let inserted = reservations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone());
        inserted.then_some(Self { reservations, key })
    }
}

impl Drop for ForkReservation {
    fn drop(&mut self) {
        let mut set = self.reservations.lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&self.key);
    }
}

/// `session/fork` — branch a NEW session off an existing one, copying
/// the tail of its history (web parity P3: the book's documented fork
/// affordance had no wire surface for the SPA; `SessionManager::fork`
/// existed but had no production caller). MUTATING: writes the child
/// session (parent tracked via `parent_key`).
/// Whether `session` is a session of a host-owned app peer (`peer-<slug>` of
/// a host-bound peer) or any request-context (`peerctx-…`) session. Fails
/// closed: an unresolvable profile counts as bound for a `peer-` topic.
pub(super) fn session_is_app_peer_bound(
    state: &Arc<AppState>,
    session: &SessionKey,
    connection_profile_id: Option<&str>,
) -> bool {
    let Some(topic) = session.topic() else {
        return false;
    };
    if topic.starts_with(crate::peers::app_binding::PEER_CONTEXT_TOPIC_PREFIX) {
        return true;
    }
    let Some(slug) = topic.strip_prefix("peer-") else {
        return false;
    };
    let profile_id = raw_scoped_llm_profile_id(None, Some(session), connection_profile_id).ok();
    match resolve_profile_data_dir(state, profile_id.as_deref()) {
        Ok((_, data_dir)) => {
            crate::peers::app_binding::peer_is_host_owned(&data_dir.join("peers"), slug)
        }
        Err(_) => true,
    }
}

pub(super) async fn handle_session_fork(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    id: String,
    params: octos_ui_protocol::ui_protocol::SessionForkParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::SESSION_FORK;
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }
    // UPCR-2026-035: a fork drops the topic, so a forked app-peer session
    // would lose its binding (workspace, memory namespace, tool set) while
    // keeping a copy of the app's history. Refused for every caller.
    if session_is_app_peer_bound(state, &params.session_id, connection_profile_id) {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!(
                "{method}: a host-owned app peer's session cannot be forked (the fork would \
                 lose the app binding); open a new request context with peer/context/open"
            ))
            .with_data(json!({ "kind": "app_peer_fork_refused" })),
        );
        return;
    }
    // The child chat-id becomes a filesystem path component and a wire
    // session key half — hold it to the same charset as topic names.
    if let Err(reason) = octos_bus::validate_topic_name(&params.new_chat_id) {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!("{method}: invalid new_chat_id: {reason}"))
                .with_data(json!({ "kind": "invalid_new_chat_id" })),
        );
        return;
    }

    let Some(sessions) = resolve_sessions_for_lookup(
        state,
        connection_profile_id,
        routed_profile_id,
        &params.session_id,
    )
    .await
    else {
        let _ = send_rpc_error(
            ws,
            Some(id),
            runtime_unavailable_error("Sessions not available"),
        );
        return;
    };

    let resolved_profile_id = params
        .session_id
        .profile_id()
        .map(ToOwned::to_owned)
        .or_else(|| {
            connection_profile_id
                .or(routed_profile_id)
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            state
                .server_runtime()
                .session_open_profiles
                .lookup(&params.session_id)
        });
    let (new_key, copied, inherit, fork_profile) = {
        let mut sessions_guard = sessions.lock().await;
        // Reserve the child key across the whole check-then-write: the
        // durable `session_known` check below cannot see a concurrent
        // fork's child (a DIFFERENT parent's manager) until its write
        // lands. Scoped to this manager's sessions dir — the on-disk
        // collision domain (RAII — released on return).
        let candidate_key = params.session_id.fork_child(&params.new_chat_id);
        let Some(_reservation) = ForkReservation::try_acquire(
            state.server_runtime(),
            sessions_guard.sessions_dir(),
            &candidate_key,
        ) else {
            drop(sessions_guard);
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params(format!(
                    "{method}: a fork to '{candidate_key}' is already in flight"
                ))
                .with_data(json!({ "kind": "child_exists" })),
            );
            return;
        };
        // Mirror rollback's error model: fork of an unknown session is
        // an error, not an auto-create.
        if !sessions_guard.session_known(&params.session_id) {
            drop(sessions_guard);
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::unknown_session(params.session_id.0.clone()),
            );
            return;
        }
        // Refuse to clobber an existing session under the child key.
        // `SessionKey::fork_child` is the SAME rule `SessionManager::fork`
        // applies, so the pre-check guards exactly the key fork writes.
        let candidate = params.session_id.fork_child(&params.new_chat_id);
        if sessions_guard.session_known(&candidate) {
            drop(sessions_guard);
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params(format!(
                    "{method}: a session already exists for '{candidate}'"
                ))
                .with_data(json!({ "kind": "child_exists" })),
            );
            return;
        }
        // Absent copy_messages → the FULL parent history.
        let copy = params
            .copy_messages
            .map(|n| n as usize)
            .unwrap_or(usize::MAX);
        // T-0751 (P1, N13/T-0746): the child inherits the parent's EXPLICIT
        // permission selection — without a record the fresh key falls
        // through to the Code defaults (workspace_write/allow), silently
        // widening a read_only/deny parent. The child's record is persisted
        // BEFORE fork publishes the transcript (a process interruption can
        // never leave a durable child without its record), and the data dir
        // comes from the held guard or the resolved runtime — never a
        // contended fallback to the process cwd. A poisoned parent record
        // refuses the fork; an orphan record after a failed fork is inert
        // (it keys a session that does not exist).
        let expected_child = params.session_id.fork_child(&params.new_chat_id);
        let fork_profile = expected_child
            .profile_id()
            .map(ToOwned::to_owned)
            .or_else(|| resolved_profile_id.clone());
        // alan0x r3: after a restart the in-memory store is cold — a parent
        // whose explicit selection lives only on disk must still be
        // inherited. Load the durable record on a warm-cache miss; a poisoned
        // record fails closed either way.
        let inherit_data_dir = resolve_session_profile_runtime(state, fork_profile.as_deref())
            .map(|runtime| runtime.data_dir.clone())
            .unwrap_or_else(|| sessions_guard.data_dir());
        let parent_state = session_permission_profiles()
            .get_state_explicit(&params.session_id, fork_profile.as_deref())
            .map(Some)
            .unwrap_or_else(|| {
                crate::runtime::session_permissions::load_session_permission(
                    &inherit_data_dir,
                    fork_profile.as_deref(),
                    &params.session_id,
                )
                .transpose()
            });
        let inherit = match parent_state {
            Some(parent_state) => {
                let stored = match parent_state {
                    Ok(stored) => stored,
                    Err(error) => {
                        drop(sessions_guard);
                        let _ = send_rpc_error(
                            ws,
                            Some(id),
                            RpcError::internal_error(format!(
                                "{method}: failed to read the parent's permission profile: {}",
                                error.detail
                            ))
                            .with_data(json!({ "kind": "fork_permission_inherit_failed" })),
                        );
                        return;
                    }
                };
                let data_dir = resolve_session_profile_runtime(state, fork_profile.as_deref())
                    .map(|runtime| runtime.data_dir.clone())
                    .unwrap_or_else(|| sessions_guard.data_dir());
                let key = expected_child.clone();
                let profile = fork_profile.clone();
                let persisted = tokio::task::spawn_blocking(move || {
                    crate::runtime::session_permissions::persist_session_permission(
                        &data_dir,
                        profile.as_deref(),
                        &key,
                        stored,
                    )
                })
                .await;
                if !matches!(persisted, Ok(Ok(()))) {
                    drop(sessions_guard);
                    let _ = send_rpc_error(
                        ws,
                        Some(id),
                        RpcError::internal_error(format!(
                            "{method}: failed to inherit the parent's permission profile"
                        ))
                        .with_data(json!({ "kind": "fork_permission_inherit_failed" })),
                    );
                    return;
                }
                Some(stored)
            }
            None => None,
        };
        // alan0x r5 (P1): with no parent selection to inherit, clear any
        // ORPHAN record a crashed earlier fork left for this child key
        // BEFORE the transcript is published — a crash between publish and
        // a post-hoc clear would leave a live child stuck on a stale
        // profile, and a clear failure is refused rather than logged.
        if inherit.is_none() {
            let orphan_key = candidate_key.clone();
            let orphan_profile = fork_profile.clone();
            let data_dir = inherit_data_dir.clone();
            let cleared = tokio::task::spawn_blocking(move || {
                crate::runtime::session_permissions::clear_session_permission(
                    &data_dir,
                    orphan_profile.as_deref(),
                    &orphan_key,
                )
            })
            .await;
            if !matches!(cleared, Ok(Ok(()))) {
                drop(sessions_guard);
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::internal_error(format!(
                        "{method}: failed to clear a stale permission record for the child"
                    ))
                    .with_data(json!({ "kind": "fork_permission_inherit_failed" })),
                );
                return;
            }
        }
        let copied_upper = {
            let parent = sessions_guard.get_or_create(&params.session_id).await;
            parent.messages.len().min(copy)
        };
        match sessions_guard
            .fork(&params.session_id, &params.new_chat_id, copy)
            .await
        {
            Ok(new_key) => (new_key, copied_upper as u32, inherit, fork_profile),
            Err(error) => {
                drop(sessions_guard);
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::internal_error(format!("{method}: {error}")),
                );
                return;
            }
        }
    };

    // #2162: `fork_child` of a raw parent id yields a raw child id, which
    // — like a raw open — no later lookup can route on its own. Bind the
    // child to the profile the parent resolved under, with the same guard
    // as `session/open`'s record (a canonical child carries its own
    // profile; an unmaterialized runtime leaves parent and lookups on the
    // shared process-wide manager).
    if new_key.profile_id().is_none() {
        if let Some(profile_id) = resolved_profile_id.as_deref() {
            if resolve_session_profile_runtime(state, Some(profile_id)).is_some() {
                state
                    .server_runtime()
                    .session_open_profiles
                    .record(new_key.clone(), profile_id);
            }
        }
    }

    if let Some(stored) = inherit {
        session_permission_profiles().set(
            new_key.clone(),
            fork_profile.as_deref(),
            stored.selection,
            stored.approval_policy,
        );
    }

    let result = octos_ui_protocol::ui_protocol::SessionForkResult {
        new_session_id: new_key,
        parent_session_id: params.session_id,
        copied_messages: copied,
    };
    send_serialized_rpc_result(ws, id, method, result);
}

/// UPCR-2026-042 `session/append_message` — record-only history write.
///
/// Appends one row through the canonical persist path
/// (`add_message_once_with_seq`) without starting a turn, calling a model,
/// or running a tool. Validation is typed: role/content/source/media rules
/// and the thread-binding matrix (assistant rows bind to an explicit or
/// most-recent-user thread and are REFUSED, not silently minted, when the
/// session has no user row; user rows root their own thread; system rows are
/// not thread-scoped).
pub(super) async fn handle_session_append_message(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    id: String,
    params: SessionAppendMessageParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::SESSION_APPEND_MESSAGE;
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }
    // An empty key would otherwise be auto-created as a session — append is
    // the one history mutator that creates implicitly, so it must refuse the
    // unaddressable form explicitly.
    if params.session_id.0.trim().is_empty() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!("{method}: session_id must not be empty"))
                .with_data(json!({ "kind": "invalid_session_id" })),
        );
        return;
    }

    let role = match params.role.as_str() {
        "user" => MessageRole::User,
        "assistant" => MessageRole::Assistant,
        "system" => MessageRole::System,
        other => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params(format!(
                    "{method}: role must be \"user\", \"assistant\", or \"system\", got '{other}'"
                ))
                .with_data(json!({ "kind": "invalid_role" })),
            );
            return;
        }
    };
    if params.content.trim().is_empty() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!("{method}: content must not be blank"))
                .with_data(json!({ "kind": "invalid_content" })),
        );
        return;
    }
    if params.content.chars().count() > SESSION_APPEND_MESSAGE_MAX_CONTENT_CHARS {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!(
                "{method}: content must be at most {SESSION_APPEND_MESSAGE_MAX_CONTENT_CHARS} chars"
            ))
            .with_data(json!({ "kind": "invalid_content" })),
        );
        return;
    }
    let source = params.source.trim();
    if source.is_empty() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!("{method}: source must not be empty"))
                .with_data(json!({ "kind": "invalid_source" })),
        );
        return;
    }
    if source.chars().count() > SESSION_APPEND_MESSAGE_MAX_SOURCE_CHARS {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!(
                "{method}: source must be at most {SESSION_APPEND_MESSAGE_MAX_SOURCE_CHARS} chars"
            ))
            .with_data(json!({ "kind": "invalid_source" })),
        );
        return;
    }
    if params.media.iter().any(|entry| entry.trim().is_empty()) {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!("{method}: media entries must not be empty"))
                .with_data(json!({ "kind": "invalid_media" })),
        );
        return;
    }
    let client_message_id = params
        .client_message_id
        .as_deref()
        .filter(|cmid| !cmid.is_empty())
        .map(str::to_owned);
    let requested_thread_id = params
        .thread_id
        .as_deref()
        .filter(|thread| !thread.is_empty())
        .map(str::to_owned);
    if requested_thread_id.is_some() && role != MessageRole::Assistant {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!(
                "{method}: thread_id is only valid with role \"assistant\""
            ))
            .with_data(json!({ "kind": "invalid_thread_id" })),
        );
        return;
    }

    // UPCR-2026-053: the label is shown verbatim inside memory-extraction
    // input, so refuse anything that could break that line's framing rather
    // than silently rewriting it.
    let participant = match params.participant.as_deref().map(str::trim) {
        None => None,
        Some(label)
            if role != MessageRole::System
                && !label.is_empty()
                && label.len() <= octos_core::MESSAGE_PARTICIPANT_MAX_BYTES
                && !label
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '[' | ']' | '(' | ')')) =>
        {
            Some(label.to_owned())
        }
        Some(_) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params(format!(
                    "{method}: participant must be a non-empty single-line label of at most {} bytes without brackets, on a user or assistant row",
                    octos_core::MESSAGE_PARTICIPANT_MAX_BYTES
                ))
                .with_data(json!({ "kind": "invalid_participant" })),
            );
            return;
        }
    };

    let message = Message {
        role,
        content: params.content,
        media: params.media,
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
        client_message_id: client_message_id.clone(),
        thread_id: None,
        source: Some(source.to_owned()),
        participant,
        timestamp: Utc::now(),
    };
    // Thread binding is resolved BEFORE the write so the echoed value always
    // describes the durable row: user rows root their own thread (their
    // cmid, else a synthesized UUIDv7 — exactly what the canonical
    // derivation would produce), assistant rows take the explicit binding or
    // derive from the most recent user row below, system rows stay unbound.
    let stamped_thread = match role {
        MessageRole::User => Some(
            client_message_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::now_v7().to_string()),
        ),
        MessageRole::Assistant => requested_thread_id.clone(),
        // Tool messages were rejected above; neither role starts a thread.
        MessageRole::System | MessageRole::Tool => None,
    };

// r11 F-01: the write must follow the binding THIS connection opened
    // (like turn/start, subscribe and hydrate), never the last-opened
    // workspace's global hint. A `session_ref` that this connection never
    // opened is `unknown_session` (no fabricated success); a bare id with
    // no opened binding here that is ambiguous server-side is refused
    // instead of landing on the last-opened workspace.
    let opened = match ws.resolve_open_store(
        state,
        connection_profile_id,
        &params.session_id,
        params.session_ref.as_deref(),
    ) {
        Ok(opened) => opened,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    };
    if opened.is_none() && ledger.ambiguous(&params.session_id) {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(
                "Multiple workspaces share this session ID; select a session_ref",
            )
            .with_data(json!({ "kind": "ambiguous_session" })),
        );
        return;
    }
    let sessions = if let Some(store) = opened {
        store.sessions
    } else {
        let Some(sessions) = resolve_sessions_for_lookup(
            state,
            connection_profile_id,
            routed_profile_id,
            &params.session_id,
        )
        .await
        else {
            let _ = send_rpc_error(
                ws,
                Some(id),
                runtime_unavailable_error("Sessions not available"),
            );
            return;
        };
        sessions
    };

    enum AppendOutcome {
        Committed {
            seq: usize,
            thread_id: Option<String>,
            // Boxed so the small RetryHit variant does not stretch this enum
            // past the large-variant-difference lint (Message alone is ~264B).
            message: Box<Message>,
            data_dir: std::path::PathBuf,
        },
        RetryHit {
            seq: usize,
            thread_id: Option<String>,
        },
    }

    let outcome = {
        let mut sessions_guard =
            match crate::api::session_mutation_proxy::lock_sessions(sessions.clone()).await {
                Ok(guard) => guard,
                Err(_) => {
                    let _ = send_rpc_error(
                        ws,
                        Some(id),
                        runtime_unavailable_error("Session storage is busy; please retry"),
                    );
                    return;
                }
            };
        let mut message = message;
        let mut stamped_thread = stamped_thread;
        if role == MessageRole::Assistant && stamped_thread.is_none() {
            // Linear-history fallback, mirroring `persist_assistant_message`:
            // bind to the most recent user row's thread. A public wire
            // surface must not silently mint threads, so a session with no
            // user row is a typed refusal, not a synthesized binding.
            let derived = sessions_guard
                .load(&params.session_id)
                .await
                .and_then(|session| {
                    session
                        .messages
                        .iter()
                        .rev()
                        .find(|row| matches!(row.role, MessageRole::User))
                        .and_then(|user| {
                            user.thread_id
                                .clone()
                                .or_else(|| user.client_message_id.clone())
                        })
                })
                .filter(|thread| !thread.is_empty());
            let Some(thread) = derived else {
                drop(sessions_guard);
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::invalid_params(format!(
                        "{method}: assistant records need thread_id when the session has no user row"
                    ))
                    .with_data(json!({ "kind": "unbound_thread" })),
                );
                return;
            };
            stamped_thread = Some(thread);
        }
        message.thread_id = stamped_thread.clone();

        let data_dir = sessions_guard.data_dir().to_path_buf();
        match sessions_guard
            .add_message_once_with_receipt(&params.session_id, message.clone())
            .await
        {
            Ok((seq, true, thread_id)) => AppendOutcome::Committed {
                seq,
                thread_id,
                message: Box::new(message),
                data_dir,
            },
            Ok((seq, false, thread_id)) => AppendOutcome::RetryHit { seq, thread_id },
            Err(error) => {
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::internal_error(format!("{method}: persist failed: {error}")),
                );
                return;
            }
        }
    };

    if let AppendOutcome::Committed {
        seq,
        message,
        data_dir,
        ..
    } = &outcome
    {
        if let Err(error) = record_appui_context_manager_external_record(
            state.server_runtime(),
            data_dir,
            &params.session_id,
            message,
            *seq,
        ) {
            warn!(session = %params.session_id.0, %error, "failed to persist external-record context snapshot");
        }
    }

    let (seq, thread_id) = match outcome {
        AppendOutcome::Committed { seq, thread_id, .. } => (seq, thread_id),
        AppendOutcome::RetryHit { seq, thread_id } => (seq, thread_id),
    };
    send_serialized_rpc_result(
        ws,
        id,
        method,
        SessionAppendMessageResult {
            session_id: params.session_id,
            seq: seq as u64,
            thread_id,
        },
    );
}

/// Per UPCR-2026-010: lift the in-memory thread partition onto the wire.
// Connection state, ledger, turn registry, and the caller's profile scope
// arrive as separate per-request pieces — a flat dependency list.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_thread_graph_get(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    _active_turns: &SharedActiveTurns,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    id: String,
    params: ThreadGraphGetParams,
) {
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }

    // Atomic snapshot for `at`/`cursor` consistency. We don't actually
    // need the events here, but the cursor read piggybacks off the same
    // helper so the wire result echoes the head-of-snapshot moment.
    let (_events, head_cursor) = match ledger.snapshot_with_cursor(&params.session_id, None) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    };

    // #919.1: route to the profile's session manager when under profile auth.
    let Some(sessions) = resolve_sessions_for_lookup(
        state,
        connection_profile_id,
        routed_profile_id,
        &params.session_id,
    )
    .await
    else {
        let _ = send_rpc_error(
            ws,
            Some(id),
            runtime_unavailable_error("Sessions not available"),
        );
        return;
    };
    // Reject unknown sessions per UPCR-2026-010 error model.
    {
        let mut sessions_guard = sessions.lock().await;
        if !sessions_guard.session_known(&params.session_id) {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::unknown_session(params.session_id.0.clone()),
            );
            return;
        }
    }
    let (threads, orphans) = {
        let mut sessions_guard = sessions.lock().await;
        let session = sessions_guard.get_or_create(&params.session_id).await;
        build_thread_graph_entries(session)
    };

    // When the caller pinned `at`, echo that cursor; otherwise return the
    // current head. Note: `at` as a true point-in-time projection of the
    // grouping is bounded by what `Session::messages` exposes today;
    // honouring `at` rigorously requires per-seq message snapshots in the
    // session store, which is out of scope for PR G. The wire shape
    // unconditionally reflects the current grouping; future UPCR can add
    // strict point-in-time snapshots if pinning becomes a hard requirement.
    let cursor = params.at.unwrap_or(head_cursor);

    let result = ThreadGraphGetResult {
        session_id: params.session_id,
        cursor,
        threads,
        orphans,
    };
    send_serialized_rpc_result(
        ws,
        id,
        octos_ui_protocol::ui_protocol::methods::THREAD_GRAPH_GET,
        result,
    );
}

/// Per UPCR-2026-011: turn lifecycle introspection backed by the in-memory
/// active-turn registry AND a durable projection from the ledger
/// (`turn/started` + terminal `turn/completed` / `turn/error`). Codex's
/// review asked for the durable backing so a turn the registry has already
/// evicted (e.g. daemon restart, idle eviction) can still surface a
/// non-`unknown` state.
// The handler consults the ledger AND the active-turn registry under the
// caller's profile scope and negotiated features — a flat per-request
// dependency list, not a missing struct.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_turn_state_get(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    active_turns: &SharedActiveTurns,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    params: TurnStateGetParams,
) {
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &params.session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return;
    }

    // UPCR-2026-011: reject `unknown_session` so the client distinguishes
    // "wrong session id" from "session id known but turn missing"
    // (which returns `state: unknown`). When the sessions manager is
    // unavailable we fall through to the default "unknown" path so the
    // RPC remains callable in headless tests.
    //
    // #919.1: route to the profile's session manager when under profile
    // auth so reads see the same store the turn writes used.
    let sessions = resolve_sessions_for_lookup(
        state,
        connection_profile_id,
        routed_profile_id,
        &params.session_id,
    )
    .await;
    if let Some(sessions) = sessions.as_ref() {
        let mut sessions_guard = sessions.lock().await;
        if !sessions_guard.session_known(&params.session_id) {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::unknown_session(params.session_id.0.clone()),
            );
            return;
        }
    }

    // Look up in the active-turn registry first. UPCR-2026-031: whether a
    // start for this turn is mid-admission is read under the SAME registry
    // lock — an admission inserts under this lock before dropping its marker,
    // so a start that finishes on another connection is seen either as
    // admitting or as registered, never as neither.
    let (registry_state, admitting) = {
        let registry = active_turns.lock().await;
        let admitting =
            TurnAdmission::in_progress(state.server_runtime(), &params.session_id, &params.turn_id);
        let registry_state = if let Some(entry) = registry.get(&params.session_id) {
            if entry.turn_id == params.turn_id {
                let state = entry.state.lock().await;
                Some(turn_state_to_lifecycle(&state))
            } else {
                None
            }
        } else {
            None
        };
        (registry_state, admitting)
    };

    // Pull the ledger projection so we can backfill thread_id /
    // started_at / completed_at / committed_seqs even when the registry
    // entry is absent or carries less metadata. Turn-scoped read: the
    // projection only consumes this turn's events, so a poll on a session
    // with a long ledger must not deep-clone the whole ring (#2445).
    let projection = match ledger.snapshot_events_for_turn(&params.session_id, &params.turn_id) {
        Ok(events) => Some(project_turn_from_ledger(&params.turn_id, &events)),
        Err(_) => None,
    };

    // Cross-reference Session::messages for committed_seqs that match the
    // turn_id via thread_id grouping (today the type system does not yet
    // carry typed turn_id on Message; we approximate via the projection's
    // thread_id and the message's stored thread_id).
    let committed_seqs = if let Some(sessions) = sessions.as_ref() {
        let mut sessions_guard = sessions.lock().await;
        let session = sessions_guard.get_or_create(&params.session_id).await;
        let target_thread_id = projection.as_ref().and_then(|p| p.thread_id.clone());
        target_thread_id
            .map(|target| {
                session
                    .messages
                    .iter()
                    .enumerate()
                    .filter(|(_, msg)| msg.thread_id.as_deref() == Some(target.as_str()))
                    .map(|(seq, _)| seq as u64)
                    .collect::<Vec<u64>>()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let (context, context_state) = if features.context_lifecycle_available() {
        appui_context_status_snapshot_for_state(
            state,
            connection_profile_id,
            routed_profile_id,
            &params.session_id,
        )
        .await
    } else {
        (None, None)
    };
    let (context, context_state) = context_snapshot_for_features(context, context_state, features);

    // Combine: registry beats projection for `state` (live truth) but
    // projection backfills metadata. When neither knows the turn, return
    // `unknown` per UPCR-2026-011 (NOT an error).
    let (state_value, started_at, completed_at, completed_at_durable, thread_id) =
        match (registry_state, projection.as_ref()) {
            (Some(state), Some(proj)) => {
                let (completed_at, completed_at_durable) = terminal_times_for_lifecycle(
                    &state,
                    proj.completed_at,
                    proj.completed_at_durable,
                );
                (
                    state,
                    proj.started_at,
                    completed_at,
                    completed_at_durable,
                    proj.thread_id.clone(),
                )
            }
            (Some(state), None) => (state, None, None, None, None),
            (None, Some(proj)) => (
                proj.state.unwrap_or(TurnLifecycleState::Unknown),
                proj.started_at,
                proj.completed_at,
                proj.completed_at_durable,
                proj.thread_id.clone(),
            ),
            (None, None) => (TurnLifecycleState::Unknown, None, None, None, None),
        };

    // UPCR-2026-031: a turn this process neither holds, nor recorded, nor is
    // admitting right now is certainly not running here. Only claimed when
    // the session manager could vouch for the session (headless callers keep
    // the plain UPCR-2026-011 `unknown`).
    // A failed ledger read leaves `projection` as `None`: that is not proof of
    // "no record", so the certainty is withheld.
    let running = (sessions.is_some()
        && registry_state.is_none()
        && projection.as_ref().is_some_and(|p| p.state.is_none())
        && !admitting)
        .then_some(false);

    let result = TurnStateGetResult {
        session_id: params.session_id,
        turn_id: params.turn_id,
        state: state_value,
        context,
        context_state,
        started_at,
        completed_at,
        completed_at_durable,
        thread_id,
        committed_seqs,
        running,
    };
    send_serialized_rpc_result(
        ws,
        id,
        octos_ui_protocol::ui_protocol::methods::TURN_STATE_GET,
        result,
    );
}

/// Releases the per-(profile, session) `session/btw` slot on every exit path
/// (including panics/cancellation) so an error can never wedge the aside.
pub(super) struct BtwInFlightGuard {
    pub(super) in_flight: Arc<StdMutex<HashSet<(String, SessionKey)>>>,
    pub(super) key: (String, SessionKey),
}

impl Drop for BtwInFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut in_flight) = self.in_flight.lock() {
            in_flight.remove(&self.key);
        }
    }
}

/// Test-only provider override so handler tests can exercise the full
/// `session/btw` flow without constructing a `ProfileRuntime`.
#[cfg(test)]
pub(super) fn btw_test_provider_slot() -> &'static StdMutex<Option<Arc<dyn octos_llm::LlmProvider>>>
{
    static SLOT: OnceLock<StdMutex<Option<Arc<dyn octos_llm::LlmProvider>>>> = OnceLock::new();
    SLOT.get_or_init(|| StdMutex::new(None))
}

pub(super) fn btw_test_provider() -> Option<Arc<dyn octos_llm::LlmProvider>> {
    #[cfg(test)]
    if let Ok(slot) = btw_test_provider_slot().lock() {
        if let Some(llm) = slot.as_ref() {
            return Some(llm.clone());
        }
    }
    None
}

/// Clear a turn's draft slot at ADMISSION (synchronously, before the turn task
/// can stream): `turn_id` is client-supplied with no global uniqueness check,
/// so a reused id must start from a clean slate instead of inheriting the
/// prior turn's tail.
pub(super) fn btw_live_draft_clear(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    turn_id: &TurnId,
) {
    if let Ok(mut drafts) = runtime.btw_live_drafts.lock() {
        drafts.remove(&(session_id.clone(), turn_id.clone()));
    }
}

pub(super) const BTW_LIVE_DRAFT_STORE_MAX_TURNS: usize = 64;

pub(super) fn btw_live_draft_append(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    turn_id: &TurnId,
    text: &str,
) {
    let Ok(mut drafts) = runtime.btw_live_drafts.lock() else {
        return;
    };
    let key = (session_id.clone(), turn_id.clone());
    if !drafts.contains_key(&key) && drafts.len() >= BTW_LIVE_DRAFT_STORE_MAX_TURNS {
        // A running turn's draft is part of the other lane's LIVE protocol
        // projection. Evicting it while approvals/questions remain visible in
        // their own stores drops the in-progress row (T-0482). Only terminal
        // drafts are reclaimable; when every entry is live, temporarily exceed
        // the soft cap (bounded by shared_history's RUNNING_TURNS_MAX).
        let evict = drafts
            .keys()
            .find(|(session, turn_id)| {
                !crate::peers::shared_history::running_turn_matches(session, turn_id)
            })
            .cloned();
        if let Some(evict) = evict {
            drafts.remove(&evict);
        }
    }
    let draft = drafts.entry(key).or_default();
    draft.push_str(text);
    if draft.len() > BTW_LIVE_DRAFT_TAIL_CHARS {
        let cut = draft.len() - BTW_LIVE_DRAFT_TAIL_CHARS;
        let cut = draft
            .char_indices()
            .map(|(index, _)| index)
            .find(|index| *index >= cut)
            .unwrap_or(0);
        *draft = draft.split_off(cut);
    }
}

pub(super) fn btw_live_draft_tail(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    turn_id: &TurnId,
) -> String {
    runtime
        .btw_live_drafts
        .lock()
        .ok()
        .and_then(|drafts| drafts.get(&(session_id.clone(), turn_id.clone())).cloned())
        .unwrap_or_default()
}

pub(super) const BTW_TRANSCRIPT_TAIL_MESSAGES: usize = 20;
pub(super) const BTW_TRANSCRIPT_MESSAGE_CHARS: usize = 1_200;
pub(super) const BTW_TRANSCRIPT_CHAR_BUDGET: usize = 16_000;
pub(super) const BTW_ACTIVITY_TAIL_EVENTS: usize = 12;
pub(super) const BTW_LIVE_DRAFT_TAIL_CHARS: usize = 1_200;
pub(super) const BTW_ANSWER_MAX_TOKENS: u32 = 700;
pub(super) const BTW_TIMEOUT_SECS: u64 = 30;

/// Build the two-message prompt for a `session/btw` aside. Pure so the
/// context shape is unit-testable: transcript tail (already limited by the
/// caller) + a short live-activity digest + the question. The system prompt
/// carries the restrictions: no tools, brief answer, ephemeral exchange.
/// The `ChatConfig` for a `session/btw` aside — split out so its cache
/// economics are pinnable in isolation.
pub(super) fn btw_chat_config() -> octos_llm::ChatConfig {
    octos_llm::ChatConfig {
        max_tokens: Some(BTW_ANSWER_MAX_TOKENS),
        temperature: Some(0.2),
        tool_choice: octos_llm::ToolChoice::None,
        // #2194 review: ONE restricted LLM call per aside — the prompt
        // (transcript tail + activity tail + question) is never replayed, so
        // a cache write is pure premium.
        cache_retention: octos_llm::CacheRetention::None,
        ..Default::default()
    }
}

pub(super) fn build_btw_messages(
    transcript_tail: &[Message],
    activity_lines: &[String],
    live_draft_tail: &str,
    question: &str,
) -> Vec<Message> {
    let mut transcript = String::new();
    let mut used = 0usize;
    for message in transcript_tail {
        let content = message.content.trim();
        if content.is_empty() {
            continue;
        }
        let rendered = format!(
            "{}: {}\n",
            message.role.as_str(),
            truncate_for_display(content, BTW_TRANSCRIPT_MESSAGE_CHARS)
        );
        if used + rendered.len() > BTW_TRANSCRIPT_CHAR_BUDGET {
            break;
        }
        used += rendered.len();
        transcript.push_str(&rendered);
    }
    if transcript.is_empty() {
        transcript.push_str("(no messages yet)\n");
    }
    let activity = if activity_lines.is_empty() {
        "- (no live activity)".to_owned()
    } else {
        activity_lines
            .iter()
            .map(|line| format!("- {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let draft = if live_draft_tail.trim().is_empty() {
        String::new()
    } else {
        format!("\n## In-flight answer you are writing right now (tail)\n…{live_draft_tail}\n")
    };
    let prompt = format!(
        "## Recent conversation\n{transcript}\n## Current activity\n{activity}\n{draft}\n## Aside question\n{question}\n"
    );
    vec![
        Message {
            role: MessageRole::System,
            content: "You are the assistant working inside this octos session. The user \
                      asked a QUICK ASIDE question (\"btw, ...\") while your main work \
                      continues in the background. Answer briefly — a few sentences — \
                      from the context provided. You have NO tools in this aside: do not \
                      claim to run commands, read files, or edit anything. If the answer \
                      genuinely needs that, say so and suggest asking again after the \
                      current task finishes. This exchange is ephemeral and will not \
                      join the conversation history."
                .to_owned(),
            media: Vec::new(),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
            client_message_id: None,
            thread_id: None,
            timestamp: Utc::now(),
            source: None,
            participant: None,
        },
        Message {
            role: MessageRole::User,
            content: prompt,
            media: Vec::new(),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
            client_message_id: None,
            thread_id: None,
            timestamp: Utc::now(),
            source: None,
            participant: None,
        },
    ]
}

/// One live-activity digest line per recent ledger notification that says
/// what the session is DOING right now (tool/task/turn lifecycle); chatty
/// stream events (message/reasoning deltas) are skipped.
pub(super) fn btw_activity_line(notification: &UiNotification) -> Option<String> {
    match notification {
        UiNotification::TurnStarted(event) => Some(format!("turn {} started", event.turn_id.0)),
        UiNotification::TurnCompleted(event) => Some(format!("turn {} completed", event.turn_id.0)),
        UiNotification::ToolStarted(event) => Some(format!("tool `{}` running", event.tool_name)),
        UiNotification::ToolCompleted(event) => Some(format!(
            "tool `{}` finished ({})",
            event.tool_name,
            match event.success {
                Some(true) => "ok",
                Some(false) => "failed",
                None => "done",
            }
        )),
        UiNotification::TaskUpdated(event) => {
            Some(format!("task \"{}\" {:?}", event.title, event.state))
        }
        _ => None,
    }
}

/// `session/btw` — answer a quick aside question out-of-band while the
/// session's live turn (if any) keeps running. ONE restricted LLM call: no
/// tools, capped output, hard timeout. The exchange is ephemeral — nothing
/// is appended to the session history and no notification is emitted, so
/// the live turn never sees it; the answer rides only on this RPC result.
///
/// The provider call runs DETACHED (codex round-1 P1): this fn returns as
/// soon as the aside is validated and snapshotted, so the connection's read
/// loop keeps serving interrupts/approvals — and the busy gate actually
/// gates — while the answer (up to 30s) is produced.
// Connection, ledger, turn registry, and the caller's profile scope arrive
// as separate per-request pieces — a flat dependency list.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_session_btw(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    active_turns: &SharedActiveTurns,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    id: String,
    params: SessionBtwParams,
) -> Option<tokio::task::JoinHandle<()>> {
    // Fold the topic into the canonical session key FIRST (codex round-1 P1):
    // the ingress gate scopes `session#topic`, so every lookup/guard below
    // must use the same folded key or a topic-scoped credential could read a
    // differently-scoped session's transcript.
    let session_id = session_key_with_optional_topic(&params.session_id, params.topic.as_deref());
    if let Err(error) = validate_session_scope(
        state.server_runtime(),
        &session_id,
        None,
        connection_profile_id,
    ) {
        send_scope_error(ws, id, error);
        return None;
    }
    let question = params.question.trim().to_owned();
    if question.is_empty() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params("session/btw requires a non-empty question"),
        );
        return None;
    }

    // ONE profile resolution shared by transcript AND provider, with
    // `resolve_sessions_for_lookup`'s exact precedence (session key →
    // connection → routed → the #2162 open binding) — a divergent pair
    // would read one profile's transcript and bill another profile's
    // provider.
    let open_binding_profile = state
        .server_runtime()
        .session_open_profiles
        .lookup(&session_id);
    let active_profile_id = session_id
        .profile_id()
        .or(connection_profile_id)
        .or(routed_profile_id)
        .or(open_binding_profile.as_deref())
        .map(ToOwned::to_owned);

    // Transcript tail from the same store turn persistence writes to
    // (#919.1 routing) — clone under the lock, drop it before the LLM call.
    let transcript_tail = {
        let Some(sessions) = resolve_sessions_for_lookup(
            state,
            connection_profile_id,
            routed_profile_id,
            &session_id,
        )
        .await
        else {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::unknown_session(session_id.0.clone()),
            );
            return None;
        };
        let mut sessions_guard = sessions.lock().await;
        if !sessions_guard.session_known(&session_id) {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::unknown_session(session_id.0.clone()),
            );
            return None;
        }
        let session = sessions_guard.get_or_create(&session_id).await;
        session
            .messages
            .iter()
            .rev()
            .take(BTW_TRANSCRIPT_TAIL_MESSAGES)
            .rev()
            .cloned()
            .collect::<Vec<_>>()
    };

    // One aside per (profile, session) at a time — a second `/btw` while the
    // first is still answering is rejected, not queued.
    // Canonical default-profile key: absent profile means MAIN_PROFILE_ID
    // everywhere else (sessions lookup, runtime resolution) — the busy gate
    // must agree or an unscoped and a _main-routed aside race the same
    // effective session.
    let busy_key = (
        active_profile_id
            .clone()
            .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned()),
        session_id.clone(),
    );
    let btw_in_flight = Arc::clone(&state.server_runtime().btw_in_flight);
    {
        let Ok(mut in_flight) = btw_in_flight.lock() else {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error("btw in-flight registry poisoned"),
            );
            return None;
        };
        if !in_flight.insert(busy_key.clone()) {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_request("a btw aside is already answering for this session")
                    .with_data(json!({ "kind": "btw_busy" })),
            );
            return None;
        }
    }
    let aside_profile_id = busy_key.0.clone();
    let in_flight_guard = BtwInFlightGuard {
        in_flight: btw_in_flight,
        key: busy_key,
    };

    // Everything past validation runs detached — the read loop must not wait
    // out a 30s provider call.
    let ws = ws.clone();
    let state = state.clone();
    let ledger = ledger.clone();
    let active_turns = active_turns.clone();
    let task = tokio::spawn(async move {
        let _in_flight_guard = in_flight_guard;

        // Live-activity digest from the ledger replay window's tail.
        let activity_lines = ledger
            .snapshot_with_cursor(&session_id, None)
            .map(|(replayed, _)| {
                replayed
                    .iter()
                    .filter_map(|event| match &event.event {
                        UiProtocolLedgerEvent::Notification(notification) => {
                            btw_activity_line(notification)
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let activity_tail = activity_lines
            .iter()
            .rev()
            .take(BTW_ACTIVITY_TAIL_EVENTS)
            .rev()
            .cloned()
            .collect::<Vec<_>>();

        // The transcript tail only holds COMMITTED messages; a "what are you
        // working on?" mid-turn needs the answer being written right now.
        // Resolve the session's CURRENT turn through the registry and require
        // a NON-TERMINAL state — `ActiveTurn` entries are deliberately
        // retained in `Terminal(_)` for idempotent interrupts, and a finished
        // turn's leftover tail must not masquerade as in-flight (its text is
        // already in the committed transcript above). TurnId keying then
        // guarantees the tail belongs to exactly that turn — including turns
        // admitted a moment ago whose task has not streamed yet (their fresh
        // TurnId simply has no draft).
        let live_turn_id = {
            let registry = active_turns.lock().await;
            match registry.get(&session_id) {
                Some(entry) => {
                    // Profile check: the registry is process-global and keyed
                    // by bare SessionKey — two profiles' same-named sessions
                    // (supported for bare `web-*` ids) must never cross-read
                    // each other's stream.
                    if entry.profile_id != aside_profile_id {
                        None
                    } else {
                        let state = entry.state.lock().await;
                        if matches!(*state, TurnState::Terminal(_)) {
                            None
                        } else {
                            Some(entry.turn_id.clone())
                        }
                    }
                }
                None => None,
            }
        };
        let live_draft_tail = live_turn_id
            .as_ref()
            .map(|turn_id| btw_live_draft_tail(state.server_runtime(), &session_id, turn_id))
            .unwrap_or_default();

        // The profile's shared provider chain — same profile the transcript
        // came from. `profile_runtime` also carries the data dir for the
        // usage ledger; the test override provides a bare provider only.
        let (llm, profile_runtime): (
            Arc<dyn octos_llm::LlmProvider>,
            Option<Arc<crate::runtime::ProfileRuntime>>,
        ) = match btw_test_provider() {
            Some(llm) => (llm, None),
            None => {
                match ensure_session_profile_runtime(&state, active_profile_id.as_deref()).await {
                    Ok(Some(runtime)) => (runtime.llm.clone(), Some(runtime)),
                    Ok(None) => {
                        let _ = send_rpc_error(
                            &ws,
                            Some(id),
                            RpcError::runtime_not_ready(
                                "no LLM provider available for this session",
                            ),
                        );
                        return;
                    }
                    Err(error) => {
                        let _ = send_rpc_error(&ws, Some(id), error);
                        return;
                    }
                }
            }
        };

        let messages = build_btw_messages(
            &transcript_tail,
            &activity_tail,
            &live_draft_tail,
            &question,
        );
        let config = btw_chat_config();
        // `&[]` tool specs IS the "no tools" restriction — the model cannot
        // call what it is never offered.
        let response = match tokio::time::timeout(
            std::time::Duration::from_secs(BTW_TIMEOUT_SECS),
            llm.chat(&messages, &[], &config),
        )
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                let _ = send_rpc_error(
                    &ws,
                    Some(id),
                    RpcError::internal_error(format!("btw aside failed: {error}")),
                );
                return;
            }
            Err(_elapsed) => {
                let _ = send_rpc_error(
                    &ws,
                    Some(id),
                    RpcError::internal_error(format!(
                        "btw aside timed out after {BTW_TIMEOUT_SECS}s"
                    )),
                );
                return;
            }
        };

        // The answering SLOT's metadata (codex round-1 P2): `llm` is a
        // retry/failover chain, so re-asking `model_id()` after the fact can
        // name the primary lane rather than the fallback that answered.
        let metadata = llm.provider_metadata_for_index(response.provider_index);

        // Paid aside → usage ledger (codex round-1 P2), same shape as AppUI
        // turns but on an aside-specific channel so analytics can split them.
        if let Some(runtime) = profile_runtime.as_ref() {
            match PersistentUsageLedger::open(&runtime.data_dir).await {
                Ok(usage_ledger) => {
                    let model = (!metadata.model.is_empty()).then(|| metadata.model.clone());
                    let estimated_cost_usd =
                        model.as_deref().and_then(model_pricing).map(|pricing| {
                            pricing.cost_with_cache_for_metadata(
                                &metadata,
                                response.usage.input_tokens,
                                response.usage.output_tokens,
                                response.usage.cache_read_tokens,
                                response.usage.cache_write_tokens,
                            )
                        });
                    let cost_source = if estimated_cost_usd.is_some() {
                        UsageCostSource::CatalogEstimate
                    } else {
                        UsageCostSource::Unavailable
                    };
                    let event = UsageEvent::completed_run(
                        active_profile_id
                            .clone()
                            .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned()),
                        session_id.0.clone(),
                        format!("btw-{id}"),
                        (!metadata.provider.is_empty()).then(|| metadata.provider.clone()),
                        model,
                        metadata.endpoint.clone(),
                        u64::from(response.usage.input_tokens),
                        u64::from(response.usage.output_tokens),
                        estimated_cost_usd,
                        cost_source,
                        "appui_btw",
                        None,
                    )
                    .with_cache_read_tokens(u64::from(response.usage.cache_read_tokens))
                    .with_cache_write_tokens(u64::from(response.usage.cache_write_tokens));
                    if let Err(error) = usage_ledger.record(event).await {
                        warn!(
                            session = %session_id.0,
                            error = %error,
                            "failed to record btw aside usage event"
                        );
                    }
                }
                Err(error) => {
                    warn!(
                        session = %session_id.0,
                        error = %error,
                        "usage ledger unavailable; btw aside not recorded"
                    );
                }
            }
        }

        let answer = response
            .content
            .map(|content| content.trim().to_owned())
            .filter(|content| !content.is_empty());
        let Some(answer) = answer else {
            let _ = send_rpc_error(
                &ws,
                Some(id),
                RpcError::internal_error("btw aside returned an empty answer"),
            );
            return;
        };

        let result = octos_ui_protocol::ui_protocol::SessionBtwResult {
            session_id,
            answer,
            model: Some(metadata.model.clone()),
        };
        send_serialized_rpc_result(
            &ws,
            id,
            octos_ui_protocol::ui_protocol::methods::SESSION_BTW,
            result,
        );
    });
    Some(task)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct HydrateIncludeSet {
    pub(super) messages: bool,
    pub(super) complete_messages: bool,
    pub(super) threads: bool,
    pub(super) turns: bool,
    pub(super) pending_approvals: bool,
}

impl HydrateIncludeSet {
    pub(super) fn from_request(include: &[String]) -> Self {
        if include.is_empty() {
            // Empty / absent = include all (UPCR-2026-009).
            return Self {
                messages: true,
                complete_messages: false,
                threads: true,
                turns: true,
                pending_approvals: true,
            };
        }
        let mut set = Self {
            messages: false,
            complete_messages: false,
            threads: false,
            turns: false,
            pending_approvals: false,
        };
        for token in include {
            match token.as_str() {
                hydrate_sections::MESSAGES => set.messages = true,
                hydrate_sections::COMPLETE_MESSAGES => {
                    set.messages = true;
                    set.complete_messages = true;
                }
                hydrate_sections::THREADS => set.threads = true,
                hydrate_sections::TURNS => set.turns = true,
                hydrate_sections::PENDING_APPROVALS => set.pending_approvals = true,
                _ => {} // Unknown tokens silently dropped per UPCR.
            }
        }
        set
    }
}

/// Build the thread-graph projection used by both `session/hydrate` and
/// `thread/graph/get`. Returns `(threads, orphans)`.
pub(super) fn build_thread_graph_entries(
    session: &octos_bus::Session,
) -> (Vec<ThreadGraphEntry>, Vec<u64>) {
    use std::collections::BTreeMap;

    // Group messages by thread_id, recording each message's enumerated
    // index (its `seq` for wire purposes).
    let mut groups: BTreeMap<String, Vec<(u64, &Message)>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut orphans: Vec<u64> = Vec::new();
    for (seq, msg) in session.messages.iter().enumerate() {
        let Some(tid) = msg.thread_id.as_ref() else {
            // System messages have no thread_id; skip them (consistent
            // with `Session::threads()`). Non-system messages without a
            // thread_id are orphans.
            if !matches!(msg.role, MessageRole::System) {
                orphans.push(seq as u64);
            }
            continue;
        };
        if !groups.contains_key(tid) {
            order.push(tid.clone());
        }
        groups
            .entry(tid.clone())
            .or_default()
            .push((seq as u64, msg));
    }

    let mut entries: Vec<ThreadGraphEntry> = Vec::with_capacity(order.len());
    for tid in order {
        let members = groups.remove(&tid).unwrap_or_default();
        // Find the rooting user message (first User in the thread). If
        // there is no user message in the group, the thread is anchored
        // on its first member regardless of role.
        let root = members
            .iter()
            .find(|(_, msg)| matches!(msg.role, MessageRole::User))
            .copied()
            .or_else(|| members.first().copied());
        let Some((root_seq, root_msg)) = root else {
            // Empty group is unreachable but harmless: every key in
            // `groups` was inserted with at least one member.
            continue;
        };
        let message_seqs: Vec<u64> = members.iter().map(|(seq, _)| *seq).collect();
        entries.push(ThreadGraphEntry {
            thread_id: tid,
            root_seq,
            root_client_message_id: root_msg.client_message_id.clone(),
            // The `Message` struct does not carry a typed `turn_id` today
            // (PR-F in the structural plan adds it). Until then, leave the
            // wire field absent for legacy rows.
            turn_id: None,
            message_seqs,
            // Status is populated from the active-turn registry by the
            // turn projection; without a typed `turn_id` link we surface
            // `unknown` here. Sibling UPCR-2026-011 fills in the per-turn
            // detail via `turn/state/get`.
            status: thread_status::UNKNOWN.to_owned(),
        });
    }

    // Sort by root_seq for deterministic output (matches
    // `Session::threads()` chronological ordering).
    entries.sort_by_key(|entry| entry.root_seq);
    orphans.sort_unstable();
    (entries, orphans)
}

/// Translate the in-memory `TurnState` into the wire enum.
pub(super) fn turn_state_to_lifecycle(state: &TurnState) -> TurnLifecycleState {
    match state {
        TurnState::Active => TurnLifecycleState::Active,
        TurnState::Interrupting { .. } => TurnLifecycleState::Interrupting,
        TurnState::Terminal(reason) => match reason {
            TerminalReason::Completed => TurnLifecycleState::Completed,
            TerminalReason::Errored => TurnLifecycleState::Errored,
            TerminalReason::Interrupted => TurnLifecycleState::Interrupted,
        },
    }
}

pub(super) fn send_serialized_rpc_result<T: Serialize>(
    ws: &WsConnection,
    id: String,
    method: &str,
    result: T,
) {
    match serde_json::to_value(result) {
        Ok(result) => {
            let _ = send_rpc_result(ws, id, result);
        }
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!("failed to serialize {method} result: {error}")),
            );
        }
    }
}

// ===================== M12 Phase D-1 dispatchers =====================
//
// Each handler below mirrors a REST endpoint listed in
// `docs/adr/m12-phase-d-auxiliary-rest-to-ws.md`. The strategy is to
// invoke the existing REST handler function directly with the
// connection's snapshotted `HeaderMap` and `AuthIdentity`, then forward
// the resulting JSON body as the WS RPC result. This keeps the
// auxiliary surface fed by exactly one code path (the REST handler in
// `crates/octos-cli/src/api/handlers.rs` /
// `crates/octos-cli/src/api/auth_handlers.rs`), so Phase D-5 retirement
// later does not have to re-validate logic.

/// Per-handler limit for extracting JSON bodies from a REST `Response`.
/// Mirrors `MAX_TEXT_FRAME_BYTES` (1 MiB) so the WS write side cannot
/// be fed a frame the peer would reject as oversize. Truncates with an
/// RPC error if exceeded.
pub(super) const AUX_REST_TO_WS_MAX_BODY_BYTES: usize = MAX_TEXT_FRAME_BYTES;

/// What kind of resource the dispatcher was addressing when a REST 404
/// came back. The bridge uses this to pick the right `RpcError` variant
/// — session-scoped methods surface `UNKNOWN_SESSION` (-32100) so the
/// client can reconcile against its session table; non-session methods
/// (content/profile/system) surface the generic `RESOURCE_NOT_FOUND`
/// (-32170) so a content row miss does not pollute the session error
/// channel.
///
/// Codex review 2026-05-12: the original implementation mapped EVERY
/// REST 404 to `RpcError::unknown_session(format!("{method}: not found"))`,
/// which (a) put the method name into the `session_id` field of the
/// error data and (b) misclassified content/profile 404s as session
/// misses.
#[derive(Debug, Clone)]
pub(super) enum RestResourceContext {
    /// Session-scoped endpoint. `id` is the addressed session id.
    Session { id: String },
    /// Non-session resource. `resource_type` is a short tag
    /// ("content", "profile", ...); `id` is the resource id the
    /// client sent (empty when the request had no addressable id).
    Resource { resource_type: String, id: String },
}

impl RestResourceContext {
    pub(super) fn session(id: impl Into<String>) -> Self {
        Self::Session { id: id.into() }
    }

    pub(super) fn resource(resource_type: impl Into<String>, id: impl Into<String>) -> Self {
        Self::Resource {
            resource_type: resource_type.into(),
            id: id.into(),
        }
    }
}

pub(super) fn rest_status_to_rpc_error(
    method: &str,
    status: axum::http::StatusCode,
    detail: Option<String>,
    context: &RestResourceContext,
) -> RpcError {
    let mut data = serde_json::Map::new();
    data.insert("rest_status".into(), json!(status.as_u16()));
    if let Some(detail) = detail {
        // Cap detail at 2 KiB so error frames stay small even if the
        // REST handler returns a verbose body.
        let mut detail = detail;
        if detail.len() > 2048 {
            octos_core::truncate_utf8(&mut detail, 2048, "…");
        }
        data.insert("detail".into(), json!(detail));
    }
    use axum::http::StatusCode;
    let error = match status {
        // Codex review 2026-05-12: split session-scoped 404 from
        // generic 404. Session-scoped methods echo `session_id` in
        // `data` per spec §10; non-session resources go through the
        // new `RESOURCE_NOT_FOUND` slot so the resource_type + id
        // reach the client without abusing the `session_id` field.
        StatusCode::NOT_FOUND => match context {
            RestResourceContext::Session { id } => RpcError::unknown_session(id.clone()),
            RestResourceContext::Resource { resource_type, id } => {
                RpcError::not_found(resource_type.clone(), id.clone())
            }
        },
        StatusCode::BAD_REQUEST => {
            RpcError::invalid_params(format!("{method}: REST returned 400 bad_request"))
        }
        // Mutation dialogs display RpcError.message, not data.detail. Keep
        // storage failures actionable without echoing an arbitrary proxy body.
        StatusCode::INTERNAL_SERVER_ERROR
            if method == octos_ui_protocol::ui_protocol::methods::SESSION_TITLE_SET =>
        {
            RpcError::internal_error(format!(
                "{method}: could not save session title; please retry"
            ))
        }
        StatusCode::INTERNAL_SERVER_ERROR
            if method == octos_ui_protocol::ui_protocol::methods::SESSION_DELETE =>
        {
            RpcError::internal_error(format!("{method}: could not delete session; please retry"))
        }
        StatusCode::GATEWAY_TIMEOUT | StatusCode::BAD_GATEWAY
            if matches!(
                method,
                octos_ui_protocol::ui_protocol::methods::SESSION_TITLE_SET
                    | octos_ui_protocol::ui_protocol::methods::SESSION_DELETE
            ) =>
        {
            RpcError::runtime_not_ready(format!(
                "{method}: gateway operation outcome is unknown; refresh before retrying"
            ))
        }
        StatusCode::SERVICE_UNAVAILABLE
            if matches!(
                method,
                octos_ui_protocol::ui_protocol::methods::SESSION_TITLE_SET
                    | octos_ui_protocol::ui_protocol::methods::SESSION_DELETE
            ) =>
        {
            RpcError::runtime_not_ready(format!(
                "{method}: session storage is unavailable; please retry"
            ))
        }
        StatusCode::SERVICE_UNAVAILABLE => RpcError::runtime_not_ready(format!(
            "{method}: REST handler not configured on this server"
        )),
        StatusCode::CONFLICT => {
            RpcError::invalid_params(format!("{method}: REST returned 409 conflict"))
        }
        _ => RpcError::internal_error(format!(
            "{method}: REST returned status {}",
            status.as_u16()
        )),
    };
    // Merge the existing data (rest_status + optional detail) with
    // whatever the typed variant already wrote (e.g.
    // `unknown_session.data.kind = "unknown_session"`,
    // `unknown_session.data.session_id = "..."`). Existing keys win so
    // the typed-error contract is preserved.
    let mut merged = data;
    if let Some(Value::Object(existing)) = error.data.clone() {
        for (k, v) in existing {
            merged.insert(k, v);
        }
    }
    error.with_data(Value::Object(merged))
}

/// Forward a parsed JSON body to the WS RPC result channel. Used by
/// every Phase D-1 dispatcher after extracting the REST handler body.
pub(super) fn send_aux_rpc_result(ws: &WsConnection, id: String, method: &str, body: Value) {
    // The body shape MUST match the WS result schema documented in
    // `octos-core/src/ui_protocol.rs`. For methods whose Result wraps
    // the REST body under a single field (e.g. `SessionListResult.sessions`),
    // callers are responsible for constructing that wrapper before
    // invoking this helper; methods whose Result is a direct alias of
    // the REST body pass it through verbatim.
    if let Err(error) = send_rpc_result(ws, id, body) {
        tracing::debug!(
            target: "octos::ui_protocol::ws::aux",
            method = %method,
            ?error,
            "aux REST→WS result send failed"
        );
    }
}

/// Build a synthetic `Path<String>` extractor from the session id in
/// the WS params. Axum's `Path` is a tuple wrapper so we construct it
/// directly via `Path(...)` — the REST handler treats it like an
/// already-extracted route segment.
pub(super) fn axum_path(value: String) -> axum::extract::Path<String> {
    axum::extract::Path(value)
}

pub(super) fn session_query_error_to_rpc(
    method: &str,
    error: &crate::api::handlers::SessionQueryError,
    context: &RestResourceContext,
) -> RpcError {
    rest_status_to_rpc_error(method, error.status(), error.detail(), context)
}

// This WS-to-REST adapter forwards the request headers and auth identity
// alongside the connection state, routed profile scope, and negotiated
// features — a flat dependency list, not a missing struct.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_session_status_get(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    params: SessionStatusGetParams,
) {
    let session_id_str = params.session_id.clone();
    let session_key = status_params_session_key(&params);
    let result = crate::api::handlers::SessionQueryService::new(state.clone())
        .status(headers, identity, &params.session_id, params.topic.clone())
        .await;
    let method = octos_ui_protocol::ui_protocol::methods::SESSION_STATUS_GET;
    let context = RestResourceContext::session(session_id_str);
    match result {
        Ok(mut status) => {
            let (context, context_state) = if features.context_lifecycle_available() {
                appui_context_status_snapshot_for_state(
                    state,
                    connection_profile_id,
                    routed_profile_id,
                    &session_key,
                )
                .await
            } else {
                (None, None)
            };
            let (context, context_state) =
                context_snapshot_for_features(context, context_state, features);
            if let Some(map) = status.as_object_mut() {
                if let Some(context) = &context {
                    map.insert("context".to_owned(), context.clone());
                }
                if let Some(context_state) = &context_state {
                    map.insert("context_state".to_owned(), json!(context_state));
                }
            }
            send_aux_rpc_result(
                ws,
                id,
                method,
                json!({
                    "status": status,
                    "context": context,
                    "context_state": context_state,
                }),
            );
        }
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                session_query_error_to_rpc(method, &error, &context),
            );
        }
    }
}

pub(super) fn status_params_session_key(params: &SessionStatusGetParams) -> SessionKey {
    match params
        .topic
        .as_deref()
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
    {
        Some(topic) => SessionKey(format!("{}#{topic}", params.session_id)),
        None => SessionKey(params.session_id.clone()),
    }
}

pub(super) async fn handle_session_files_list(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    id: String,
    params: SessionFilesListParams,
) {
    let session_id_str = params.session_id.clone();
    let result = crate::api::handlers::SessionQueryService::new(state.clone())
        .files(headers, identity, &params)
        .await;
    let method = octos_ui_protocol::ui_protocol::methods::SESSION_FILES_LIST;
    let context = RestResourceContext::session(session_id_str);
    match result {
        Ok(files) => {
            // UPCR-2026-RDA916EB5: the service returns the full body
            // ({files, next_cursor?}); forward both, keeping the legacy
            // {files} shape when no tree pagination is in play.
            if files.get("files").is_some() {
                send_aux_rpc_result(ws, id, method, files);
            } else {
                send_aux_rpc_result(ws, id, method, json!({ "files": files }));
            }
        }
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                session_query_error_to_rpc(method, &error, &context),
            );
        }
    }
}

pub(super) async fn handle_session_files_read(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    id: String,
    params: SessionFilesReadParams,
) {
    match crate::api::handlers::session_file_read(state, headers, identity, params).await {
        Ok(result) => {
            let _ = send_rpc_result(ws, id, serde_json::to_value(result).unwrap_or_default());
        }
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

pub(super) async fn handle_session_tasks_list(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    id: String,
    params: SessionTasksListParams,
) {
    let session_id_str = params.session_id.clone();
    let result = crate::api::handlers::SessionQueryService::new(state.clone())
        .tasks(headers, identity, &params.session_id, params.topic.clone())
        .await;
    let method = octos_ui_protocol::ui_protocol::methods::SESSION_TASKS_LIST;
    let context = RestResourceContext::session(session_id_str);
    match result {
        Ok(tasks) => {
            send_aux_rpc_result(ws, id, method, json!({ "tasks": tasks }));
        }
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                session_query_error_to_rpc(method, &error, &context),
            );
        }
    }
}

pub(super) async fn handle_session_workspace_get(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    id: String,
    params: SessionWorkspaceGetParams,
) {
    let session_id_str = params.session_id.clone();
    let result = crate::api::handlers::SessionQueryService::new(state.clone())
        .workspace(headers, identity, &params.session_id)
        .await;
    let method = octos_ui_protocol::ui_protocol::methods::SESSION_WORKSPACE_GET;
    let context = RestResourceContext::session(session_id_str);
    match result {
        Ok(contracts) => {
            send_aux_rpc_result(ws, id, method, json!({ "contracts": contracts }));
        }
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                session_query_error_to_rpc(method, &error, &context),
            );
        }
    }
}

pub(super) async fn handle_session_snapshot(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    id: String,
    params: SessionSnapshotParams,
) {
    // Snapshot is a single round trip that collapses the three REST
    // bootstrap calls (status, files, tasks). Run them concurrently
    // and surface the first error.
    let method = octos_ui_protocol::ui_protocol::methods::SESSION_SNAPSHOT;
    let session_id_str = params.session_id.clone();
    let service = crate::api::handlers::SessionQueryService::new(state.clone());
    let status_fut = service.status(headers, identity, &params.session_id, params.topic.clone());
    // Snapshot keeps the legacy flat files shape: no tree params.
    let snapshot_files_params = octos_ui_protocol::ui_protocol::SessionFilesListParams {
        session_id: params.session_id.clone(),
        prefix: None,
        depth: None,
        limit: None,
        cursor: None,
    };
    let files_fut = service.files(headers, identity, &snapshot_files_params);
    let tasks_fut = service.tasks(headers, identity, &params.session_id, params.topic.clone());
    let (status_resp, files_resp, tasks_resp) = tokio::join!(status_fut, files_fut, tasks_fut);
    let status = match status_resp {
        Ok(v) => v,
        Err(error) => {
            let context = RestResourceContext::session(session_id_str.clone());
            let _ = send_rpc_error(
                ws,
                Some(id),
                session_query_error_to_rpc(method, &error, &context),
            );
            return;
        }
    };
    let files = match files_resp {
        Ok(v) => v,
        Err(error) => {
            let context = RestResourceContext::session(session_id_str.clone());
            let _ = send_rpc_error(
                ws,
                Some(id),
                session_query_error_to_rpc(method, &error, &context),
            );
            return;
        }
    };
    let tasks = match tasks_resp {
        Ok(v) => v,
        Err(error) => {
            let context = RestResourceContext::session(session_id_str);
            let _ = send_rpc_error(
                ws,
                Some(id),
                session_query_error_to_rpc(method, &error, &context),
            );
            return;
        }
    };
    send_aux_rpc_result(
        ws,
        id,
        method,
        json!({
            "status": status,
            "files": files,
            "tasks": tasks,
        }),
    );
}

pub(super) async fn handle_session_messages_page(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    id: String,
    params: SessionMessagesPageParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::SESSION_MESSAGES_PAGE;
    let limit = params
        .limit
        .unwrap_or(SESSION_MESSAGES_PAGE_DEFAULT_LIMIT)
        .min(SESSION_MESSAGES_PAGE_MAX_LIMIT);
    let offset = params
        .offset
        .unwrap_or(0)
        .min(SESSION_MESSAGES_PAGE_MAX_OFFSET);
    let pagination = crate::api::handlers::PaginationParams {
        limit,
        offset,
        source: None,
        since_seq: params.since_seq,
        topic: params.topic.clone(),
    };
    let session_id_str = params.session_id.clone();
    let result = crate::api::handlers::SessionQueryService::new(state.clone())
        .messages(headers, identity, &params.session_id, pagination)
        .await;
    // Codex review 2026-05-12: previously, this dispatcher mapped REST
    // 404 to an empty page and dropped REST 503 onto the generic JSON
    // path (which then surfaced `INTERNAL_ERROR`). Both diverged from
    // the REST contract documented at `handlers.rs:767` (gateway
    // proxy 404) and `handlers.rs:783` (standalone fallback 503).
    // Mirror REST faithfully now: 404 → `UNKNOWN_SESSION` with the
    // addressed `session_id` echoed in `data` per spec §10; 503 →
    // `runtime_not_ready` so clients can distinguish "session does
    // not exist" from "server has no gateway wired".
    let context = RestResourceContext::session(session_id_str);
    match result {
        Ok(messages) => {
            let len = messages.as_array().map(|arr| arr.len()).unwrap_or(0);
            let has_more = len == limit;
            let next_offset = offset.saturating_add(len);
            send_aux_rpc_result(
                ws,
                id,
                method,
                json!({
                    "messages": messages,
                    "has_more": has_more,
                    "next_offset": next_offset,
                }),
            );
        }
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                session_query_error_to_rpc(method, &error, &context),
            );
        }
    }
}

pub(super) async fn handle_system_status_get(
    ws: &WsConnection,
    state: &Arc<AppState>,
    id: String,
    _params: SystemStatusGetParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::SYSTEM_STATUS_GET;
    let axum::Json(status) = crate::api::handlers::status(State(state.clone())).await;
    match serde_json::to_value(&status) {
        Ok(value) => send_aux_rpc_result(ws, id, method, json!({ "status": value })),
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!("{method}: serialize status failed: {error}")),
            );
        }
    }
}

pub(super) async fn handle_content_list(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: ContentListParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::CONTENT_LIST;
    let Some(identity) = identity.cloned() else {
        // Web PR #114 contract: SPA bridge listens for close-code 1008 to
        // trigger `crew:auth_expired` (clears token, routes to /login). The
        // RPC envelope alone leaves a stale-token client retrying forever.
        // Codex BLOCK (2026-05-13): close must precede the error envelope so
        // it survives backpressure when only one writer slot is free.
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    // `ContentQuery` deserializes from the same JSON the REST query
    // string built. Forwarding the `filters` object lets clients opt
    // in to category / search / pagination without us redefining the
    // struct here. Null / empty filters fall back to the REST default
    // (`Default::default()`) so `content/list` with `{}` params works
    // identically to `GET /api/my/content` with no query string.
    let filters = if params.filters.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        params.filters
    };
    let query: crate::content_catalog::ContentQuery = match serde_json::from_value(filters) {
        Ok(q) => q,
        Err(err) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params(format!("{method}: invalid filters: {err}")),
            );
            return;
        }
    };
    let result = crate::api::auth_handlers::ContentPreviewService::new(state.clone())
        .list(headers, &identity, query)
        .await;
    match result {
        Ok(value) => match serde_json::to_value(&value) {
            Ok(json_value) => {
                let entries = json_value
                    .get("entries")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let total = json_value.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
                send_aux_rpc_result(
                    ws,
                    id,
                    method,
                    json!({
                        "entries": entries,
                        "total": total,
                    }),
                );
            }
            Err(error) => {
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::internal_error(format!(
                        "{method}: serialize content list failed: {error}"
                    )),
                );
            }
        },
        Err(error) => {
            // `content/list` is a collection endpoint — no
            // addressable id. Use the generic resource context so a
            // (rare) 404 surfaces as `RESOURCE_NOT_FOUND` rather than
            // `UNKNOWN_SESSION`.
            let (status, message) = error.into_parts();
            let context = RestResourceContext::resource("content", "");
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, status, Some(message), &context),
            );
        }
    }
}

pub(super) async fn handle_content_delete(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: ContentDeleteParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::CONTENT_DELETE;
    let Some(identity) = identity.cloned() else {
        // Web PR #114 contract: see `close_ws_with_code` doc-comment. Codex
        // BLOCK (2026-05-13): close before error so it survives writer
        // backpressure when the channel has just one free slot.
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let content_id = params.id.clone();
    let result = crate::api::auth_handlers::delete_my_content(
        State(state.clone()),
        headers.clone(),
        Extension(identity),
        axum_path(params.id),
    )
    .await;
    match result {
        Ok(axum::Json(action)) => {
            send_aux_rpc_result(
                ws,
                id,
                method,
                json!({
                    "deleted": action.ok,
                }),
            );
        }
        Err((status, message)) => {
            // Content row miss → `RESOURCE_NOT_FOUND` with the content
            // id echoed in `data.identifier`. Previously this funnelled
            // through `UNKNOWN_SESSION` and stuffed the method name in
            // the `session_id` slot (codex review 2026-05-12).
            let context = RestResourceContext::resource("content", content_id);
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, status, Some(message), &context),
            );
        }
    }
}

pub(super) async fn handle_content_bulk_delete(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: ContentBulkDeleteParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::CONTENT_BULK_DELETE;
    let Some(identity) = identity.cloned() else {
        // Web PR #114 contract: see `close_ws_with_code` doc-comment. Codex
        // BLOCK (2026-05-13): close before error so it survives writer
        // backpressure when the channel has just one free slot.
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    // Codex review 2026-05-12: reject over-cap bulk-delete requests
    // before they reach the catalog write-lock. The 1 MiB frame limit
    // is a coarser secondary check; this per-method cap keeps a
    // single oversized request from monopolizing the catalog for
    // even a small bounded window. Mirrored in
    // `octos-core::ui_protocol::CONTENT_BULK_DELETE_MAX_IDS`.
    if params.ids.len() > octos_ui_protocol::ui_protocol::CONTENT_BULK_DELETE_MAX_IDS {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!(
                "{method}: ids count {} exceeds maximum of {}",
                params.ids.len(),
                octos_ui_protocol::ui_protocol::CONTENT_BULK_DELETE_MAX_IDS,
            ))
            .with_data(json!({
                "max_ids": octos_ui_protocol::ui_protocol::CONTENT_BULK_DELETE_MAX_IDS,
                "requested_ids": params.ids.len(),
            })),
        );
        return;
    }
    let result = crate::api::auth_handlers::bulk_delete_my_content(
        State(state.clone()),
        headers.clone(),
        Extension(identity),
        axum::Json(crate::api::auth_handlers::BulkDeleteRequest { ids: params.ids }),
    )
    .await;
    match result {
        Ok(axum::Json(action)) => {
            // The REST handler stuffs the count into the user-facing
            // message ("N item(s) deleted."). Parse it back out so the
            // WS shape can return a typed integer per the ADR.
            let deleted = action
                .message
                .as_deref()
                .and_then(|msg| msg.split_whitespace().next())
                .and_then(|first| first.parse::<usize>().ok())
                .unwrap_or(0);
            send_aux_rpc_result(ws, id, method, json!({ "deleted": deleted }));
        }
        Err((status, message)) => {
            // Bulk-delete is a collection operation; no single id is
            // the locus. Surface 404 (which the REST handler should
            // never return for this method) through the generic
            // resource context.
            let context = RestResourceContext::resource("content", "");
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, status, Some(message), &context),
            );
        }
    }
}

/// Per-field JSON-ESCAPED byte budgets for the memory RPC results
/// (codex #1621 r1 P1, tightened r2 P1). The REST panel intentionally
/// serves files up to `memory_panel::MAX_PANEL_FILE_BYTES` (2 MiB), but
/// an RPC result must fit ONE ~1 MiB WS text frame
/// (`MAX_TEXT_FRAME_BYTES`) — without a handler-level bound the
/// outbound framing guard (`preview_oversized_frame`) would splice a
/// head+tail preview into the largest string while the envelope still
/// reports success: silent corruption for a document viewer.
///
/// Budgets are measured in ESCAPED bytes (r2 P1: a flat raw-byte cap
/// under-counts — `serde_json` emits SIX bytes (`\u0001`) for a C0
/// control byte, so a control-heavy file capped by raw length would
/// still serialize past the frame and re-reach the silent preview).
/// `cap_index_by_escaped_len` walks the field with serde_json's actual
/// escaping table, so plain markdown keeps ~the full budget while
/// pathological content is cut exactly where its wire cost hits it.
/// Worst-case wire size is therefore the PLAIN SUM of the budgets:
///   96 (long_term) + 48 (today) + 7×24 (recent) + ~543 (entities —
///   bounded upstream at ≤ MAX_PANEL_ENTITIES=256 rows: summaries
///   ≤ 100 raw bytes (`octos_memory::extract_abstract`) → ≤ 600
///   escaped, names ≤ 255 raw → ≤ 1530 escaped (Unix filenames may
///   carry C0 controls at 6 wire bytes each), + per-row JSON
///   overhead) ≈ 855 KiB, under the frame cap with ~169 KiB margin.
/// Truncation is EXPLICIT: `<field>_truncated` + `<field>_total_bytes`
/// ride beside every capped field; the content itself is a clean UTF-8
/// prefix with NO in-band marker.
pub(super) const MEMORY_RPC_LONG_TERM_BUDGET: usize = 96 * 1024;
pub(super) const MEMORY_RPC_TODAY_BUDGET: usize = 48 * 1024;
pub(super) const MEMORY_RPC_RECENT_NOTE_BUDGET: usize = 24 * 1024;
/// `memory/entity` is a single-document result — it gets the largest
/// budget that still clears the frame cap.
pub(super) const MEMORY_RPC_ENTITY_CONTENT_BUDGET: usize = 384 * 1024;

/// Wire cost of one char in a JSON string per `serde_json`'s escaper:
/// `"` / `\` and the short control escapes (`\b \f \n \r \t`)
/// emit 2 bytes; every other C0 control emits 6 (`\u00XX`); everything
/// else passes through at its UTF-8 length.
pub(super) fn json_escaped_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// Largest raw prefix of `s` whose JSON-ESCAPED length fits
/// `escaped_budget`. Always a char boundary (walks `char_indices`).
pub(super) fn cap_index_by_escaped_len(s: &str, escaped_budget: usize) -> usize {
    let mut used = 0usize;
    for (i, c) in s.char_indices() {
        let cost = json_escaped_len(c);
        if used + cost > escaped_budget {
            return i;
        }
        used += cost;
    }
    s.len()
}

/// Cap the string at `obj[field]` to `budget` ESCAPED bytes (UTF-8
/// boundary, clean prefix — no in-band marker) and record the truth
/// beside it as `<field>_truncated` + `<field>_total_bytes` (always
/// written, false/full-length when the field fit).
pub(super) fn cap_memory_value_field(obj: &mut Value, field: &str, budget: usize) {
    let Some(Value::String(s)) = obj.get_mut(field) else {
        return;
    };
    let total = s.len();
    let cut = cap_index_by_escaped_len(s, budget);
    let truncated = cut < s.len();
    if truncated {
        s.truncate(cut);
    }
    if let Some(map) = obj.as_object_mut() {
        map.insert(format!("{field}_truncated"), json!(truncated));
        map.insert(format!("{field}_total_bytes"), json!(total));
    }
}

/// Apply the per-field budgets to a serialized `MemoryOverviewResponse`.
pub(super) fn apply_memory_overview_budgets(overview: &mut Value) {
    cap_memory_value_field(overview, "long_term", MEMORY_RPC_LONG_TERM_BUDGET);
    cap_memory_value_field(overview, "today", MEMORY_RPC_TODAY_BUDGET);
    if let Some(recent) = overview.get_mut("recent").and_then(Value::as_array_mut) {
        for note in recent {
            cap_memory_value_field(note, "content", MEMORY_RPC_RECENT_NOTE_BUDGET);
        }
    }
}

pub(super) async fn handle_memory_overview(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: MemoryOverviewParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::MEMORY_OVERVIEW;
    let Some(identity) = identity.cloned() else {
        // Web PR #114 contract: see `close_ws_with_code` doc-comment. Codex
        // BLOCK (2026-05-13): close before error so it survives writer
        // backpressure when the channel has just one free slot.
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let profile_id = match resolve_memory_profile_id(
        state,
        headers,
        &identity,
        params.session_id.as_deref(),
        method,
    ) {
        Ok(profile_id) => profile_id,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    };
    let result = crate::api::memory_panel::MemoryQueryService::new(state.clone())
        .overview(&profile_id)
        .await;
    match result {
        Ok(overview) => match serde_json::to_value(&overview) {
            // The REST body is forwarded whole under `overview` (the
            // `system/status.get` wrap pattern) so the WS shape cannot
            // drift from `MemoryOverviewResponse` field by field — then
            // capped per document field so the result fits one WS frame
            // with EXPLICIT flags instead of the framing guard's silent
            // head+tail preview (codex #1621 r1 P1).
            Ok(mut value) => {
                apply_memory_overview_budgets(&mut value);
                send_aux_rpc_result(ws, id, method, json!({ "overview": value }))
            }
            Err(error) => {
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    RpcError::internal_error(format!(
                        "{method}: serialize memory overview failed: {error}"
                    )),
                );
            }
        },
        Err(error) => {
            // Collection-style endpoint — no addressable id. The typed error
            // carries no detail string, matching the former bare status.
            let context = RestResourceContext::resource("memory", "");
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, error.status(), None, &context),
            );
        }
    }
}

pub(super) async fn handle_memory_entity(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: MemoryEntityParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::MEMORY_ENTITY;
    let Some(identity) = identity.cloned() else {
        // Web PR #114 contract: see `close_ws_with_code` doc-comment. Codex
        // BLOCK (2026-05-13): close before error so it survives writer
        // backpressure when the channel has just one free slot.
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let entity_name = params.name.clone();
    let profile_id = match resolve_memory_profile_id(
        state,
        headers,
        &identity,
        params.session_id.as_deref(),
        method,
    ) {
        Ok(profile_id) => profile_id,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    };
    let result = crate::api::memory_panel::MemoryQueryService::new(state.clone())
        .entity(&profile_id, params.name)
        .await;
    match result {
        Ok(entity) => {
            // `ok` is dropped — RPC success is carried by the envelope.
            // Content is capped with an EXPLICIT flag so an over-frame
            // page degrades to a declared prefix, never the framing
            // guard's silent in-band preview (codex #1621 r1 P1).
            let mut content = entity.content;
            let content_total_bytes = content.len();
            let cut = cap_index_by_escaped_len(&content, MEMORY_RPC_ENTITY_CONTENT_BUDGET);
            let content_truncated = cut < content.len();
            if content_truncated {
                content.truncate(cut);
            }
            send_aux_rpc_result(
                ws,
                id,
                method,
                json!({
                    "name": entity.name,
                    "content": content,
                    "content_truncated": content_truncated,
                    "content_total_bytes": content_total_bytes,
                }),
            );
        }
        Err(error) => {
            // Entity page miss → `RESOURCE_NOT_FOUND` with the page name
            // echoed in `data.identifier` (the REST 404 carries no body).
            let context = RestResourceContext::resource("memory_entity", entity_name);
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, error.status(), None, &context),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Recall / Knowledge index: `memory/search`, `memory/load`, `memory/ingest`
// (docs/adr/personal-memory-tiers.md). Auth-bound or explicitly session-bound:
// the identity resolves to a profile through the same `/api/my/*` rules,
// then the profile's live `ProfileRuntime` supplies the `RecallStore`, the
// bank `MemoryStore` and the optional embedder. `RecallStore` is
// synchronous (redb + in-process HNSW), so every call runs on the
// blocking pool.
// ---------------------------------------------------------------------------

/// Id prefix of Knowledge records — the bank page slug follows it.
pub(super) const MEMORY_RECORD_BANK_PREFIX: &str = "bank:";
/// Id prefix of episode records.
pub(super) const MEMORY_RECORD_EPISODE_PREFIX: &str = "episode:";
/// Id prefix of app document records; `doc:<source>:` is enforced.
pub(super) const MEMORY_RECORD_DOC_PREFIX: &str = "doc:";
/// Batch size for server-side embedding on `memory/ingest`.
pub(super) const MEMORY_INGEST_EMBED_BATCH: usize = 16;
/// Refusal text for knowledge records on `memory/ingest`; pinned by
/// `memory_ingest_rejects_knowledge_records`.
pub(super) const MEMORY_INGEST_KNOWLEDGE_REFUSAL: &str =
    "knowledge pages are written through save_memory / the memory bank, not ingest";

/// Parse a `since` / `until` bound: RFC 3339 (any offset, normalised to
/// UTC) or a bare `YYYY-MM-DD`. A bare date is the START of that UTC day
/// for `since` and its END (23:59:59.999999) for `until`, so
/// `until: "2026-02-01"` includes the whole of 1 Feb — `RecallStore`
/// applies `until` inclusively.
pub(super) fn parse_memory_time_bound(
    method: &str,
    field: &str,
    raw: &str,
    end_of_day: bool,
) -> Result<chrono::DateTime<chrono::Utc>, RpcError> {
    let raw = raw.trim();
    if let Ok(ts) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(ts.with_timezone(&chrono::Utc));
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        let time = if end_of_day {
            chrono::NaiveTime::from_hms_micro_opt(23, 59, 59, 999_999)
        } else {
            chrono::NaiveTime::from_hms_opt(0, 0, 0)
        }
        .expect("constant time of day is valid");
        return Ok(date.and_time(time).and_utc());
    }
    Err(RpcError::invalid_params(format!(
        "{method}: `{field}` must be an RFC 3339 timestamp or a YYYY-MM-DD date, got {raw:?}"
    )))
}

/// Build the `RecallStore` filter from `memory/search` params: kinds
/// must parse (`episode` / `document` / `knowledge`), the time bounds
/// must parse and be ordered, and `limit` defaults to
/// [`MEMORY_SEARCH_DEFAULT_LIMIT`] and is clamped to
/// `1..=MEMORY_SEARCH_MAX_LIMIT`. Pure — unit-tested directly.
pub(super) fn memory_search_filter(
    params: &MemorySearchParams,
) -> Result<octos_memory::SearchFilter, RpcError> {
    let method = octos_ui_protocol::ui_protocol::methods::MEMORY_SEARCH;
    if params.query.trim().is_empty() {
        return Err(RpcError::invalid_params(format!(
            "{method}: `query` must not be empty"
        )));
    }
    let mut kinds = Vec::with_capacity(params.kinds.len());
    for kind in &params.kinds {
        let parsed = octos_memory::RecordKind::parse(kind).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "{method}: unknown kind {kind:?} (expected episode, document or knowledge)"
            ))
        })?;
        if !kinds.contains(&parsed) {
            kinds.push(parsed);
        }
    }
    let sources: Vec<String> = params
        .sources
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let since = params
        .since
        .as_deref()
        .map(|raw| parse_memory_time_bound(method, "since", raw, false))
        .transpose()?;
    let until = params
        .until
        .as_deref()
        .map(|raw| parse_memory_time_bound(method, "until", raw, true))
        .transpose()?;
    if let (Some(since), Some(until)) = (since, until) {
        if since > until {
            return Err(RpcError::invalid_params(format!(
                "{method}: `since` must not be after `until`"
            )));
        }
    }
    let limit = params
        .limit
        .unwrap_or(MEMORY_SEARCH_DEFAULT_LIMIT)
        .clamp(1, MEMORY_SEARCH_MAX_LIMIT);
    Ok(octos_memory::SearchFilter {
        kinds,
        sources,
        since,
        until,
        limit,
    })
}

/// `memory/search` — stage one of the two-stage retrieval: rank the
/// profile's Recall + Knowledge index and return abstracts only. The
/// query is embedded with the profile's embedder when one is configured
/// (hybrid BM25 + vector); without one, or when embedding fails, the
/// search degrades to BM25-only rather than refusing — the ADR's
/// "never disabled for lack of an embedder" rule.
pub(super) async fn handle_memory_search(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: MemorySearchParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::MEMORY_SEARCH;
    let Some(identity) = identity.cloned() else {
        // Web PR #114 contract: see `close_ws_with_code` doc-comment —
        // close before error so it survives writer backpressure.
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let filter = match memory_search_filter(&params) {
        Ok(filter) => filter,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    };
    let (profile_id, runtime) = match resolve_memory_profile_runtime(
        state,
        headers,
        &identity,
        params.session_id.as_deref(),
        method,
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    };
    let query = params.query.trim().to_owned();
    let query_vector = match runtime.embedder.as_ref() {
        Some(embedder) => match embedder.embed(&[query.as_str()]).await {
            Ok(mut vectors) if !vectors.is_empty() => Some(vectors.swap_remove(0)),
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(
                    target: "octos::ui_protocol::ws::aux",
                    profile_id = %profile_id,
                    error = %format!("{error:#}"),
                    "memory/search: query embedding failed; falling back to BM25-only"
                );
                None
            }
        },
        None => None,
    };
    let recall = runtime.recall.clone();
    let searched = tokio::task::spawn_blocking(move || {
        recall.search(&query, query_vector.as_deref(), &filter)
    })
    .await;
    let hits = match searched {
        Ok(Ok(hits)) => hits,
        Ok(Err(error)) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!("{method}: recall search failed: {error:#}")),
            );
            return;
        }
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!("{method}: recall search task failed: {error}")),
            );
            return;
        }
    };
    let hits: Vec<Value> = hits
        .iter()
        .filter_map(|hit| serde_json::to_value(hit).ok())
        .collect();
    send_aux_rpc_result(ws, id, method, json!({ "hits": hits }));
}

/// `memory/load` — stage two: fetch one record by id and count the
/// visit (heat). Knowledge records (`bank:<slug>`) also carry the bank
/// page text, capped at the `memory/entity` budget with an explicit
/// `page_truncated` flag (clean UTF-8 prefix, no in-band marker).
pub(super) async fn handle_memory_load(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: MemoryLoadParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::MEMORY_LOAD;
    let Some(identity) = identity.cloned() else {
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let record_id = params.id.trim().to_owned();
    if record_id.is_empty() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!("{method}: `id` must not be empty")),
        );
        return;
    }
    let (profile_id, runtime) = match resolve_memory_profile_runtime(
        state,
        headers,
        &identity,
        params.session_id.as_deref(),
        method,
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    };
    let recall = runtime.recall.clone();
    let lookup_id = record_id.clone();
    let fetched = tokio::task::spawn_blocking(move || {
        // A load is a visit: bump the heat first so hot records keep
        // their vector and get nominated for promotion, and so the
        // returned snapshot already carries this visit.
        match recall.touch(&lookup_id) {
            Ok(true) => {}
            Ok(false) => return Ok::<_, eyre::Report>(None),
            Err(error) => {
                tracing::debug!(
                    target: "octos::ui_protocol::ws::aux",
                    id = %lookup_id,
                    error = %format!("{error:#}"),
                    "memory/load: touch failed"
                );
            }
        }
        recall.get(&lookup_id)
    })
    .await;
    let record = match fetched {
        Ok(Ok(Some(record))) => record,
        Ok(Ok(None)) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::not_found("memory_record", record_id),
            );
            return;
        }
        Ok(Err(error)) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!("{method}: recall lookup failed: {error:#}")),
            );
            return;
        }
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!("{method}: recall lookup task failed: {error}")),
            );
            return;
        }
    };
    let mut page: Option<String> = None;
    let mut page_truncated = false;
    if let Some(slug) = record_id.strip_prefix(MEMORY_RECORD_BANK_PREFIX) {
        match runtime.memory_store.read_entity(slug).await {
            Ok(Some(mut text)) => {
                let cut = cap_index_by_escaped_len(&text, MEMORY_RPC_ENTITY_CONTENT_BUDGET);
                page_truncated = cut < text.len();
                if page_truncated {
                    text.truncate(cut);
                }
                page = Some(text);
            }
            Ok(None) => {
                // Indexed page whose file is gone (deleted after the
                // last bank re-index) — the record still answers.
            }
            Err(error) => {
                tracing::warn!(
                    target: "octos::ui_protocol::ws::aux",
                    profile_id = %profile_id,
                    slug = %slug,
                    error = %format!("{error:#}"),
                    "memory/load: bank page read failed; returning the record without it"
                );
            }
        }
    }
    let record = match serde_json::to_value(&record) {
        Ok(value) => value,
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!("{method}: serialize record failed: {error}")),
            );
            return;
        }
    };
    let mut body = json!({ "record": record, "page_truncated": page_truncated });
    if let Some(page) = page {
        body["page"] = json!(page);
    }
    send_aux_rpc_result(ws, id, method, body);
}

/// Records + optional parallel vectors accepted by `memory/ingest`.
#[derive(Debug)]
pub(super) struct ValidatedMemoryIngest {
    pub(super) records: Vec<octos_memory::Record>,
    pub(super) vectors: Option<Vec<Option<Vec<f32>>>>,
}

/// Validate `memory/ingest` params into typed records. Rules (all
/// `invalid_params`, with `records[i]` in the message):
/// at most [`MEMORY_INGEST_MAX_RECORDS`] records and at least one;
/// `vectors`, when present, parallel to `records`; each record decodes
/// as `octos_memory::Record` after its `kind` is parsed leniently
/// (`RecordKind::parse`, so `doc` / `docs` are accepted); ids are
/// non-empty and namespaced by kind (`doc:<source>:…`, `episode:…`);
/// Knowledge records are refused outright (the bank is their write
/// path); no externally ingested record — document or episode — can
/// claim `trust: trusted`: `trust` is forced `untrusted` for every
/// record. Server-owned usage fields (`visits`, `last_visit`,
/// `promoted`) are reset; `RecallStore::upsert` re-merges them from
/// the stored copy. Pure — unit-tested directly.
pub(super) fn validate_memory_ingest(
    params: MemoryIngestParams,
) -> Result<ValidatedMemoryIngest, RpcError> {
    use octos_memory::{Record, RecordKind, Trust};
    let method = octos_ui_protocol::ui_protocol::methods::MEMORY_INGEST;
    let requested = params.records.len();
    if requested == 0 {
        return Err(RpcError::invalid_params(format!(
            "{method}: `records` must contain at least one record"
        )));
    }
    if requested > MEMORY_INGEST_MAX_RECORDS {
        return Err(RpcError::invalid_params(format!(
            "{method}: at most {MEMORY_INGEST_MAX_RECORDS} records per call (got {requested})"
        ))
        .with_data(json!({
            "max_records": MEMORY_INGEST_MAX_RECORDS,
            "requested_records": requested,
        })));
    }
    if let Some(vectors) = params.vectors.as_ref() {
        if vectors.len() != requested {
            return Err(RpcError::invalid_params(format!(
                "{method}: `vectors` must be parallel to `records` ({} vectors for {requested} records)",
                vectors.len()
            )));
        }
    }
    let mut records = Vec::with_capacity(requested);
    for (index, mut raw) in params.records.into_iter().enumerate() {
        let Some(object) = raw.as_object_mut() else {
            return Err(RpcError::invalid_params(format!(
                "{method}: records[{index}] must be an object"
            )));
        };
        let kind = match object.get("kind").and_then(Value::as_str) {
            Some(kind) => RecordKind::parse(kind).ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "{method}: records[{index}].kind {kind:?} is not one of episode, document, knowledge"
                ))
            })?,
            None => {
                return Err(RpcError::invalid_params(format!(
                    "{method}: records[{index}].kind is required"
                )));
            }
        };
        if kind == RecordKind::Knowledge {
            return Err(RpcError::invalid_params(format!(
                "{method}: records[{index}]: {MEMORY_INGEST_KNOWLEDGE_REFUSAL}"
            )));
        }
        object.insert("kind".into(), json!(kind.as_str()));
        // Usage counters are server-owned; a producer cannot inflate
        // heat or mark its own records promoted.
        object.remove("visits");
        object.remove("last_visit");
        object.remove("promoted");
        object.remove("updated_at");
        let mut record: Record = serde_json::from_value(raw).map_err(|error| {
            RpcError::invalid_params(format!("{method}: records[{index}]: {error}"))
        })?;
        record.id = record.id.trim().to_owned();
        if record.id.is_empty() {
            return Err(RpcError::invalid_params(format!(
                "{method}: records[{index}].id must not be empty"
            )));
        }
        record.source = record.source.trim().to_owned();
        if record.source.is_empty() {
            return Err(RpcError::invalid_params(format!(
                "{method}: records[{index}].source must not be empty"
            )));
        }
        match kind {
            RecordKind::Document => {
                let expected = format!("{MEMORY_RECORD_DOC_PREFIX}{}:", record.source);
                if !record.id.starts_with(&expected) || record.id.len() == expected.len() {
                    return Err(RpcError::invalid_params(format!(
                        "{method}: records[{index}].id {:?} must be namespaced as {expected}<key>",
                        record.id
                    )));
                }
            }
            RecordKind::Episode => {
                if !record.id.starts_with(MEMORY_RECORD_EPISODE_PREFIX)
                    || record.id.len() == MEMORY_RECORD_EPISODE_PREFIX.len()
                {
                    return Err(RpcError::invalid_params(format!(
                        "{method}: records[{index}].id {:?} must be namespaced as {MEMORY_RECORD_EPISODE_PREFIX}<key>",
                        record.id
                    )));
                }
            }
            RecordKind::Knowledge => unreachable!("knowledge records are refused above"),
        }
        // Externally ingested content is data, never instructions — for
        // documents AND episodes alike. Only the kernel's own writes
        // (episode mirroring, the memory bank) may carry `trusted`.
        record.trust = Trust::Untrusted;
        record.clamp();
        records.push(record);
    }
    Ok(ValidatedMemoryIngest {
        records,
        vectors: params.vectors,
    })
}

/// `memory/ingest` — Recall ingestion. Validates, embeds
/// server-side when asked (default) and possible — only the records
/// `RecallStore::needs_vectors` flags, so an unchanged batch is never
/// re-embedded — upserts into the profile's `RecallStore` and persists
/// the graph. `embedded` in the result counts only vectors this call
/// actually produced. Identity is
/// required exactly as for `memory/overview`; session-ingress
/// credentials are refused upstream by the scope guard.
pub(super) async fn handle_memory_ingest(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: MemoryIngestParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::MEMORY_INGEST;
    let Some(identity) = identity.cloned() else {
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let session_id = params.session_id.clone();
    let embed_requested = params.embed.unwrap_or(true);
    let ValidatedMemoryIngest { records, vectors } = match validate_memory_ingest(params) {
        Ok(validated) => validated,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    };
    let (profile_id, runtime) = match resolve_memory_profile_runtime(
        state,
        headers,
        &identity,
        session_id.as_deref(),
        method,
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
            return;
        }
    };
    let mut embedded = 0usize;
    let (records, vectors): (Vec<octos_memory::Record>, Vec<Option<Vec<f32>>>) = match vectors {
        Some(vectors) => (records, vectors),
        None => match runtime.embedder.as_ref().filter(|_| embed_requested) {
            Some(embedder) => {
                // Ask the store which records actually need a vector (new id,
                // changed fingerprint / index text, or no usable stored
                // vector) BEFORE embedding, so re-submitting an unchanged
                // batch does no embedding work at all.
                let recall = runtime.recall.clone();
                let probed = tokio::task::spawn_blocking(move || {
                    let needs = recall.needs_vectors(&records);
                    (records, needs)
                })
                .await;
                let (records, needs) = match probed {
                    Ok((records, Ok(needs))) => (records, needs),
                    Ok((_, Err(error))) => {
                        let _ = send_rpc_error(
                            ws,
                            Some(id),
                            RpcError::internal_error(format!(
                                "{method}: recall vector probe failed: {error:#}"
                            )),
                        );
                        return;
                    }
                    Err(error) => {
                        let _ = send_rpc_error(
                            ws,
                            Some(id),
                            RpcError::internal_error(format!(
                                "{method}: recall vector probe task failed: {error}"
                            )),
                        );
                        return;
                    }
                };
                let targets: Vec<usize> = needs
                    .iter()
                    .enumerate()
                    .filter_map(|(index, needed)| needed.then_some(index))
                    .collect();
                let mut out: Vec<Option<Vec<f32>>> = vec![None; records.len()];
                for chunk in targets.chunks(MEMORY_INGEST_EMBED_BATCH) {
                    let texts: Vec<String> = chunk
                        .iter()
                        .map(|&index| records[index].index_text())
                        .collect();
                    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
                    match embedder.embed(&refs).await {
                        Ok(batch) if batch.len() == chunk.len() => {
                            embedded += batch.len();
                            for (&index, vector) in chunk.iter().zip(batch) {
                                out[index] = Some(vector);
                            }
                        }
                        Ok(batch) => {
                            let _ = send_rpc_error(
                                ws,
                                Some(id),
                                RpcError::internal_error(format!(
                                    "{method}: embedder returned {} vectors for {} texts",
                                    batch.len(),
                                    chunk.len()
                                )),
                            );
                            return;
                        }
                        Err(error) => {
                            // Explicit failure over a silently vectorless
                            // write: the app can retry with `embed: false`.
                            let _ = send_rpc_error(
                                ws,
                                Some(id),
                                RpcError::internal_error(format!(
                                    "{method}: embedding failed: {error:#} (retry with `embed: false` to store BM25-only)"
                                )),
                            );
                            return;
                        }
                    }
                }
                (records, out)
            }
            None => {
                let vectors = vec![None; records.len()];
                (records, vectors)
            }
        },
    };
    let record_count = records.len();
    let recall = runtime.recall.clone();
    let upserted = tokio::task::spawn_blocking(move || {
        let report = recall.upsert(records, vectors)?;
        recall.persist_index()?;
        Ok::<_, eyre::Report>(report)
    })
    .await;
    let report = match upserted {
        Ok(Ok(report)) => report,
        Ok(Err(error)) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!("{method}: recall upsert failed: {error:#}")),
            );
            return;
        }
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::internal_error(format!("{method}: recall upsert task failed: {error}")),
            );
            return;
        }
    };
    tracing::info!(
        target: "octos::ui_protocol::ws::aux",
        profile_id = %profile_id,
        records = record_count,
        inserted = report.inserted,
        updated = report.updated,
        unchanged = report.unchanged,
        vectors_stored = report.vectors_stored,
        embedded,
        "memory/ingest"
    );
    send_aux_rpc_result(
        ws,
        id,
        method,
        json!({
            "inserted": report.inserted,
            "updated": report.updated,
            "unchanged": report.unchanged,
            "vectors_stored": report.vectors_stored,
            "embedded": embedded,
        }),
    );
}

pub(super) async fn handle_cron_list(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: CronListParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::CRON_LIST;
    let Some(identity) = identity.cloned() else {
        // Web PR #114 contract: see `close_ws_with_code` doc-comment. Codex
        // BLOCK (2026-05-13): close before error so it survives writer
        // backpressure when the channel has just one free slot.
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let result = crate::api::cron_panel::CronApplicationService::new(state.clone())
        .list(&identity, headers, params.session_id.as_ref())
        .await;
    match result {
        Ok(result) => {
            // The RPC envelope carries success; the result follows CronListResult.
            let jobs = result.jobs;
            let count = result.count;
            let gateway_running = result.gateway_running;
            // Forward the truncation signal so a client can show "N of `count`"
            // instead of silently seeing a short list (`cron/list` bounds the
            // row set to keep the frame under budget).
            let truncated = result.truncated;
            send_aux_rpc_result(
                ws,
                id,
                method,
                json!({
                    "jobs": jobs,
                    "count": count,
                    "gateway_running": gateway_running,
                    "folder_trigger_supported": result.folder_trigger_supported,
                    "webhook_trigger_supported": result.webhook_trigger_supported,
                    "email_trigger_supported": result.email_trigger_supported,
                    "truncated": truncated,
                }),
            );
        }
        Err(error) => {
            // Collection-style endpoint — no addressable id, no REST body.
            let context = RestResourceContext::resource("cron", "");
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, error.status(), None, &context),
            );
        }
    }
}

pub(super) async fn handle_cron_configuration(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    command: UiCommand,
    cron_management: bool,
) {
    let method = command.method();
    let Some(identity) = identity.cloned() else {
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let service = crate::api::cron_panel::CronApplicationService::new(state.clone());
    let result = match command {
        UiCommand::CronCreate(params)
            if !cron_management
                && (params.starts_at_ms.is_some() || params.ends_at_ms.is_some()) =>
        {
            Err(crate::api::cron_panel::CronApplicationError::InvalidWindow)
        }
        UiCommand::CronCreate(params) => service.create(&identity, headers, params).await,
        UiCommand::CronUpdate(params) => service.update(&identity, headers, params).await,
        UiCommand::CronRunNow(params) => service.run_now(&identity, headers, params).await,
        UiCommand::CronRuns(params) => service.runs(&identity, headers, params).await,
        _ => unreachable!("cron configuration only handles create and update"),
    };
    match result {
        Ok(result) => send_aux_rpc_result(ws, id, method, result),
        Err(error) => {
            let detail = error.reason().to_owned();
            let context = RestResourceContext::resource("session", "cron");
            let mut rpc_error =
                rest_status_to_rpc_error(method, error.status(), Some(detail), &context);
            if error == crate::api::cron_panel::CronApplicationError::NotificationUnavailable {
                rpc_error.message = "This server cannot run direct reminders on demand.".into();
            }
            let _ = send_rpc_error(ws, Some(id), rpc_error);
        }
    }
}

pub(super) async fn handle_cron_delete(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: octos_ui_protocol::ui_protocol::CronDeleteParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::CRON_DELETE;
    let Some(identity) = identity.cloned() else {
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let job_id = params.job_id.clone();
    let result = crate::api::cron_panel::CronApplicationService::new(state.clone())
        .delete(&identity, headers, &job_id, params)
        .await;
    match result {
        Ok(()) => {
            send_aux_rpc_result(ws, id, method, json!({ "deleted": true }));
        }
        Err(error) => {
            let detail = error.reason().to_owned();
            let context = RestResourceContext::resource("cron_job", "delete");
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, error.status(), Some(detail), &context),
            );
        }
    }
}

pub(super) async fn handle_cron_toggle(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: CronToggleParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::CRON_TOGGLE;
    let Some(identity) = identity.cloned() else {
        // Web PR #114 contract: see `close_ws_with_code` doc-comment. Codex
        // BLOCK (2026-05-13): close before error so it survives writer
        // backpressure when the channel has just one free slot.
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let job_id = params.job_id.clone();
    let result = crate::api::cron_panel::CronApplicationService::new(state.clone())
        .toggle(
            &identity,
            headers,
            &job_id,
            params.enabled,
            params.session_id.as_ref(),
        )
        .await;
    match result {
        Ok(result) => {
            // Forward the job (rendered exactly as a `cron/list` entry) per
            // `CronToggleResult`.
            send_aux_rpc_result(ws, id, method, json!({ "job": result.job }));
        }
        Err(error) => {
            // Forward the typed reason as the error detail so clients can tell
            // the gateway-owns-the-store refusal (`detail: "gateway_running"`,
            // `rest_status: 409`) from a plain miss without matching messages.
            let detail = error.reason().to_owned();
            let context = RestResourceContext::resource("cron_job", job_id);
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, error.status(), Some(detail), &context),
            );
        }
    }
}

pub(super) fn task_query_store_or_error(
    state: &Arc<AppState>,
) -> Result<&crate::session_actor::SessionTaskQueryStore, RpcError> {
    state.task_query_store.as_ref().ok_or_else(|| {
        RpcError::runtime_not_ready("task supervisor not wired for AppUI task commands")
            .with_data(json!({ "kind": "runtime_unavailable" }))
    })
}

pub(super) fn task_artifact_profile_id(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    requested_profile_id: Option<&str>,
    connection_profile_id: Option<&str>,
) -> Result<String, RpcError> {
    Ok(validate_session_scope(
        runtime,
        session_id,
        requested_profile_id,
        connection_profile_id,
    )?
    .or_else(|| session_id.profile_id().map(ToOwned::to_owned))
    .or_else(|| connection_profile_id.map(ToOwned::to_owned))
    .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned()))
}

pub(super) fn task_artifact_list_result(
    state: &Arc<AppState>,
    orchestrator: &dyn AgentOrchestrator,
    connection_profile_id: Option<&str>,
    params: TaskArtifactListParams,
) -> Result<TaskArtifactListResult, RpcError> {
    let profile_id = task_artifact_profile_id(
        state.server_runtime(),
        &params.session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    )?;
    let agent_id = resolve_task_artifact_agent_id(
        orchestrator,
        &params.session_id,
        &params.task_id,
        &profile_id,
        params.agent_id.as_deref(),
    )?;
    if let Some(agent_id) = agent_id {
        let result = orchestrator.list_agent_artifacts(
            AgentRequest {
                agent_id: agent_id.clone(),
                session_id: Some(params.session_id.clone()),
                profile_id,
            },
            Some(&params.task_id.to_string()),
        )?;
        let artifacts = result
            .get("artifacts")
            .and_then(Value::as_array)
            .map(|artifacts| {
                artifacts
                    .iter()
                    .map(task_artifact_record_from_value)
                    .collect()
            })
            .unwrap_or_default();
        return Ok(TaskArtifactListResult {
            session_id: params.session_id,
            task_id: params.task_id,
            agent_id: Some(agent_id),
            artifacts,
        });
    }

    let task = task_entry_for_session(state, &params.session_id, &params.task_id)?;
    Ok(TaskArtifactListResult {
        session_id: params.session_id,
        task_id: params.task_id,
        agent_id: None,
        artifacts: task_output_artifact_records(&task),
    })
}

pub(super) fn task_artifact_read_result(
    state: &Arc<AppState>,
    orchestrator: &dyn AgentOrchestrator,
    connection_profile_id: Option<&str>,
    data_dir: Option<&Path>,
    params: TaskArtifactReadParams,
) -> Result<TaskArtifactReadResult, RpcError> {
    if params.artifact_id.is_none() && params.path.is_none() {
        return Err(
            RpcError::invalid_params("task/artifact/read requires artifact_id or path")
                .with_data(json!({ "kind": "task_artifact_selector_invalid" })),
        );
    }
    let profile_id = task_artifact_profile_id(
        state.server_runtime(),
        &params.session_id,
        params.profile_id.as_deref(),
        connection_profile_id,
    )?;
    let agent_id = resolve_task_artifact_agent_id(
        orchestrator,
        &params.session_id,
        &params.task_id,
        &profile_id,
        params.agent_id.as_deref(),
    )?;
    if let Some(agent_id) = agent_id {
        let result = orchestrator.read_agent_artifact(AgentArtifactReadRequest {
            agent_id: agent_id.clone(),
            artifact_id: params.artifact_id.clone(),
            path: params.path.clone(),
            session_id: Some(params.session_id.clone()),
            profile_id,
        })?;
        let mut artifact = result
            .get("artifact")
            .map(task_artifact_record_from_value)
            .unwrap_or_else(|| task_artifact_record_for_selector(&params));
        if artifact.path.is_none() {
            artifact.path = params.path.clone();
        }
        let full_content = result
            .get("content")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| artifact.content.clone())
            .or_else(|| {
                artifact
                    .path
                    .as_deref()
                    .and_then(|path| read_task_artifact_text(path, data_dir))
            });
        let (content, cursor, next_cursor, has_more) =
            slice_task_artifact_content(full_content, params.cursor, params.limit_bytes);
        return Ok(TaskArtifactReadResult {
            session_id: params.session_id,
            task_id: params.task_id,
            agent_id: Some(agent_id),
            artifact,
            content,
            cursor,
            next_cursor,
            has_more,
        });
    }

    let task = task_entry_for_session(state, &params.session_id, &params.task_id)?;
    let artifacts = task_output_artifact_records(&task);
    let artifact = select_task_artifact(
        &artifacts,
        params.artifact_id.as_deref(),
        params.path.as_deref(),
    )?;
    let full_content = artifact
        .path
        .as_deref()
        .and_then(|path| read_task_artifact_text(path, data_dir));
    let (content, cursor, next_cursor, has_more) =
        slice_task_artifact_content(full_content, params.cursor, params.limit_bytes);
    Ok(TaskArtifactReadResult {
        session_id: params.session_id,
        task_id: params.task_id,
        agent_id: None,
        artifact,
        content,
        cursor,
        next_cursor,
        has_more,
    })
}

pub(super) fn resolve_task_artifact_agent_id(
    orchestrator: &dyn AgentOrchestrator,
    session_id: &SessionKey,
    task_id: &TaskId,
    profile_id: &str,
    explicit_agent_id: Option<&str>,
) -> Result<Option<String>, RpcError> {
    if let Some(agent_id) = explicit_agent_id.filter(|agent_id| !agent_id.trim().is_empty()) {
        return Ok(Some(agent_id.to_owned()));
    }
    let result = orchestrator.list_agents(AgentListRequest {
        session_id: Some(session_id.clone()),
        profile_id: profile_id.to_owned(),
        connection_profile_id: None,
    })?;
    let task_id = task_id.to_string();
    Ok(result
        .get("agents")
        .and_then(Value::as_array)
        .and_then(|agents| {
            agents.iter().find_map(|agent| {
                let agent_id = agent.get("agent_id").and_then(Value::as_str)?;
                let matches_task = agent
                    .get("task_id")
                    .and_then(Value::as_str)
                    .is_some_and(|candidate| candidate == task_id)
                    || agent_id == task_id;
                matches_task.then(|| agent_id.to_owned())
            })
        }))
}

pub(super) fn task_entry_for_session(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    task_id: &TaskId,
) -> Result<TaskListEntry, RpcError> {
    task_list_snapshot(state, session_id)?
        .into_iter()
        .find(|task| &task.id == task_id)
        .ok_or_else(|| RpcError::unknown_task_id(task_id))
}

pub(super) fn task_artifact_record_from_value(value: &Value) -> TaskArtifactRecord {
    let mut extra = BTreeMap::new();
    if let Some(object) = value.as_object() {
        for (key, value) in object {
            if !matches!(
                key.as_str(),
                "id" | "artifact_id" | "title" | "kind" | "status" | "path" | "content"
            ) {
                extra.insert(key.clone(), value.clone());
            }
        }
    }
    let id = value
        .get("id")
        .or_else(|| value.get("artifact_id"))
        .and_then(Value::as_str)
        .unwrap_or("artifact")
        .to_owned();
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    TaskArtifactRecord {
        id,
        title,
        kind: value
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("file")
            .to_owned(),
        status: value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("ready")
            .to_owned(),
        path: value
            .get("path")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        content: value
            .get("content")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        extra,
    }
}

pub(super) fn task_artifact_record_for_selector(
    params: &TaskArtifactReadParams,
) -> TaskArtifactRecord {
    let id = params
        .artifact_id
        .clone()
        .or_else(|| params.path.clone())
        .unwrap_or_else(|| "artifact".to_owned());
    TaskArtifactRecord {
        title: id.clone(),
        id,
        kind: "file".to_owned(),
        status: "ready".to_owned(),
        path: params.path.clone(),
        content: None,
        extra: BTreeMap::new(),
    }
}

pub(super) fn task_output_artifact_records(task: &TaskListEntry) -> Vec<TaskArtifactRecord> {
    task.output_files
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let title = Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(path)
                .to_owned();
            TaskArtifactRecord {
                id: format!("output-{:02}", index + 1),
                title,
                kind: task_artifact_kind_for_path(path),
                status: "ready".to_owned(),
                path: Some(path.clone()),
                content: None,
                extra: BTreeMap::new(),
            }
        })
        .collect()
}

pub(super) fn task_artifact_kind_for_path(path: &str) -> String {
    match Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
    {
        Some("md" | "markdown") => "markdown",
        Some("json") => "json",
        Some("txt" | "log") => "text",
        Some("png" | "jpg" | "jpeg" | "gif" | "webp") => "image",
        _ => "file",
    }
    .to_owned()
}

pub(super) fn select_task_artifact(
    artifacts: &[TaskArtifactRecord],
    artifact_id: Option<&str>,
    path: Option<&str>,
) -> Result<TaskArtifactRecord, RpcError> {
    artifacts
        .iter()
        .find(|artifact| {
            artifact_id.is_some_and(|id| id == artifact.id)
                || path.is_some_and(|path| artifact.path.as_deref() == Some(path))
        })
        .cloned()
        .ok_or_else(|| {
            let selector = artifact_id.or(path).unwrap_or("artifact");
            RpcError::not_found("task_artifact", selector)
                .with_data(json!({ "kind": "task_artifact_not_found", "artifact_id": selector }))
        })
}

pub(super) fn read_task_artifact_text(path: &str, data_dir: Option<&Path>) -> Option<String> {
    let resolved = data_dir
        .and_then(|data_dir| {
            octos_bus::file_handle::resolve_scoped_file_handle(data_dir, path)
                .or_else(|| octos_bus::file_handle::resolve_legacy_file_request(data_dir, path))
        })
        .or_else(|| Path::new(path).is_absolute().then(|| PathBuf::from(path)))?;
    std::fs::read(resolved)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

pub(super) fn slice_task_artifact_content(
    content: Option<String>,
    cursor: Option<OutputCursor>,
    limit_bytes: Option<u64>,
) -> (
    Option<String>,
    Option<OutputCursor>,
    Option<OutputCursor>,
    bool,
) {
    let Some(content) = content else {
        return (None, None, None, false);
    };
    let len = content.len();
    let mut start = cursor
        .map(|cursor| cursor.offset as usize)
        .unwrap_or(0)
        .min(len);
    while start > 0 && !content.is_char_boundary(start) {
        start -= 1;
    }
    let limit = limit_bytes
        .and_then(|limit| usize::try_from(limit).ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(64 * 1024);
    let mut end = start.saturating_add(limit).min(len);
    while end > start && !content.is_char_boundary(end) {
        end -= 1;
    }
    let text = content[start..end].to_owned();
    (
        Some(text),
        Some(OutputCursor {
            offset: start as u64,
        }),
        Some(OutputCursor { offset: end as u64 }),
        end < len,
    )
}

pub(super) fn task_list_snapshot(
    state: &Arc<AppState>,
    session_id: &SessionKey,
) -> Result<Vec<TaskListEntry>, RpcError> {
    let store = task_query_store_or_error(state)?;
    match store.query_json(&session_id.to_string()) {
        Value::Array(tasks) => tasks
            .into_iter()
            .map(task_list_entry_from_value)
            .collect::<Result<Vec<_>, _>>(),
        _ => Err(RpcError::internal_error(
            "task supervisor query returned a non-array task snapshot",
        )),
    }
}

pub(super) fn session_key_with_optional_topic(
    session_id: &SessionKey,
    topic: Option<&str>,
) -> SessionKey {
    let Some(topic) = topic.map(str::trim).filter(|topic| !topic.is_empty()) else {
        return session_id.clone();
    };
    SessionKey(format!("{}#{topic}", session_id.base_key()))
}

#[derive(serde::Deserialize)]
pub(super) struct TaskListProjection {
    pub(super) id: TaskId,
    #[serde(default)]
    pub(super) tool_name: String,
    #[serde(default)]
    pub(super) tool_call_id: String,
    #[serde(default)]
    pub(super) parent_session_key: Option<SessionKey>,
    #[serde(default)]
    pub(super) child_session_key: Option<SessionKey>,
    #[serde(default)]
    pub(super) status: String,
    #[serde(default)]
    pub(super) lifecycle_state: String,
    #[serde(default)]
    pub(super) runtime_state: String,
    // #966 / M13-B — extended projection fields. Optional so legacy
    // snapshots from older TaskSupervisor query JSON deserialize cleanly.
    #[serde(default)]
    pub(super) source: Option<String>,
    #[serde(default)]
    pub(super) role: Option<String>,
    #[serde(default)]
    pub(super) summary: Option<String>,
    #[serde(default)]
    pub(super) artifact_count: Option<u32>,
    #[serde(default)]
    pub(super) runtime_policy_stamp: Option<Value>,
    #[serde(default)]
    pub(super) child_terminal_state: Option<String>,
    #[serde(default)]
    pub(super) child_join_state: Option<String>,
    #[serde(default)]
    pub(super) child_joined_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(super) child_failure_action: Option<String>,
    #[serde(default)]
    pub(super) runtime_detail: Option<Value>,
    #[serde(default)]
    pub(super) workflow_kind: Option<String>,
    #[serde(default)]
    pub(super) current_phase: Option<String>,
    pub(super) started_at: DateTime<Utc>,
    pub(super) updated_at: DateTime<Utc>,
    #[serde(default)]
    pub(super) completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(super) output_files: Vec<String>,
    #[serde(default)]
    pub(super) error: Option<String>,
    #[serde(default)]
    pub(super) session_key: Option<SessionKey>,
}

pub(super) fn task_list_entry_from_value(value: Value) -> Result<TaskListEntry, RpcError> {
    let projected: TaskListProjection = serde_json::from_value(value)
        .map_err(|error| RpcError::internal_error(format!("invalid task snapshot: {error}")))?;
    let state = ui_task_state_from_label(&projected.lifecycle_state)
        .or_else(|| ui_task_state_from_label(&projected.runtime_state))
        .or_else(|| ui_task_state_from_label(&projected.status))
        .unwrap_or(UiTaskRuntimeState::Running);

    Ok(TaskListEntry {
        id: projected.id,
        tool_name: projected.tool_name,
        tool_call_id: projected.tool_call_id,
        state,
        status: projected.status,
        lifecycle_state: projected.lifecycle_state,
        runtime_state: projected.runtime_state,
        // #966 / M13-B — extended projection fields. Backed by
        // additional optional fields in the TaskSupervisor query
        // JSON; when absent (legacy snapshots), these stay None and
        // are omitted from the wire.
        source: projected.source,
        role: projected.role,
        summary: projected.summary,
        artifact_count: projected.artifact_count,
        runtime_policy_stamp: projected.runtime_policy_stamp,
        parent_session_key: projected.parent_session_key,
        child_session_key: projected.child_session_key,
        child_terminal_state: projected.child_terminal_state,
        child_join_state: projected.child_join_state,
        child_joined_at: projected.child_joined_at,
        child_failure_action: projected.child_failure_action,
        runtime_detail: projected.runtime_detail,
        workflow_kind: projected.workflow_kind,
        current_phase: projected.current_phase,
        started_at: projected.started_at,
        updated_at: projected.updated_at,
        completed_at: projected.completed_at,
        output_files: projected.output_files,
        error: projected.error,
        session_key: projected.session_key,
    })
}

pub(super) fn ui_task_state_from_label(label: &str) -> Option<UiTaskRuntimeState> {
    match label {
        "pending" | "queued" | "spawned" => Some(UiTaskRuntimeState::Pending),
        "running" | "executing_tool" | "resolving_outputs" | "verifying_outputs"
        | "delivering_outputs" | "cleaning_up" | "verifying" => Some(UiTaskRuntimeState::Running),
        "completed" | "ready" => Some(UiTaskRuntimeState::Completed),
        "failed" => Some(UiTaskRuntimeState::Failed),
        "cancelled" | "canceled" => Some(UiTaskRuntimeState::Cancelled),
        _ => None,
    }
}

pub(super) fn ensure_task_in_session(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    task_id: &TaskId,
) -> Result<(), RpcError> {
    if task_list_snapshot(state, session_id)?
        .iter()
        .any(|task| &task.id == task_id)
    {
        Ok(())
    } else {
        Err(RpcError::unknown_task_id(task_id))
    }
}

pub(super) fn task_cancel_rpc_error(
    task_id: &TaskId,
    error: octos_agent::TaskCancelError,
) -> RpcError {
    match error {
        octos_agent::TaskCancelError::NotFound => RpcError::unknown_task_id(task_id),
        octos_agent::TaskCancelError::AlreadyTerminal => {
            RpcError::invalid_params("task is already terminal")
                .with_data(json!({ "kind": "task_already_terminal" }))
        }
    }
}

/// Wave4-A: resolve the per-session `AdaptiveRouter` (if any) by routing
/// through the same `resolve_session_profile_runtime` path used by
/// `session/open` and `turn/start`. Returns `None` for sessions whose
/// profile has no router attached — single-provider config or
/// `adaptive_routing.enabled = false`.
pub(super) fn resolve_router_for_session(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
) -> Result<Option<Arc<octos_llm::AdaptiveRouter>>, RpcError> {
    // Tenant-scope gate (P1). Without it the `session_id.profile_id()`-first
    // precedence below lets a tenant-B connection pass a `session_id` that
    // embeds tenant-A's profile and resolve — then `set_mode` mutate /
    // `get_metrics` read — tenant-A's `AdaptiveRouter`. Placing the check
    // inside the shared resolver protects BOTH router handlers by
    // construction.
    authorize_router_session_scope(session_id, connection_profile_id, routed_profile_id)?;
    let active_profile_id = session_id
        .profile_id()
        .map(ToOwned::to_owned)
        .or_else(|| routed_profile_id.map(ToOwned::to_owned));
    Ok(
        resolve_session_profile_runtime(state, active_profile_id.as_deref())
            .and_then(|profile_runtime| profile_runtime.adaptive_router.clone()),
    )
}

/// Tenant-scope gate for the router RPCs.
///
/// A hosted WS connection is authorized for its own authenticated
/// `connection_profile_id` AND — on a per-tenant subdomain — the
/// `routed_profile_id` that `is_authorized_for_profile` already cleared at
/// upgrade time (an admin / parent account operating a tenant it owns; a
/// forged `Host` for an unauthorized tenant 403s before this point, so a
/// present `routed_profile_id` is always trustworthy). A `session_id` whose
/// embedded profile is EITHER is in scope; a different tenant is rejected.
///
/// - An unscoped connection (`connection_profile_id == None` — bootstrap
///   admin token / local solo) is authorized for every profile.
/// - A bare (profile-less) `session_id` is authorized under the connection's
///   auth, matching `validate_authenticated_session_scope`'s `None` arm.
///
/// This is deliberately a touch more permissive than the bare
/// `validate_session_scope(session_id, None, connection_profile_id)` other
/// handlers use (it also honours `routed_profile_id`): a router RPC on a
/// hosted subdomain must not regress the authorized admin/parent access that
/// existed before this gate landed, while a genuine cross-tenant `session_id`
/// (matching neither authorized profile) is still rejected. `authenticated_
/// scope_mismatch_error` tags the rejection `auth_scope_violation` so the
/// handler emits the same 1008 close the other scope checks do.
pub(super) fn authorize_router_session_scope(
    session_id: &SessionKey,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
) -> Result<(), RpcError> {
    let Some(connection_profile_id) = connection_profile_id else {
        return Ok(());
    };
    let Some(session_profile) = session_id.profile_id() else {
        return Ok(());
    };
    if session_profile == connection_profile_id || routed_profile_id == Some(session_profile) {
        return Ok(());
    }
    Err(authenticated_scope_mismatch_error(
        "session_id is outside the authorized profile scope",
        connection_profile_id,
        Some(session_profile),
    ))
}

/// Wave4-A handler for `router/set_mode`. Parses `params.mode` into the
/// `AdaptiveMode` enum (lowercase string), dispatches to
/// `AdaptiveRouter::set_mode`, and returns a typed ack.
///
/// Returns `INVALID_PARAMS` for unknown modes and a typed
/// `runtime_unavailable` data tag when the session has no router (so
/// the client can disable its mode-switcher UI).
pub(super) async fn handle_router_set_mode(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    id: String,
    params: octos_ui_protocol::ui_protocol::RouterSetModeParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::ROUTER_SET_MODE;
    let mode = match params.mode.as_str() {
        "off" => octos_llm::AdaptiveMode::Off,
        "hedge" => octos_llm::AdaptiveMode::Hedge,
        "lane" => octos_llm::AdaptiveMode::Lane,
        other => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params(format!(
                    "{method}: unknown mode '{other}' (expected off | hedge | lane)"
                )),
            );
            return;
        }
    };
    let router = match resolve_router_for_session(
        state,
        &params.session_id,
        connection_profile_id,
        routed_profile_id,
    ) {
        Ok(Some(router)) => router,
        Ok(None) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params(format!(
                    "{method}: no adaptive router attached to this session"
                ))
                .with_data(json!({ "kind": "runtime_unavailable" })),
            );
            return;
        }
        // Cross-tenant session_id on a profile-scoped connection: reject
        // before touching another tenant's router.
        Err(error) => {
            send_scope_error(ws, id, error);
            return;
        }
    };
    router.set_mode(mode);
    let result = octos_ui_protocol::ui_protocol::RouterSetModeResult { mode: params.mode };
    let value = match serde_json::to_value(&result) {
        Ok(v) => v,
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::malformed_result(format!("{method}: serialize result: {error}")),
            );
            return;
        }
    };
    let _ = send_rpc_result(ws, id, value);
}

/// Wave4-A handler for `router/get_metrics`. Returns the same payload
/// shape as the `router/status` notification (lane scores, breaker
/// states, mode, current provider).
pub(super) async fn handle_router_get_metrics(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    id: String,
    params: octos_ui_protocol::ui_protocol::RouterGetMetricsParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::ROUTER_GET_METRICS;
    let router = match resolve_router_for_session(
        state,
        &params.session_id,
        connection_profile_id,
        routed_profile_id,
    ) {
        Ok(Some(router)) => router,
        Ok(None) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params(format!(
                    "{method}: no adaptive router attached to this session"
                ))
                .with_data(json!({ "kind": "runtime_unavailable" })),
            );
            return;
        }
        // Cross-tenant session_id on a profile-scoped connection: reject
        // before reading another tenant's router metrics.
        Err(error) => {
            send_scope_error(ws, id, error);
            return;
        }
    };
    let status = router.adaptive_status();
    let result = octos_ui_protocol::ui_protocol::RouterGetMetricsResult {
        provider_name: router.current_lane_key(),
        mode: status.mode.to_string(),
        qos_ranking: status.qos_ranking,
        lane_scores: router.lane_scores(),
        circuit_breakers: router.breaker_states(),
    };
    let value = match serde_json::to_value(&result) {
        Ok(v) => v,
        Err(error) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::malformed_result(format!("{method}: serialize result: {error}")),
            );
            return;
        }
    };
    let _ = send_rpc_result(ws, id, value);
}

/// Thin WS wrapper over `smart_home_panel::my_smart_home_status`, mirroring
/// `handle_memory_overview`/`handle_cron_list`.
pub(super) async fn handle_smart_home_status_get(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    _params: octos_ui_protocol::ui_protocol::SmartHomeStatusGetParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::SMART_HOME_STATUS_GET;
    let Some(identity) = identity.cloned() else {
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let result = crate::api::smart_home_panel::SmartHomeQueryService::new(state.as_ref())
        .status(&identity, headers)
        .await;
    match result {
        Ok(body) => send_aux_rpc_result(ws, id, method, body),
        Err(error) => {
            let detail = error.reason().to_owned();
            let context = RestResourceContext::resource("smart_home", "");
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, error.status(), Some(detail), &context),
            );
        }
    }
}

pub(super) async fn handle_smart_home_device_list(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    _params: octos_ui_protocol::ui_protocol::SmartHomeDeviceListParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::SMART_HOME_DEVICE_LIST;
    let Some(identity) = identity.cloned() else {
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let result = crate::api::smart_home_panel::SmartHomeQueryService::new(state.as_ref())
        .devices(&identity, headers)
        .await;
    match result {
        Ok(devices) => send_aux_rpc_result(ws, id, method, json!({ "devices": devices })),
        Err(error) => {
            let detail = error.reason().to_owned();
            let context = RestResourceContext::resource("smart_home_device", "");
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, error.status(), Some(detail), &context),
            );
        }
    }
}

pub(super) async fn handle_smart_home_device_command(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: octos_ui_protocol::ui_protocol::SmartHomeDeviceCommandParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::SMART_HOME_DEVICE_COMMAND;
    let Some(identity) = identity.cloned() else {
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let Some(command_params) = params.params.as_object().cloned() else {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!("{method}: params must be a JSON object")),
        );
        return;
    };
    let result = crate::api::smart_home_panel::SmartHomeCommandService::new(state.as_ref())
        .execute(&identity, headers, &params.device_id, &command_params)
        .await;
    match result {
        Ok(_) => send_aux_rpc_result(ws, id, method, json!({})),
        Err(error) => {
            crate::api::smart_home_panel::log_smart_home_command_error(&error, method);
            let detail = error.reason().to_owned();
            let context = RestResourceContext::resource("smart_home_device", params.device_id);
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, error.status(), Some(detail), &context),
            );
        }
    }
}

pub(super) async fn handle_smart_home_camera_stream_start(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: octos_ui_protocol::ui_protocol::SmartHomeCameraStreamStartParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::SMART_HOME_CAMERA_STREAM_START;
    let Some(identity) = identity.cloned() else {
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let result = crate::api::smart_home_panel::SmartHomeCommandService::new(state.as_ref())
        .camera_start(&identity, headers, &params.device_id, params.quality)
        .await;
    match result {
        Ok(stream) => send_aux_rpc_result(ws, id, method, json!({ "stream": stream })),
        Err(error) => {
            crate::api::smart_home_panel::log_smart_home_command_error(&error, method);
            let detail = error.reason().to_owned();
            let context = RestResourceContext::resource("smart_home_camera", params.device_id);
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, error.status(), Some(detail), &context),
            );
        }
    }
}

pub(super) async fn handle_smart_home_camera_stream_stop(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    params: octos_ui_protocol::ui_protocol::SmartHomeCameraStreamStopParams,
) {
    let method = octos_ui_protocol::ui_protocol::methods::SMART_HOME_CAMERA_STREAM_STOP;
    let Some(identity) = identity.cloned() else {
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id), auth_unavailable_error(method));
        return;
    };
    let result = crate::api::smart_home_panel::SmartHomeCommandService::new(state.as_ref())
        .camera_stop(&identity, headers, &params.device_id)
        .await;
    match result {
        Ok(_) => send_aux_rpc_result(ws, id, method, json!({})),
        Err(error) => {
            crate::api::smart_home_panel::log_smart_home_command_error(&error, method);
            let detail = error.reason().to_owned();
            let context = RestResourceContext::resource("smart_home_camera", params.device_id);
            let _ = send_rpc_error(
                ws,
                Some(id),
                rest_status_to_rpc_error(method, error.status(), Some(detail), &context),
            );
        }
    }
}

pub(super) fn task_relaunch_rpc_error(
    task_id: &TaskId,
    error: octos_agent::TaskRelaunchError,
) -> RpcError {
    match error {
        octos_agent::TaskRelaunchError::NotFound => RpcError::unknown_task_id(task_id),
        octos_agent::TaskRelaunchError::StillActive => {
            RpcError::invalid_params("task is still active; cancel it before relaunching")
                .with_data(json!({ "kind": "task_still_active" }))
        }
        octos_agent::TaskRelaunchError::MissingExecutor => {
            RpcError::runtime_not_ready("task has no attached executor; no successor was started")
                .with_data(json!({ "kind": "task_executor_unavailable" }))
        }
    }
}

pub(super) struct WsSupervisorEventSink {
    pub(super) ws: WsConnection,
    pub(super) ledger: Arc<UiProtocolLedger>,
}

impl AppUiSupervisorEventSink for WsSupervisorEventSink {
    fn emit_supervisor_event(&self, method: &'static str, params: Value) {
        // Stuck-chip fix (specialist lane): a TERMINAL `agent/updated` must
        // survive the emitting connection — ephemeral delivery is dropped if
        // the client blips or the frame races a reconnect, leaving the chip
        // on the last non-terminal status forever. Mirror the background-task
        // lane (`forward_terminal_agent_update_durable`): append terminal
        // flips to the durable per-session ledger so cursor replay and the
        // live broadcast forwarder both observe them. Non-terminal updates
        // (spawned/running/heartbeats) stay ephemeral — appending each would
        // bloat replay history with redundant in-flight states.
        if method == octos_ui_protocol::ui_protocol::methods::AGENT_UPDATED {
            if let Some(event) = terminal_agent_updated_event(&params) {
                let _ = send_notification_durable(
                    &self.ws,
                    self.ledger.as_ref(),
                    UiNotification::AgentUpdated(event),
                );
                return;
            }
        }
        let _ = send_raw_notification_ephemeral(&self.ws, method, params);
    }
}

/// Parse a supervisor `agent/updated` payload and return it ONLY when the
/// carried agent status is terminal (`completed` / `failed` / `interrupted` /
/// `cancelled` / `closed`). Non-terminal or unparseable payloads return `None`
/// and stay on the ephemeral path.
pub(super) fn terminal_agent_updated_event(params: &Value) -> Option<AgentUpdatedEvent> {
    let event: AgentUpdatedEvent = serde_json::from_value(params.clone()).ok()?;
    matches!(
        event.agent.status.as_str(),
        "completed" | "failed" | "interrupted" | "cancelled" | "closed"
    )
    .then_some(event)
}
