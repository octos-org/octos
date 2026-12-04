//! Turn result builders, path/text sanitization, voice/sentinel helpers, and frame sizing.

use super::*;

/// Outcome of transitioning into a terminal state. `None` means we lost the
/// race — state was already terminal — and the caller must NOT emit anything.
pub(super) struct TerminalTransition {
    /// The final terminal reason reflected on the wire. May differ from the
    /// caller's `expected` if state was `Interrupting`.
    pub(super) reason: TerminalReason,
    /// Pending ack channel from a concurrent interrupt handler; signal after
    /// the wire-side emission completes.
    pub(super) ack: Option<oneshot::Sender<()>>,
}

/// Issue #1337 codex round-2: build a `TurnSessionResult` from the
/// agent-task `done` JSON. Sources `committed_seq` from the
/// carrier-pinned `final_assistant_committed_seq` rather than the
/// loop-wide `cursor.seq`.
///
/// Trimmed-dedupe scenario the loop's `cursor.seq` cannot describe
/// correctly:
///
///   1. Assistant carrier row is persisted at seq N (with `tool_calls`).
///   2. Subsequent tool rows persist at seq N+1, N+2, ...
///   3. The loop's `cursor` ends up at seq N+2.
///   4. `final_assistant_message_id` was stamped at the assistant row
///      (seq N) — that's the durable per-row identity.
///
/// Building `TurnSessionResult` from `cursor.seq` here would pair the
/// assistant's `message_id` (seq N) with a tool-row `committed_seq`
/// (seq N+2). Capability-aware clients that key off
/// `session_result.{committed_seq, message_id}` would see a contract
/// violation. This helper sources `committed_seq` from
/// `final_assistant_committed_seq` so it pins to the assistant row
/// regardless of how many tool rows followed in the same turn.
///
/// Degrades to `None` when either the carrier seq or the message_id is
/// absent (no synthesis + skipped carrier + JSONL write failures).
pub(super) fn build_turn_session_result_from_done(event: &Value) -> Option<TurnSessionResult> {
    let committed_seq = event
        .get("final_assistant_committed_seq")
        .and_then(Value::as_u64)?;
    let message_id = event
        .get("message_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)?;
    Some(TurnSessionResult {
        committed_seq,
        message_id,
        // `turn/start` does not carry a per-prompt `client_message_id`
        // (see `TurnStartParams`), so the originating-cmid lookup
        // degrades to `None` on the WS path. The gateway path
        // (`SessionActor::*`) carries cmids end to end — once that
        // path also pipes through `TurnCompletionDetails`, this branch
        // picks up cmid naturally.
        client_message_id: None,
    })
}

/// Cancel every still-running `spawn_only` background task this session
/// registered, on `turn/interrupt`.
///
/// Root cause this closes: a `spawn_only` tool (`run_pipeline` /
/// `deep_research`) detaches into its OWN `tokio::spawn` whose `JoinHandle` is
/// dropped, not awaited. The interrupt path's `agent_task.abort()` only stops
/// the foreground agent loop, so a hung pipeline kept running for minutes
/// after the user pressed Esc / `/stop`. `supervisor.cancel` fires each task's
/// cancel token, which the spawn_only worker now races against
/// (`octos-agent/src/agent/execution.rs`) and drops the in-flight pipeline /
/// LLM / web_search future at its next poll.
///
/// Turns are serialized per session, so the live background tasks belong to
/// the turn being interrupted. Already-terminal tasks are skipped
/// (`cancel` would return `AlreadyTerminal`); the call is idempotent.
///
/// The current turn's supervisor may be a restored projection of a task whose
/// producer belongs to an earlier turn. When the session store is available,
/// route through its execution-owner bridge exactly like explicit `task/cancel`;
/// cancelling the projection directly while that owner is reachable would fire
/// only its fresh token while the real producer continued to `Completed`. If
/// the owner is gone or out of process, the store keeps the same fallback
/// semantics as explicit `task/cancel`. Without a store the supervisor is the
/// only available authority, preserving the legacy fallback.
pub(super) fn cancel_session_spawn_only_tasks(
    store: Option<&crate::session_actor::SessionTaskQueryStore>,
    supervisor: &octos_agent::TaskSupervisor,
    session_id: &SessionKey,
) {
    for task in supervisor.get_tasks_for_session(&session_id.to_string()) {
        if task.status.is_terminal() {
            continue;
        }
        if let Some(store) = store {
            if let Err(octos_agent::TaskCancelError::NotFound) = store.cancel_task(&task.id) {
                tracing::debug!(
                    task_id = %task.id,
                    session = %session_id,
                    "spawn_only interrupt found no registered task supervisor"
                );
            }
        } else {
            let _ = supervisor.cancel(&task.id);
        }
    }
}

/// Atomically transition the turn state to `Terminal(_)` exactly once.
/// `Active` → `Terminal(expected)`. `Interrupting { ack }` →
/// `Terminal(Interrupted)` with `ack` for the caller to signal. `Terminal(_)`
/// is left intact — caller is the loser of a race and must not emit.
pub(super) async fn transition_to_terminal(
    turn_state: &TokioMutex<TurnState>,
    expected: TerminalReason,
) -> Option<TerminalTransition> {
    let mut state = turn_state.lock().await;
    let (reason, ack) = match std::mem::replace(&mut *state, TurnState::Active) {
        TurnState::Active => (expected, None),
        TurnState::Interrupting { ack, .. } => (TerminalReason::Interrupted, Some(ack)),
        TurnState::Terminal(prior) => {
            *state = TurnState::Terminal(prior);
            return None;
        }
    };
    *state = TurnState::Terminal(reason);
    Some(TerminalTransition { reason, ack })
}

/// Translate an `eyre::Report` escaping the agent loop into the
/// user-facing string the SPA renders inside a `runtime_error` envelope.
///
/// Codex round-2 MAJOR 2: the agent loop bails with the original
/// `eyre::Report` (still wrapping `LlmError`), so a naive
/// `error.to_string()` here would surface the operator-grade Display
/// string ("API error (anthropic/...): provider quota exhausted —
/// HTTP 403 ...") instead of the user-actionable
/// `HarnessError::message()` ("Provider quota exhausted (anthropic/...)
/// — top up or switch provider (...)").
///
/// Resolution ladder:
///   1. If a `HarnessError` is already in the chain (future-proofing
///      for loops that bail with a typed wrapper), use its
///      `message()` directly.
///   2. Else if an `LlmError` is in the chain, re-classify it via
///      `HarnessError::from_llm_error` and emit that message.
///   3. Fall through to the raw report Display string for non-LLM
///      failures (tool execution errors, plugin protocol errors, etc.)
///      where the report already carries the right text.
pub(super) fn classify_runtime_error_message(error: &eyre::Report) -> String {
    use octos_agent::HarnessError;
    use octos_llm::LlmError;
    // Lane-attributed composites carry the complete account of which lanes
    // failed and which API style addressed each one. A typed cause names only
    // its carrier lane, so lead with the actionable typed message and retain
    // the composite summary when it is present.
    let outer = error.to_string();
    let with_lane_summary = |typed: &str| {
        if outer.contains("api_style=") {
            format!("{typed} [lanes: {outer}]")
        } else {
            typed.to_owned()
        }
    };
    for cause in error.chain() {
        if let Some(harness) = cause.downcast_ref::<HarnessError>() {
            return with_lane_summary(harness.message());
        }
    }
    for cause in error.chain() {
        if let Some(llm) = cause.downcast_ref::<LlmError>() {
            return with_lane_summary(HarnessError::from_llm_error(llm).message());
        }
    }
    outer
}

/// UPCR-2026-014 follow-up (issue #1332): optional token + session_result
/// payload threaded from the agent-task `done` event into the lifecycle
/// terminal emit. Missing on paths with no LLM token data (M9 fixture,
/// slash-command shortcut, review/start).
#[derive(Debug, Default, Clone)]
pub(super) struct TurnCompletionDetails {
    pub(super) cursor: Option<UiCursor>,
    pub(super) tokens_in: Option<u32>,
    pub(super) tokens_out: Option<u32>,
    pub(super) session_result: Option<TurnSessionResult>,
    /// Exact usage of this turn (completed or failed), not the input/output
    /// session cost snapshot.
    pub(super) token_usage: Option<EnvelopeTokenUsage>,
    pub(super) partial_result: Option<TurnErrorPartialResult>,
}

/// Atomically transition state and emit exactly one terminal event. No-op if
/// the state is already `Terminal(_)`. See `transition_to_terminal` for the
/// state-machine details.
///
/// `completion_details` is consulted only when `expected_reason` is
/// `Completed`, except `token_usage`, which also accompanies an error or an
/// interrupt (the standalone turn's live tracker after its task stopped).
/// Populated on the standalone-turn path
/// from `done` (input/output tokens + structured token usage + cursor +
/// per-row identity); left as
/// `None` for paths that do not run the LLM (slash command, review/start
/// scatter-join, M9 fixture replays).
#[allow(clippy::too_many_arguments)]
/// #48b — the Errored-terminal observability decision: returns the
/// `malformed_exhausted` event DETAIL (the marker's payload — from just
/// after the marker up to the first `:`, i.e. `feedback_limit=3
/// observed_malformed=4`) when the terminal message STARTS WITH the marker
/// (prefix only — a marker buried mid-text does not trigger), else None
/// (the ordinary turn_error path applies unchanged).
pub(super) fn malformed_exhausted_detail_for_terminal(message: &str) -> Option<String> {
    let rest = message.strip_prefix(octos_agent::MALFORMED_TOOLCALL_EXHAUSTED_MARKER)?;
    let rest = rest.trim_start();
    let detail = rest.split(':').next().unwrap_or("").trim();
    (!detail.is_empty()).then(|| detail.to_owned())
}

pub(super) fn report_terminal_delivery_error(error: SendError) {
    tracing::warn!(
        ?error,
        "terminal durable delivery failed; completion was not acknowledged"
    );
}

#[allow(clippy::too_many_arguments)] // #48b: pre-existing 9-arg terminal emitter; not widened by this change
pub(super) async fn try_emit_terminal(
    turn_state: &TokioMutex<TurnState>,
    expected_reason: TerminalReason,
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    turn_id: &TurnId,
    error_payload: Option<(&str, &str)>,
    completion_details: Option<TurnCompletionDetails>,
    // task-return-unconsumed-steer-inputs: the turn's `turn/steer` buffer, if
    // it has one. Settled (returned as `turn/steer_dropped`) after the state
    // flips to Terminal and BEFORE the terminal frame below — see
    // `settle_leftover_steers`.
    steer_buffer: Option<&octos_agent::SharedSteerBuffer>,
    // Outer-loop #4 (§4.2): the peers root for a PEER session's build-cache
    // slot release at an error or interrupted terminal. `None` on paths that
    // cannot be a peer turn (M9 fixtures, review scatter-join, slash
    // dispatch) — those sessions hold no slot, so the release no-ops.
    peers_root: Option<&std::path::Path>,
) -> Result<(), SendError> {
    // Single terminal gate: state → Terminal, then the steer settlement
    // (`turn/steer_dropped`), then — below — the terminal frame.
    let Some(TerminalTransition { reason, ack }) = transition_to_terminal_settling_steers(
        turn_state,
        expected_reason,
        steer_buffer,
        SteerReturnSink::Live { ws, ledger },
        session_id,
        turn_id,
    )
    .await
    else {
        ledger
            .ensure_session_available(session_id)
            .map_err(|error| SendError::LifecycleFailure(error.to_string()))?;
        return Ok(());
    };

    // Terminal delivery failures are returned before any acknowledgement.
    let send_result = match reason {
        TerminalReason::Completed => {
            let details = completion_details.unwrap_or_default();
            let tokens_in = details.tokens_in;
            let tokens_out = details.tokens_out;
            // #2807 — the terminal frame goes through the offloaded lane so a
            // stalled stdio host reader pins no executor worker while the
            // drain loop emits it.
            let result = send_notification_lifecycle_offloaded(
                ws,
                ledger,
                UiNotification::TurnCompleted(TurnCompletedEvent {
                    session_id: session_id.clone(),
                    topic: None,
                    turn_id: turn_id.clone(),
                    cursor: details.cursor,
                    // UPCR-2026-014 (M9-α-9) addendum fields. The SSE
                    // bridge that originally fed `session_result` was
                    // removed in M9-α-5/α-6 (PR #855); issue #1332 wires
                    // the same values straight from the agent task's
                    // `done` event so the WS path is no longer dormant.
                    tokens_in,
                    tokens_out,
                    session_result: details.session_result,
                    // The provider's structured usage for this turn, so the
                    // v2 `TurnTerminal` projection carries reasoning and
                    // cache tokens instead of zeros.
                    token_usage: details.token_usage,
                }),
            )
            .await;
            // The canonical `turn_completed` terminal reaches the client as a
            // native v2 `TurnTerminal`, projected from the lifecycle
            // `UiNotification::TurnCompleted` emitted above (see
            // `project_lifecycle_event_to_v2_wire`) — the same path errored and
            // interrupted terminals already take. No separate envelope is
            // emitted here.
            let _ = (tokens_in, tokens_out);
            result
        }
        TerminalReason::Errored => {
            // A pre-dispatch failure (for example peer lifetime persistence)
            // skips the result writer, so release here as an idempotent net.
            release_peer_build_cache_slot(
                peers_root,
                session_id,
                turn_id,
                turn_state,
                crate::build_cache::pool::SlotOutcome::Failed,
            );
            let (code, message) = error_payload.unwrap_or(("runtime_error", "turn failed"));
            // #48b — OLP observability: when the terminal error CARRIES the
            // malformed-exhausted marker as a PREFIX, emit ONLY the
            // `malformed_exhausted` event row (detail derived from the
            // marker's payload) — no turn_error row for this terminal; the
            // marker in the middle of an ordinary message does not trigger.
            if let Some(detail) = malformed_exhausted_detail_for_terminal(message) {
                if let Some(data_dir) = ledger.config_data_dir() {
                    crate::obs_events::append_obs_event(
                        &data_dir,
                        &crate::obs_events::ObsEvent::new("malformed_exhausted", &detail)
                            .session(Some(session_id.0.as_str())),
                    );
                }
                let result = send_turn_error_with_details_offloaded(
                    ws,
                    ledger,
                    session_id,
                    turn_id,
                    code,
                    message,
                    completion_details,
                )
                .await;
                if result.is_ok()
                    && let Some(ack) = ack
                {
                    let _ = ack.send(());
                }
                return result;
            }
            send_turn_error_with_details_offloaded(
                ws,
                ledger,
                session_id,
                turn_id,
                code,
                message,
                completion_details,
            )
            .await
        }
        TerminalReason::Interrupted => {
            let (code, message) = error_payload.unwrap_or(("interrupted", "turn interrupted"));
            // Only the usage the turn reported before it stopped; an
            // interrupted turn has no partial result.
            let details = completion_details.map(|details| TurnCompletionDetails {
                token_usage: details.token_usage,
                ..TurnCompletionDetails::default()
            });
            let result = send_turn_error_with_details_offloaded(
                ws, ledger, session_id, turn_id, code, message, details,
            )
            .await;
            // Outer-loop #4 (§4.2): an INTERRUPTED turn never reaches
            // `write_peer_result_if_peer_session` (it aborts the agent task
            // before the done/error event), so the peer's held slot must be
            // released HERE or one client interrupt leaks it until serve
            // restart — with peer_slots=2, two interrupts pool-exhaust the
            // fleet. Idempotent: a turn that already released at its terminal
            // finds no registry entry.
            release_peer_build_cache_slot(
                peers_root,
                session_id,
                turn_id,
                turn_state,
                crate::build_cache::pool::SlotOutcome::Cancelled,
            );
            result
        }
    };
    send_result?;
    if let Some(ack) = ack {
        let _ = ack.send(());
    }
    Ok(())
}

/// UPCR-2026-014 M9-γ dual-emit helper for `MessageDelta` /
/// `ReasoningDelta` / `ToolStarted` / `ToolProgress` / `ToolCompleted` (the legacy
/// notifications surfaced by `forward_progress_event`).
///
/// For every legacy notification produced by the progress mapper, this
/// helper appends a parallel `projection/envelope` notification to the
/// ledger. The per-connection live filter
/// (`live_event_passes_capability_filter`) routes each connection to
/// exactly one shape — legacy clients see only the legacy event,
/// `projection.envelope.v1` clients see only the envelope.
///
/// Mapping from the legacy notification's `turn_id` (UUIDv7 from
/// `pre_stamp_turn_thread_id`) to envelope `thread_id`: stringify the
/// turn UUID. This mirrors the convention that
/// `pre_stamp_turn_thread_id` uses for assistant/tool row writes, so
/// envelopes and persisted message rows share the same thread identity.
///
/// `ToolCompleted.success` mapping (lossy per § 14.2 + ADR):
///   - `Some(true)`  → `EnvelopeToolEndStatus::Complete`
///   - `Some(false)` → `EnvelopeToolEndStatus::Error`
///   - `None`        → `EnvelopeToolEndStatus::Complete` (fallback;
///     legacy emits without a success bit are rare and the projection
///     treats them as a clean exit).
///
/// `Skipped` and `Aborted` variants require future signal sources
/// (deadline-skip plumbing, interrupt propagation) and are NOT
/// Compact preview of a tool call's arguments for envelope display, bounded
/// to [`octos_ui_protocol::ui_protocol::ENVELOPE_TOOL_ARGUMENTS_PREVIEW_MAX`].
/// Object arguments render as `key: value` pairs (`command: "cargo test",
/// timeout: 30`) — the human `shell(…)` reading, not raw JSON braces. This is
/// display fidelity only; the full arguments stay on the live
/// `ToolStarted` notification and in the agent transcript.
pub(super) fn envelope_tool_arguments_preview(arguments: &Value) -> String {
    let rendered = match arguments {
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| format!("{key}: {value}"))
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    };
    octos_core::truncated_utf8(
        &rendered,
        octos_ui_protocol::ui_protocol::ENVELOPE_TOOL_ARGUMENTS_PREVIEW_MAX,
        "…",
    )
}

