//! JSON-RPC response/error framing, durable/lifecycle/ephemeral delivery, and goal generation guards.

use super::*;

/// Send a JSON-RPC RESPONSE that, when over-cap and un-truncatable, falls back to
/// a minimal same-id error instead of stranding the client request.
///
/// DO-NOT-SHIP fix: `frame_for` returns `None` when the primary frame is still
/// over [`MAX_TEXT_FRAME_BYTES`] after the oversized-frame preview pass
/// (pathological / structural). For a request RESPONSE the request handlers
/// IGNORE the returned `Result` (the call sites `let _ =` it), so a silent
/// `None` would leave the client waiting forever on its request id with NO reply
/// and NO connection close. Instead we synthesize a guaranteed-tiny same-id
/// JSON-RPC error reply (no echoed large payload) and send THAT, so the client
/// always gets a reply to its id. The over-cap `result` is NOT echoed.
pub(crate) fn send_rpc_result(
    ws: &(impl FrameSink + ?Sized),
    id: String,
    result: Value,
) -> Result<(), SendError> {
    match frame_for(&RpcResponse::success(id.clone(), result)) {
        Some(frame) => ws.send_lifecycle_frame(frame),
        None => send_minimal_rpc_error_fallback(ws, Some(id)),
    }
}

pub(super) fn send_ui_rpc_result(
    ws: &(impl FrameSink + ?Sized),
    id: String,
    result: UiRpcResult,
) -> Result<(), SendError> {
    let value = result
        .into_result_value()
        .map_err(|_| SendError::LifecycleFailure("typed rpc result serialization".into()))?;
    send_rpc_result(ws, id, value)
}

/// Send a JSON-RPC ERROR response, falling back to a minimal same-id error when
/// the (possibly large) error payload is itself over-cap and un-deliverable.
///
/// DO-NOT-SHIP fix: same rationale as [`send_rpc_result`]. If `error.data` /
/// `error.message` is so large that `frame_for` returns `None`, we drop the
/// oversized data and emit a minimal same-id error with a short static message,
/// so the client still gets a reply to its id rather than waiting forever.
pub(crate) fn send_rpc_error(
    ws: &(impl FrameSink + ?Sized),
    id: Option<String>,
    error: RpcError,
) -> Result<(), SendError> {
    match frame_for(&RpcErrorResponse::new(id.clone(), error)) {
        Some(frame) => ws.send_lifecycle_frame(frame),
        None => send_minimal_rpc_error_fallback(ws, id),
    }
}

/// Emit the minimal same-id error reply for an over-cap RPC RESPONSE. Distinct
/// counter + warn (vs. the notification-drop `over_cap_dropped` path) so the
/// minimized-RPC path is observable. Absolute last resort: if even the minimal
/// same-id error frame is over cap (only reachable when the request `id` is
/// pathologically huge — practically unreachable), latch the connection failed
/// and surface `LifecycleFailure` so the read loop tears down (rather than
/// looping or panicking).
pub(super) fn send_minimal_rpc_error_fallback(
    ws: &(impl FrameSink + ?Sized),
    id: Option<String>,
) -> Result<(), SendError> {
    metrics::counter!("ws.send.rpc.over_cap_minimized").increment(1);
    tracing::warn!(
        target: "octos::ui_protocol::ws",
        has_id = id.is_some(),
        "rpc response over cap after preview; replacing with minimal same-id error reply"
    );
    match minimal_rpc_error_frame(id, RPC_RESPONSE_TOO_LARGE_MESSAGE) {
        Some(frame) => ws.send_lifecycle_frame(frame),
        None => {
            // Unreachable in practice: the only way a minimal error envelope
            // (jsonrpc + short static message + id) exceeds the cap is a
            // pathologically huge request `id`. Latch the connection failed and
            // close it — do NOT loop or panic.
            metrics::counter!("ws.send.rpc.minimal_error_over_cap").increment(1);
            tracing::error!(
                target: "octos::ui_protocol::ws",
                "minimal rpc error frame itself over cap (huge request id?); closing connection"
            );
            // Enqueue the close BEFORE latching failed: `send_lifecycle` is
            // rejected (FatalClosed) once `mark_failed` sets the latch, which
            // would silently drop the 1011 close frame. Close first so the
            // client actually receives the code, THEN latch failed to tear down
            // the read loop.
            let _ = close_ws_with_code(ws, 1011, "rpc_response_undeliverable");
            ws.mark_failed();
            Err(SendError::LifecycleFailure(
                "minimal rpc error frame over cap".into(),
            ))
        }
    }
}

