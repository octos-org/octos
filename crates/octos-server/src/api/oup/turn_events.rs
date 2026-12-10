//! The event pump of a standalone turn: forward what the agent task reports
//! until the turn reaches its terminal, by a final answer, an error, a lost
//! terminal or an interrupt.

use super::*;

/// What the pump works on. The receivers and trackers are borrowed because
/// the caller goes on using them after the terminal.
pub(super) struct TurnEvents<'a> {
    pub(super) state: &'a Arc<AppState>,
    pub(super) session_runtime: &'a Arc<crate::runtime::SessionRuntime>,
    pub(super) session_id: &'a SessionKey,
    pub(super) turn_id: &'a TurnId,
    pub(super) ws: Arc<dyn TurnConnection>,
    pub(super) ledger: &'a Arc<UiProtocolLedger>,
    pub(super) progress_dropped: &'a Arc<AtomicU64>,
    pub(super) turn_end_hooks: &'a Option<Arc<octos_agent::HookExecutor>>,
    pub(super) turn_end_summary: &'a String,
    pub(super) turn_end_hook_ctx: &'a octos_agent::HookContext,
    pub(super) peer_lifetime_turn: &'a Option<PeerLifetimeTurn>,
    pub(super) dispatched_prompt: &'a Option<Arc<DispatchedTurnPrompt>>,
    pub(super) token_tracker: &'a Arc<octos_agent::TokenTracker>,
    pub(super) turn_state: &'a Arc<TokioMutex<TurnState>>,
    pub(super) steer_buffer: &'a Option<octos_agent::SharedSteerBuffer>,
    pub(super) peers_root: &'a Option<std::path::PathBuf>,
    pub(super) turn_writes: &'a Option<Arc<turn_commit::Capture>>,
    pub(super) tool_registry: &'a Arc<octos_agent::ToolRegistry>,
    pub(super) gathered_peer_results: &'a GatheredPeerResults,
    pub(super) progress_context: &'a ProgressMappingContext,
    pub(super) contracts: &'a Arc<UiProtocolContractStores>,
    pub(super) progress_workspace_root: &'a Option<std::path::PathBuf>,
    pub(super) interrupt_rx: &'a mut mpsc::Receiver<()>,
    pub(super) progress_rx: &'a mut mpsc::Receiver<String>,
    pub(super) agent_finished_rx: &'a mut mpsc::Receiver<()>,
    pub(super) voice_failure_rx: &'a mut Option<mpsc::UnboundedReceiver<octos_agent::TurnFailure>>,
    pub(super) voice_reply: &'a mut Option<turn_voice::VoiceReply>,
    pub(super) task_output_delta_tracker: &'a mut TaskOutputDeltaTracker,
}

/// How the pump ended.
pub(super) struct Pumped {
    pub(super) interrupt_observed: bool,
    pub(super) final_tokens_consumed: u64,
    pub(super) final_goal_reply: Option<String>,
}