pub(super) fn progress_assistant_iteration(event: &Value) -> Option<u32> {
    event
        .get("iteration")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
}

/// Both ordinary and marker-filtered voice deltas use the producer identity.
/// Emit one live progress notification as its native canonical v2 envelope.
///
/// This is the single lane: assistant/reasoning/tool content is written to the
/// ledger directly as [`PayloadV2`], never as a legacy `Payload` row projected
/// later. Assistant deltas keep the producer's iteration identity when one is
/// present (the canonical persisted row adopts the same id, so streamed deltas
/// and the persisted finalizer stitch into ONE segment); a delta without an
/// iteration (e.g. a synthesized subagent line) falls back to the durable
/// segment ordinal, matching what the persisted-row path would compute.
pub(super) fn envelope_tool_write_path(arguments: &Value) -> Option<String> {
    let path = arguments.get("path")?.as_str()?.trim();
    if path.is_empty() {
        return None;
    }
    Some(octos_core::truncated_utf8(path, 1024, "…"))
}

pub(super) fn emit_progress_envelope(
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    notification: &UiNotification,
    iteration: Option<u32>,
) {
    use octos_ui_protocol::ui_protocol::EnvelopeToolEndStatus;
    let (thread_id, payload): (String, PayloadV2) = match notification {
        UiNotification::MessageDelta(event) => {
            let thread = event.turn_id.0.to_string();
            let assistant_segment_id = match iteration {
                Some(iteration) => {
                    crate::api::events::assistant_segment_id_for_iteration(&thread, iteration)
                }
                None => format!(
                    "{}:assistant:{}",
                    thread,
                    ledger.projection_v2_assistant_segment_index(session_id, &thread, u64::MAX)
                ),
            };
            (
                thread,
                PayloadV2::AssistantDelta {
                    text: event.text.clone(),
                    assistant_segment_id,
                },
            )
        }
        UiNotification::ReasoningDelta(event) => (
            event.turn_id.0.to_string(),
            PayloadV2::ReasoningDelta {
                text: event.text.clone(),
            },
        ),
        UiNotification::ToolStarted(event) => (
            event.turn_id.0.to_string(),
            PayloadV2::ToolStart {
                tool_call_id: event.tool_call_id.clone(),
                name: event.tool_name.clone(),
                // Display fidelity for the tool card (`shell(cd … && …)`),
                // bounded so a 1MB tool-arg blob never lands in every
                // persisted envelope + hydrate replay.
                arguments_preview: event
                    .arguments
                    .as_ref()
                    .map(envelope_tool_arguments_preview)
                    // `{}` args render as "" — the spec says omit, not
                    // empty-string.
                    .filter(|preview| !preview.is_empty()),
                write_path: event.arguments.as_ref().and_then(envelope_tool_write_path),
            },
        ),
        UiNotification::ToolProgress(event) => {
            let Some(message) = event.message.clone() else {
                return;
            };
            (
                event.turn_id.0.to_string(),
                PayloadV2::ToolProgress {
                    tool_call_id: event.tool_call_id.clone(),
                    message,
                },
            )
        }
        UiNotification::ToolCompleted(event) => {
            let status = match event.success {
                Some(true) | None => EnvelopeToolEndStatus::Complete,
                Some(false) => EnvelopeToolEndStatus::Error,
            };
            let error = match status {
                // Bounded like `output_preview`: the error source can be
                // arbitrary-length tool output, and this string lands in
                // the durable ledger + every hydrate replay.
                EnvelopeToolEndStatus::Error => event.output_preview.as_deref().map(|s| {
                    octos_core::truncated_utf8(
                        s,
                        octos_ui_protocol::ui_protocol::ENVELOPE_TOOL_OUTPUT_PREVIEW_MAX,
                        "…",
                    )
                }),
                _ => None,
            };
            (
                event.turn_id.0.to_string(),
                PayloadV2::ToolEnd {
                    tool_call_id: event.tool_call_id.clone(),
                    status,
                    error,
                    reason: None,
                    // Result excerpt for the `⎿ …` line under the card.
                    output_preview: event.output_preview.as_deref().map(|preview| {
                        octos_core::truncated_utf8(
                            preview,
                            octos_ui_protocol::ui_protocol::ENVELOPE_TOOL_OUTPUT_PREVIEW_MAX,
                            "…",
                        )
                    }),
                    duration_ms: event.duration_ms,
                },
            )
        }
        _ => return,
    };
    if let Err(error) = ledger.try_emit_envelope_v2(session_id, thread_id, payload, None) {
        warn_ledger_failure("tool lifecycle projection", &error);
    }
}