/// Push a WebSocket close frame with an explicit status code and reason. The
/// `writer_loop` forwards the close to the peer and then drains; callers
/// should `return` immediately after this call.
///
/// Used to signal durable auth failure (code 1008 / "auth_expired"). The SPA
/// bridge (Web PR #114, `auth-context.tsx`) subscribes to close-code 1008 to
/// invoke `crew:auth_expired`, which clears the cached token and routes to
/// /login. Callers MUST enqueue this close frame BEFORE any accompanying
/// `RpcError` envelope: under writer-channel backpressure (capacity-1 with one
/// slot used), only the first try_send survives, and the close is the
/// load-bearing signal the SPA listens for (codex BLOCK 2026-05-13).
pub(super) fn close_ws_with_code(
    ws: &(impl FrameSink + ?Sized),
    code: u16,
    reason: &str,
) -> Result<(), SendError> {
    let frame = WsMessage::Close(Some(axum::extract::ws::CloseFrame {
        code,
        reason: reason.into(),
    }));
    ws.send_lifecycle_frame(frame)
}

/// Send a scope-validation error back to the caller and, when the error came
/// from `validate_authenticated_session_scope` (i.e. the connection IS
/// authenticated and the requested scope doesn't match), accompany it with a
/// close-code 1008 frame so the SPA `crew:auth_expired` listener fires.
/// Non-auth scope errors (malformed input, etc.) leave the socket open, and
/// stdio connections never get the close: they carry no auth identity, and a
/// Close frame would end the stdio writer loop (#2040).
pub(super) fn send_scope_error(ws: &(impl FrameSink + ?Sized), id: String, error: RpcError) {
    let auth_violation = is_auth_scope_violation(&error);
    // Codex BLOCK (2026-05-13): when the writer channel has just one free
    // slot, the close-code is the load-bearing signal — the SPA uses it to
    // detect auth-expiry and clear its token. Enqueue the close FIRST so it
    // survives backpressure even if the courtesy error envelope is dropped.
    //
    // #2040: the close is a WebSocket-only signal. A stdio connection has no
    // auth identity (its scope comes from the session/open candidate, not a
    // token), and a Close frame ends the stdio writer loop — dropping the
    // error envelope queued behind it and tearing down the transport with
    // the request unanswered. Stdio gets the error reply only.
    if auth_violation && !ws.is_stdio() {
        let _ = close_ws_with_code(ws, 1008, "auth_expired");
    }
    let _ = send_rpc_error(ws, Some(id), error);
}

/// Codex #1336 round-2 BLOCKER 1: per-connection capability filter
/// applied at the DIRECT-SEND boundary. Mirrors what
/// [`live_event_passes_capability_filter`] does for the broadcast
/// forwarder so the per-connection mutual exclusion contract holds
/// for the originating connection too — not just for other
/// connections receiving the same event via fan-out.
///
/// Returns `true` when the wire frame should be sent on this
/// connection; `false` when the connection's negotiated feature set
/// filters it out (e.g. a `projection.envelope.v1` client that must
/// not receive a legacy `MessageDelta` direct-send).
pub(super) fn direct_send_passes_capability_filter(
    ws: &dyn TurnConnection,
    event: &UiProtocolLedgerEvent,
) -> bool {
    let features = ws.snapshot_live_features();
    live_event_passes_capability_filter(event, features)
}

/// The bookkeeping the delivery-twin result mappings report on, shared by
/// the lifecycle and durable lanes.
pub(super) struct SendMeta {
    pub(super) cursor: UiCursor,
    pub(super) delivery_metric: Option<UiProtocolDeliveryMetric>,
    pub(super) method: String,
}

/// Shared result mapping of the lifecycle delivery twins: delivery metric,
/// durable-cursor bookkeeping, and the `delivery_failed` warn.
pub(super) fn finish_lifecycle_send(
    ws: &dyn TurnConnection,
    meta: SendMeta,
    sent: Result<(), SendError>,
) -> Result<(), SendError> {
    match sent {
        Ok(()) => {
            record_ui_protocol_delivery_metric(meta.delivery_metric);
            ws.metrics().record_durable_cursor(&meta.cursor);
            Ok(())
        }
        Err(SendError::LifecycleFailure(reason)) => {
            // The ledger entry stays — the spec calls this `delivery_failed`
            // from the caller's perspective (turn aborts cleanly).
            tracing::warn!(
                target: "octos::ui_protocol::ws",
                method = %meta.method,
                reason = %reason,
                "lifecycle notification not delivered; entry remains in ledger as delivery_failed"
            );
            Err(SendError::LifecycleFailure(reason))
        }
        Err(other) => Err(other),
    }
}

