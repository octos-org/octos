use super::*;

pub(crate) async fn handle_session_append_message(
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

    // r11 F-01: resolve through the binding THIS connection opened (like
    // hydrate/turn-start), never the last-opened workspace's global hint.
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