/// Dispatch a single non-terminal progress JSON value out to the WS / ledger.
///
/// Extracted from `run_standalone_turn` so the spawn_only post-terminal drain
/// task (issue #961) can reuse the same fan-out as the main `select!` loop.
/// The function only handles `_ =>` (non-`done`/`error`) events; callers must
/// route `"done"` and `"error"` through their own terminal paths.
///
/// `saw_delta` is updated to `true` if a `MessageDelta` notification was
/// produced (callers in the main loop use it to backfill the final assistant
/// content on the terminal). The drain task passes a discard reference since
/// it runs strictly after the terminal has already been emitted.
#[allow(clippy::too_many_arguments)]
/// #2807 — async so every durable forward parks COOPERATIVELY on the stdio
/// lane (via the offloaded senders) instead of a blocking `SyncSender::send`
/// that would pin an executor worker — and park this drain loop before it
/// can ever reach the terminal gate — while a stdio host reads slowly.
pub(super) async fn forward_progress_event(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    progress_context: &ProgressMappingContext,
    contracts: &UiProtocolContractStores,
    progress_workspace_root: Option<&Path>,
    task_output_delta_tracker: &mut TaskOutputDeltaTracker,
    saw_delta: &mut bool,
    event: &Value,
) {
    if event.get("type").and_then(Value::as_str) == Some("agent_updated") {
        if let (Some(session_id_value), Some(agent_value)) =
            (event.get("session_id"), event.get("agent"))
        {
            if let (Ok(event_session_id), Ok(agent)) = (
                serde_json::from_value::<SessionKey>(session_id_value.clone()),
                serde_json::from_value::<UiAgentRecord>(agent_value.clone()),
            ) {
                let _ = send_notification_durable_offloaded(
                    ws,
                    ledger,
                    UiNotification::AgentUpdated(AgentUpdatedEvent {
                        session_id: event_session_id,
                        agent,
                    }),
                )
                .await;
            }
        }
        return;
    }

    if let Some(delta) = task_output_delta_tracker.observe_progress_event(session_id, event) {
        // task/output/delta is durable: drops surface as
        // protocol/replay_lossy so the client can resync.
        let _ =
            send_notification_durable_offloaded(ws, ledger, UiNotification::TaskOutputDelta(delta))
                .await;
    }
    let mut mapping = map_progress_json(progress_context, event);
    apply_progress_contract_side_effects(
        contracts,
        progress_context,
        progress_workspace_root,
        event,
        &mut mapping,
    );
    for notification in mapping.notifications {
        // UPCR-2026-014 M9-γ dual-emit: every legacy notification gets a
        // canonical envelope appended to the ledger alongside it. The
        // per-connection live filter (`live_event_passes_capability_filter`)
        // routes each connection to exactly one shape: legacy clients see
        // only the legacy notification, projection.envelope.v1 clients
        // see only the envelope.
        emit_progress_envelope(
            ledger,
            session_id,
            &notification,
            progress_assistant_iteration(event),
        );
        match notification {
            UiNotification::MessageDelta(_) => {
                *saw_delta = true;
                let _ = send_notification_ephemeral(ws, ledger, notification);
            }
            UiNotification::ReasoningDelta(_) => {
                let _ = send_notification_ephemeral(ws, ledger, notification);
            }
            UiNotification::ApprovalRequested(request) => {
                if send_notification_durable_offloaded(
                    ws,
                    ledger,
                    UiNotification::ApprovalRequested(request.clone()),
                )
                .await
                .is_err()
                {
                    cancel_approval_after_request_send_failure(
                        contracts,
                        ws,
                        ledger,
                        &request.session_id,
                        &request.approval_id,
                        &request.turn_id,
                    )
                    .await;
                }
            }
            notification => {
                let _ = send_notification_durable_offloaded(ws, ledger, notification).await;
            }
        }
    }
    if let Some(warning) = mapping.warning {
        let _ =
            send_notification_durable_offloaded(ws, ledger, UiNotification::Warning(warning)).await;
    }
    if let Some(status) = mapping.status {
        // Tag with this connection's id so its forwarder skips
        // the broadcast copy after the direct send below.
        let event = match ledger.try_append_progress_from(status.event, ws.connection_id()) {
            Ok(event) => event,
            Err(error) => {
                tracing::warn!(
                    target: "octos::ui_protocol::ws",
                    error = %error,
                    "progress status was not persisted; skipping direct send"
                );
                return;
            }
        };
        let _ = send_ledger_event_durable_offloaded(ws, ledger, event.event).await;
    }
}

pub(super) fn apply_progress_contract_side_effects(
    contracts: &UiProtocolContractStores,
    context: &ProgressMappingContext,
    workspace_root: Option<&Path>,
    event: &Value,
    mapping: &mut UiProgressMapping,
) {
    for notification in mapping.notifications.iter_mut() {
        if let UiNotification::ApprovalRequested(request) = notification {
            harden_progress_emitted_approval(request);
            contracts.approvals.request(request.clone());
        }
    }

    let Some(status) = mapping.status.as_mut() else {
        return;
    };
    let Some(notice) = status.event.metadata.file_mutation.as_mut() else {
        return;
    };
    let explicit_diff = event.get("diff").and_then(Value::as_str);
    let materialized_diff = if explicit_diff.is_none() {
        materialize_file_mutation_diff(notice, workspace_root)
    } else {
        None
    };
    let diff = explicit_diff.or(materialized_diff.as_deref());
    // `diff_previews(None)` returns the singleton installed during
    // connection-open (durable when `state.sessions` is wired,
    // ephemeral otherwise). The store does its own write-ahead before
    // the in-memory map update.
    contracts.diff_previews(None).upsert_file_mutation(
        context.session_id.clone(),
        &context.turn_id,
        notice,
        diff,
    );
    // serde(skip) only protects the wire/disk copy; the live ledger and its
    // broadcasts retain this struct. Drop the baseline as soon as it is consumed.
    notice.previous_content = None;
    notice.created = None;
}

/// Harden an `ApprovalRequestedEvent` produced from a tool/progress payload.
///
/// Tools can emit their own `approval_requested` progress event, which
/// `map_approval_requested` lifts straight into a notification. Two
/// invariants must be enforced before the event lands in the pending
/// approval store or on the wire:
///
/// 1. Risk is always sourced from the manifest. A tool-claimed risk on the
///    upstream payload is logged at WARN and dropped — it would otherwise
///    let `rm_rf` self-attest as `low`.
/// 2. Path-shaped strings inside the typed details (`cwd`,
///    `filesystem.paths`, `filesystem.writable_roots`,
///    `sandbox.writable_roots`) are passed through `sanitize_display_path`
///    so RTL overrides, zero-width characters, and traversal sequences
///    cannot spoof the rendered path.
pub(super) fn harden_progress_emitted_approval(event: &mut ApprovalRequestedEvent) {
    if let Some(claimed) = event.risk.as_deref() {
        tracing::warn!(
            tool = %event.tool_name,
            claimed_risk = %claimed,
            "tool-emitted approval risk is ignored; using manifest-declared risk"
        );
    }
    event.risk = Some(server_risk_for(&event.tool_name));

    let Some(typed) = event.typed_details.as_mut() else {
        return;
    };
    if let Some(command) = typed.command.as_mut() {
        if let Some(cwd) = command.cwd.as_deref() {
            command.cwd = Some(sanitize_display_path(cwd));
        }
    }
    if let Some(filesystem) = typed.filesystem.as_mut() {
        for path in filesystem.paths.iter_mut() {
            *path = sanitize_display_path(path);
        }
        for root in filesystem.writable_roots.iter_mut() {
            *root = sanitize_display_path(root);
        }
    }
    if let Some(sandbox) = typed.sandbox.as_mut() {
        for root in sandbox.writable_roots.iter_mut() {
            *root = sanitize_display_path(root);
        }
    }
}

pub(super) fn truncate_utf8(mut value: String, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value;
    }
    let mut boundary = max_bytes;
    while !value.is_char_boundary(boundary) {
        boundary = boundary.saturating_sub(1);
    }
    value.truncate(boundary);
    value
}

pub(super) fn truncate_for_display(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut truncated = value
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    truncated.push('…');
    truncated
}

pub(super) fn prompt_text(input: &[InputItem]) -> Option<String> {
    let parts = input
        .iter()
        .filter_map(|item| match item {
            InputItem::Text { text } if !text.trim().is_empty() => Some(text.trim()),
            _ => None,
        })
        .collect::<Vec<_>>();

    (!parts.is_empty()).then(|| parts.join("\n"))
}

pub(super) fn task_id_field(event: &Value) -> Option<TaskId> {
    event.get("task_id").and_then(Value::as_str)?.parse().ok()
}

pub(super) fn task_output_delta_text(event: &Value) -> Option<String> {
    match event.get("type").and_then(Value::as_str)? {
        "tool_progress" | "task_progress" | "task_output" => string_field(
            event,
            &["text", "output", "progress_message", "message", "status"],
        ),
        "tool_end" => string_field(event, &["output_preview"]),
        _ => None,
    }
    .filter(|text| !text.is_empty())
}

pub(super) fn string_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    })
}

pub(crate) fn runtime_unavailable_error(message: impl Into<String>) -> RpcError {
    RpcError::internal_error(message).with_data(json!({
        "kind": "runtime_unavailable",
    }))
}

/// True when `error` (anywhere in its eyre chain) is an OS permission-denied
/// failure. The common trigger is session bootstrap failing to create
/// `<workspace>/.octos-workspace.toml` in a folder the user can't write to.
/// Structural — downcasts to `std::io::Error` — not string matching.
pub(super) fn is_permission_denied_error(error: &eyre::Report) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
    })
}

/// Clear, actionable RPC error for the "session workspace folder isn't writable"
/// case (a session/open bootstrap denied writing its `.octos-workspace.toml`).
/// Names the folder so the user can act; the client renders `data.message`
/// verbatim (preferred over the numeric code), so it reads as a plain sentence
/// instead of an opaque "failed to bootstrap session runtime".
pub(super) fn workspace_not_writable_error(workspace: Option<&str>) -> RpcError {
    let sentence = match workspace {
        Some(path) => format!(
            "Can't start a session in {path} — the folder isn't writable (permission denied). \
             octos needs to create a .octos-workspace.toml there. Start octos in a folder you \
             own, or make this one writable."
        ),
        None => "Can't start a session — the workspace folder isn't writable (permission denied). \
                 Start octos in a folder you own, or make it writable."
            .to_string(),
    };
    RpcError::internal_error(sentence.clone()).with_data(json!({
        "kind": "workspace_not_writable",
        "workspace": workspace,
        "message": sentence,
    }))
}

/// Clear, actionable RPC error for "another octos process already owns this
/// profile's data directory" — redb is single-writer-single-process, so a
/// second `octos serve` against the same data dir can never open the episode
/// store.
///
/// This is a deployment mistake with two concrete fixes, not an internal
/// fault, so it gets its own `kind` (clients can render a remedy instead of a
/// stack-shaped string) and the sentence names both ways out. `data.message`
/// is rendered verbatim by clients, matching [`workspace_not_writable_error`].
pub(super) fn profile_runtime_switching_error(profile_id: &str) -> RpcError {
    let sentence = format!(
        "Profile '{profile_id}' is switching to its updated configuration while earlier \
         work finishes; retry shortly."
    );
    RpcError::internal_error(sentence.clone()).with_data(json!({
        "kind": "profile_runtime_switching",
        "profile_id": profile_id,
        "message": sentence,
    }))
}

pub(super) fn data_dir_locked_error(profile_id: &str, error: &eyre::Report) -> RpcError {
    let sentence = format!(
        "Can't start a session for profile '{profile_id}' — another octos process already \
         owns this profile's data directory, and its storage allows only one writer. \
         Stop the other `octos serve` (if it is supervised, e.g. by launchd, stop the \
         service rather than the process — it will be restarted otherwise), or give this \
         instance its own storage with `--instance-data-dir <dir>`. Details: {error:#}"
    );
    RpcError::internal_error(sentence.clone()).with_data(json!({
        "kind": "data_dir_locked",
        "profile_id": profile_id,
        "message": sentence,
    }))
}

pub(super) fn assistant_message_projection(
    response: &octos_agent::ConversationResponse,
    message_index: usize,
    turn: &str,
) -> Option<MessageProjectionOverride> {
    response
        .assistant_segments
        .message_iterations
        .iter()
        .find(|(index, _)| *index == message_index)
        .map(|(_, iteration)| {
            MessageProjectionOverride::AssistantSegment(
                crate::api::events::assistant_segment_id_for_iteration(turn, *iteration),
            )
        })
}

pub(super) fn final_assistant_segment_id(
    response: &octos_agent::ConversationResponse,
    turn: &str,
) -> String {
    let identity = crate::api::events::assistant_segment_id_for_iteration(
        turn,
        response.assistant_segments.final_iteration,
    );
    // A controller-authored final can follow a tool-bearing model preamble
    // from this same iteration. It is not that preamble's canonical carrier.
    if response
        .assistant_segments
        .message_iterations
        .iter()
        .any(|(index, iteration)| {
            *iteration == response.assistant_segments.final_iteration
                && response.messages.get(*index).is_some_and(|message| {
                    message.role == MessageRole::Assistant
                        && !is_metadata_only_assistant_row(message)
                })
        })
    {
        format!("{identity}:final")
    } else {
        identity
    }
}

pub(super) fn final_assistant_message_for_response(
    response: &octos_agent::ConversationResponse,
) -> Option<Message> {
    if response.content.is_empty()
        || response
            .assistant_segments
            .message_iterations
            .iter()
            .any(|(index, iteration)| {
                *iteration == response.assistant_segments.final_iteration
                    && response.messages.get(*index).is_some_and(|message| {
                        is_final_assistant_carrier_under_trimmed_equality(
                            message,
                            &response.content,
                        )
                    })
            })
    {
        return None;
    }
    let mut message = Message::assistant(response.content.clone());
    message.reasoning_content = response.reasoning_content.clone();
    Some(message)
}