pub(super) fn send_notification_lifecycle(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    notification: UiNotification,
) -> Result<(), SendError> {
    let Some((frame, meta)) = prepare_lifecycle_send(ws, ledger, notification)? else {
        return Ok(());
    };
    let sent = ws.send_lifecycle(frame);
    finish_lifecycle_send(ws, meta, sent)
}

/// #2807 — async twin of [`send_notification_lifecycle`] for the turn drain
/// loop's terminal forwards: identical prep, bookkeeping, and error
/// semantics (keep the two in lockstep), but the enqueue goes through
/// [`WsConnection::send_lifecycle_offloaded`], whose stdio lane parks this
/// task cooperatively instead of pinning an executor worker on a blocking
/// `SyncSender::send`.
pub(super) async fn send_notification_lifecycle_offloaded(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    notification: UiNotification,
) -> Result<(), SendError> {
    let Some((frame, meta)) = prepare_lifecycle_send(ws, ledger, notification)? else {
        return Ok(());
    };
    let sent = ws.send_lifecycle_offloaded(frame).await;
    finish_lifecycle_send(ws, meta, sent)
}

/// #2065 — the #1959 watermark identity for a goal frame: the SCOPED
/// goal-store key its generation was allocated under (registered
/// atomically with the allocation by `next_goal_event_generation` — the
/// producer's BUILD-TIME key, never a later re-resolution of the
/// last-writer-wins cwd map, which a concurrent open flips). Falls back to
/// the plain wire session id for unstamped/unregistered generations
/// (legacy events, hand-built test frames, FIFO-evicted entries) — exactly
/// the pre-fix behavior for exactly the events that predate the registry.
///
/// Takes the orchestrator STATE lock briefly; callers must resolve this
/// BEFORE taking the guard-map lock (the two never nest).
pub(super) fn goal_event_watermark_identity(wire_session: &str, generation: u64) -> String {
    default_agent_orchestrator()
        .goal_event_watermark_key(generation)
        .map(|key| key.0)
        .unwrap_or_else(|| wire_session.to_owned())
}

/// #1959 — per-scope monotonic guard for goal chip events. Returns `false`
/// (DROP) when a `SessionGoalUpdated` / `SessionGoalCleared` carries a
/// `generation` that is not greater than the last goal event already emitted
/// for the same SCOPED goal identity (S3; wire-session fallback for
/// unregistered generations) — so a stale update that races behind a clear
/// can never be delivered after it (the client would otherwise resurrect the
/// cleared chip). Non-goal notifications and legacy `generation == 0` events
/// (older backend, or events built before #1959) always pass. Both direct-send
/// boundaries (`send_notification_durable` for the RPC-derived clear,
/// `send_notification_ephemeral` for the interactive update) funnel through
/// here, so ordering holds regardless of which path an event takes.
pub(super) fn goal_event_passes_generation_guard(
    runtime: &ServerRuntime,
    notification: &UiNotification,
) -> bool {
    let (session, generation) = match notification {
        UiNotification::SessionGoalUpdated(e) => (e.session_id.0.as_str(), e.generation),
        UiNotification::SessionGoalCleared(e) => (e.session_id.0.as_str(), e.generation),
        _ => return true,
    };
    // S3: resolve the scoped identity FIRST (orchestrator state lock,
    // released) — then take the guard lock. The two never nest.
    let identity = goal_event_watermark_identity(session, generation);
    let mut guard = runtime
        .goal_event_generations
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    goal_event_generation_admits(&mut guard, &identity, generation)
}