impl TurnEvents<'_> {
    pub(super) async fn pump(self) -> Pumped {
        let Self {
            state,
            session_runtime,
            session_id,
            turn_id,
            ws,
            ledger,
            progress_dropped,
            turn_end_hooks,
            turn_end_summary,
            turn_end_hook_ctx,
            peer_lifetime_turn,
            dispatched_prompt,
            token_tracker,
            turn_state,
            steer_buffer,
            peers_root,
            turn_writes,
            tool_registry,
            gathered_peer_results,
            progress_context,
            contracts,
            progress_workspace_root,
            interrupt_rx,
            progress_rx,
            agent_finished_rx,
            voice_failure_rx,
            voice_reply,
            task_output_delta_tracker,
        } = self;
        let mut saw_delta = false;
        let mut interrupt_observed = false;
        // #1133 — fold the `done` event's `tokens_in + tokens_out` into a
        // running total so the post-turn goal accountant can call
        // `record_goal_turn(..., tokens_consumed, elapsed)` with real
        // numbers. The agent_task only ever emits one `done` per turn (the
        // outer match below breaks immediately), so this is effectively
        // a once-write; using a mutable u64 keeps the wiring narrow and
        // avoids a second pass through `response.token_usage`.
        let mut final_tokens_consumed: u64 = 0;
        // Only the current turn's committed final answer may claim completion.
        // Errored fragments and unrelated history rows are never candidates.
        let mut final_goal_reply: Option<String> = None;

        // Terminal-branch tails shared by `done`, `error` and the lost-terminal path below.
        macro_rules! record_peer_turn_result {
            ($outcome:expr, $text:expr) => {{
                let text: &str = $text;
                if let Err(error) = state.ui_protocol.workspace_teams.record_result(
                    &session_runtime.profile.data_dir,
                    &session_runtime.workspace_root,
                    &session_id,
                    &turn_id.0.to_string(),
                    text,
                ) {
                    tracing::warn!(%error, "failed to persist workspace peer result");
                }
                write_peer_result_if_peer_session(
                    &state,
                    &session_id,
                    &turn_id,
                    $outcome,
                    text,
                    final_tokens_consumed,
                    peer_lifetime_turn.as_ref(),
                );
                maybe_enqueue_peer_fleet_synthesis(&state, &session_id).await;
            }};
        }
        macro_rules! master_fleet_synthesis {
            () => {
                maybe_enqueue_peer_fleet_synthesis_for_master(
                    &state,
                    &session_id,
                    &session_runtime.profile.profile_id,
                )
                .await
            };
        }
        macro_rules! turn_end_hooks {
            () => {{
                flush_replay_lossy(&ws, &ledger, &session_id, &progress_dropped);
                crate::session_actor::emit_lifecycle_hook_payload(
                    turn_end_hooks.as_ref(),
                    &session_id,
                    octos_agent::HookPayload::on_turn_end(
                        turn_end_summary.clone(),
                        Some(&turn_end_hook_ctx),
                    ),
                )
                .await;
            }};
        }
        loop {
            // Race progress events against the interrupt signal so an interrupt
            // can wake us out of `progress_rx.recv()` even if the agent task is
            // mid-await. The state mutex is the actual race winner; this select
            // is a notification, not a guard.
            //
            // task-interrupt-breaks-progress-wait: on `Interrupted` we BREAK
            // right here. The old shape (`continue`, then a post-select check)
            // re-entered the select with the interrupt arm disabled and waited
            // for the NEXT progress event — a silent long tool (`bash sleep …`)
            // held the terminal back until the ~8 s status_word heartbeat and the
            // client's 5 s turn/interrupt ack timed out.
            let event = match crate::turn_loop::next_turn_loop_step(
                interrupt_rx,
                progress_rx,
                agent_finished_rx,
                interrupt_observed,
            )
            .await
            {
                crate::turn_loop::TurnLoopStep::Interrupted => {
                    // The handler transitioned state to `Interrupting`. Drop any
                    // remaining progress events on the floor; they are no longer
                    // observable to the client.
                    interrupt_observed = true;
                    break;
                }
                crate::turn_loop::TurnLoopStep::Closed => break,
                crate::turn_loop::TurnLoopStep::AgentFinished => {
                    if let Some(prompt) = dispatched_prompt.as_ref() {
                        prompt.persist(session_id).await;
                    }
                    // #2807 — the agent body ended but no terminal event made it
                    // through the drain (its send was shed past
                    // TERMINAL_SEND_BUDGET, or the task panicked). Terminate the
                    // turn here instead of parking in recv() forever: the rotator
                    // and the delivery worker keep the progress channel open, so
                    // `Closed` alone never fires. The shed terminal frame is
                    // disclosed by the replay_lossy counter flushed below. The
                    // closing work mirrors the error arm minus the event-carried
                    // fields (the goal sentinel died with the shed event; the
                    // usage below charges the live tracker instead, #2811).
                    final_tokens_consumed =
                        final_tokens_consumed.saturating_add(tracker_live_spend(token_tracker));
                    let lost_message =
                        "the agent task ended without producing a deliverable terminal event";
                    warn!(
                        session = %session_id.0,
                        turn = %turn_id.0,
                        "agent task ended without a terminal event; emitting terminal_lost"
                    );
                    record_peer_turn_result!(TurnTerminalOutcome::Errored, lost_message);
                    master_fleet_synthesis!();
                    turn_end_hooks!();
                    try_emit_terminal(
                        turn_state,
                        TerminalReason::Errored,
                        &ws,
                        ledger,
                        session_id,
                        turn_id,
                        Some(("terminal_lost", lost_message)),
                        None,
                        steer_buffer.as_ref(),
                        peers_root.as_deref(),
                    )
                    .await
                    .unwrap_or_else(report_terminal_delivery_error);
                    break;
                }
                crate::turn_loop::TurnLoopStep::Progress(data) => {
                    match serde_json::from_str::<Value>(&data) {
                        Ok(event) => event,
                        Err(_) => continue,
                    }
                }
            };
            match event.get("type").and_then(Value::as_str) {
                Some("done") => {
                    if !saw_delta {
                        if let Some(content) = event.get("content").and_then(Value::as_str) {
                            if !content.is_empty() {
                                // message/delta is ephemeral per spec § 9 — drops
                                // are silent at DEBUG.
                                let _ = send_notification_ephemeral(
                                    &ws,
                                    ledger,
                                    UiNotification::MessageDelta(MessageDeltaEvent {
                                        session_id: session_id.clone(),
                                        topic: None,
                                        turn_id: turn_id.clone(),
                                        text: content.to_string(),
                                    }),
                                );
                            }
                        }
                    }
                    // #1133 — capture the agent task's reported token spend
                    // for the post-turn goal accountant. The agent_task spawn
                    // builds this JSON from `response.token_usage` so we
                    // observe the SAME numbers that flow through the cost
                    // accountant / supervisor hooks. Saturating add keeps the
                    // accumulator total-safe for malformed payloads.
                    let (tokens_in, tokens_out) =
                        add_event_tokens(&event, &mut final_tokens_consumed);
                    // Issue #1332: thread `done` payload data into the
                    // `turn/completed` lifecycle event. Tokens come from the
                    // same `response.token_usage` values the cost accountant
                    // sees; `session_result` is built from the cursor +
                    // message_id the persist block stamped when the final
                    // assistant row committed. The SSE bridge that
                    // originally fed these fields was removed in
                    // M9-α-5/α-6 (PR #855) — without this wiring the
                    // capability-gated fields stayed `None` for every
                    // WS-driven turn, leaving capability-aware clients
                    // unable to tell "no data" from "stub".
                    let done_cursor: Option<UiCursor> = event
                        .get("cursor")
                        .filter(|value| !value.is_null())
                        .and_then(|value| serde_json::from_value(value.clone()).ok());
                    // Issue #1337 codex round-2: prefer the carrier-pinned
                    // committed_seq for `TurnSessionResult`. The
                    // assistant-row carrier captures its seq at stamp time;
                    // the loop's `cursor` may have advanced past it onto a
                    // following tool row in the trimmed-dedupe path (where
                    // an assistant row with tool_calls is followed by tool
                    // rows). Building `session_result.committed_seq` from
                    // `cursor.seq` would break per-row identity because
                    // `message_id` still points at the assistant row.
                    let session_result = build_turn_session_result_from_done(&event);
                    if session_result.is_some() {
                        final_goal_reply = event
                            .get("content")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                    }
                    let details = TurnCompletionDetails {
                        cursor: done_cursor,
                        tokens_in: Some(u32::try_from(tokens_in).unwrap_or(u32::MAX)),
                        tokens_out: Some(u32::try_from(tokens_out).unwrap_or(u32::MAX)),
                        session_result,
                        token_usage: event
                            .get("token_usage")
                            .and_then(|usage| serde_json::from_value(usage.clone()).ok()),
                        partial_result: None,
                    };
                    // #1801 v2: a peer session's terminal leaves its result on
                    // the blackboard (result.md beside the brief). #1965 — the
                    // turn's accumulated spend (folded from this `done` event
                    // just above) rides along so a goal-bound peer charges the
                    // master goal's budget.
                    record_peer_turn_result!(
                        TurnTerminalOutcome::Completed,
                        event.get("content").and_then(Value::as_str).unwrap_or("")
                    );
                    // #2003 — also evaluate on the MASTER-idle edge. No-ops for a peer
                    // session (handled just above) and for a session with no fleet.
                    // FIX-04: flush any accumulated drops before the lifecycle
                    // terminal so the client knows the cursor is incomplete.
                    turn_end_hooks!();
                    if let Some(capture) = turn_writes.as_ref() {
                        if tool_registry.spawn_only_was_invoked() {
                            octos_agent::progress::TurnWriteSink::invalidate(capture.as_ref());
                        }
                        let capture = capture.clone();
                        if let Err(err) = tokio::task::spawn_blocking(move || capture.save_images())
                            .await
                            .unwrap_or_else(|join| Err(std::io::Error::other(join)))
                        {
                            tracing::warn!(%err, "could not save turn file images");
                        }
                    }
                    // Keep continuation admission out of the terminal→receipt gap.
                    // The dispatcher takes this same registry lock before claiming
                    // a queued synthesis. No provider work is awaited under it.
                    let active_registry = Arc::clone(&state.server_runtime().active_turns);
                    let admission = active_registry.lock().await;
                    let terminal_result = try_emit_terminal(
                        turn_state,
                        TerminalReason::Completed,
                        &ws,
                        ledger,
                        session_id,
                        turn_id,
                        None,
                        Some(details),
                        steer_buffer.as_ref(),
                        peers_root.as_deref(),
                        // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
                    )
                    .await;
                    match terminal_result {
                        Ok(()) => {}
                        Err(error) => {
                            report_terminal_delivery_error(error);
                            break;
                        }
                    };
                    if let Err(error) = commit_gathered_peer_results(
                        state.server_runtime(),
                        &session_runtime.profile.data_dir.join("peers"),
                        session_id,
                        gathered_peer_results,
                        &*turn_state.lock().await,
                        &event,
                    ) {
                        tracing::warn!(?error, "failed to commit peer consumption receipts");
                    }
                    drop(admission);
                    master_fleet_synthesis!();
                    break;
                }
                Some("error") => {
                    if let Some(prompt) = dispatched_prompt.as_ref() {
                        prompt.persist(session_id).await;
                    }
                    let message = event
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("turn failed")
                        .to_string();
                    // #1969 — fold the errored turn's accumulated usage into
                    // `final_tokens_consumed` BEFORE the peer-result write and the
                    // post-turn `record_goal_turn`, mirroring the `done` arm. The
                    // agent loop now attaches the turn total to the bailed error
                    // and the agent task surfaces it on this event, so a peer/goal
                    // turn that burned tokens before failing charges its real spend
                    // instead of under-charging 0. Absent (older/malformed payload,
                    // or a non-loop error with no carrier) → 0, as before.
                    add_event_tokens(&event, &mut final_tokens_consumed);
                    // Voice fail-fast: a classified `TurnFailure` rode the side
                    // channel. Speak a short apology through the SAME TTS worker as
                    // a normal reply, and DRAIN the worker before the terminal so
                    // the audio is emitted ahead of the terminal frame (a canonical
                    // client's post-completion barrier would otherwise drop a
                    // file/attached envelope emitted after the terminal). Surface
                    // the classified variant as the terminal code + the friendly
                    // spoken text as the message. Text turns: unchanged.
                    let voice_failure = voice_failure_rx.as_mut().and_then(|rx| rx.try_recv().ok());
                    let (code, wire_msg): (&str, String) = match &voice_failure {
                        Some(failure) => {
                            let speech = crate::api::voice_turn::voice_error_speech(failure);
                            if let Some(voice) = voice_reply.as_mut() {
                                voice.speak_and_drain(speech).await;
                            }
                            let code = match failure {
                                octos_agent::TurnFailure::LlmError { error, .. } => {
                                    error.variant_name()
                                }
                                octos_agent::TurnFailure::EmptyResponse => "empty_response",
                            };
                            (code, speech.to_string())
                        }
                        None => (
                            event
                                .get("code")
                                .and_then(Value::as_str)
                                .unwrap_or("runtime_error"),
                            message,
                        ),
                    };
                    let turn_outcome = if code.contains("rate_limit")
                        || code.contains("rate_limited")
                        || wire_msg.contains("rate_limit")
                        || wire_msg.contains("rate_limited")
                        || code.contains("429")
                        || wire_msg.contains("429")
                    {
                        TurnTerminalOutcome::RateLimited
                    } else {
                        TurnTerminalOutcome::Errored
                    };
                    // #1965/#1969 — `final_tokens_consumed` now carries the errored
                    // turn's real accumulated spend (folded from this event's token
                    // fields just above), so a goal-bound peer that rate-limited
                    // mid-run charges the master goal instead of 0.
                    record_peer_turn_result!(turn_outcome, &wire_msg);
                    // #2003 — also evaluate on the MASTER-idle edge. No-ops for a peer
                    // session (handled just above) and for a session with no fleet.
                    master_fleet_synthesis!();
                    turn_end_hooks!();
                    try_emit_terminal(
                        turn_state,
                        TerminalReason::Errored,
                        &ws,
                        ledger,
                        session_id,
                        turn_id,
                        Some((code, wire_msg.as_str())),
                        Some(TurnCompletionDetails {
                            // Only the structured current-turn result may supply
                            // this total. Progress cost updates are session totals.
                            token_usage: event
                                .get("token_usage")
                                .and_then(|value| serde_json::from_value(value.clone()).ok()),
                            partial_result: event
                                .get("partial_result")
                                .and_then(|value| serde_json::from_value(value.clone()).ok()),
                            ..Default::default()
                        }),
                        steer_buffer.as_ref(),
                        peers_root.as_deref(),
                        // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
                    )
                    .await
                    .unwrap_or_else(report_terminal_delivery_error);
                    break;
                }
                _ => {
                    // Voice turn: accumulate streamed `token` text and hand off each
                    // complete sentence to the FIFO TTS worker for immediate synthesis,
                    // AND emit the same text — minus the trailing `[[VISUAL:...]]`
                    // marker — as the UI `message/delta`, then SKIP the generic token
                    // forward so the raw marker never reaches the wire (#1477).
                    if let Some(sent_delta) = voice_reply
                        .as_mut()
                        .and_then(|voice| voice.on_token(&event))
                    {
                        saw_delta |= sent_delta;
                        // Token handled for this voice turn — do NOT forward the
                        // raw token (it may carry the in-band marker).
                        continue;
                    }
                    forward_progress_event(
                        &ws,
                        ledger,
                        session_id,
                        progress_context,
                        contracts.as_ref(),
                        progress_workspace_root.as_deref(),
                        task_output_delta_tracker,
                        &mut saw_delta,
                        &event,
                    )
                    .await;
                }
            }
        }
        Pumped {
            interrupt_observed,
            final_tokens_consumed,
            final_goal_reply,
        }
    }
}
