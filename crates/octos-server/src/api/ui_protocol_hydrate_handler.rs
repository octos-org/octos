/// UPCR-2026-RF506E103 — whether one history row belongs in this connection's
/// `session/hydrate` / `session/rollback` transcript. The record of a
/// delivered workspace peer message reaches only connections that negotiated
/// `peer.team_message_record.v1`; every other connection keeps the transcript
/// it had before the record existed. `seq` stays the history index, so an
/// omitted record never renumbers another row.
fn hydrate_shows_row(row: &Message, features: ConnectionUiFeatures) -> bool {
    features.peer_team_message_record_v1
        || row.source.as_deref() != Some(workspace_team::MESSAGE_SOURCE)
}

/// Per UPCR-2026-009: bundle the chat-state projection into one RPC.
///
/// Atomicity invariant (codex's review ask): the ledger snapshot and the
/// returned `cursor` are read in one critical section via
/// [`UiProtocolLedger::snapshot_with_cursor`]. A concurrent appender cannot
/// land an event with cursor ≤ result.cursor that the client did not also
/// observe — so a follow-up `session/hydrate { after: result.cursor }`
/// returns only events strictly after the snapshot, with no gap.
// The handler threads the ledger, approval/question stores, turn registry,
// and the caller's profile scope plus negotiated features as one flat
// per-request dependency list.
#[allow(clippy::too_many_arguments)]
async fn handle_session_hydrate(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &Arc<UiProtocolLedger>,
    approvals: &PendingApprovalStore,
    questions: &PendingQuestionStore,
    active_turns: &SharedActiveTurns,
    connection_profile_id: Option<&str>,
    routed_profile_id: Option<&str>,
    features: ConnectionUiFeatures,
    id: String,
    params: SessionHydrateParams,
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
    if params.include.len() > SESSION_HYDRATE_INCLUDE_MAX {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_params(format!(
                "session/hydrate include too large: {} > {}",
                params.include.len(),
                SESSION_HYDRATE_INCLUDE_MAX
            ))
            .with_data(json!({
                "kind": "include_too_large",
                "limit": SESSION_HYDRATE_INCLUDE_MAX,
            })),
        );
        return;
    }

    let store = or_reply!(ws, id, ws.resolve_open_store(
        state,
        connection_profile_id,
        &params.session_id,
        params.session_ref.as_deref(),
    ));
    if store.is_none()
        && (ledger.storage_session_id(&params.session_id) != params.session_id
            || ledger.has_recovered_scoped_history(&params.session_id))
    {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::invalid_request("Open the workspace session before hydrating it"),
        );
        return;
    }
    let ledger = store.as_ref().map(|store| &store.ledger).unwrap_or(ledger);
    let storage_key = ledger.storage_session_id(&params.session_id);
    // Atomic snapshot of (events ≥ after, head cursor) — closes the
    // codex-flagged gap where reading events and head separately could
    // miss any event committed in between.
    let snapshot = if let Some(cursor) = &params.message_cursor {
        if params.after.is_some() || !params.include.is_empty() {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params("message_cursor requires an unfiltered read"),
            );
            return;
        }
        if cursor.snapshot.stream != storage_key.0 {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::cursor_invalid("Message cursor belongs to another session or workspace"),
            );
            return;
        }
        // Body-only pages retain the original resume point and need no event replay.
        ledger
            .replay_for_store_async(storage_key.clone(), None)
            .await
            .and_then(|(events, head)| {
                if cursor.snapshot.seq > head {
                    return Err(RpcError::cursor_invalid(
                        "Message cursor is ahead of the session",
                    ));
                }
                Ok((events, cursor.snapshot.clone()))
            })
    } else {
        ledger
            .snapshot_for_store_async(storage_key.clone(), params.after.clone())
            .await
    };
    let (mut replayed, head_cursor) = or_reply!(ws, id, snapshot);
    replayed.retain(|event| {
        replayed_event_visible_to_connection(event, ws.connection_id, approvals, questions)
    });

    let include_set = HydrateIncludeSet::from_request(&params.include);
    // #919.1: route to the profile's session manager when the connection
    // has a profile scope. Turn persistence writes to
    // `SessionRuntime.sessions`; reads must hit the same handle or we'd
    // report `unknown_session` on reconnect-hydrate.
    let sessions = match &store {
        Some(store) => Some(store.sessions.clone()),
        None => {
            resolve_sessions_for_lookup(
                state,
                connection_profile_id,
                routed_profile_id,
                &params.session_id,
            )
            .await
        }
    };
    let Some(sessions) = sessions else {
        let _ = send_rpc_error(
            ws,
            Some(id),
            runtime_unavailable_error("Sessions not available"),
        );
        return;
    };
    // Reject unknown sessions per UPCR-2026-009 error model. The session
    // must already exist (typically via a prior `session/open` call); we
    // do NOT auto-create on hydrate.
    {
        let mut sessions_guard =
            match super::session_mutation_proxy::lock_sessions(sessions.clone()).await {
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
        if !sessions_guard.session_known(&params.session_id) {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::unknown_session(params.session_id.0.clone()),
            );
            return;
        }
        if let Some(cursor) = params.message_cursor.as_ref().filter(|c| c.offset != 0) {
            let session = sessions_guard.get_or_create(&params.session_id).await;
            let chunk = hydrate_message_chunk(&session.messages, cursor);
            drop(sessions_guard);
            deliver_message_chunk(ws, id, &params.session_id, cursor, chunk);
            return;
        }
    }
    // Hydrate carries the same canonical v2 records as live delivery. Route
    // historical retained source records through the projector too, so an old
    // on-disk turn/spawn_complete row remains readable without restoring a
    // legacy wire lane.
    let mut replayed_envelopes = if features.projection_envelope_v2 && include_set.messages {
        Some(
            replayed
                .iter()
                .filter_map(|event| {
                    let UiProtocolLedgerEvent::Notification(UiNotification::EnvelopeV2(envelope)) =
                        project_lifecycle_event_to_v2_wire(ledger, &event.event, &event.cursor)?
                    else {
                        return None;
                    };
                    matches!(
                        &envelope.envelope.payload,
                        PayloadV2::BackgroundChildCompleted { .. }
                    )
                    .then_some(envelope.envelope)
                })
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };
    let mut replayed_tool_envelopes = if features.projection_envelope_v2 && include_set.messages {
        Some(
            replayed
                .iter()
                .filter_map(|event| {
                    let UiProtocolLedgerEvent::Notification(UiNotification::EnvelopeV2(envelope)) =
                        project_lifecycle_event_to_v2_wire(ledger, &event.event, &event.cursor)?
                    else {
                        return None;
                    };
                    hydrate_replays_tool_payload(&envelope.envelope).then_some(envelope.envelope)
                })
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };

    let (mut replayed_projection_envelopes, mut projection_thread_sequences) =
        if features.projection_envelope_v2 && include_set.messages {
            let projected = replayed
                .iter()
                .filter_map(|event| {
                    let UiProtocolLedgerEvent::Notification(UiNotification::EnvelopeV2(envelope)) =
                        project_lifecycle_event_to_v2_wire(ledger, &event.event, &event.cursor)?
                    else {
                        return None;
                    };
                    Some(envelope.envelope)
                })
                .collect::<Vec<_>>();
            let (events, checkpoints) = compact_hydrate_projection_replay(projected);
            (Some(events), Some(checkpoints))
        } else {
            (None, None)
        };

    let expose_message_id = features.projection_envelope_v2 && include_set.messages;
    // One complete-or-error scan for Changes and canonical identities, off the
    // async executor. Never replace the client snapshot with a partial history.
    let retained = if include_set.messages {
        let ledger = Arc::clone(ledger);
        let session = params.session_id.clone();
        let through = head_cursor.clone();
        let references = tokio::task::spawn_blocking(move || {
            ledger.retained_hydrate_references(&session, &through, expose_message_id)
        })
        .await
        .map_err(|error| {
            warn!(%error, "hydrate reference worker failed");
            super::ui_protocol_ledger::hydrate_references_error("worker_failed", None)
        })
        .and_then(|result| result);
        match references {
            Ok(references) => references,
            Err(error) => {
                let _ = send_rpc_error(ws, Some(id), error);
                return;
            }
        }
    } else {
        Vec::new()
    };
    // UPCR-2026-086: tool outcomes come from the same retained scan that
    // feeds the canonical identities — keyed by tool_call_id, never by text.
    // A provider can reuse an id in a later turn; when the retained
    // completions for one id disagree, the outcome is ambiguous and the row
    // omits is_error ("unknown") instead of showing one occurrence's result
    // for both.
    let completions_by_id: std::collections::HashMap<
        String,
        Vec<(bool, octos_ui_protocol::ui_protocol::TurnId)>,
    > = {
        let mut by_id: std::collections::HashMap<
            String,
            Vec<(bool, octos_ui_protocol::ui_protocol::TurnId)>,
        > = std::collections::HashMap::new();
        for event in &retained {
            if let Some((id, Some(success), turn)) =
                super::ui_protocol_ledger::tool_completed_outcome(&event.event)
            {
                by_id.entry(id).or_default().push((success, turn));
            }
        }
        by_id
    };
    let canonical_envelopes = if expose_message_id {
        retained
            .iter()
            .filter(|event| event.cursor.seq <= head_cursor.seq)
            .filter_map(|event| {
                let UiProtocolLedgerEvent::Notification(UiNotification::EnvelopeV2(envelope)) =
                    project_lifecycle_event_to_v2_wire(ledger, &event.event, &event.cursor)?
                else {
                    return None;
                };
                matches!(
                    envelope.envelope.payload,
                    PayloadV2::AssistantPersisted { .. }
                        | PayloadV2::BackgroundChildCompleted { .. }
                )
                .then_some(envelope)
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let claimed_message_ids = canonical_envelopes
        .iter()
        .filter(|notification| notification.session_id == params.session_id)
        .filter_map(|notification| match &notification.envelope.payload {
            PayloadV2::AssistantPersisted { meta, .. } => Some(meta.message_id.as_str()),
            PayloadV2::BackgroundChildCompleted { message_id, .. } => Some(message_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();

    // Lock once; gather all the in-memory chat state we need so the
    // result reflects a single sessions-side snapshot.
    let work_mode;
    let (messages, threads_projection, context, context_state) = {
        let mut sessions_guard =
            match super::session_mutation_proxy::lock_sessions(sessions.clone()).await {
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
        let data_dir = sessions_guard.data_dir();
        let resident = sessions_guard.get_or_create(&params.session_id).await;
        // An explicit export can read sealed segments without expanding the
        // resident Session or changing the normal reconnect memory budget.
        let archived;
        let session = if include_set.complete_messages && resident.is_partial() {
            let Some(full) = sessions_guard
                .load_full(&params.session_id)
                .await
                .filter(|full| !full.is_partial())
            else {
                let _ = send_rpc_error(
                    ws,
                    Some(id),
                    runtime_unavailable_error("Complete session history is unavailable"),
                );
                return;
            };
            archived = full;
            &archived
        } else {
            &*resident
        };
        work_mode = features
            .session_work_mode_v1
            .then(|| WorkMode::from_stored(session.work_mode.as_deref()));
        let (context, context_state) = if params.message_cursor.is_none()
            && features.context_lifecycle_available()
        {
            let (context, context_state) = appui_context_inspection_snapshot(
                state.server_runtime(),
                &data_dir,
                &params.session_id,
                &session.messages,
                true,
            );
            context_snapshot_for_features(Some(context), Some(context_state), features)
        } else {
            (None, None)
        };
        let canonical_identities = hydrated_canonical_message_identities(
            &params.session_id,
            &session.messages,
            &canonical_envelopes,
        );
        // UPCR-2026-086 (alan0x r2): an id's outcome is shown only when every
        // durable tool row with it can be matched — the row count must equal
        // the retained completions and they must agree. A completion that
        // fell out of retention must not lend its outcome to an older row.
        // alan0x r4: equal counts do not identify the matching call — a
        // rolled-back turn's completion must not lend its outcome to a
        // surviving row that reused the id. Resolve each completion's turn
        // to its thread through the retained ledger projection and keep it
        // only when that thread survived; a turn with no ledger linkage
        // falls back to the count rule.
        // Unconditional, matching main's T-0752 merge: also the surviving-
        // thread authority for scoping the ledger-derived sections.
        let threads_projection = Some(build_thread_graph_entries(session));
        let surviving_threads: std::collections::HashSet<&str> = threads_projection
            .iter()
            .flat_map(|(graph, _)| graph.iter())
            .map(|entry| entry.thread_id.as_str())
            .collect();
        let tool_outcomes: std::collections::HashMap<String, bool> = {
            let mut rows_by_id: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for msg in &session.messages {
                if msg.role.as_str() == "tool"
                    && let Some(id) = msg.tool_call_id.as_deref()
                {
                    *rows_by_id.entry(id).or_default() += 1;
                }
            }
            let requested_row = params
                .message_cursor
                .as_ref()
                .and_then(|cursor| session.messages.get(cursor.seq));
            completions_by_id
                .iter()
                .filter(|(id, _)| {
                    requested_row.is_none_or(|row| row.tool_call_id.as_ref() == Some(*id))
                })
                .filter_map(|(id, outcomes)| {
                    let outcomes: Vec<bool> = outcomes
                        .iter()
                        .filter(|(_, turn)| {
                            match project_turn_from_ledger(turn, &retained).thread_id {
                                Some(thread) => surviving_threads.contains(thread.as_str()),
                                // alan0x r5: the start fell outside retention —
                                // is_none_or would admit a rolled-back turn's
                                // completion. Keep an unlinked completion only
                                // when no retained start for this call id
                                // belongs to a DIFFERENT turn (evidence the id
                                // was reused across turns).
                                None => !retained.iter().any(|event| {
                                    let UiProtocolLedgerEvent::Notification(
                                        UiNotification::EnvelopeV2(envelope),
                                    ) = &event.event
                                    else {
                                        return false;
                                    };
                                    matches!(
                                        &envelope.envelope.payload,
                                        PayloadV2::ToolStart { tool_call_id, .. }
                                            if tool_call_id == id
                                                && envelope.envelope.turn_id != turn.0.to_string()
                                    )
                                }),
                            }
                        })
                        .map(|(outcome, _)| *outcome)
                        .collect();
                    (rows_by_id.get(id.as_str()).copied().unwrap_or(0) == outcomes.len()
                        && !outcomes.is_empty()
                        && outcomes.iter().all(|&o| o == outcomes[0]))
                    .then(|| (id.clone(), outcomes[0]))
                })
                .collect()
        };
        let project = |seq: usize, msg: &Message, tool_name: Option<&str>, content: String| {
            // Shared user-transcript projection (#3498): media-view rows lose
            // their model-routing fields on EVERY hydrate lane (first page
            // and cursor chunks alike); the model history keeps them.
            let content = if msg.role == MessageRole::Tool {
                octos_core::transcript_projection::strip_model_internal_media_fields(
                    tool_name, &content,
                )
            } else {
                content
            };
            let canonical_identity = canonical_identities.get(&seq);
            let seq = seq as u64;
            // V2 clients get a transcript identity that matches
            // assistant_persisted/background_child_completed.
            let message_id = if expose_message_id {
                canonical_identity.map(|(id, _)| id.clone()).or_else(|| {
                    let candidate = format!(
                        "{}:{seq}:{}",
                        params.session_id.0,
                        msg.timestamp.timestamp_nanos_opt().unwrap_or(0),
                    );
                    // A rejected claim must not re-enter as the
                    // fallback ID: the client correlates by ID even
                    // when source is absent. Leave it unbound.
                    (!claimed_message_ids.contains(candidate.as_str())).then_some(candidate)
                })
            } else {
                None
            };
            let source = canonical_identity
                .filter(|(_, background)| *background)
                .map(|_| "background".to_owned());
            HydratedMessage {
                seq,
                role: msg.role.as_str().to_owned(),
                content,
                turn_id: None, // Message struct does not carry typed turn_id today
                thread_id: msg.thread_id.clone(),
                client_message_id: msg.client_message_id.clone(),
                persisted_at: msg.timestamp,
                message_id,
                source,
                // The store persists reasoning; without this the
                // "· reasoning" block vanishes on every client
                // restart. Same v2 gate as message_id/source.
                reasoning_content: if expose_message_id {
                    msg.reasoning_content.clone()
                } else {
                    None
                },
                // P1.3 fix: surface canonical-ledger media so a
                // client reconnecting after a disconnect can
                // re-render the same `.md` / `.mp3` / `.pptx`
                // attachment carried by the v2 projection.
                media: msg.media.clone(),
                // UPCR-2026-039: ungated like media. A client
                // without v2 tool envelopes (a stdio host) names
                // reloaded tool rows from these.
                tool_call_id: msg.tool_call_id.clone(),
                tool_name: tool_name.map(str::to_owned),
                tool_calls: hydrated_tool_calls(msg),
                // UPCR-2026-086: the row's outcome from the
                // retained completion, only for tool rows with a
                // recorded result; absent means unknown.
                is_error: (msg.role.as_str() == "tool")
                    .then(|| {
                        msg.tool_call_id
                            .as_deref()
                            .and_then(|id| tool_outcomes.get(id))
                            .map(|success| !success)
                    })
                    .flatten(),
                peer_message: workspace_team::message_record(msg),
            }
        };
        if let Some(cursor) = &params.message_cursor {
            let seq = cursor.seq;
            let chunk = hydrate_message_chunk(&session.messages, cursor).and_then(|mut chunk| {
                let msg = &session.messages[seq];
                let name = hydrated_tool_names(&session.messages).nth(seq).flatten();
                // Bound owned row allocations before copying potentially large reasoning,
                // attachment lists or descriptors. The encoder checks escaped bytes.
                let strings = msg
                    .media
                    .iter()
                    .map(String::as_str)
                    .chain(
                        msg.tool_calls
                            .iter()
                            .flatten()
                            .flat_map(|c| [c.id.as_str(), c.name.as_str()]),
                    )
                    .chain(msg.client_message_id.as_deref())
                    .chain(name)
                    .chain(
                        msg.reasoning_content
                            .as_deref()
                            .filter(|_| expose_message_id),
                    );
                if strings.map(|s| s.len() + 2).sum::<usize>() > MAX_TEXT_FRAME_BYTES {
                    return Err(hydrate_budget_error());
                }
                let body = std::mem::take(&mut chunk.row.content);
                chunk.row = project(seq, msg, name, body);
                Ok(chunk)
            });
            drop(sessions_guard);
            deliver_message_chunk(ws, id, &params.session_id, cursor, chunk);
            return;
        }
        let messages = include_set.messages.then(|| {
            session
                .messages
                .iter()
                .zip(hydrated_tool_names(&session.messages))
                .enumerate()
                .filter(|(seq, _)| {
                    params
                        .after
                        .as_ref()
                        .is_none_or(|after| *seq as u64 > after.seq)
                })
                .filter(|(_, (msg, _))| hydrate_shows_row(msg, features))
                .map(|(seq, (msg, name))| project(seq, msg, name, msg.content.clone()))
                .collect::<Vec<_>>()
        });
        // T-0752: the surviving-thread authority — built above (T-0732 r5
        // hoisted it ahead of the outcomes oracle).
        (messages, threads_projection, context, context_state)
    };

    let threads = if include_set.threads {
        threads_projection
            .clone()
            .map(|(threads, _orphans)| threads)
    } else {
        None
    };

    let surviving_thread_ids: std::collections::HashSet<&str> = threads_projection
        .as_ref()
        .map(|(threads, _)| {
            threads
                .iter()
                .map(|entry| entry.thread_id.as_str())
                .collect()
        })
        .unwrap_or_default();

    // T-0752: every ledger-derived section is scoped to threads that survived
    // the store's trim — a rolled-back turn's envelopes, tool events, and file
    // mutations must not rebuild it after a refresh.
    let envelope_survives = |envelope: &octos_ui_protocol::ui_protocol::EnvelopeV2| {
        let thread_id = envelope.thread_id.as_str();
        // alan0x r4: a background child completes on its own
        // `<parent>:background:<task>` stream — keep it when the PARENT
        // thread survived the trim (parent thread ids contain no colon).
        surviving_thread_ids.contains(thread_id)
            || thread_id
                .split_once(":background:")
                .is_some_and(|(parent, _)| surviving_thread_ids.contains(parent))
    };
    if let Some(envelopes) = replayed_envelopes.as_mut() {
        envelopes.retain(envelope_survives);
    }
    if let Some(envelopes) = replayed_tool_envelopes.as_mut() {
        envelopes.retain(envelope_survives);
    }
    if let Some(envelopes) = replayed_projection_envelopes.as_mut() {
        envelopes.retain(envelope_survives);
    }
    // alan0x r5: the resume checkpoints must follow the same trim — a
    // checkpoint for a thread whose projection was dropped would resume a
    // client onto a rolled-back stream.
    if let Some(sequences) = projection_thread_sequences.as_mut() {
        sequences.retain(|thread_id, _| {
            surviving_thread_ids.contains(thread_id.as_str())
                || thread_id
                    .split_once(":background:")
                    .is_some_and(|(parent, _)| surviving_thread_ids.contains(parent))
        });
    }
    let live_turn_id = {
        let registry = active_turns.lock().await;
        registry
            .get(&params.session_id)
            .filter(|entry| entry.store == storage_key)
            .map(|entry| entry.turn_id.clone())
    };
    let turns = if include_set.turns {
        let projected_threads = threads_projection
            .as_ref()
            .map(|(t, _)| t.clone())
            .unwrap_or_default();
        Some(
            collect_session_turns(
                &params.session_id,
                Some(&storage_key),
                active_turns,
                &replayed,
                &projected_threads,
            )
            .await
            .into_iter()
            // T-0752: a turn whose thread did not survive the store's trim
            // (a rollback) is not replayed — otherwise a refreshed client
            // rebuilds the rolled-back turn from lifecycle state even though
            // its messages are gone.
            // A live turn may have no persisted thread yet (alan0x r2); an
            // INCREMENTAL read can also fail to resolve a completed turn's
            // thread (its linking envelope precedes the cursor). `None` is
            // kept only for the turn still in the active registry (alan0x
            // r4): a completed turn with no resolvable thread in the
            // surviving graph is a rolled-back turn — drop it.
            .filter(|turn| {
                turn.thread_id
                    .as_deref()
                    .map(|thread_id| surviving_thread_ids.contains(thread_id))
                    .unwrap_or_else(|| live_turn_id.as_ref() == Some(&turn.turn_id))
            })
            .collect(),
        )
    } else {
        None
    };

    let pending_approvals = if include_set.pending_approvals {
        let mut events: Vec<_> = approvals
            .pending_for_session(&params.session_id)
            .into_iter()
            .filter(|approval| {
                PromptId::Approval(&approval.approval_id).in_store(ledger, &approval.session_id)
            })
            .filter(|approval| {
                pending_approval_visible_to_connection(approvals, approval, ws.connection_id.0)
            })
            .collect();
        match spend_rpc::pending(ws, state, ledger, &params.session_id, routed_profile_id).await {
            Ok(spend) => events.extend(spend),
            Err(error) => {
                let _ = send_rpc_error(ws, Some(id), error);
                return;
            }
        }
        Some(events)
    } else {
        None
    };

    // UPCR-2026-023: hydrate still-pending structured user-questions alongside
    // pending approvals (same `pending_approvals` include section), but only
    // for a connection that negotiated `user_question.v1` — a client without
    // the capability has no `user_question/respond` path, so the section is
    // omitted (not `null`) exactly like a non-negotiated wire event is
    // filtered out. Mirrors the `session/open` pending-question replay gate.
    let pending_questions = if include_set.pending_approvals && features.user_question_v1 {
        Some(
            questions
                .pending_for_session(&params.session_id)
                .into_iter()
                .filter(|question| {
                    PromptId::Question(&question.question_id).in_store(ledger, &question.session_id)
                })
                .filter(|question| {
                    pending_question_visible_to_connection(questions, question, ws.connection_id.0)
                })
                .collect(),
        )
    } else {
        None
    };

    let file_mutations: Option<Vec<octos_ui_protocol::ui_protocol::UiFileMutationNotice>> =
        include_set.messages.then(|| {
            // T-0752 + alan0x r3: resolve each mutation to the thread of the
            // LATEST tool start for its call BEFORE the mutation row — the
            // retained list is seq-ordered, so a reused call id attributes
            // each occurrence to its own turn, not the last one globally.
            let mut threads: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut rows = Vec::new();
            for entry in &retained {
                if let Some((call, thread)) =
                    super::ui_protocol_ledger::tool_start_reference(&entry.event)
                {
                    threads.insert(call.to_owned(), thread.to_owned());
                }
                if let Some(notice) = super::ui_protocol_ledger::file_mutation(&entry.event) {
                    let thread = notice
                        .tool_call_id
                        .as_deref()
                        .and_then(|call| threads.get(call).cloned());
                    rows.push((notice.clone(), thread));
                }
            }
            // A mutation whose resolved thread was rolled back is dropped; a
            // session-level mutation (no start row) stays.
            rows.retain(|(_, thread)| {
                thread
                    .as_deref()
                    .is_none_or(|thread| surviving_thread_ids.contains(thread))
            });
            rows.into_iter().map(|(notice, _)| notice).collect()
        });

    let router_failovers = include_set.messages.then(|| {
        retained
            .iter()
            .filter_map(|entry| super::ui_protocol_ledger::router_failover(&entry.event).cloned())
            .collect()
    });

    let result = SessionHydrateResult {
        message_chunk: None,
        file_mutations,
        router_failovers,
        session_id: params.session_id,
        cursor: head_cursor,
        context,
        context_state,
        messages,
        threads,
        turns,
        pending_approvals,
        pending_questions,
        replayed_envelopes,
        replayed_tool_envelopes,
        replayed_projection_envelopes,
        projection_thread_sequences,
        work_mode,
    };
    send_hydrate_result(ws, id, result, include_set.complete_messages).await;
}