/// Trimmed-equality predicate shared between the synth-skip helper
/// (`final_assistant_content_already_persisted`) and the persist-loop
/// carrier flip (`is_final_assistant_carrier_under_trimmed_equality`).
///
/// Both call sites MUST use this same predicate, otherwise a row
/// that the synth-skip helper recognises as a duplicate carrier
/// would not flip `final_assistant_persisted` in the persist loop,
/// causing the `final_send` oneshot to resolve to `None` for
/// self-paced loops (codex round-1 P2 on PR #1231).
///
/// Tool rows return `false` because tool outputs render as chips,
/// not chat bubbles, so they cannot be the source of (or target of
/// dedupe against) a duplicate bubble.
///
/// Caller is responsible for trimming `trimmed_content` BEFORE the
/// call. Passing the un-trimmed value is a silent bug: a final
/// content of `"X "` would not match an iter-N carrier of `"X"`.
pub(super) fn is_assistant_row_trimmed_equal(message: &Message, trimmed_content: &str) -> bool {
    message.role == MessageRole::Assistant && message.content.trim() == trimmed_content
}

/// NEW-10 codex round-1 P2 carrier-flip companion: returns true
/// when the iter-N `message` from `response.messages` is the
/// trimmed-equal carrier of `response_content` and the synth-skip
/// helper (`final_assistant_content_already_persisted`) would
/// recognise it as such.
///
/// The persist loop in `handle_chat_turn` calls this to decide
/// whether to flip `final_assistant_persisted=true` after the
/// `add_message_with_seq` Ok branch. The pre-#1231 byte-exact
/// `message.content == response.content` check is a strict subset
/// of this; this helper extends it to the trimmed case so callers
/// cover the same set of rows the synth-skip helper deduplicates.
///
/// `response_content` is the raw (un-trimmed) value; the helper
/// trims internally to keep both call sites in lockstep without
/// the caller having to remember to pre-trim.
pub(super) fn is_final_assistant_carrier_under_trimmed_equality(
    message: &Message,
    response_content: &str,
) -> bool {
    if response_content.is_empty() {
        return false;
    }
    let trimmed_response = response_content.trim();
    if trimmed_response.is_empty() {
        return false;
    }
    is_assistant_row_trimmed_equal(message, trimmed_response)
}

/// On the NEW-03 synthesised-spawn-only-ack skip path, pick the text
/// to feed the post-turn self-paced reschedule oneshot.
///
/// Inputs:
/// - `synth_ack_content`: the synthesised "Background work started
///   for `<tool>`. ..." text from `response.content`.
/// - `last_persisted_preamble_assistant`: the LAST non-empty
///   preamble assistant row that the persist loop committed for this
///   turn, if any.
///
/// Strategy:
/// - When a preamble row was persisted (e.g. a self-paced loop emits
///   "Starting... <<loop-next-in: 60s>>" alongside the spawn_only
///   tool call), return that preamble text. The post-turn parser
///   reads its `<<loop-next-in: ...>>` hint deterministically
///   without depending on the history-fallback walk (whose `.last()`
///   semantics can race with a fast `BackgroundResultSender` row
///   landing before the post-turn block runs). (Codex round-3 P2.)
/// - Otherwise return the synth-ack text. The parser finds no hint
///   and `apply_self_paced_response` stamps the default delay,
///   keeping a bare-spawn-only self-paced loop scheduled. (Codex
///   round-1 P2.)
pub(super) fn captured_final_reply_for_synth_ack_skip(
    synth_ack_content: String,
    last_persisted_preamble_assistant: Option<&str>,
) -> String {
    last_persisted_preamble_assistant
        .map(ToOwned::to_owned)
        .unwrap_or(synth_ack_content)
}

/// NEW-03 (PR #1190): the gate that decides whether the JSONL persist
/// site must SKIP committing the synthesised "Background work started
/// for `<tool>`." ack row.
///
/// The gate is INTENTIONALLY tool-name-agnostic. It keys solely on
/// two booleans observable at the persist site:
///
/// - `synthesized_from_spawn_only`: the agent-loop flag that lifts to
///   `true` only when the CURRENT iteration's response contains ANY
///   tool call where `tools.is_spawn_only(tc.name)` returns true
///   (`agent/loop_runner.rs::process_message_inner`). Any
///   plugin/manifest-declared spawn_only tool, plus the builtin
///   `run_pipeline` registered with `mark_spawn_only` in
///   `runtime/profile.rs`, flips this bit — so the gate naturally
///   covers `podcast_generate`, `podcast_voices` (if spawn_only-marked
///   by its manifest), `run_pipeline`, `mofa_slides`, `bg_research`,
///   and any future spawn_only tool with no change here.
/// - `final_assistant_in_scope`: the local
///   `final_assistant_message(...)` returned `Some(_)` — i.e. the
///   synthesised carrier Message exists and would otherwise be
///   committed. Without this guard a `synthesized_from_spawn_only`
///   response whose `final_assistant_message` filter returned `None`
///   (defensive: the carrier was filtered out upstream) would set the
///   skip flag, but the surrounding `if let Some(message) =
///   final_assistant` block already short-circuits in that case.
///   Keeping both conditions in one helper makes the invariant
///   testable.
///
/// Round-2 soak NEW-03 follow-up: extracted from the inline persist
/// site so the name-agnostic invariant can be locked in by a
/// parameter-only unit test, without requiring a full
/// `run_standalone_turn` harness.
pub(super) fn should_skip_synthesized_spawn_only_ack_persist(
    synthesized_from_spawn_only: bool,
    final_assistant_in_scope: bool,
) -> bool {
    synthesized_from_spawn_only && final_assistant_in_scope
}

/// Detach ordinary WebSocket turns without cancelling their pending prompts
/// or releasing execution slots. Each join retires only its exact dispatch,
/// even when another connection has already reused the client-supplied id.
pub(super) async fn detach_connection_turns(
    active_turns: &SharedActiveTurns,
    connection_turns: &SharedConnectionTurns,
    scopes: &ScopePolicy,
) {
    let turns = std::mem::take(&mut *connection_turns.lock().await);
    for (session_id, registered) in turns {
        let active = active_turns.lock().await;
        if active
            .get(&session_id)
            .is_some_and(|turn| !registered.matches(turn))
        {
            continue;
        }
        // Retain the existing disconnect boundary for remembered grants. Work
        // needing a new approval can park until an authorized reconnect.
        scopes.evict_session(&session_id);
        drop(active);
        let active_turns = active_turns.clone();
        tokio::spawn(async move {
            registered.finished.clone().await;
            let mut active = active_turns.lock().await;
            if active
                .get(&session_id)
                .is_some_and(|turn| registered.matches(turn))
            {
                active.remove(&session_id);
            }
        });
    }
}

/// Build the wire frame for a JSON value, returning `None` and incrementing
/// the lifecycle-error counter on serialization failure (which only happens
/// when a payload contains non-serializable data; treat as lifecycle).
pub(super) fn frame_for<T: serde::Serialize>(value: &T) -> Option<WsMessage> {
    match app_ui_codec::to_compact_json(value) {
        Ok(text) => frame_text_within_cap(text).map(WsMessage::text),
        Err(error) => {
            metrics::counter!("ws.send.error.lifecycle").increment(1);
            tracing::warn!(
                target: "octos::ui_protocol::ws",
                error = %error,
                "failed to serialize ws frame"
            );
            None
        }
    }
}

/// Turn a serialized frame into a deliverable (< [`MAX_TEXT_FRAME_BYTES`]) body,
/// or `None` if it cannot be made deliverable.
///
/// HARD GUARANTEE / last-resort behavior: [`frame_for`] must NEVER cause an
/// over-cap frame to be enqueued/sent as a successful send. [`preview_oversized_frame`]
/// truncates the largest string field(s) and then the largest JSON array(s) to
/// fit under [`TRUNCATED_FRAME_TARGET_BYTES`]; that recovers every realistic
/// oversized frame (one dominant string OR a large history/list array). If after
/// ALL of that the body is STILL over [`MAX_TEXT_FRAME_BYTES`] — only reachable
/// for a pathological frame (one giant non-string scalar, or non-JSON / parse
/// failure that cannot be rewritten) — we return `None`.
///
/// Returning `None` is safe at every one of the five [`frame_for`] call sites.
/// NOTIFICATION callers tolerate `None` by SKIPPING the enqueue (never
/// unwraps/panics) — dropping a notification is fine because no request id is
/// awaiting a reply:
///   * `send_raw_notification_ephemeral` -> `.ok_or(SendError::BackpressureDrop)?`
///   * `send_notification_ephemeral` -> `.ok_or(SendError::BackpressureDrop)?`
///   * `frame_from_ledger` -> returns the `Option<WsMessage>` directly (caller
///     `send_ledger_event_durable` maps `None` -> `Err(SendError::BackpressureDrop)`).
///
/// REQUEST/RESPONSE callers MUST NOT silently drop on `None` — the request
/// handlers ignore the returned `Result` (`let _ =`), so a dropped reply would
/// strand the client on its request id forever. They instead synthesize a
/// guaranteed-tiny same-id minimal JSON-RPC error reply (see
/// [`send_minimal_rpc_error_fallback`]):
///   * `send_rpc_result` -> on `None`, send a minimal same-id error response.
///   * `send_rpc_error` -> on `None`, send a minimal same-id error (drop the
///     oversized `error.data` / `error.message`).
///
/// So a still-over-cap NOTIFICATION frame is dropped (not sent) and logged,
/// which is strictly better than emitting a contract-violating over-cap frame:
/// the over-cap frame would be rejected by the transport's `frame_too_large`
/// guard anyway, so it is undeliverable either way — `None` just makes that
/// explicit and observable (no over-cap WsMessage is ever constructed). For an
/// over-cap RESPONSE the client still receives a same-id error reply.
pub(super) fn frame_text_within_cap(text: String) -> Option<String> {
    let previewed = preview_oversized_frame(text);
    if previewed.len() > MAX_TEXT_FRAME_BYTES {
        metrics::counter!("ws.send.error.over_cap_dropped").increment(1);
        // Surface the routing method (best-effort parse) + byte size so this is
        // observable. The over-cap body is dropped, never enqueued.
        let method = serde_json::from_str::<Value>(&previewed)
            .ok()
            .and_then(|v| v.get("method").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| "<unparseable>".to_owned());
        tracing::warn!(
            target: "octos::ui_protocol::ws",
            method = %method,
            bytes = previewed.len(),
            cap = MAX_TEXT_FRAME_BYTES,
            "outbound frame still over cap after truncation; dropping (not enqueued)"
        );
        return None;
    }
    Some(previewed)
}