/// Pure core of [`goal_event_passes_generation_guard`] (extracted for testing:
/// the outer fn's `static` map can't be reset between tests). Admits an event
/// only when its `generation` strictly exceeds the last admitted generation for
/// the session, recording it. Legacy `generation == 0` always admits and never
/// updates the watermark (an old backend never stamps, so gating on it would
/// wedge the chip).
pub(super) fn goal_event_generation_admits(
    last_by_session: &mut HashMap<String, u64>,
    session: &str,
    generation: u64,
) -> bool {
    if generation == 0 {
        return true;
    }
    let last = last_by_session.get(session).copied().unwrap_or(0);
    if generation <= last {
        return false;
    }
    // #1959 (codex #7) — bound the process-global watermark map. There is no
    // session-close hook here, so cap growth: once the map is large, drop the
    // watermarks. A reset only re-admits the NEXT event per session (each event
    // has a fresh higher generation), so the worst case is losing stale-drop
    // protection for one racy window after a reset — far rarer than the leak.
    const MAX_TRACKED_SESSIONS: usize = 8192;
    if last_by_session.len() >= MAX_TRACKED_SESSIONS && !last_by_session.contains_key(session) {
        last_by_session.clear();
    }
    last_by_session.insert(session.to_string(), generation);
    true
}

/// Shared result mapping of the durable delivery twins: delivery metric,
/// durable-cursor bookkeeping, and the immediate replay_lossy on a
/// backpressure drop.
pub(super) fn finish_durable_send(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    meta: SendMeta,
    sent: Result<(), SendError>,
) -> Result<(), SendError> {
    match sent {
        Ok(()) => {
            record_ui_protocol_delivery_metric(meta.delivery_metric);
            ws.metrics().record_durable_cursor(&meta.cursor);
            Ok(())
        }
        Err(SendError::BackpressureDrop) => {
            // Best-effort: try to tell the client right away. If even the
            // lossy frame cannot enqueue, accumulate and flush later.
            emit_replay_lossy_opportunistic(ws, ledger, &meta.cursor.stream);
            Err(SendError::BackpressureDrop)
        }
        Err(other) => Err(other),
    }
}

pub(super) fn send_notification_durable(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    notification: UiNotification,
) -> Result<(), SendError> {
    let Some((frame, meta)) = prepare_durable_send(ws, ledger, notification)? else {
        return Ok(());
    };
    let sent = ws.send_durable(frame, &meta.method);
    finish_durable_send(ws, ledger, meta, sent)
}

/// #2807 — async twin of [`send_notification_durable`] for the turn drain
/// loop's durable forwards (the steer settlement inside the terminal gate):
/// identical prep, metrics, and replay_lossy semantics — keep the two in
/// lockstep — but the enqueue goes through
/// [`WsConnection::send_durable_offloaded`], whose stdio lane parks THIS
/// task cooperatively instead of pinning an executor worker on a blocking
/// `SyncSender::send`.
pub(super) async fn send_notification_durable_offloaded(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    notification: UiNotification,
) -> Result<(), SendError> {
    let Some((frame, meta)) = prepare_durable_send(ws, ledger, notification)? else {
        return Ok(());
    };
    let sent = ws.send_durable_offloaded(frame, &meta.method).await;
    finish_durable_send(ws, ledger, meta, sent)
}

/// #2815 — budgeted twin of [`send_notification_durable_offloaded`] for the
/// agent task's own approval/question prompt sends. The caller parks the
/// agent task — the one task that holds the turn's completion sender — so a
/// full stdio queue must not hold it past [`PROMPT_SEND_BUDGET`]: past the
/// budget the send sheds as [`SendError::BackpressureDrop`], the same shape
/// a full WS queue produces instantly, and the callers' existing
/// fail-closed arms (cancel + deny / fallback) run. The shed flows through
/// `finish_durable_send`'s backpressure accounting, so the lossy frame is
/// disclosed immediately. Dropping the inner future is safe: the offloaded
/// lane is cancellable at every await with an atomic enqueue (#2065).
pub(super) async fn send_notification_durable_offloaded_budgeted(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    notification: UiNotification,
) -> Result<(), SendError> {
    let Some((frame, meta)) = prepare_durable_send(ws, ledger, notification)? else {
        return Ok(());
    };
    let sent = match tokio::time::timeout(
        PROMPT_SEND_BUDGET,
        ws.send_durable_offloaded(frame, &meta.method),
    )
    .await
    {
        Ok(sent) => sent,
        Err(_elapsed) => {
            // A concurrent lifecycle failure may have latched the
            // connection during the park; report the latch instead of
            // masking it as backpressure, so the caller's keep-pending arm
            // sees the same `FatalClosed` the probe loop would have
            // returned (no drop accounting, mirroring `send_durable`'s
            // latched arm).
            if ws.is_failed() {
                return Err(SendError::FatalClosed);
            }
            // Mirror send_durable's BackpressureDrop accounting: the count
            // lands in the accumulator first, then finish_durable_send's
            // immediate replay_lossy attempt discloses it (or re-queues the
            // count when the lossy frame cannot enqueue either).
            ws.metrics().dropped_count.fetch_add(1, Ordering::Relaxed);
            metrics::counter!("ws.send.drop.backpressure", "method" => meta.method.clone())
                .increment(1);
            tracing::warn!(
                target: "octos::ui_protocol::ws",
                method = %meta.method,
                budget_secs = PROMPT_SEND_BUDGET.as_secs(),
                "durable prompt send shed past the send budget on a stalled consumer"
            );
            Err(SendError::BackpressureDrop)
        }
    };
    finish_durable_send(ws, ledger, meta, sent)
}