/// Oversized outbound frame -> head+tail preview (truncate-in-place, NO disk).
///
/// Today an outbound UI-protocol frame whose serialized length exceeds
/// [`MAX_TEXT_FRAME_BYTES`] (1 MiB) is undeliverable: the transport's
/// `validate_text_frame_boundary` rejects it with `frame_too_large` and the
/// content is lost ("Message too large"). This is the codex pattern for
/// user-facing output: when a frame would exceed the cap, truncate its
/// largest string field(s) IN PLACE to a head + tail preview (keep the
/// beginning AND the end, drop the middle) with a byte-count marker, so the
/// frame becomes deliverable (< 1 MiB) and the user still sees the start and
/// the end of the dominant payload. NO disk write, NO FileRef, NO file store,
/// NO session/owner scoping (that whole class of complexity is intentionally
/// avoided — it is the entire point of this approach).
///
/// This is the generic preview used by [`frame_for`], including message and
/// tool notifications. Session hydration uses [`hydrate_frame`] to preserve
/// complete transcript rows and authoritative snapshot fields.
///
/// Algorithm (serialized frame `> MAX_TEXT_FRAME_BYTES`):
///   1. Parse the frame JSON. Parse failure -> return the original unchanged;
///      [`frame_text_within_cap`] then drops it (returns `None`) because it is
///      still over cap and cannot be rewritten.
///   2. Collect every string field by JSON-escaped length, tagged with a
///      [`FieldTier`] (reasoning < tool I/O < conversation text), and cut the
///      lowest tier first, all of its over-cap fields to one shared cap, so a
///      reply is only shortened when reasoning and tool output cannot absorb
///      the excess, and no field is ever blanked.
///   3. Rewrite each cut field to a head+tail preview: keep the first H and last T
///      bytes (UTF-8 char-boundary safe — never split a codepoint), drop the
///      middle, insert `\n…… [<N> bytes truncated] ……\n` between head and
///      tail (N = dropped byte count of the ORIGINAL field). The field's
///      budget is computed by ESCAPED length so the rewritten frame is
///      provably under the target. A field already carrying the marker is not
///      collected again, so a frame is never previewed twice.
///   4. Serialize once to verify; only if still over target fall through to
///      the structural case.
///   5. STRUCTURAL case: if no string field can be further truncated but the
///      frame is still over target, find the LARGEST JSON array and drop its
///      middle/trailing elements (keeping valid JSON — elements are simply
///      removed; the count is implicit, no heterogeneous marker is injected
///      into an array of objects). Re-measure and keep iterating over strings
///      and arrays until under target or nothing left to shrink. Most
///      structurally-huge frames are big because of one large array
///      (history/list), so this recovers the realistic structural case while
///      keeping the frame valid JSON.
///   6. LAST RESORT: if after ALL string + array truncation the body is STILL
///      over target (pathological: one giant non-string scalar, or a parse
///      failure that could not be rewritten), return the best-effort body
///      unchanged. [`frame_text_within_cap`] then observes it is still over
///      [`MAX_TEXT_FRAME_BYTES`] and returns `None` so `frame_for` drops it
///      (never enqueues an over-cap frame). Never panics, never emits an
///      over-cap frame as a successful send.
pub(super) fn preview_oversized_frame(text: String) -> String {
    preview_frame_with_budget(text, MAX_TEXT_FRAME_BYTES, TRUNCATED_FRAME_TARGET_BYTES)
}

pub(super) fn preview_frame_with_budget(
    text: String,
    max_bytes: usize,
    target_bytes: usize,
) -> String {
    // Fast path: under the cap -> byte-identical pass-through.
    if text.len() <= max_bytes {
        return text;
    }
    // #2446: the truncation below is hundreds of ms of pure CPU per multi-MB
    // frame (parse + measure + full-tree walk + up to two full
    // serializations; the structural fallback re-serializes per round), and
    // every outbound frame flows through here on the connection task's
    // executor — inlined, every task sharing that worker starves for the
    // whole stretch. Hand the stretch to the runtime: `block_in_place`
    // parks this worker's scheduler so other tasks migrate while the
    // truncation runs. `block_in_place` is only legal on a multi-threaded
    // runtime worker — not on current-thread runtimes (panics), not inside
    // a LocalSet (panics even under a multi-threaded handle; no LocalSet
    // exists in this workspace today) — so anything else keeps the inline
    // path. The output is byte-identical either way, only where it runs
    // changes; if every worker is inside this preview at once, tasks wait
    // just like the old inline behavior (never worse).
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| preview_uncapped_frame(text, target_bytes))
        }
        _ => preview_uncapped_frame(text, target_bytes),
    }
}

/// The over-budget truncation itself. Synchronous and CPU-bound by design — see
/// [`preview_oversized_frame`] for the offload contract.
pub(super) fn preview_uncapped_frame(text: String, target_bytes: usize) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
        // Not parseable as JSON -> cannot rewrite; return unchanged. The
        // caller (`frame_text_within_cap`) drops it as still-over-cap.
        return text;
    };

    // Single-pass design (黑板第 2 条 2c, replacing the O(payload × rounds)
    // truncate-one/re-serialize loop that cost ~10s on multi-MB hydrate
    // replies):
    //   1. measure the serialized length ONCE;
    //   2. one walk collects every truncatable string (path, escaped len,
    //      raw len), sorted largest-first;
    //   3. compute each field's escaped budget against a running overhead
    //      (current length minus everything already truncated), preview it
    //      head+tail WITHOUT re-serializing, and subtract the savings —
    //      until the running estimate fits the target;
    //   4. serialize ONCE to verify; if the estimate was optimistic (rare:
    //      escape-factor drift), run ONE structural fallback round
    //      (array-shrink loop) — so the whole function performs at most 2
    //      full serializations.
    let initial_len = match serde_json::to_string(&value) {
        Ok(s) => s.len(),
        Err(_) => return text,
    };
    if initial_len <= target_bytes {
        return serde_json::to_string(&value).unwrap_or(text);
    }

    // Pass 1: collect every truncatable string with its value tier, then cut
    // tier by tier — reasoning, then tool I/O, then everything else (replies,
    // prompts) — so a reply is only touched when the cheaper tiers cannot
    // absorb the excess. Within a tier every field is capped at ONE shared
    // escaped length (water-filling): fields under the cap stay whole, fields
    // over it become head+tail previews of the cap. No field is ever blanked,
    // which the old largest-first loop did whenever the rest of the frame was
    // still over target (its leftover budget for the biggest field was 0).
    let mut candidates: Vec<TruncationCandidate> = Vec::new();
    let mut path: Vec<PathSeg> = Vec::new();
    collect_truncatable_strings(&value, &mut path, FieldTier::Content, &mut candidates);

    let mut running_len = initial_len;
    for tier in [FieldTier::Reasoning, FieldTier::ToolIo, FieldTier::Content] {
        if running_len <= target_bytes {
            break;
        }
        let excess = running_len - target_bytes;
        let tier_sizes: Vec<usize> = candidates
            .iter()
            .filter(|c| c.tier == tier)
            .map(|c| c.escaped_len)
            .collect();
        let Some(cap) = shared_field_cap(&tier_sizes, excess, tier.min_preview_escaped_bytes())
        else {
            continue;
        };
        for candidate in candidates
            .iter()
            .filter(|c| c.tier == tier && c.escaped_len > cap)
        {
            let preview = build_head_tail_preview(
                field_at_path(&value, &candidate.path)
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                candidate.raw_len,
                cap,
            )
            // Unreachable: the cap never drops below the tier's floor, which
            // always holds the marker plus a head and a tail.
            .unwrap_or_else(|| UNPREVIEWABLE_STUB.to_owned());
            let new_escaped = json_escaped_len_bytes(preview.as_bytes());
            if !set_field_at_path(&mut value, &candidate.path, Value::String(preview)) {
                return text;
            }
            running_len = running_len - candidate.escaped_len + new_escaped;
        }
    }

    // Structural fallback: strings alone could not fit (or did, and this
    // verifies it). Serialize ONCE to verify the estimate.
    let mut serialized = match serde_json::to_string(&value) {
        Ok(s) => s,
        Err(_) => return text,
    };
    if serialized.len() <= target_bytes {
        return serialized;
    }

    // Still over target -> structural case (many huge sibling strings each
    // stubbed, or giant non-string payload). Fall back to the array-shrink
    // loop, reusing the original helpers. Bounded: each round removes >= 1
    // element and there are finitely many.
    let mut rounds = 0usize;
    loop {
        rounds += 1;
        if rounds > 64 {
            return serialized;
        }
        if !shrink_largest_array(&mut value) {
            return serde_json::to_string(&value).unwrap_or(text);
        }
        serialized = match serde_json::to_string(&value) {
            Ok(s) => s,
            Err(_) => return text,
        };
        if serialized.len() <= target_bytes {
            return serialized;
        }
    }
}

/// How much a string field is worth keeping whole when a frame must shrink.
/// Cut in declaration order: a model's reasoning trace first, then tool
/// arguments/output (recoverable by re-running, and usually the bulk), and
/// only then conversation text such as assistant replies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum FieldTier {
    Reasoning,
    ToolIo,
    Content,
}

impl FieldTier {
    /// Tier of the value under `key` in an object, given the object's own tier
    /// and whether it is a tool message (`"role": "tool"`). A nested value
    /// never ranks above its container.
    pub(super) fn for_key(key: &str, container: FieldTier, in_tool_message: bool) -> FieldTier {
        let own = match key {
            "reasoning_content" | "reasoning" | "thinking" => FieldTier::Reasoning,
            "arguments" | "output" | "stdout" | "stderr" | "tool_output" => FieldTier::ToolIo,
            "content" if in_tool_message => FieldTier::ToolIo,
            _ => FieldTier::Content,
        };
        own.min(container)
    }
}

/// One string field that may be cut to a head+tail preview.
pub(super) struct TruncationCandidate {
    pub(super) path: Vec<PathSeg>,
    pub(super) escaped_len: usize,
    pub(super) raw_len: usize,
    pub(super) tier: FieldTier,
}

impl FieldTier {
    /// Smallest escaped length a field of this tier is ever cut to (marker
    /// included). Reasoning and tool I/O may shrink to a short head+tail
    /// glimpse — a long session has hundreds of them, and a larger floor
    /// leaves the frame over target, which drops whole messages in the
    /// structural fallback. Conversation text keeps ~1 KiB.
    pub(super) fn min_preview_escaped_bytes(self) -> usize {
        MARKER_ESCAPED_RESERVE_BYTES
            + match self {
                FieldTier::Reasoning | FieldTier::ToolIo => 256,
                FieldTier::Content => 1024,
            }
    }
}

/// The largest shared escaped-length cap (at least `floor`) that, applied to
/// every field in `sizes`, saves at least `excess` bytes. When even `floor`
/// cannot save that much, returns `floor` (cut this tier as far as it goes and
/// let the next tier absorb the rest). `None` when no field is over `floor`.
pub(super) fn shared_field_cap(sizes: &[usize], excess: usize, floor: usize) -> Option<usize> {
    let savings = |cap: usize| -> usize { sizes.iter().map(|&len| len.saturating_sub(cap)).sum() };
    let largest = sizes.iter().copied().max()?;
    if largest <= floor {
        return None;
    }
    if savings(floor) <= excess {
        return Some(floor);
    }
    // savings() falls as the cap rises; find the highest cap that still saves
    // `excess`. Invariant: savings(lo) >= excess, savings(hi) < excess.
    let (mut lo, mut hi) = (floor, largest);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if savings(mid) >= excess {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some(lo)
}

/// Single-walk collection of every truncatable string field (large enough to
/// be worth truncating, not already carrying the full truncation-marker
/// sentinel), tagged with its [`FieldTier`].
pub(super) fn collect_truncatable_strings(
    value: &Value,
    path: &mut Vec<PathSeg>,
    tier: FieldTier,
    out: &mut Vec<TruncationCandidate>,
) {
    match value {
        Value::String(s) => {
            let escaped = json_escaped_len_bytes(s.as_bytes());
            if escaped > MARKER_ESCAPED_RESERVE_BYTES && !contains_full_truncation_marker(s) {
                out.push(TruncationCandidate {
                    path: path.clone(),
                    escaped_len: escaped,
                    raw_len: s.len(),
                    tier,
                });
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                path.push(PathSeg::Index(idx));
                collect_truncatable_strings(item, path, tier, out);
                path.pop();
            }
        }
        Value::Object(map) => {
            let in_tool_message = map.get("role").and_then(Value::as_str) == Some("tool");
            for (key, item) in map {
                path.push(PathSeg::Key(key.clone()));
                let child_tier = FieldTier::for_key(key, tier, in_tool_message);
                collect_truncatable_strings(item, path, child_tier, out);
                path.pop();
            }
        }
        _ => {}
    }
}

/// Drop elements from the LARGEST JSON array in `value` to shrink the frame,
/// keeping the result valid JSON. Returns `true` if it removed at least one
/// element (so the caller should re-measure and keep iterating); `false` if
/// there is no array with > 1 element left to shrink.
///
/// We remove from the MIDDLE outward (keeping the head and tail of the list, so
/// a history/timeline still shows its start and end). T-0281: the dropped
/// middle is replaced by ONE omission-marker element carrying the cumulative
/// count (`__octos_preview_omitted__{count,head_kept,tail_kept}`), so the client
/// can render "N rows omitted" instead of mistaking the bounded preview for the
/// complete history. Preview consumers are generic JSON renderers that display
/// array elements by shape; the marker is one extra object row, which they
/// render harmlessly (no element-schema break — a preview is a display
/// projection, not a typed record stream).
pub(super) fn shrink_largest_array(value: &mut Value) -> bool {
    // Locate the path of the largest (by element count) array with > 1 element.
    let mut best: Option<(Vec<PathSeg>, usize)> = None;
    let mut path: Vec<PathSeg> = Vec::new();
    walk_for_largest_array(value, &mut path, &mut best);
    let Some((array_path, len)) = best else {
        return false;
    };
    if len <= 1 {
        return false;
    }
    let Some(Value::Array(items)) = field_at_path_mut(value, &array_path) else {
        return false;
    };
    // Remove ~half of the elements from the middle, but always at least one and
    // at least enough to make progress on a very large array. Keep the head and
    // tail so the start/end of the list survive.
    // T-0281: the structural loop may shrink in several rounds. Fold any
    // omission marker from a prior round into a running total FIRST (and remove
    // it), so exactly ONE cumulative marker survives — a per-round marker would
    // itself be dropped as a middle element on the next round, silently losing
    // the earlier count.
    let mut prior_omitted = 0u64;
    items.retain(|el| {
        // Fold only the EXACT marker shape the writer emits (count u64 plus
        // head/tail); an arbitrary user object that merely uses the key is a
        // real row, not a marker — leave it in place.
        if let Some(m) = el.get("__octos_preview_omitted__") {
            let is_marker = m.get("count").and_then(Value::as_u64).is_some()
                && m.get("head_kept").is_some()
                && m.get("tail_kept").is_some();
            if is_marker {
                prior_omitted = prior_omitted.saturating_add(m["count"].as_u64().unwrap_or(0));
                return false;
            }
        }
        true
    });
    // If the array held ONLY marker rows it is now empty: nothing real to
    // shrink, emit the cumulative marker alone.
    if items.is_empty() {
        items.push(serde_json::json!({
            "__octos_preview_omitted__": {
                "count": prior_omitted,
                "head_kept": 0,
                "tail_kept": 0,
            }
        }));
        return prior_omitted != 0;
    }
    let drop_count = (items.len() / 2).max(1);
    let keep = items.len() - drop_count;
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let total = items.len();
    // T-0281: do NOT drop the middle silently. Replace it with ONE omission
    // marker element carrying the CUMULATIVE dropped count and the kept
    // head/tail sizes, so the client can render "N rows omitted" instead of
    // mistaking the bounded preview for the complete history. Additive (a new
    // element shape under `__octos_preview_omitted__`); clients that predate it
    // see one extra object row rather than a silent gap.
    // UPCR-2026-R66A2FE31 (T-0281): bounded previews mark the omitted middle.
    let marker = serde_json::json!({
        "__octos_preview_omitted__": {
            "count": prior_omitted.saturating_add(drop_count as u64),
            "head_kept": head,
            "tail_kept": tail,
        }
    });
    let mut idx = 0usize;
    items.retain(|_| {
        let keep_this = idx < head || idx >= total - tail;
        idx += 1;
        keep_this
    });
    // Insert the marker at the drop boundary (after the kept head).
    items.insert(head.min(items.len()), marker);
    true
}

/// Walk the tree recording the path of the array with the most elements.
pub(super) fn walk_for_largest_array(
    value: &Value,
    path: &mut Vec<PathSeg>,
    best: &mut Option<(Vec<PathSeg>, usize)>,
) {
    match value {
        Value::Array(items) => {
            let is_better = match best {
                Some((_, best_len)) => items.len() > *best_len,
                None => true,
            };
            if is_better {
                *best = Some((path.clone(), items.len()));
            }
            for (idx, item) in items.iter().enumerate() {
                path.push(PathSeg::Index(idx));
                walk_for_largest_array(item, path, best);
                path.pop();
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                path.push(PathSeg::Key(key.clone()));
                walk_for_largest_array(item, path, best);
                path.pop();
            }
        }
        _ => {}
    }
}

/// Resolve a path to a `&mut Value` (for shrinking an array in place).
pub(super) fn field_at_path_mut<'a>(
    value: &'a mut Value,
    path: &[PathSeg],
) -> Option<&'a mut Value> {
    let mut current = value;
    for seg in path {
        current = match (current, seg) {
            (Value::Object(map), PathSeg::Key(key)) => map.get_mut(key)?,
            (Value::Array(items), PathSeg::Index(idx)) => items.get_mut(*idx)?,
            _ => return None,
        };
    }
    Some(current)
}

/// Target serialized ceiling for a rewritten frame. Held well under the
/// 1 MiB [`MAX_TEXT_FRAME_BYTES`] cap so the marker, JSON escaping, and the
/// RPC envelope can never push the deliverable frame back over the hard cap.
/// 900 KiB leaves > 124 KiB of headroom.
pub(super) const TRUNCATED_FRAME_TARGET_BYTES: usize = 900 * 1024;

/// Reserved ESCAPED-length headroom for the truncation marker inserted
/// between head and tail. The marker is `\n…… [<N> bytes truncated] ……\n`:
/// two `\n` (escape to 2 bytes each = 4), four `…` (each a 3-byte UTF-8 char
/// that escapes 1:1 = 12), the fixed ` [ bytes truncated] ` scaffold
/// (~22 bytes, all 1:1), and N rendered as decimal digits (1:1). N is a byte
/// count of a single frame field, so it is at most ~20 digits. 128 bytes is
/// comfortably conservative; the head/tail budget reserves it so the marker
/// can never push the field past its escaped budget.
pub(super) const MARKER_ESCAPED_RESERVE_BYTES: usize = 128;

/// Minimum escaped budget below which a field cannot hold even a marker +
/// a few bytes of head/tail; such a field is replaced with this stub so the
/// iteration can continue reducing other fields. Rare (pathological envelope).
pub(super) const UNPREVIEWABLE_STUB: &str = "[oversized field omitted]";

/// Per-byte JSON-escaped length of a UTF-8 byte buffer, EXCLUDING the
/// surrounding quotes. Matches `serde_json`'s default string serialization:
/// * `"`, `\`, `\n`, `\r`, `\t`, backspace (0x08), form feed (0x0c) -> 2 bytes;
/// * other C0 control bytes (no short escape) -> `\u00XX` = 6 bytes;
/// * everything else (incl. multi-byte UTF-8 lead/continuation bytes) -> 1.
///
/// Operating on raw bytes lets us probe arbitrary offsets without panicking on
/// a non-`&str`-boundary slice; the per-byte cost equals the char-wise escape
/// because every UTF-8 continuation/lead byte is in the 1:1 arm.
pub(super) fn json_escaped_len_bytes(bytes: &[u8]) -> usize {
    let mut len = 0usize;
    for &b in bytes {
        len += match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0x00..=0x1f => 6,
            _ => 1,
        };
    }
    len
}

/// JSON-escaped length of a single `char`, using the same byte-class rules as
/// [`json_escaped_len_bytes`]. Any non-ASCII scalar (>= U+0080) escapes 1:1 to
/// its UTF-8 byte length; only the ASCII range can incur a short escape (2) or
/// a `\u00XX` control escape (6).
pub(super) fn json_escaped_len_char(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// Number of leading bytes of `s` whose JSON-escaped length fits within
/// `escaped_budget`, stopped at a UTF-8 char boundary so a codepoint is never
/// split. Walks chars from the front, accumulating each char's escaped cost.
pub(super) fn head_bytes_within_escaped_budget(s: &str, escaped_budget: usize) -> usize {
    let mut used_escaped = 0usize;
    let mut raw_end = 0usize;
    for (idx, ch) in s.char_indices() {
        let cost = json_escaped_len_char(ch);
        if used_escaped + cost > escaped_budget {
            break;
        }
        used_escaped += cost;
        raw_end = idx + ch.len_utf8();
    }
    raw_end
}

/// Number of trailing bytes of `s` whose JSON-escaped length fits within
/// `escaped_budget`, stopped at a UTF-8 char boundary. Walks chars from the
/// back. Returns the raw byte length of the kept suffix.
pub(super) fn tail_bytes_within_escaped_budget(s: &str, escaped_budget: usize) -> usize {
    let mut used_escaped = 0usize;
    let mut raw_start = s.len();
    for (idx, ch) in s.char_indices().rev() {
        let cost = json_escaped_len_char(ch);
        if used_escaped + cost > escaped_budget {
            break;
        }
        used_escaped += cost;
        raw_start = idx;
    }
    s.len() - raw_start
}

/// Build a head+tail preview string for `field` whose JSON-ESCAPED length is
/// `<= field_escaped_budget`. Keeps the first H and last T bytes (UTF-8 safe),
/// dropping the middle, with `\n…… [<N> bytes truncated] ……\n` between them
/// (N = `original_raw_len` minus kept head+tail bytes). Returns `None` when
/// the budget cannot even hold the marker plus a non-empty head, so the caller
/// can fall back. Head-leaning 50/50 split of the post-marker budget.
pub(super) fn build_head_tail_preview(
    field: &str,
    original_raw_len: usize,
    field_escaped_budget: usize,
) -> Option<String> {
    // Reserve room for the marker; the rest is head + tail.
    let content_escaped_budget = field_escaped_budget.checked_sub(MARKER_ESCAPED_RESERVE_BYTES)?;
    if content_escaped_budget == 0 {
        return None;
    }
    // Head-leaning split: head gets the ceil-half, tail the floor-half.
    let head_escaped_budget = content_escaped_budget.div_ceil(2);
    let tail_escaped_budget = content_escaped_budget - head_escaped_budget;

    let head_len = head_bytes_within_escaped_budget(field, head_escaped_budget);
    // The tail must not overlap the head.
    let remaining = &field[head_len..];
    let tail_len = tail_bytes_within_escaped_budget(remaining, tail_escaped_budget);

    let head = &field[..head_len];
    let tail = &field[field.len() - tail_len..];
    let dropped = original_raw_len.saturating_sub(head_len + tail_len);

    // If we kept the entire field (nothing dropped) the preview would not be a
    // truncation at all; that only happens when the field already fit the
    // budget, which the caller's serialized-size loop would not have reached.
    Some(format!("{head}\n…… [{dropped} bytes truncated] ……\n{tail}"))
}

/// A path into a JSON value: object keys and array indices.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum PathSeg {
    Key(String),
    Index(usize),
}

/// True iff `s` already contains the EXACT full head+tail truncation-marker
/// scaffold produced by [`build_head_tail_preview`]:
/// `\n…… [<N> bytes truncated] ……\n` (N a decimal byte count). Used as a
/// secondary "already previewed" guard in [`collect_truncatable_strings`] that is
/// robust to array-shrink index drift (path-set staleness).
///
/// This matches the COMPLETE scaffold — the leading `\n…… [` prefix and the
/// `] ……\n` suffix with a parseable decimal between — NOT the bare phrase
/// `bytes truncated`. A user payload that merely contains the phrase (or even
/// `[123 bytes truncated]` without the `……` glyph scaffold) is therefore NOT
/// matched and is still eligible for truncation, preserving the
/// `payload_containing_marker_phrase_is_still_truncated` guarantee.
pub(super) fn contains_full_truncation_marker(s: &str) -> bool {
    // Anchor on the marker prefix, then verify the suffix scaffold follows with
    // only decimal digits in between (the `<N> bytes truncated` slot).
    let mut search_from = 0;
    while let Some(rel) = s[search_from..].find("\n…… [") {
        let after_prefix = search_from + rel + "\n…… [".len();
        if let Some(suffix_rel) = s[after_prefix..].find(" bytes truncated] ……\n") {
            let digits = &s[after_prefix..after_prefix + suffix_rel];
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
        }
        // Advance past this prefix occurrence and keep scanning.
        search_from = after_prefix;
    }
    false
}

/// Resolve a path to a `&Value` (for reading the current field text).
pub(super) fn field_at_path<'a>(value: &'a Value, path: &[PathSeg]) -> Option<&'a Value> {
    let mut current = value;
    for seg in path {
        current = match (current, seg) {
            (Value::Object(map), PathSeg::Key(key)) => map.get(key)?,
            (Value::Array(items), PathSeg::Index(idx)) => items.get(*idx)?,
            _ => return None,
        };
    }
    Some(current)
}