pub(super) fn send_notification_ephemeral(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    notification: UiNotification,
) -> Result<(), SendError> {
    // #1959 — drop a stale goal chip update that a newer clear already
    // superseded for this session (see `goal_event_passes_generation_guard`).
    if !goal_event_passes_generation_guard(ws.server_runtime(), &notification) {
        return Ok(());
    }
    // Ephemeral frames are NOT appended to the ledger — they are explicitly
    // non-durable per spec § 9. Drops never need a `replay_lossy` summary.
    // Every legacy `message/delta` send funnels through here exactly once
    // (the producing turn task's direct send) — feed the `session/btw`
    // live-draft tail BEFORE the capability filter so envelope-negotiated
    // connections still record it. TurnId keying isolates streams.
    if let UiNotification::MessageDelta(delta) = &notification {
        btw_live_draft_append(
            ws.server_runtime(),
            &delta.session_id,
            &delta.turn_id,
            &delta.text,
        );
    }
    let method = notification.method().to_string();
    // Codex #1336 round-2 BLOCKER 1: apply the per-connection
    // capability filter to ephemeral direct sends too. `MessageDelta`
    // is the load-bearing case — every keystroke from the LLM is an
    // ephemeral direct send, and a `projection.envelope.v1` client
    // expects the canonical envelope shape exclusively.
    //
    // Ephemerals are NOT in the ledger so we wrap the notification in
    // a synthetic `Notification` ledger event for the filter check
    // only (it never reaches disk). This keeps the filter helper
    // signature uniform across direct-send paths.
    let filter_event = UiProtocolLedgerEvent::Notification(notification.clone());
    let delivery_metric = ui_protocol_delivery_metric(&filter_event);
    if !direct_send_passes_capability_filter(ws, &filter_event) {
        return Ok(());
    }
    let rpc = match notification.into_rpc_notification() {
        Ok(rpc) => rpc,
        Err(error) => {
            tracing::debug!(
                target: "octos::ui_protocol::ws",
                method = %method,
                error = %error,
                "failed to serialize ephemeral notification"
            );
            return Err(SendError::BackpressureDrop);
        }
    };
    let frame = frame_for(&rpc).ok_or(SendError::BackpressureDrop)?;
    let _ = ledger; // unused for ephemeral, kept for symmetry with durable
    match ws.send_ephemeral(frame, &method) {
        Ok(()) => {
            record_ui_protocol_delivery_metric(delivery_metric);
            Ok(())
        }
        Err(error) => Err(error),
    }
}

pub(super) fn send_ledger_event_durable(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    event: UiProtocolLedgerEvent,
) -> Result<(), SendError> {
    // Codex #1336 round-2 BLOCKER 1: this helper is called from THREE
    // paths — (a) the live forwarder, which already filters via
    // `live_event_passes_capability_filter(features)` BEFORE invoking;
    // (b) the session/open replay loop, which ALSO already filters
    // before invoking; (c) handler-direct paths that flush a ledger
    // event they just appended (progress status, opened-event,
    // synthetic emits) — these always send shapes that aren't gated
    // by `projection_envelope` (Progress, SessionOpened, etc.).
    // Adding a second filter pass here would double up with (a) +
    // (b) — and in tests where the forwarder's `features` arg is set
    // explicitly without syncing `WsConnection::live_features`, the
    // second pass would drop events the forwarder approved. The
    // `send_notification_*` family is where γ-cutover direct sends
    // arrive and where the per-connection filter is applied.
    let (frame, method, delivery_metric, cursor) = ledger_event_frame(event)?;
    let sent = ws.send_durable(frame, &method);
    finish_ledger_event_send(ws, ledger, delivery_metric, cursor, sent)
}