/// Replace the value at `path` with `new_value`. Returns false if the path no
/// longer resolves.
pub(super) fn set_field_at_path(value: &mut Value, path: &[PathSeg], new_value: Value) -> bool {
    let mut current = value;
    for (i, seg) in path.iter().enumerate() {
        let is_last = i + 1 == path.len();
        match (current, seg) {
            (Value::Object(map), PathSeg::Key(key)) => {
                let Some(slot) = map.get_mut(key) else {
                    return false;
                };
                if is_last {
                    *slot = new_value;
                    return true;
                }
                current = slot;
            }
            (Value::Array(items), PathSeg::Index(idx)) => {
                let Some(slot) = items.get_mut(*idx) else {
                    return false;
                };
                if is_last {
                    *slot = new_value;
                    return true;
                }
                current = slot;
            }
            _ => return false,
        }
    }
    false
}

/// M15-F5 (#44): build the production server→client notification(s) implied by
/// a goal/loop autonomy RPC result. Pure, env-free, ledger-free — used both by
/// the evidence writer and (Codex P2) by the production dispatch so clients
/// receive the protocol frames even when no soak evidence dir is set.
pub(super) fn autonomy_rpc_notifications(method: &str, result: &Value) -> Vec<UiNotification> {
    use octos_ui_protocol::ui_protocol::methods;
    use octos_ui_protocol::ui_protocol::{
        LoopUpdatedEvent, MonitorUpdatedEvent, SessionGoalClearedEvent, SessionGoalUpdatedEvent,
    };
    let mut notifications = Vec::new();
    match method {
        methods::SESSION_GOAL_SET | methods::SESSION_GOAL_OPERATOR_TRANSITION => {
            if let Ok(event) = serde_json::from_value::<SessionGoalUpdatedEvent>(result.clone()) {
                notifications.push(UiNotification::SessionGoalUpdated(event));
            }
        }
        methods::SESSION_GOAL_CLEAR => {
            if let Ok(event) = serde_json::from_value::<SessionGoalClearedEvent>(result.clone()) {
                notifications.push(UiNotification::SessionGoalCleared(event));
            }
        }
        // Codex P2: `loop/create` AND the `loop/pause` `loop/resume`
        // `loop/delete` state controls all return a `loop` snapshot — emit a
        // `loop/updated` so a UI tracking these notifications sees the new
        // loop state without re-polling. (`loop/fire_now` is deliberately NOT
        // here: the single `loop/fired` for a manual fire is emitted once at
        // the scheduler drain site, when the continuation actually fires, to
        // avoid double-counting the fire — see
        // `scheduled_continuation_notifications`.)
        methods::LOOP_CREATE
        | methods::LOOP_PAUSE
        | methods::LOOP_RESUME
        | methods::LOOP_DELETE => {
            if let Ok(event) = serde_json::from_value::<LoopUpdatedEvent>(result.clone()) {
                notifications.push(UiNotification::LoopUpdated(event));
            }
        }
        // #1977 — monitor create + pause/resume/delete all return a
        // `monitor` snapshot; emit `monitor/updated` so a tracking UI sees
        // the new state without re-polling. `monitor/fired` and
        // `monitor/expired` are emitted at their own runtime sites (the
        // wake enqueue / the expiry sweep), never from an RPC result.
        methods::MONITOR_CREATE
        | methods::MONITOR_PAUSE
        | methods::MONITOR_RESUME
        | methods::MONITOR_DELETE => {
            if let Ok(event) = serde_json::from_value::<MonitorUpdatedEvent>(result.clone()) {
                notifications.push(UiNotification::MonitorUpdated(event));
            }
        }
        _ => {}
    }
    notifications
}

/// Normal production builds keep the genuine wire notifications and compile
/// no AppUI soak-evidence side effects.
pub(super) fn record_autonomy_rpc_evidence(method: &str, result: &Value) -> Vec<UiNotification> {
    autonomy_rpc_notifications(method, result)
}

/// M15-F5 (#44), Codex P2: emit the server→client `loop/fired` (or
/// `session/goal/updated`) notification for a SCHEDULED autonomy fire — a
/// self-paced / fixed-interval / maintenance loop that fires through the
/// due-loop scheduler, OR a goal continuation. The manual `loop/fire_now` RPC
/// is handled by `record_autonomy_rpc_evidence`; scheduled fires never pass
/// through that RPC path, so without this they produced no `loop/fired`
/// transcript row or loop-ledger entry. Returns the notification(s) to
/// dispatch and (when an evidence dir is set) appends the matching
/// loop/goal-ledger line.
/// #1977 blocker 8 — build the `monitor/fired` notification for a draining
/// monitor wake continuation (reason `External("monitor_fired")`), reading the
/// monitor id / name / event count from the continuation metadata the enqueue
/// stuffed there. `None` for any other continuation. The capability filter
/// gates the result to connections that negotiated `coding.monitor_runtime.v1`.
pub(super) fn monitor_fired_notification(
    session_id: &SessionKey,
    profile_id: &str,
    continuation: &QueuedMasterContinuation,
) -> Option<UiNotification> {
    use octos_ui_protocol::ui_protocol::MonitorFiredEvent;
    match &continuation.reason {
        MasterContinuationReason::External(kind)
            if kind == crate::autonomy::agent_orchestrator::MONITOR_FIRED_EXTERNAL_KIND => {}
        _ => return None,
    }
    let monitor_id = continuation
        .metadata
        .get(crate::autonomy::agent_orchestrator::MONITOR_META_ID)?
        .clone();
    let name = continuation
        .metadata
        .get(crate::autonomy::agent_orchestrator::MONITOR_META_NAME)
        .cloned();
    let line_count = continuation
        .metadata
        .get(crate::autonomy::agent_orchestrator::MONITOR_META_LINE_COUNT)
        .and_then(|value| value.parse::<u64>().ok());
    let fired_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok());
    Some(UiNotification::MonitorFired(MonitorFiredEvent {
        session_id: session_id.clone(),
        profile_id: Some(profile_id.to_owned()),
        monitor_id,
        name,
        line_count,
        fired_at_ms,
    }))
}

pub(super) fn scheduled_continuation_notifications(
    session_id: &SessionKey,
    profile_id: &str,
    reason: &MasterContinuationReason,
    loop_id: Option<&str>,
    goal_id: Option<&str>,
) -> Vec<UiNotification> {
    let evidence_dir = None::<PathBuf>;
    scheduled_continuation_to_dir(
        evidence_dir.as_deref(),
        session_id,
        profile_id,
        reason,
        loop_id,
        goal_id,
    )
}

/// M15-F5 (#44), Codex P2: directory-parameterised core of
/// `scheduled_continuation_notifications`. `dir` is `Some` only when an
/// evidence dir is active (soak); the ledger write is skipped otherwise. Pure
/// and env-free so it is unit-testable.
pub(super) fn scheduled_continuation_to_dir(
    dir: Option<&Path>,
    session_id: &SessionKey,
    profile_id: &str,
    reason: &MasterContinuationReason,
    loop_id: Option<&str>,
    goal_id: Option<&str>,
) -> Vec<UiNotification> {
    use octos_ui_protocol::ui_protocol::{LoopFiredEvent, UiLoopFire};
    let _ = (dir, goal_id);
    let mut notifications = Vec::new();
    match reason {
        MasterContinuationReason::LoopFire => {
            let Some(loop_id) = loop_id else {
                return notifications;
            };
            notifications.push(UiNotification::LoopFired(LoopFiredEvent {
                session_id: session_id.clone(),
                profile_id: Some(profile_id.to_owned()),
                loop_id: loop_id.to_owned(),
                loop_state: None,
                fire: Some(UiLoopFire {
                    queued: true,
                    duplicate: Some(false),
                    continuation_id: None,
                    dedupe_key: None,
                    reason: Some("LoopFire".to_owned()),
                    priority: None,
                    message: None,
                    extra: std::collections::BTreeMap::new(),
                }),
                ok: Some(true),
                status: Some("queued".to_owned()),
            }));
        }
        MasterContinuationReason::GoalContinue => {
            // The goal record snapshot is not in scope at the scheduler drain
            // site; the goal-ledger `goal_continuation` row + the existing
            // `session/goal/updated` emitted at goal-set time already satisfy
            // the verifier's goal-event requirement, so we do not synthesize a
            // partial `SessionGoalUpdated` here.
        }
        _ => {}
    }
    notifications
}

/// CONTRACT: this helper bypasses the typed `UiNotification` ledger
/// path and the envelope dual-emit. It exists ONLY for AppUI
/// supervisor-event methods that are NOT in the M9-γ envelope-superseded
/// set (e.g. `agent/updated`, `agent/output_delta`,
/// `agent/artifact_updated`, and the other `WsSupervisorEventSink`
/// surfaces).
///
/// Codex #1336 round-3 BLOCKER 1 (defense in depth): the helper now
/// REFUSES to dispatch a `method` that is envelope-superseded under the
/// M9-γ cutover gate — even on legacy connections — to make the
/// envelope-only contract enforceable by construction. Future callers
/// who reach for a legacy `message/delta` / `tool/started` / `…` send
/// via the raw helper fail closed with a debug log instead of leaking
/// a frame past `direct_send_passes_capability_filter`. Use
/// [`send_notification_ephemeral`] (typed `UiNotification`) +
/// [`emit_envelope_for_legacy_notification`] for those methods.
pub(super) fn send_raw_notification_ephemeral(
    ws: &dyn TurnConnection,
    method: &'static str,
    params: Value,
) -> Result<(), SendError> {
    use octos_ui_protocol::ui_protocol::methods as ui_methods;
    // Envelope-superseded legacy methods are off-limits to the raw
    // helper — they MUST flow through the typed `UiNotification` path
    // so `send_notification_ephemeral` / `send_notification_durable` /
    // `send_notification_lifecycle` can apply the per-connection
    // capability filter AND `emit_envelope_for_legacy_notification`
    // can publish the canonical envelope dual-emit.
    if matches!(
        method,
        ui_methods::MESSAGE_DELTA
            | ui_methods::MESSAGE_REASONING_DELTA
            | ui_methods::TOOL_STARTED
            | ui_methods::TOOL_PROGRESS
            | ui_methods::TOOL_COMPLETED
            | ui_methods::FILE_ATTACHED
            | ui_methods::TURN_COMPLETED
    ) {
        tracing::error!(
            target: "octos::ui_protocol::ws",
            method = %method,
            "send_raw_notification_ephemeral refused: envelope-superseded method must use \
             send_notification_ephemeral + emit_envelope_for_legacy_notification"
        );
        return Err(SendError::BackpressureDrop);
    }
    let notification = octos_ui_protocol::ui_protocol::RpcNotification::new(method, params);
    let frame = frame_for(&notification).ok_or(SendError::BackpressureDrop)?;
    ws.send_ephemeral(frame, method)
}

/// task-return-unconsumed-steer-inputs: where a `turn/steer_dropped` return
/// goes. The live connection sends durably AND ledgers; a closed connection
/// (see `abort_connection_turns`) can only ledger — the reconnecting client
/// replays it, still ahead of the terminal.
pub(crate) enum SteerReturnSink<'a> {
    Live {
        ws: &'a dyn TurnConnection,
        ledger: &'a UiProtocolLedger,
    },
    LedgerOnly {
        ledger: &'a UiProtocolLedger,
    },
}

/// task-return-unconsumed-steer-inputs: drain whatever `turn/steer` inputs the
/// server accepted (`steered:true`) but never fed to the loop, and return
/// them to the client as ONE `turn/steer_dropped` notification (buffer
/// order preserved). Sent durable — the payload is user text, so it must not
/// be lost to backpressure — and appended to the ledger so a reconnecting
/// client replays it. Emits nothing for an empty buffer. Returns the number
/// of inputs returned.
///
/// ORDER CONTRACT (`event.turn_steer_dropped.v1`): this runs after the turn
/// state flipped to Terminal (no more steers can be accepted) and BEFORE the
/// terminal frame — see `transition_to_terminal_settling_steers`, the single
/// gate every terminal outlet goes through. A client that sees the terminal
/// without a preceding `turn/steer_dropped` naming its steer may conclude the
/// steer was consumed.
pub(crate) async fn settle_leftover_steers(
    buffer: &octos_agent::SharedSteerBuffer,
    sink: SteerReturnSink<'_>,
    session_id: &SessionKey,
    turn_id: &TurnId,
    interrupt_observed: bool,
) -> usize {
    let leftovers = buffer.drain();
    let count = leftovers.len();
    let Some(notification) = crate::steer_return::leftover_steer_notification(
        session_id,
        turn_id,
        leftovers,
        interrupt_observed,
    ) else {
        return 0;
    };
    warn!(
        session = %session_id.0,
        turn = %turn_id.0,
        dropped = count,
        interrupted = interrupt_observed,
        "turn/steer input(s) were still pending when the turn ended; returning them \
         to the client as turn/steer_dropped ahead of the terminal"
    );
    match sink {
        // #2807 — the terminal gate runs inside the turn drain loop, so the
        // live forward goes through the offloaded lane: a stalled stdio host
        // reader must pin no executor worker while the turn terminates.
        SteerReturnSink::Live { ws, ledger } => {
            let _ = send_notification_durable_offloaded(ws, ledger, notification).await;
        }
        SteerReturnSink::LedgerOnly { ledger } => {
            if let Err(error) = ledger.try_append_notification(notification) {
                warn_ledger_failure("returned steer input", &error);
            }
        }
    }
    count
}

/// task-return-unconsumed-steer-inputs: THE terminal gate. Every terminal
/// outlet (live `try_emit_terminal`, the connection-close abort path, the
/// early `turn/started`-failed bail-outs) flips the state through here so the
/// `event.turn_steer_dropped.v1` order — state Terminal → steers settled →
/// terminal frame — cannot be bypassed. Returns the transition for the caller
/// to emit its terminal frame, or `None` if the turn was already terminal.
pub(super) async fn transition_to_terminal_settling_steers(
    turn_state: &TokioMutex<TurnState>,
    expected_reason: TerminalReason,
    steer_buffer: Option<&octos_agent::SharedSteerBuffer>,
    sink: SteerReturnSink<'_>,
    session_id: &SessionKey,
    turn_id: &TurnId,
) -> Option<TerminalTransition> {
    let transition = transition_to_terminal(turn_state, expected_reason).await?;
    // Every terminal path, including shortcuts and boot failures, returns its claim.
    let outcome = match transition.reason {
        TerminalReason::Completed => crate::build_cache::pool::SlotOutcome::Completed,
        TerminalReason::Errored => crate::build_cache::pool::SlotOutcome::Failed,
        TerminalReason::Interrupted => crate::build_cache::pool::SlotOutcome::Cancelled,
    };
    release_peer_build_cache_slot(None, session_id, turn_id, turn_state, outcome);
    if let Some(buffer) = steer_buffer {
        settle_leftover_steers(
            buffer,
            sink,
            session_id,
            turn_id,
            matches!(transition.reason, TerminalReason::Interrupted),
        )
        .await;
    }
    Some(transition)
}

/// #2807 — the turn drain loop's terminal forward: same event shape the
/// sync `send_turn_error` family used to deliver, now through the offloaded
/// lifecycle lane so a stalled stdio host reader pins no executor worker.
/// An interrupted terminal carries only the usage reported before the stop.
/// #2807 — the turn drain loop's detailed terminal forward: same event
/// shape, delivered through the offloaded lifecycle lane.
pub(super) async fn send_turn_error_with_details_offloaded(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    turn_id: &TurnId,
    code: impl Into<String>,
    message: impl Into<String>,
    details: Option<TurnCompletionDetails>,
) -> Result<(), SendError> {
    let details = details.unwrap_or_default();
    send_notification_lifecycle_offloaded(
        ws,
        ledger,
        UiNotification::TurnError(TurnErrorEvent {
            session_id: session_id.clone(),
            topic: None,
            turn_id: turn_id.clone(),
            code: code.into(),
            message: message.into(),
            token_usage: details.token_usage,
            partial_result: details.partial_result,
        }),
    )
    .await
}

/// Wave4-A: build a `RouterStatusEvent` from an `AdaptiveRouter` snapshot.
/// `router` is `None` for sessions without an adaptive router attached;
/// callers MUST skip emission in that case.
pub(crate) fn build_router_status_event(
    session_id: &SessionKey,
    router: &Arc<octos_llm::AdaptiveRouter>,
) -> octos_ui_protocol::ui_protocol::RouterStatusEvent {
    let status = router.adaptive_status();
    octos_ui_protocol::ui_protocol::RouterStatusEvent {
        session_id: session_id.clone(),
        provider_name: router.current_lane_key(),
        mode: status.mode.to_string(),
        qos_ranking: status.qos_ranking,
        lane_scores: router.lane_scores(),
        circuit_breakers: router.breaker_states(),
    }
}

/// Wave4-A: emit a `RouterStatus` notification on the durable path.
///
/// Codex P1: this MUST NOT use lifecycle delivery — `send_lifecycle`
/// latches the connection as `failed` on backpressure / closed, which
/// the read loop interprets as "tear down everything". A status pill
/// frame missing under backpressure is not worth killing the turn.
/// Durable delivery still ledgers the frame for reconnect-replay but
/// degrades gracefully under push pressure.
///
/// #2811 — the enqueue goes through the offloaded durable lane: both
/// call sites run on the turn task (pre-turn and post-loop), so a full
/// stdio queue parks this task cooperatively instead of pinning an
/// executor worker on a blocking `SyncSender::send`.
///
/// No-op when `router` is `None`.
pub(super) async fn emit_router_status_durable(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    router: Option<&Arc<octos_llm::AdaptiveRouter>>,
) {
    let Some(router) = router else {
        return;
    };
    let event = build_router_status_event(session_id, router);
    let notif = UiNotification::RouterStatus(event);
    let method = notif.method().to_string();
    if let Err(error) = send_notification_durable_offloaded(ws, ledger, notif).await {
        tracing::debug!(
            target: "octos::ui_protocol::ws",
            method = %method,
            error = ?error,
            "router/status durable enqueue failed; non-fatal for turn"
        );
    }
}

pub(super) fn spawn_router_failover_forwarder(
    ws: Arc<dyn TurnConnection>,
    ledger: Arc<UiProtocolLedger>,
    session_id: SessionKey,
    router: Option<Arc<octos_llm::AdaptiveRouter>>,
) -> Option<tokio::task::JoinHandle<()>> {
    let router = router?;
    let mut rx = router.subscribe_failover();
    let session_id_str = session_id.0.clone();
    let join = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    // Codex P1: filter on originating_session_id. When
                    // the publisher provided a session id, only forward
                    // events that match this forwarder's session. When
                    // it didn't (test paths / CLI smoke), pass through
                    // so headless tests still observe failover events.
                    if let Some(originating) = event.originating_session_id.as_deref() {
                        if originating != session_id_str {
                            continue;
                        }
                    }
                    // #48c — the EVENT row is stricter than the notice
                    // filter above (which stays verbatim): only an
                    // EXPLICIT own-session stamp writes a row. None and
                    // other sessions write nothing.
                    let own_session_event =
                        event.originating_session_id.as_deref() == Some(session_id_str.as_str());
                    if own_session_event {
                        // #48b — OLP observability: same-shaped
                        // `fallback_switch` row as the gateway path, written
                        // BEFORE the durable client notice; best-effort (an
                        // unwritable data_dir or a None data_dir skips the
                        // row and never blocks the notice).
                        if let Some(data_dir) = ledger.config_data_dir() {
                            let detail = format!(
                                "router failover: {} -> {} ({}, {}ms)",
                                event.from_provider,
                                event.to_provider,
                                event.reason,
                                event.elapsed_ms
                            );
                            crate::obs_events::append_obs_event(
                                &data_dir,
                                &crate::obs_events::ObsEvent::new("fallback_switch", &detail)
                                    .session(Some(&session_id_str))
                                    .model_lane(Some(&event.to_provider)),
                            );
                        }
                    }
                    let notif = UiNotification::RouterFailover(
                        octos_ui_protocol::ui_protocol::RouterFailoverEvent {
                            session_id: session_id.clone(),
                            from_provider: event.from_provider,
                            to_provider: event.to_provider,
                            reason: event.reason,
                            elapsed_ms: event.elapsed_ms,
                        },
                    );
                    // Best-effort durable — failover events ledger for
                    // reconnect-replay. Hard-close errors (FatalClosed,
                    // Closed) mean the client is gone; break out so
                    // this task can't outlive the connection (Codex P1).
                    match send_notification_durable(&ws, &ledger, notif) {
                        Ok(()) => {}
                        Err(SendError::FatalClosed) | Err(SendError::Closed) => {
                            tracing::debug!(
                                target: "octos::ui_protocol::ws",
                                "failover forwarder: connection closed; exiting"
                            );
                            break;
                        }
                        Err(SendError::LifecycleFailure(_)) | Err(SendError::BackpressureDrop) => {
                            // Drop surfaced as a `replay_lossy`
                            // opportunistic emission inside
                            // `send_notification_durable`. Continue.
                            continue;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::debug!(
                        target: "octos::ui_protocol::ws",
                        skipped,
                        "router failover subscriber lagged — events dropped"
                    );
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    Some(join)
}

/// Wave4-A (Codex P1): abort + await the failover forwarder so the
/// detached task cannot outlive the connection or forward a frame to a
/// half-torn-down writer. `abort()` is best-effort; the subsequent
/// `await` is what guarantees the task has actually stopped before
/// turn cleanup returns. Awaiting an aborted JoinHandle returns a
/// `JoinError` we ignore.
pub(super) async fn stop_failover_forwarder(handle: Option<tokio::task::JoinHandle<()>>) {
    if let Some(handle) = handle {
        handle.abort();
        let _ = handle.await;
    }
}

/// Short STATIC message used for the minimal same-id error reply emitted when a
/// request RESPONSE (result or error) is too large to deliver even after the
/// oversized-frame preview pass. It carries NO echoed payload — only enough for
/// the client to fail the awaiting request id cleanly.
pub(super) const RPC_RESPONSE_TOO_LARGE_MESSAGE: &str = "response payload too large to deliver";

/// Build a MINIMAL JSON-RPC error response frame for `id` carrying only a short
/// static `message` (code `INTERNAL_ERROR` / -32603, NO `data`). It is tiny by
/// construction, so it fits under [`MAX_TEXT_FRAME_BYTES`] for every realistic
/// `id`. Returns `None` ONLY if even this minimal envelope is over cap — which
/// can happen only when the request `id` itself is pathologically huge (inbound
/// parsing caps the whole request frame at 1 MiB but NOT the id alone, so a
/// near-cap string id is acceptable). Callers treat that residual `None` as the
/// absolute last resort (latch the connection failed / close).
///
/// CRITICAL (codex DO-NOT-SHIP): this MUST serialize and size-check the envelope
/// DIRECTLY — it must NOT route through [`frame_for`]/[`preview_oversized_frame`].
/// The preview pass truncates the largest string field; for a near-cap `id` that
/// is the `id` itself, which would emit a valid under-cap error under a MODIFIED
/// id the client never awaited, leaving the original request stranded. The `id`
/// must be preserved EXACTLY: either the exact-id envelope already fits and we
/// send it, or it does not and we return `None` (caller fail-closes) — never a
/// wrong-id reply.
pub(super) fn minimal_rpc_error_frame(
    id: Option<String>,
    message: &'static str,
) -> Option<WsMessage> {
    let error = RpcError::new(
        octos_ui_protocol::ui_protocol::rpc_error_codes::INTERNAL_ERROR,
        message,
    );
    match app_ui_codec::to_compact_json(&RpcErrorResponse::new(id, error)) {
        Ok(text) if text.len() <= MAX_TEXT_FRAME_BYTES => Some(WsMessage::text(text)),
        // Only reachable when the request `id` itself is pathologically huge.
        // Do NOT truncate to fit — that would corrupt the id. Return `None` so
        // the caller fail-closes rather than sending a wrong-id reply.
        Ok(_) => None,
        Err(error) => {
            metrics::counter!("ws.send.error.lifecycle").increment(1);
            tracing::warn!(
                target: "octos::ui_protocol::ws",
                error = %error,
                "failed to serialize minimal rpc error frame"
            );
            None
        }
    }
}