/// Async twin of [`send_ledger_event_durable`] for the live-forwarder task
/// (#2065): shares the prep and the metrics / `replay_lossy` accounting
/// (`ledger_event_frame`, `finish_ledger_event_send`), but the enqueue
/// goes through [`WsConnection::send_durable_offloaded`], whose stdio lane
/// parks THIS task cooperatively (non-blocking probe + async sleep) instead
/// of a blocking `SyncSender::send` — never an executor-worker stall, and
/// cancellable with an atomic enqueue so abort+join leaves nothing
/// detached in flight.
pub(super) async fn send_ledger_event_durable_offloaded(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    event: UiProtocolLedgerEvent,
) -> Result<(), SendError> {
    let (frame, method, delivery_metric, cursor) = ledger_event_frame(event)?;
    let sent = ws.send_durable_offloaded(frame, &method).await;
    finish_ledger_event_send(ws, ledger, delivery_metric, cursor, sent)
}

/// Shared prep for the two ledger senders: the wire frame plus the method,
/// delivery metric and cursor read before the event is consumed.
fn ledger_event_frame(
    event: UiProtocolLedgerEvent,
) -> Result<
    (
        WsMessage,
        String,
        Option<UiProtocolDeliveryMetric>,
        Option<UiCursor>,
    ),
    SendError,
> {
    let method = ledger_event_method(&event).to_string();
    let delivery_metric = ui_protocol_delivery_metric(&event);
    // `event` already carries its cursor (set by the ledger before storage)
    // — pull a copy out before consuming the event into a frame.
    let cursor = ledger_event_cursor(&event);
    let frame = frame_from_ledger(event).ok_or(SendError::BackpressureDrop)?;
    Ok((frame, method, delivery_metric, cursor))
}

/// Shared accounting after a ledger send: metric + durable cursor on success,
/// `replay_lossy` for the cursor's stream on a backpressure drop.
fn finish_ledger_event_send(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    delivery_metric: Option<UiProtocolDeliveryMetric>,
    cursor: Option<UiCursor>,
    sent: Result<(), SendError>,
) -> Result<(), SendError> {
    match sent {
        Ok(()) => {
            record_ui_protocol_delivery_metric(delivery_metric);
            if let Some(cursor) = cursor {
                ws.metrics().record_durable_cursor(&cursor);
            }
            Ok(())
        }
        Err(SendError::BackpressureDrop) => {
            if let Some(cursor) = cursor.as_ref() {
                emit_replay_lossy_opportunistic(ws, ledger, &cursor.stream);
            }
            Err(SendError::BackpressureDrop)
        }
        Err(other) => Err(other),
    }
}

pub(super) fn frame_from_ledger(event: UiProtocolLedgerEvent) -> Option<WsMessage> {
    let notification = match event.into_rpc_notification() {
        Ok(rpc) => rpc,
        Err(error) => {
            tracing::warn!(
                target: "octos::ui_protocol::ws",
                error = %error,
                "ledger event failed to serialize"
            );
            return None;
        }
    };
    frame_for(&notification)
}

pub(super) fn ledger_event_method(event: &UiProtocolLedgerEvent) -> &'static str {
    match event {
        UiProtocolLedgerEvent::Notification(n) => n.method(),
        UiProtocolLedgerEvent::Progress(_) => {
            octos_ui_protocol::ui_protocol::methods::PROGRESS_UPDATED
        }
    }
}

pub(super) fn ledger_event_cursor(event: &UiProtocolLedgerEvent) -> Option<UiCursor> {
    // #924 NIT 7: exhaustive on both `UiProtocolLedgerEvent` AND the
    // inner `UiNotification`. A `_ => None` catchall would let a
    // future cursor-bearing variant compile cleanly while silently
    // being skipped for replay-lossy cursor extraction (#921 was
    // exactly that bug for cursor-bearing notification variants).
    // The rule for new variants: if you add a `cursor: UiCursor` or
    // `cursor: Option<UiCursor>` field, add it here too. Variants
    // whose "cursor" is an `OutputCursor` (task output stream) are
    // explicitly NOT surfaced here — that's a separate replay channel.
    match event {
        UiProtocolLedgerEvent::Notification(notification) => match notification {
            UiNotification::SessionOpened(SessionOpened { cursor, .. }) => cursor.clone(),
            UiNotification::TurnCompleted(TurnCompletedEvent { cursor, .. }) => cursor.clone(),
            UiNotification::TurnSpawnComplete(spawn) => Some(spawn.cursor.clone()),
            UiNotification::EnvelopeV2(envelope) => envelope.envelope.cursor.clone(),
            // Non-cursor-bearing variants — exhaustively enumerated so a
            // future addition forces an explicit decision here.
            UiNotification::TurnStarted(_)
            | UiNotification::MessageDelta(_)
            | UiNotification::ReasoningDelta(_)
            | UiNotification::VisualGenerating(_)
            | UiNotification::VisualSucceeded(_)
            | UiNotification::VisualFailed(_)
            | UiNotification::VoiceExit(_)
            | UiNotification::SkillActionJobUpdated(_)
            | UiNotification::ToolStarted(_)
            | UiNotification::ToolProgress(_)
            | UiNotification::ToolCompleted(_)
            | UiNotification::ApprovalRequested(_)
            | UiNotification::ApprovalAutoResolved(_)
            | UiNotification::ApprovalDecided(_)
            | UiNotification::ApprovalCancelled(_)
            | UiNotification::UserQuestionCancelled(_)
            // UPCR-2026-023: structured user-questions are non-cursor-bearing
            // (like approval/requested); the durable ledger cursor on the
            // surrounding LedgeredUiProtocolEvent is authoritative for replay.
            | UiNotification::UserQuestionRequested(_)
            | UiNotification::TaskUpdated(_)
            // Plan snapshots are non-cursor-bearing; the surrounding
            // LedgeredUiProtocolEvent cursor is authoritative for replay.
            | UiNotification::PlanUpdated(_)
            // TaskOutputDelta carries an `OutputCursor`, not a `UiCursor`.
            | UiNotification::TaskOutputDelta(_)
            | UiNotification::ProgressUpdated(_)
            | UiNotification::Warning(_)
            | UiNotification::TurnError(_)
            | UiNotification::TurnSteerDropped(_)
            // ReplayLossy references a `last_durable_cursor` belonging to
            // the events it summarises, not its own — surfacing it here
            // would re-loop the replay flag onto itself.
            | UiNotification::ReplayLossy(_)
            | UiNotification::FileAttached(_)
            // Streamed reply-audio chunks are ephemeral; their ordering lives
            // in the segment_id/seq, not a durable ledger cursor.
            | UiNotification::VoiceAudioChunk(_)
            | UiNotification::SessionEventBridged(_)
            // Wave4-A: router/queue notifications don't carry their own
            // cursor — they're stateless lifecycle pushes.
            | UiNotification::RouterStatus(_)
            | UiNotification::RouterFailover(_)
            | UiNotification::QueueState(_)
            // M15 autonomy notifications do not carry durable UiCursor values.
            // AgentOutputDelta carries an OutputCursor for the agent output
            // stream, which is reconciled through agent/output/read.
            | UiNotification::AgentUpdated(_)
            | UiNotification::AgentOutputDelta(_)
            | UiNotification::AgentArtifactUpdated(_)
            | UiNotification::SessionGoalUpdated(_)
            | UiNotification::SessionGoalCleared(_)
            | UiNotification::LoopUpdated(_)
            | UiNotification::LoopFired(_)
            // #1977 monitor notifications are stateless lifecycle pushes
            // (no durable cursor of their own), like the loop family.
            | UiNotification::MonitorUpdated(_)
            | UiNotification::MonitorFired(_)
            | UiNotification::MonitorExpired(_)
            // M16 context lifecycle notifications carry context generation
            // hashes, not replay cursors. The durable ledger cursor is on
            // the surrounding LedgeredUiProtocolEvent.
            | UiNotification::ContextCompactionCompleted(_)
            | UiNotification::ContextCompactionStarted(_)
            | UiNotification::ContextNormalizationReported(_)
            | UiNotification::ContextStateReported(_)
            // Whole-job orchestration status is a stateless lifecycle push
            // (no durable cursor of its own).
            | UiNotification::SessionOrchestration(_)
            // #1801 v3: peer staging carries filesystem facts (brief path /
            // cwd / branch), not a replay cursor; the durable ledger cursor
            // on the surrounding LedgeredUiProtocolEvent is authoritative.
            | UiNotification::PeerStaged(_)
            // Passive server-autonomous peer lifecycle update carries no
            // independent replay cursor; ledger cursor is authoritative.
            | UiNotification::PeerUpdated(_)
            // peer/closed likewise carries only teardown facts (slug / topic),
            // not a replay cursor — same authoritative-ledger-cursor rule.
            | UiNotification::PeerClosed(_)
            // #2019: the human sink carries an origin + text + timestamp, not
            // a replay cursor; the surrounding ledger event's cursor is what
            // a reconnecting client resumes from.
            | UiNotification::BackgroundActivity(_)
            // UPCR-2026-RF506E103: `seq` here is the history index of the
            // recorded row, not a replay cursor.
            | UiNotification::PeerTeamMessageReceived(_) => None,
        },
        UiProtocolLedgerEvent::Progress(_) => None,
    }
}

/// Best-effort: append a `protocol/replay_lossy` summary to the ledger and
/// try to enqueue it. Failures here are logged and discarded — the next
/// successful send will retry via `flush_replay_lossy`.
pub(super) fn emit_replay_lossy_opportunistic(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    session_stream: &str,
) {
    let session_id = SessionKey(session_stream.to_string());
    let dropped = ws.metrics().dropped_count.swap(0, Ordering::Relaxed);
    if dropped == 0 {
        return;
    }
    let last_cursor = ws.metrics().snapshot_last_cursor();
    let lossy = UiNotification::ReplayLossy(ReplayLossyEvent {
        session_id,
        dropped_count: dropped,
        last_durable_cursor: last_cursor,
    });
    let event = match ledger.try_append_notification_from(lossy, ws.connection_id()) {
        Ok(event) => event,
        Err(error) => {
            ws.metrics()
                .dropped_count
                .fetch_add(dropped, Ordering::Relaxed);
            tracing::warn!(
                target: "octos::ui_protocol::ws",
                error = %error,
                "replay_lossy could not be persisted; will retry on next send"
            );
            return;
        }
    };
    let method = octos_ui_protocol::ui_protocol::methods::REPLAY_LOSSY.to_string();
    let frame = match frame_from_ledger(event.event) {
        Some(frame) => frame,
        None => return,
    };
    if ws.try_enqueue(frame).is_err() {
        // Channel is still full or closed. Push the count back and let the
        // next successful send opportunity flush it.
        ws.metrics()
            .dropped_count
            .fetch_add(dropped, Ordering::Relaxed);
        tracing::warn!(
            target: "octos::ui_protocol::ws",
            method = %method,
            "replay_lossy could not be queued; will retry on next send"
        );
    }
}

/// #2807 — deliver the agent task's terminal event into the shared progress
/// channel under [`TERMINAL_SEND_BUDGET`]. On a stalled consumer the send is
/// shed and counted into the turn's drop counter (surfaced as
/// `replay_lossy` at the turn boundary); the drain loop's completion-signal
/// arm then terminates the turn with `terminal_lost` instead of parking.
pub(super) async fn deliver_terminal_progress_event(
    tx: &tokio::sync::mpsc::Sender<String>,
    progress_dropped: &AtomicU64,
    payload: String,
) {
    if tokio::time::timeout(TERMINAL_SEND_BUDGET, tx.send(payload))
        .await
        .is_ok()
    {
        return;
    }
    progress_dropped.fetch_add(1, Ordering::Relaxed);
    metrics::counter!("ws.send.drop.backpressure", "method" => "turn_terminal").increment(1);
    tracing::warn!(
        budget_secs = TERMINAL_SEND_BUDGET.as_secs(),
        "terminal progress event shed past the send budget; counted into replay_lossy"
    );
}

/// Drain any accumulated drops as a final `protocol/replay_lossy` before a
/// turn boundary. Intended to be called just before `turn/completed` or
/// `turn/error` so the client knows the cursor is incomplete.
pub(super) fn flush_replay_lossy(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    progress_dropped: &Arc<AtomicU64>,
) {
    let progress_drops = progress_dropped.swap(0, Ordering::Relaxed);
    if progress_drops > 0 {
        ws.metrics()
            .dropped_count
            .fetch_add(progress_drops, Ordering::Relaxed);
    }
    if ws.metrics().dropped_count.load(Ordering::Relaxed) == 0 {
        return;
    }
    emit_replay_lossy_opportunistic(ws, ledger, &session_id.0);
}
