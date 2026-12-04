//! OUP transport connections (`WsConnection`, `FrameSink`), workspace/status stores, and metrics.

use super::*;

/// Outcome of pushing a frame onto the per-connection writer channel.
///
/// All cases are non-fatal at the channel layer; callers decide how to react.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SendError {
    /// Channel is full. The frame was not enqueued. For durable notifications
    /// this triggers a `protocol/replay_lossy` summary; for ephemeral frames
    /// it is logged at DEBUG and dropped.
    BackpressureDrop,
    /// Writer task has exited (peer disconnected or socket error). No further
    /// sends will succeed on this connection.
    Closed,
    /// A lifecycle send (turn lifecycle, RPC reply) failed. The string carries
    /// a short reason for the calling turn to abort cleanly and mark the
    /// ledger entry `delivery_failed`.
    LifecycleFailure(String),
    /// #924 BLOCK 2: a prior lifecycle/RPC send already latched the
    /// connection as failed. Background tasks (turn forwarders, live
    /// forwarders, ledger fan-out) MUST stop enqueueing onto a dead
    /// channel — callers treat this exactly like `Closed`.
    FatalClosed,
}

// Send-site categorization per M9-FIX-04 § Acceptance criteria:
//   • lifecycle  — RPC results/errors, turn/started, turn/completed,
//                  turn/error. Use `send_notification_lifecycle` /
//                  `send_rpc_*`; errors propagate; ledger entry stays as
//                  `delivery_failed`.
//   • durable    — tool/task/approval/warning. Use
//                  `send_notification_durable`; drops bump dropped_count
//                  and emit `protocol/replay_lossy`.
//   • ephemeral  — message/delta. Use `send_notification_ephemeral`;
//                  drops are silent (spec § 9).

#[derive(Debug, Default)]
pub(crate) struct ConnectionMetrics {
    pub(crate) dropped_count: AtomicU64,
    pub(crate) last_durable_seq: AtomicU64,
    pub(crate) last_durable_stream: tokio::sync::Mutex<Option<String>>,
}

impl ConnectionMetrics {
    pub(super) fn record_durable_cursor(&self, cursor: &UiCursor) {
        self.last_durable_seq.store(cursor.seq, Ordering::Relaxed);
        if let Ok(mut stream) = self.last_durable_stream.try_lock() {
            *stream = Some(cursor.stream.clone());
        }
    }

    pub(super) fn snapshot_last_cursor(&self) -> Option<UiCursor> {
        let seq = self.last_durable_seq.load(Ordering::Relaxed);
        if seq == 0 {
            return None;
        }
        let stream = self
            .last_durable_stream
            .try_lock()
            .ok()
            .and_then(|guard| guard.clone())?;
        Some(UiCursor { stream, seq })
    }
}

/// Per-connection writer handle: hands frames to a dedicated drainer task.
///
/// Replaces the old `Arc<Mutex<WsSink>>` pattern so no caller ever holds a
/// lock across the network `await`. Cloning is cheap; the underlying writer
/// task lives until the channel is closed (last sender dropped) or the sink
/// errors.
#[derive(Clone)]
pub(super) struct ConnectionFailureSignal {
    pub(super) failed: Arc<std::sync::atomic::AtomicBool>,
    pub(super) failed_notify: Arc<tokio::sync::Notify>,
}

impl ConnectionFailureSignal {
    pub(super) fn mark_failed(&self) {
        self.failed
            .store(true, std::sync::atomic::Ordering::Release);
        // Wake every current and future `notified()` waiter so the read
        // loop wakes immediately on an idle connection. `notify_waiters`
        // alone has no permit-stash behaviour; combined with the Acquire
        // load in the select! arm a late `notified().await` will still
        // see `failed == true` and bail out before parking.
        self.failed_notify.notify_waiters();
    }
}

/// Transport-neutral outbound frame sink shared by WebSocket and stdio OUP
/// connections for JSON-RPC response/error/close emission.
pub(crate) trait FrameSink: Send + Sync {
    fn is_stdio(&self) -> bool;
    fn mark_failed(&self);
    fn send_lifecycle_frame(&self, frame: WsMessage) -> Result<(), SendError>;
}

#[derive(Clone)]
pub(crate) struct WsConnection {
    pub(super) notification_identity: Option<AuthIdentity>,
    pub(super) writer: mpsc::Sender<WsMessage>,
    pub(super) stdio_writer: Option<std::sync::mpsc::SyncSender<WsMessage>>,
    pub(super) metrics: Arc<ConnectionMetrics>,
    /// Unique within the process. Stamped onto every ledger append we
    /// also direct-send so the live forwarder running on this same
    /// connection can drop the broadcast copy and avoid duplicate
    /// delivery to the WS.
    pub(super) connection_id: ConnectionId,
    /// #922.2: latched when a lifecycle/RPC send hits backpressure or a
    /// closed writer. The read loop polls this and breaks cleanly so a
    /// silently-dropped RPC reply does not strand the client.
    pub(super) failed: Arc<std::sync::atomic::AtomicBool>,
    /// #924 BLOCK 1: a Notify woken in tandem with `failed.store(true)`.
    /// The connection main loop `select!`s on this alongside the inbound
    /// frame stream so a lifecycle/RPC send failure on an idle socket
    /// triggers cleanup immediately rather than waiting indefinitely
    /// for the next client frame.
    pub(super) failed_notify: Arc<tokio::sync::Notify>,
    /// Codex #1336 round-2 BLOCKER 1: snapshot of the connection's
    /// negotiated `ConnectionUiFeatures`. The send-helper layer
    /// consults this to apply `live_event_passes_capability_filter`
    /// to DIRECT sends, mirroring what the replay/live-forwarder
    /// paths already do. Without it, a connection that negotiated
    /// `projection.envelope.v1` still received the legacy
    /// `MessageDelta` / `TurnCompleted` / tool / canonical projection
    /// frames directly from handler code — violating the mutual
    /// exclusion the γ cutover gate is supposed to enforce.
    ///
    /// Mutated only by `handle_client_hello_rpc` (via
    /// [`update_live_features`]). Reads are far more frequent than
    /// writes, so `RwLock` is the right fit.
    pub(super) live_features: Arc<std::sync::RwLock<ConnectionUiFeatures>>,
    /// `octos serve --host-managed`: this connection is an external client
    /// (anything but the host token). Turns it starts get no tool that
    /// executes code, administers the server or reaches peers
    /// (`host_managed::external_turn_tool_allowed`).
    pub(super) external: Arc<std::sync::atomic::AtomicBool>,
    /// Work-secret ingress remains connection-bound even outside host-managed
    /// mode, so closing a revoked grant also stops its admitted work.
    pub(super) session_ingress: bool,
    pub(super) ingress_generation: Option<u64>,
    pub(super) _ingress_scope_lifetime: Option<crate::contracts::background_work::ScopeLease>,
    /// Sessions with a live ledger forwarder running for this connection,
    /// counted per session. Held by [`LiveForwarderRegistration`] for the
    /// forwarder task's lifetime, so the synchronous send helpers can tell
    /// whether an untagged ledger append will reach this connection.
    pub(super) live_forwarder_sessions: Arc<StdMutex<HashMap<SessionKey, usize>>>,
    pub(super) search_cursors: Arc<StdMutex<session_history_search::Cursors>>,
    pub(super) server_runtime: Arc<ServerRuntime>,
}

/// A live forwarder's entry in [`WsConnection::live_forwarder_sessions`],
/// released when the forwarder task ends — including on abort, which drops
/// the task's future.
pub(super) struct LiveForwarderRegistration {
    pub(super) sessions: Arc<StdMutex<HashMap<SessionKey, usize>>>,
    pub(super) session_id: SessionKey,
}

impl Drop for LiveForwarderRegistration {
    fn drop(&mut self) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = sessions.get_mut(&self.session_id) {
            *count -= 1;
            if *count == 0 {
                sessions.remove(&self.session_id);
            }
        }
    }
}

impl WsConnection {
    pub(crate) fn new_with_runtime(
        writer: mpsc::Sender<WsMessage>,
        server_runtime: Arc<ServerRuntime>,
    ) -> Self {
        Self {
            writer,
            stdio_writer: None,
            metrics: Arc::new(ConnectionMetrics::default()),
            connection_id: ConnectionId::next(),
            failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            failed_notify: Arc::new(tokio::sync::Notify::new()),
            live_features: Arc::new(std::sync::RwLock::new(ConnectionUiFeatures::default())),
            external: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            session_ingress: false,
            notification_identity: None,
            ingress_generation: None,
            _ingress_scope_lifetime: None,
            live_forwarder_sessions: Arc::default(),
            search_cursors: Arc::default(),
            server_runtime,
        }
    }

    /// Mark (or clear) this connection as an external client.
    pub(crate) fn set_external(&self, external: bool) {
        self.external.store(external, Ordering::Release);
    }

    /// Whether this connection is an external client of a host-managed
    /// server.
    pub(crate) fn is_external(&self) -> bool {
        self.external.load(Ordering::Acquire)
    }

    pub(super) fn new_stdio_with_runtime(
        writer: std::sync::mpsc::SyncSender<WsMessage>,
        server_runtime: Arc<ServerRuntime>,
    ) -> Self {
        let (unused_writer, _unused_rx) = mpsc::channel(1);
        Self {
            writer: unused_writer,
            stdio_writer: Some(writer),
            metrics: Arc::new(ConnectionMetrics::default()),
            connection_id: ConnectionId::next(),
            failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            failed_notify: Arc::new(tokio::sync::Notify::new()),
            live_features: Arc::new(std::sync::RwLock::new(
                ConnectionUiFeatures::stdio_defaults(),
            )),
            external: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            session_ingress: false,
            notification_identity: None,
            ingress_generation: None,
            _ingress_scope_lifetime: None,
            live_forwarder_sessions: Arc::default(),
            search_cursors: Arc::default(),
            server_runtime,
        }
    }

    /// Record a live forwarder for `session_id` until the returned
    /// registration drops (see [`spawn_live_forwarder`]).
    pub(super) fn register_live_forwarder(
        &self,
        session_id: &SessionKey,
    ) -> LiveForwarderRegistration {
        *self
            .live_forwarder_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(session_id.clone())
            .or_default() += 1;
        LiveForwarderRegistration {
            sessions: self.live_forwarder_sessions.clone(),
            session_id: session_id.clone(),
        }
    }

    /// Whether a live forwarder for `session_id` runs for this connection,
    /// i.e. whether an untagged ledger append for the session reaches it.
    pub(super) fn has_live_forwarder(&self, session_id: &SessionKey) -> bool {
        self.live_forwarder_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(session_id)
    }

    /// Ordinary WebSocket turns belong to the server. Session ingress, stdio,
    /// tool hosts and host-managed external clients remain connection-bound:
    /// their private calls/prompts/control cannot transfer to a new socket.
    pub(super) fn server_owns_turns(&self) -> bool {
        !self.is_stdio()
            && !self.is_external()
            && !self.session_ingress
            && !crate::peers::host_tools::connection_hosts_tools(self.connection_id.0)
    }

    /// True for the `octos serve --stdio` transport (see [`Self::new_stdio`]).
    /// Stdio carries no auth identity, and `write_stdio_message` answers a
    /// `Close` frame by ENDING the writer loop — so WebSocket-only signals
    /// (e.g. the 1008 auth-expiry close) must not be enqueued on it (#2040).
    pub(super) fn is_stdio(&self) -> bool {
        self.stdio_writer.is_some()
    }

    /// Codex #1336 round-2 BLOCKER 1: snapshot the per-connection
    /// feature set so the send helpers can apply the same capability
    /// filter the broadcast forwarder uses. Cheap because
    /// `ConnectionUiFeatures` is `Copy`.
    pub(super) fn snapshot_live_features(&self) -> ConnectionUiFeatures {
        match self.live_features.read() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    /// Codex #1336 round-2 BLOCKER 1: update the per-connection
    /// feature set after `client/hello` negotiation. Called by
    /// `handle_client_hello_rpc` so subsequent direct-sends apply the
    /// new filter immediately.
    pub(super) fn update_live_features(&self, features: ConnectionUiFeatures) {
        let mut guard = match self.live_features.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = features;
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.failed.load(std::sync::atomic::Ordering::Acquire)
    }

    /// #924 BLOCK 1: handle to the latch-wakeup notify for the read
    /// loop's `select!` arm. Cloned cheaply (just an `Arc` bump).
    pub(super) fn failed_notify(&self) -> Arc<tokio::sync::Notify> {
        self.failed_notify.clone()
    }

    pub(super) fn failure_signal(&self) -> ConnectionFailureSignal {
        ConnectionFailureSignal {
            failed: self.failed.clone(),
            failed_notify: self.failed_notify.clone(),
        }
    }

    pub(super) fn mark_failed(&self) {
        self.failure_signal().mark_failed();
    }

    pub(crate) fn connection_id(&self) -> ConnectionId {
        self.connection_id
    }

    pub(super) fn try_enqueue(&self, frame: WsMessage) -> Result<(), SendError> {
        // #924 BLOCK 2: once the connection is latched as failed every
        // further enqueue must fail loudly. Background tasks (turn
        // forwarders, live forwarders, ledger fan-out) keep pumping
        // until the connection cleanup aborts their handles; without
        // this gate they would push frames onto a writer the read loop
        // is about to drop, masking the original lifecycle failure and
        // wasting work. `FatalClosed` is callers' signal to treat the
        // connection like `Closed`.
        if self.failed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(SendError::FatalClosed);
        }
        if let Some(writer) = self.stdio_writer.as_ref() {
            return match writer.try_send(frame) {
                Ok(()) => Ok(()),
                Err(std::sync::mpsc::TrySendError::Full(_)) => Err(SendError::BackpressureDrop),
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Err(SendError::Closed),
            };
        }
        // Update the queue-depth gauge whenever we touch the channel — cheap
        // and gives an accurate signal even when sends succeed.
        let depth = WS_WRITER_CHANNEL_CAPACITY.saturating_sub(self.writer.capacity());
        metrics::gauge!("ws.connection.queue_depth").set(depth as f64);
        match self.writer.try_send(frame) {
            Ok(_) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err(SendError::BackpressureDrop),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(SendError::Closed),
        }
    }

    pub(super) fn enqueue_durable_or_lifecycle(&self, frame: WsMessage) -> Result<(), SendError> {
        if self.failed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(SendError::FatalClosed);
        }
        let Some(writer) = self.stdio_writer.as_ref() else {
            return self.try_enqueue(frame);
        };
        // R-04: these SYNC callers run on executor workers (RPC replies from
        // the read/dispatch path). A blocking `SyncSender::send` would park a
        // worker until the stalled host reader drains — freezing dispatch,
        // cancellation and cleanup for the connection. Fail closed instead:
        // `send_lifecycle` maps this to `LifecycleFailure` + `mark_failed`
        // (tearing the connection down) and `send_durable` to a counted drop
        // with ledger replay. The never-drop cooperative park lives on the
        // async offloaded lanes, which can await without pinning a worker.
        match writer.try_send(frame) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::TrySendError::Full(_)) => Err(SendError::BackpressureDrop),
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Err(SendError::Closed),
        }
    }

    /// Lifecycle: turn lifecycle / RPC reply. Caller acts on the failure.
    ///
    /// #922.2: a lifecycle-frame backpressure drop is treated as a
    /// connection failure. The latched `failed` flag tells the read
    /// loop to stop dispatch and tear down — better than silently
    /// dropping RPC replies (which left clients timing out while the
    /// server thought the call succeeded).
    pub(super) fn send_lifecycle(&self, frame: WsMessage) -> Result<(), SendError> {
        match self.enqueue_durable_or_lifecycle(frame) {
            Ok(_) => Ok(()),
            Err(SendError::BackpressureDrop) => {
                metrics::counter!("ws.send.error.lifecycle").increment(1);
                tracing::warn!(
                    target: "octos::ui_protocol::ws",
                    reason = "backpressure",
                    "lifecycle ws send failed; aborting connection"
                );
                self.mark_failed();
                Err(SendError::LifecycleFailure(
                    "writer channel full for lifecycle frame".into(),
                ))
            }
            Err(SendError::Closed) => {
                metrics::counter!("ws.send.error.lifecycle").increment(1);
                tracing::warn!(
                    target: "octos::ui_protocol::ws",
                    reason = "closed",
                    "lifecycle ws send failed; aborting connection"
                );
                self.mark_failed();
                Err(SendError::LifecycleFailure(
                    "writer channel closed for lifecycle frame".into(),
                ))
            }
            Err(SendError::FatalClosed) => {
                // #924 BLOCK 2: prior caller already latched the
                // connection failed; surface the lifecycle-shape error
                // for any callsite still doing work on this connection.
                Err(SendError::LifecycleFailure(
                    "connection already latched as failed".into(),
                ))
            }
            Err(other) => Err(other),
        }
    }

    /// Durable notification: tool/task/approval. Errors are logged WARN; the
    /// ledger still records the event so a future replay catches up.
    pub(super) fn send_durable(&self, frame: WsMessage, method: &str) -> Result<(), SendError> {
        match self.enqueue_durable_or_lifecycle(frame) {
            Ok(_) => Ok(()),
            Err(SendError::BackpressureDrop) => {
                self.metrics.dropped_count.fetch_add(1, Ordering::Relaxed);
                metrics::counter!("ws.send.drop.backpressure", "method" => method.to_string())
                    .increment(1);
                tracing::warn!(
                    target: "octos::ui_protocol::ws",
                    method,
                    reason = "backpressure",
                    "durable ws send dropped; emitting replay_lossy"
                );
                Err(SendError::BackpressureDrop)
            }
            Err(SendError::Closed) => {
                metrics::counter!("ws.send.drop.closed", "method" => method.to_string())
                    .increment(1);
                metrics::counter!("ws.send.error.durable", "method" => method.to_string())
                    .increment(1);
                tracing::warn!(
                    target: "octos::ui_protocol::ws",
                    method,
                    reason = "closed",
                    "durable ws send failed; client gone"
                );
                Err(SendError::Closed)
            }
            Err(SendError::FatalClosed) => {
                // #924 BLOCK 2: connection already latched failed by a
                // prior lifecycle send — no point counting another
                // dropped row.
                metrics::counter!("ws.send.drop.closed", "method" => method.to_string())
                    .increment(1);
                Err(SendError::FatalClosed)
            }
            Err(other) => Err(other),
        }
    }

    /// Ephemeral frame: `message/delta`. Drops are silent per spec § 9.
    pub(super) fn send_ephemeral(&self, frame: WsMessage, method: &str) -> Result<(), SendError> {
        match self.try_enqueue(frame) {
            Ok(_) => Ok(()),
            Err(SendError::BackpressureDrop) => {
                tracing::debug!(
                    target: "octos::ui_protocol::ws",
                    method,
                    "ephemeral ws send dropped under backpressure"
                );
                Err(SendError::BackpressureDrop)
            }
            Err(SendError::Closed) => {
                metrics::counter!("ws.send.drop.closed", "method" => method.to_string())
                    .increment(1);
                tracing::debug!(
                    target: "octos::ui_protocol::ws",
                    method,
                    "ephemeral ws send dropped; channel closed"
                );
                Err(SendError::Closed)
            }
            Err(SendError::FatalClosed) => {
                // #924 BLOCK 2: silently drop, consistent with the spec
                // § 9 "ephemeral frames may be dropped" rule. The
                // connection is already torn down by the read loop.
                Err(SendError::FatalClosed)
            }
            Err(other) => Err(other),
        }
    }

    /// #2065 — await-safe durable enqueue for the live-forwarder task. The
    /// sync stdio durable lane (`enqueue_durable_or_lifecycle`) fails closed
    /// on a full queue (R-04: a blocking `SyncSender::send` there parked
    /// executor workers and froze dispatch/cancellation); hopping the sync
    /// senders to `spawn_blocking` would trade that for a worse hazard,
    /// because an in-flight blocking closure survives the task's abort and
    /// can enqueue a stale frame AFTER the lane was retired. Here the stdio
    /// lane instead parks COOPERATIVELY: a non-blocking `try_send` probe with
    /// a bounded async sleep between probes. That keeps the stdio never-drop
    /// durable semantics on THIS lane (the frame waits for capacity), never
    /// occupies an executor worker, and is cancellable at every await with
    /// an ATOMIC enqueue: after abort+join there is no
    /// detached in-flight work that could still enqueue. The WS lane keeps
    /// its non-blocking `try_send`+`replay_lossy` semantics via
    /// [`Self::send_durable`], byte-identical to the sync callers.
    pub(super) async fn send_durable_offloaded(
        &self,
        frame: WsMessage,
        method: &str,
    ) -> Result<(), SendError> {
        if self.stdio_writer.is_none() {
            return self.send_durable(frame, method);
        }
        const CAPACITY_PROBE_WINDOW: std::time::Duration = std::time::Duration::from_millis(15);
        let mut frame = frame;
        loop {
            if self.failed.load(std::sync::atomic::Ordering::Acquire) {
                return Err(SendError::FatalClosed);
            }
            let writer = self
                .stdio_writer
                .as_ref()
                .expect("stdio_writer checked above");
            match writer.try_send(frame) {
                Ok(()) => return Ok(()),
                Err(std::sync::mpsc::TrySendError::Full(returned)) => {
                    frame = returned;
                    tokio::time::sleep(CAPACITY_PROBE_WINDOW).await;
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    // Mirror `send_durable`'s Closed accounting.
                    metrics::counter!("ws.send.drop.closed", "method" => method.to_string())
                        .increment(1);
                    metrics::counter!("ws.send.error.durable", "method" => method.to_string())
                        .increment(1);
                    tracing::warn!(
                        target: "octos::ui_protocol::ws",
                        method,
                        reason = "closed",
                        "durable ws send failed; client gone"
                    );
                    return Err(SendError::Closed);
                }
            }
        }
    }

    /// Async twin of [`Self::send_lifecycle`] (#2807): identical error
    /// semantics, but the stdio lane parks COOPERATIVELY (non-blocking
    /// probe then async sleep, mirroring [`Self::send_durable_offloaded`])
    /// where the sync lane fails closed on a full queue (R-04: its callers
    /// cannot await, and a blocking `SyncSender::send` there pinned an
    /// executor worker while the turn drain loop emits its terminal
    /// forward). The WS lane delegates to [`Self::send_lifecycle`]
    /// unchanged, keeping the #922.2 latched-failure mapping byte-identical
    /// to the sync callers.
    pub(super) async fn send_lifecycle_offloaded(&self, frame: WsMessage) -> Result<(), SendError> {
        if self.stdio_writer.is_none() {
            return self.send_lifecycle(frame);
        }
        if self.failed.load(std::sync::atomic::Ordering::Acquire) {
            // #2811 — mirror `send_lifecycle`'s FatalClosed arm (#924 BLOCK
            // 2): surface the lifecycle-shape error so the offloaded twin's
            // error semantics really are identical to the sync callers'.
            return Err(SendError::LifecycleFailure(
                "connection already latched as failed".into(),
            ));
        }
        let writer = self
            .stdio_writer
            .as_ref()
            .expect("stdio_writer checked above");
        let mut frame = frame;
        loop {
            // Mirror send_durable_offloaded: re-check the latch every probe
            // so a concurrently-failed connection stops spinning.
            if self.failed.load(std::sync::atomic::Ordering::Acquire) {
                return Err(SendError::LifecycleFailure(
                    "connection already latched as failed".into(),
                ));
            }
            match writer.try_send(frame) {
                Ok(()) => return Ok(()),
                Err(std::sync::mpsc::TrySendError::Full(returned)) => {
                    frame = returned;
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    // Mirror send_lifecycle's Closed arm for the stdio lane:
                    // a dead host latches the connection, exactly like the
                    // blocking send's error did.
                    metrics::counter!("ws.send.error.lifecycle").increment(1);
                    tracing::warn!(
                        target: "octos::ui_protocol::ws",
                        reason = "closed",
                        "lifecycle ws send failed; aborting connection"
                    );
                    self.mark_failed();
                    return Err(SendError::LifecycleFailure(
                        "writer channel closed for lifecycle frame".into(),
                    ));
                }
            }
        }
    }

    /// Dedicated writer-task loop: drains the channel into the actual sink.
    ///
    /// Exits on the first sink error (peer gone) or once all senders drop.
    /// We deliberately do not hold a lock across `sink.send().await` — the
    /// channel is the lock-free coordination point.
    pub(crate) async fn writer_loop(mut sink: WsSink, mut rx: mpsc::Receiver<WsMessage>) {
        let mut ping_interval = tokio::time::interval(ws_liveness_ping_interval());
        ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // First tick fires immediately; skip it so we don't ship a heartbeat
        // before any real frame.
        ping_interval.tick().await;
        loop {
            tokio::select! {
                maybe_msg = rx.recv() => {
                    match maybe_msg {
                        Some(msg) => {
                            let closing = matches!(&msg, WsMessage::Close(_));
                            if sink.send(msg).await.is_err() || closing {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                _ = ping_interval.tick() => {
                    // Send a JSON-RPC notification as the keepalive instead of
                    // a binary `Ping`. Codex review on the mini5 intermittent
                    // disconnect (2026-05-13): browsers auto-Pong control
                    // frames at the WebSocket layer — they never reach
                    // JS-land `onmessage`. The SPA bridge tracks its own
                    // 60 s idle timeout (`ui-protocol-bridge.ts:195`) that
                    // only refreshes on text frames observed by the JS
                    // handler. Binary Ping kept the TCP connection alive
                    // for proxies but left the bridge timer starving, so
                    // it tore the socket down after every minute of idle.
                    // A text-frame heartbeat ticks both meters at once.
                    //
                    // The binary Ping rides along anyway (#2447): it is the
                    // inbound evidence the read loop's liveness deadline
                    // needs, since a text heartbeat can never be answered by
                    // an idle client. It stays invisible to JS `onmessage`,
                    // so the bridge timer above still runs on the text frame.
                    if sink
                        .send(WsMessage::Ping(Vec::new().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    let payload =
                        "{\"jsonrpc\":\"2.0\",\"method\":\"server/heartbeat\",\"params\":{}}";
                    if sink
                        .send(WsMessage::Text(payload.into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
        // Best-effort close — ignore errors; peer may already be gone.
        let _ = sink.close().await;
    }
}

impl FrameSink for WsConnection {
    fn is_stdio(&self) -> bool {
        WsConnection::is_stdio(self)
    }

    fn mark_failed(&self) {
        WsConnection::mark_failed(self)
    }

    fn send_lifecycle_frame(&self, frame: WsMessage) -> Result<(), SendError> {
        WsConnection::send_lifecycle(self, frame)
    }
}

// `UiProtocolContractStores` + `contract_stores()` moved VERBATIM to the
// non-`api` `crate::contracts` (Phase 3 of goal-in-chat), so `octos chat
// --peers` shares the identical process-global pending-prompt registry. Used
// here through the `use` at the top of this file; no logic changed.

#[derive(Default)]
pub(crate) struct SessionWorkspaceStore {
    pub(super) entries:
        std::sync::Mutex<HashMap<(String, SessionKey), SessionSideEntry<SessionWorkspaceBinding>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionWorkspaceBinding {
    /// Effective workspace used by tools, panes, goals, and the UI.
    pub(super) root: PathBuf,
    /// Only a genuine Tier-1/Tier-2 cwd belongs here. `None` means `root` was
    /// the derived Tier-3 workspace and must not relocate transcript storage.
    pub(super) runtime_hint: Option<PathBuf>,
}

impl SessionWorkspaceStore {
    /// Publish the resolved tool/UI workspace while retaining whether it came
    /// from an explicit cwd. Keeping the provenance separate prevents a
    /// derived Tier-3 workspace from being fed back into SessionRuntimeCache as
    /// a Tier-1/Tier-2 hint on the next request.
    pub(super) fn set_resolved(
        &self,
        profile_id: &str,
        session_id: SessionKey,
        root: PathBuf,
        runtime_hint: Option<PathBuf>,
    ) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        session_side_insert(
            &mut entries,
            (profile_id.to_owned(), session_id),
            SessionWorkspaceBinding { root, runtime_hint },
        );
    }

    pub(super) fn get(&self, profile_id: &str, session_id: &SessionKey) -> Option<PathBuf> {
        self.snapshot(profile_id, session_id)
            .map(|binding| binding.root)
    }

    pub(super) fn remove(&self, profile_id: &str, session_id: &SessionKey) {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(profile_id.to_owned(), session_id.clone()));
    }

    /// Clone the complete binding under one mutex acquisition. Consumers that
    /// need both root and provenance must use this snapshot so a concurrent
    /// `session/open` cannot pair one binding's root with another's hint.
    pub(super) fn snapshot(
        &self,
        profile_id: &str,
        session_id: &SessionKey,
    ) -> Option<SessionWorkspaceBinding> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        session_side_get(&mut entries, &(profile_id.to_owned(), session_id.clone()))
    }

    pub(super) fn runtime_hint(
        &self,
        profile_id: &str,
        session_id: &SessionKey,
    ) -> Option<PathBuf> {
        self.snapshot(profile_id, session_id)
            .and_then(|binding| binding.runtime_hint)
    }

    /// Insert `root` under `session_id` ONLY when no entry exists yet, holding
    /// the lock across the check + insert. Returns whether this call inserted
    /// (`true`) or found an established entry it left untouched (`false`). PR 4b
    /// Fix 2: the fleet-keeper re-seed's never-overwrite guard was a separate
    /// `get()` then `set()` (two lock acquisitions) that a concurrent
    /// `session/open` `set` (the authoritative live-client cwd) could race
    /// between, letting a headless seed clobber the real workspace. `set_if_absent`
    /// collapses that to one atomic step so the seed can only ever fill a gap.
    pub(super) fn set_if_absent(
        &self,
        profile_id: &str,
        session_id: SessionKey,
        root: PathBuf,
        runtime_hint: Option<PathBuf>,
    ) -> bool {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (profile_id.to_owned(), session_id);
        if entries.contains_key(&key) {
            return false;
        }
        session_side_insert(
            &mut entries,
            key,
            SessionWorkspaceBinding { root, runtime_hint },
        );
        true
    }
}

/// PR 4b — re-seed the in-memory maps a HEADLESS fleet-keeper (no live client)
/// never got from a `session/open` after a serve restart, from ONE bounded,
/// validated, PAIRED [`FleetKeeperSeed`] per wire (codex round 2). The global
/// master-continuation drain runs this pre-pass BEFORE its two gates.
///
/// For each seed the workspace root AND the cwd scope come from the SAME pending
/// continuation ([`InProcessAgentOrchestrator::pending_fleet_keeper_seeds`] pairs
/// and validates them), so:
/// - `set_if_absent(wire, root, runtime_hint)` clears Gate A (workspace-known)
///   while restoring transcript-relocation provenance. Only an explicit
///   `workspace_has_runtime_hint=true` reconstructs a hint; derived and legacy
///   roots remain tool/UI workspaces without moving transcript storage. The
///   seed key is the `wire_key_from_goal_key` strip — byte-identical to the gate
///   probe (THE landmine); a mismatch would strand the keeper silently.
/// - `set_goal_scope_if_absent(wire, scope)` (only for a scoped key) clears Gate
///   D (`goal_target_is_dispatchable`, which for a cwd-scoped target requires
///   `goal_scopes[wire] == scope` — empty after a headless restart, so a scoped
///   keeper would otherwise be surfaced yet `continue`d SILENTLY).
///
/// Pairing them in the accessor is only half the fix: the APPLICATION must be
/// all-or-nothing too, or a wire whose workspace already exists but whose scope
/// is absent gets a MIXED pair (codex round 3). Concrete, no race needed: a live
/// UNscoped session leaves `session_workspaces[wire] = /live` with `goal_scopes`
/// absent; a scoped seed `(wire, A, /A)` would `set_if_absent` the workspace
/// (no-op, `/live` present) yet `set_goal_scope_if_absent` scope A — Gate A then
/// passes on `/live` and Gate D on A, so the keeper runs in `/live`, not `/A`.
///
/// So gate the WHOLE seed on the wire having no workspace, and on the seed
/// agreeing with whatever scope the wire already has (never a half/mixed pair):
/// - Scoped (`scope = Some`): seed only when the workspace is absent AND the
///   goal scope is absent or EQUAL to the seed's.
///   - A workspace already present (a live session, or a prior seed) skips both
///     — never inject a scope into a wire whose workspace belongs to someone
///     else.
///   - A DIFFERENT scope present skips both: the wire's active folder is another
///     one, this keeper is not dispatchable there (Gate D), and its root must
///     not become that folder's workspace.
///   - An EQUAL scope with no workspace is what a serve restart leaves: scopes
///     are restored from `goal-scopes.json` at boot (#1973), workspaces only by
///     a `session/open`. The scope is the hash of the folder, so the seed's root
///     is that scope's folder. Requiring the scope to be ABSENT here stranded
///     every restarted scoped keeper until a client reopened its session.
///
///   `wire` is the `wire_key_from_goal_key` strip so the workspace key is
///   byte-identical to the drain gate probe.
/// - Plain (`scope = None`): only a workspace to seed (Gate D is always true for
///   an unscoped target); fill the workspace gap.
///
/// Both stores stay atomically never-overwrite via `set_if_absent`, so a live
/// entry is authoritative and the seed only ever fills a genuine GAP. The
/// accessor already did the `is_dir` validation, dedupe, and cap.
///
/// v1 residual (bounded, documented — deliberately NOT hardened): the two maps
/// have independent locks, so a concurrent `session/open` that publishes its
/// scope before its workspace (see `session/open`) could, in a sub-tick
/// interleave between this gate's check and its set, still leave a one-turn
/// mismatch on that precise keeper wire. It is bounded to one turn, needs a
/// concurrent open on the exact wire, and the module is dormant until PR 5 (which
/// sets the controller key server-side). A fully cross-map-atomic establish is a
/// follow-up.
pub(super) fn reseed_fleet_keeper_candidates(
    workspaces: &SessionWorkspaceStore,
    orchestrator: &InProcessAgentOrchestrator,
    seeds: Vec<FleetKeeperSeed>,
) {
    for seed in seeds {
        let profile_id = workspace_profile_scope(None, &seed.wire);
        match seed.scope {
            Some(scope) => {
                // Seed only a wire with no workspace, and only a pair that
                // agrees with the scope the wire already has — never a mixed
                // pair.
                let registered = orchestrator.goal_scope(&seed.wire);
                if workspaces.get(&profile_id, &seed.wire).is_none()
                    && registered.is_none_or(|registered| registered == scope)
                {
                    let root = PathBuf::from(&seed.root);
                    let runtime_hint =
                        (seed.workspace_has_runtime_hint == Some(true)).then(|| root.clone());
                    workspaces.set_if_absent(&profile_id, seed.wire.clone(), root, runtime_hint);
                    orchestrator.set_goal_scope_if_absent(&seed.wire, &scope);
                }
            }
            None => {
                let root = PathBuf::from(&seed.root);
                let runtime_hint =
                    (seed.workspace_has_runtime_hint == Some(true)).then(|| root.clone());
                workspaces.set_if_absent(&profile_id, seed.wire, root, runtime_hint);
            }
        }
    }
}

/// Resolve the profile component of an in-memory session-workspace key.
///
/// Authenticated SPA sessions deliberately use raw `web-*` ids, so the
/// `SessionKey` alone is not an isolation boundary. Every workspace lookup
/// therefore uses the profile already resolved by the protocol entrypoint.
pub(super) fn workspace_profile_scope(profile_id: Option<&str>, session_id: &SessionKey) -> String {
    profile_id
        .or_else(|| session_id.profile_id())
        .unwrap_or(MAIN_PROFILE_ID)
        .to_owned()
}

// Durable profile-scoped permission storage lives in runtime::session_permissions.
/// Session permission state honoring the serve-level dangerous default
/// (`--danger-full-access`, octos' analogue of Claude Code's
/// `--dangerously-skip-permissions`): a session with NO explicit
/// `/permissions` selection falls back to the full-access profile —
/// sandbox off, network allowed, approvals never — instead of the gated
/// workspace-write default. The flag is solo-gated at serve startup (the
/// same keystone that gates selecting the profile from the menu), and an
/// explicit per-session choice always wins.
pub(super) fn session_permission_error_to_rpc(error: SessionPermissionError) -> RpcError {
    if error.kind == "session_permission_invalid" {
        RpcError::invalid_params("stored session permission is invalid").with_data(json!({
            "kind": error.kind,
            "detail": error.detail,
        }))
    } else {
        runtime_unavailable_error(format!(
            "stored session permission is unavailable: {}",
            error.detail
        ))
        .with_data(json!({"kind": error.kind}))
    }
}

pub(super) fn effective_session_permission_state(
    state: &AppState,
    session_id: &SessionKey,
    authorized_profile_id: Option<&str>,
) -> Result<StoredSessionPermissionProfile, RpcError> {
    if let Some(stored) =
        session_permission_profiles().get_state_explicit(session_id, authorized_profile_id)
    {
        return stored.map_err(session_permission_error_to_rpc);
    }
    // UPCR-2026-R1EFC56A3: a chat is read-only with no network unless it was
    // explicitly set otherwise, and its record survives a restart.
    if is_chat_session(state, session_id) {
        return Ok(StoredSessionPermissionProfile::chat_default());
    }
    // The dangerous default is granted ONLY where an EXPLICIT Full Access
    // selection would also be allowed (codex P1/P2 on #1639): Local
    // deployment mode (`effective_permissions_for_session` rejects
    // DangerFullAccess for Tenant/Cloud — an unscoped default there would
    // fail every unselected session/open) AND a session key that does not
    // encode a non-solo tenant/cloud scope (the same defence-in-depth gate
    // `permission_selection_allowed` applies, so a tenant-scoped session
    // can't be handed host access via the fallback). A session that fails
    // either check falls through to the gated workspace-write default.
    if state.dangerous_default_permissions
        && state.deployment_mode == crate::config::DeploymentMode::Local
        && !session_id_encodes_non_solo_scope(session_id)
    {
        return Ok(StoredSessionPermissionProfile {
            selection: octos_ui_protocol::ui_protocol::PermissionProfileSelection {
                mode: octos_ui_protocol::ui_protocol::PermissionProfileMode::DangerFullAccess,
                network: octos_ui_protocol::ui_protocol::PermissionNetworkPolicy::Allow,
            },
            approval_policy: Some(octos_agent::ApprovalPolicy::Never),
        });
    }
    // Network-on default: a fresh Local session with no explicit selection gets
    // Workspace-Write with network ALLOWED (filesystem still sandboxed, approvals
    // unchanged) so `npm install` / git / fetch work out of the box — the macOS
    // SBPL otherwise emits `(deny network*)` and silently breaks the most common
    // dev workflow. Scoped exactly like the dangerous default (Local deployment +
    // a session key that doesn't encode a tenant/cloud scope) so cloud/tenant
    // stays network-denied. Opt OUT with `--no-network` (`OCTOS_NO_NETWORK=1`).
    // An explicit `/permissions` choice still overrides this.
    if !state.default_network_denied
        && state.deployment_mode == crate::config::DeploymentMode::Local
        && !session_id_encodes_non_solo_scope(session_id)
    {
        return Ok(StoredSessionPermissionProfile {
            selection: octos_ui_protocol::ui_protocol::PermissionProfileSelection {
                mode: octos_ui_protocol::ui_protocol::PermissionProfileMode::WorkspaceWrite,
                network: octos_ui_protocol::ui_protocol::PermissionNetworkPolicy::Allow,
            },
            approval_policy: None,
        });
    }
    Ok(StoredSessionPermissionProfile::default())
}

#[derive(Default)]
pub(crate) struct SessionContextStatusStore {
    pub(super) statuses: std::sync::Mutex<HashMap<SessionKey, SessionSideEntry<Value>>>,
}

impl SessionContextStatusStore {
    pub(super) fn set(&self, session_id: SessionKey, status: Value) {
        let mut statuses = self
            .statuses
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        session_side_insert(&mut statuses, session_id, status);
    }

    pub(super) fn get(&self, session_id: &SessionKey) -> Option<Value> {
        let mut statuses = self
            .statuses
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        session_side_get(&mut statuses, session_id)
    }

    pub(super) fn remove(&self, session_id: &SessionKey) {
        self.statuses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(session_id);
    }
}

/// Per-turn lifecycle state tracked by the registry under a single `Mutex`
/// guard. Together with the `interrupt_tx` signalling channel, this is the
/// boundary that makes interrupt-vs-natural-completion atomic and ensures
/// exactly one terminal event reaches the wire.
///
/// State transitions:
/// ```text
///        (turn/start)
///             |
///             v
///   +------- Active -------+
///   |          |           |
///   |   (handler           |   (task observes
///   |    interrupts)       |    natural finish)
///   |          v           |          v
///   |    Interrupting      |   Terminal(Completed)
///   |          |           |          /
///   |    (task acks)       |   Terminal(Errored)
///   |          v           v
///   +--> Terminal(Interrupted) <------+
/// ```
/// All terminal-event emission sites must lock the state, observe `Active` or
/// `Interrupting`, and atomically transition to `Terminal(_)` before sending.
/// Any path that sees a `Terminal(_)` state is a no-op (lost the race).
/// What caused a turn to be interrupted.
///
/// The turn runtime reports this to the client on `turn/error`, so it has to
/// name the ACTUAL cause. `peer_close` deliberately aborts the closed peer's
/// in-flight turn over the same `interrupt_tx` path `turn/interrupt` uses
/// (see `interrupt_closed_peer_turn`), and the message was hardcoded to
/// "interrupted by client" — so a peer whose review was aborted mid-flight
/// reported an interrupt from a client that had sent nothing, pointing an
/// investigator at the wrong subsystem. Observed live: a peer three tool calls
/// into a 550-line review, closed by its master, blamed the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InterruptOrigin {
    /// `turn/interrupt` from the connected client.
    Client,
    /// The work-secret grant for this session no longer validates.
    IngressRevoked,
    /// `peer_close` retired the peer while this turn was still running.
    PeerClose,
    /// UPCR-2026-034 `peer/context/close` released the request context.
    ContextClose,
    /// UPCR-2026-034 `peer/purge` erased the peer (#2604).
    PeerPurge,
    /// The connection-bound turn's transport closed (`abort_connection_turns`)
    /// — including a work-secret revocation reaching the turn through its
    /// socket close (T-0241).
    ConnectionClosed,
}

impl InterruptOrigin {
    /// The `turn/error` message for this origin.
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::Client => "turn interrupted by client",
            Self::IngressRevoked => "automatic turn interrupted: session ingress grant revoked",
            Self::PeerClose => {
                "turn interrupted by peer_close — the peer was retired while this \
                 turn was still running, so its in-flight work was discarded"
            }
            Self::ContextClose => {
                "turn interrupted by peer/context/close — the request context was \
                 released, so its in-flight work was discarded"
            }
            Self::PeerPurge => {
                "turn interrupted by peer/purge — the app's agent was erased, so its \
                 in-flight work was discarded"
            }
            Self::ConnectionClosed => "turn interrupted: the connection it was bound to closed",
        }
    }
}

#[derive(Debug)]
pub(super) enum TurnState {
    /// Turn is running normally; eligible for interrupt.
    Active,
    /// Handler captured an interrupt request and is waiting for the task to
    /// emit the terminal event and signal `ack`. `origin` records WHO asked, so
    /// the terminal event can name the real cause.
    Interrupting {
        ack: oneshot::Sender<()>,
        origin: InterruptOrigin,
    },
    /// Terminal state — exactly one terminal event has been emitted.
    Terminal(TerminalReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalReason {
    Completed,
    Errored,
    Interrupted,
}

impl TerminalReason {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            TerminalReason::Completed => "completed",
            TerminalReason::Errored => "errored",
            TerminalReason::Interrupted => "interrupted",
        }
    }
}

/// Retained by the registry so connection cleanup can finish durability even
/// after aborting the outer turn task. Joining the agent first prevents its
/// normal persist loop from racing a fallback append.
pub(super) struct DispatchedTurnPrompt {
    pub(super) server_runtime: Arc<ServerRuntime>,
    pub(super) text: String,
    /// UPCR-2026-RF506E103: set when the prompt is a recorded workspace peer
    /// message, so a recovered row stays attributed.
    pub(super) attribution: Option<postturn_context_batch::PromptAttribution>,
    pub(super) sessions: Arc<TokioMutex<octos_bus::SessionManager>>,
    pub(super) thread_id: String,
    pub(super) data_dir: std::path::PathBuf,
    pub(super) context: Arc<StdMutex<ContextManager>>,
    pub(super) agent_abort: AbortHandle,
    pub(super) agent_finished: futures::future::Shared<futures::future::BoxFuture<'static, ()>>,
}

impl DispatchedTurnPrompt {
    pub(super) async fn abort_and_wait(&self, outer_abort: Option<&AbortHandle>) {
        // Canonical appends use spawn_blocking: aborting their async owner
        // mid-append would release the session lock before the disk write
        // finishes. Let any current commit finish before cancelling either
        // task, and prevent the agent from starting another commit meanwhile.
        let sessions = self.sessions.lock().await;
        if let Some(outer_abort) = outer_abort {
            outer_abort.abort();
        }
        self.agent_abort.abort();
        self.agent_finished.clone().await;
        drop(sessions);
    }

    pub(super) async fn persist(&self, session: &SessionKey) {
        self.agent_finished.clone().await;
        postturn_context_batch::persist_interrupted_turn_prompt(
            &self.server_runtime,
            &self.sessions,
            session,
            &self.thread_id,
            &self.text,
            self.attribution.as_ref(),
            &self.data_dir,
            &self.context,
        )
        .await;
    }
}

#[derive(Clone)]
pub(crate) struct ActiveTurn {
    pub(super) turn_id: TurnId,
    /// Resolved profile the turn was admitted under (canonical: absent maps
    /// to `MAIN_PROFILE_ID`). `session/btw` verifies it before injecting the
    /// turn's live draft into an aside — the registry is process-global and
    /// keyed by bare `SessionKey`, so two profiles' same-named sessions would
    /// otherwise cross-read each other's stream.
    pub(super) profile_id: String,
    /// Per-turn state guard; held by both the registry entry and by the turn
    /// task so interrupt + natural-completion races serialize on a single lock.
    pub(super) state: Arc<TokioMutex<TurnState>>,
    /// Single-shot wake-up so the turn loop can return from `progress_rx.recv`
    /// promptly when an interrupt arrives. `None` once consumed.
    pub(super) interrupt_tx: Arc<TokioMutex<Option<mpsc::Sender<()>>>>,
    /// Per-turn pending-input buffer for `turn/steer` (codex
    /// `TurnState.pending_input` parity). `Some` for regular standalone
    /// turns — `turn/steer` pushes into it under the registry lock and the
    /// agent loop drains at the next iteration boundary. `None` for
    /// non-steerable turns (code review, M9 protocol fixtures), mirroring
    /// codex's `ActiveTurnNotSteerable` for review/compact turn kinds.
    pub(super) steer: Option<octos_agent::SharedSteerBuffer>,
    pub(super) abort: AbortHandle,
    pub(super) dispatched_prompt: Option<Arc<DispatchedTurnPrompt>>,
    /// UPCR-2026-R4946304A (T-0241): per-turn cancellation token. Fired by
    /// every abort path (turn/interrupt capture, connection close/revocation
    /// cleanup) BEFORE the agent task is aborted, so in-flight tool workers
    /// terminate their subprocesses and record honest cancelled results
    /// instead of running to their own timeout after the client was told
    /// the turn stopped.
    pub(super) turn_cancel: tokio_util::sync::CancellationToken,
    /// The connection whose request started the turn (`turn/start`,
    /// `review/start`); `None` for server-initiated turns (continuations).
    /// `octos serve --host-managed` lets an external connection steer,
    /// interrupt and answer only turns it owns (UPCR-2026-036): turn ids are
    /// client-chosen, so a bare id proves nothing.
    pub(super) owner: Option<ConnectionId>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ConnectionUiFeatures {
    pub(super) notification_access: bool,
    pub(super) typed_approvals: bool,
    pub(super) pane_snapshots: bool,
    pub(super) session_workspace_cwd: bool,
    pub(super) session_sandbox: bool,
    pub(super) harness_task_control: bool,
    pub(super) harness_task_artifacts: bool,
    /// UPCR-2026-009 `state.session_hydrate.v1` negotiated.
    pub(super) session_hydrate: bool,
    /// UPCR-2026-010 `state.thread_graph.v1` negotiated.
    pub(super) thread_graph: bool,
    /// UPCR-2026-011 `state.turn_state_get.v1` negotiated.
    pub(super) turn_state_get: bool,
    /// M10 Phase 1 `event.spawn_complete.v1` negotiated. Retained solely for
    /// historic durable-record compatibility; new background completions use
    /// unconditional canonical v2 child envelopes.
    pub(super) spawn_complete: bool,
    /// UPCR-2026-014 M9-α-9 `event.file_attached.v1` negotiated. When
    /// set, the connection receives one `file/attached` envelope per
    /// artefact delivered by a `spawn_only` background tool — a
    /// dedicated wire signal that runs alongside the canonical v2 child
    /// payload's media.
    /// Defensive against the slides soak (2026-05-24) failure mode
    /// where the richer envelopes' placement logic dropped PPTX
    /// deliveries on the SPA's chat thread.
    pub(super) file_attached: bool,
    /// `event.voice_audio.v1` negotiated. When set, the voice turn streams
    /// reply audio as `voice/audio_chunk` notifications (base64 frames) for
    /// progressive MSE playback; otherwise it falls back to whole-file
    /// `file/attached` audio.
    pub(super) voice_audio: bool,
    /// Two-phase ASR admission. Strictly opt-in so older clients keep using
    /// the legacy `turn/start` voice path unchanged.
    pub(super) voice_asr_admission_v1: bool,
    /// `plan.todos.v1` negotiated. When set, the server streams the
    /// `update_plan` tool's checklist as `plan/updated` notifications and
    /// replays the latest snapshot on `session/open`. Otherwise the plan rides
    /// out only on the legacy `tool/completed` `structured_metadata` path.
    pub(super) plan_todos: bool,
    /// #2019 `event.background_activity.v1`: the HUMAN sink over background
    /// events that today only wake the model (monitor event lines, claimed
    /// fleet outbox events). Not negotiated → the connection never receives
    /// `background/activity`, so a client that cannot render it never sees an
    /// "unknown notification" (the ui-protocol v2 migration trap).
    pub(super) background_activity: bool,
    /// Stage 1 `projection.envelope.v2` negotiated. This is deliberately
    /// independent from the v1 flag and defaults to false on every transport.
    /// When set, the connection receives the cursor-stamped v2 projection
    /// wire shape and neither legacy nor v1 projection frames.
    pub(super) projection_envelope_v2: bool,
    /// M12 Phase D-1 `auxiliary.rest_to_ws.v1` negotiated. Unlocks the
    /// thirteen auxiliary JSON-RPC methods (`session/list`,
    /// `session/snapshot`, `session/messages_page`, `session/status.get`,
    /// `session/files.list`, `session/tasks.list`,
    /// `session/workspace.get`, `session/title.set`, `session/delete`,
    /// `system/status.get`, `content/list`, `content/delete`,
    /// `content/bulk_delete`) on the existing WS connection.
    /// Capability-gated per ADR
    /// `docs/adr/m12-phase-d-auxiliary-rest-to-ws.md`. REST endpoints
    /// remain available for clients that do not negotiate this feature.
    /// **Strict opt-in (codex review):** the gate fires for these methods
    /// regardless of whether `header_present` is true, so a client that
    /// sends no feature header at all still receives
    /// `method_not_supported` and falls back to REST. This is what makes
    /// Phase D-1 truly additive — pre-existing clients cannot trip into
    /// the new methods without explicit negotiation.
    pub(super) auxiliary_rest_to_ws_v1: bool,
    pub(super) memory_session_scope_v1: bool,
    /// UPCR-2026-021 M15 autonomy capability root. Optional agent, goal,
    /// and loop groups are honoured only when this base capability is
    /// negotiated too.
    pub(super) coding_autonomy_v1: bool,
    /// UPCR-2026-021 M15 agent lifecycle inspection/control group.
    pub(super) coding_agent_control_v1: bool,
    /// UPCR-2026-021 M15 persisted goal runtime group.
    pub(super) coding_goal_runtime_v1: bool,
    /// UPCR-2026-021 M15 recurring loop runtime group.
    pub(super) coding_loop_runtime_v1: bool,
    /// #1977 zero-token monitor runtime group.
    pub(super) coding_monitor_runtime_v1: bool,
    /// UPCR-2026-019 typed backend-owned product review workflow.
    pub(super) review_start_v1: bool,
    /// M16 backend-owned context generation/checkpoint/compaction lifecycle.
    pub(super) context_lifecycle_v1: bool,
    /// UPCR-2026-029 additive semantic-context/provider-cache diagnostics.
    /// Meaningful only alongside the parent context lifecycle capability.
    pub(super) context_semantic_cache_v1: bool,
    /// `context.state.v1`: push `context/state_reported` with the live token
    /// estimate as a turn's prompt grows. Meaningful only alongside the
    /// parent context lifecycle capability; strictly opt-in because it adds
    /// a notification kind older clients cannot decode.
    pub(super) context_state_v1: bool,
    /// UPCR-2026-023 `user_question.v1` negotiated. When set, the connection's
    /// turn task installs a [`SessionUserQuestionRequester`] so the agent's
    /// `ask_user_question` tool blocks on `user_question/respond`. When unset,
    /// the requester is not installed and the tool degrades to its
    /// structured-metadata fallback.
    pub(super) user_question_v1: bool,
    /// Generic UI-callable skill action discovery and invocation.
    pub(super) skill_actions_v1: bool,
    /// Persisted background skill action jobs and their update events.
    pub(super) skill_action_jobs_v1: bool,
    /// UPCR-2026-R48CB467B `profile.skills.reviewed_install.v1` negotiated.
    /// Strictly opt-in (unlike the legacy header-absent allowances): the
    /// reviewed-install method did not exist before this feature, so no
    /// legacy client can be relying on header-absent access.
    pub(super) skill_reviewed_install_v1: bool,
    /// task-return-unconsumed-steer-inputs: client asked for the
    /// dropped-before-terminal steer settlement guarantee.
    pub(super) turn_steer_dropped_v1: bool,
    /// Opt-in active-turn-only steer precondition.
    pub(super) turn_steer_active_only_v1: bool,
    /// Explicit acknowledgement of complete-live-history append retries.
    pub(super) session_append_full_history_retry_v1: bool,
    /// UPCR-2026-053: client asked whether `participant` is persisted.
    pub(super) session_append_participant_v1: bool,
    /// UPCR-2026-RF506E103: client renders the record of a delivered
    /// workspace peer message. Strictly opt-in on every transport: without
    /// it the connection gets neither `peer/team/message_received` nor the
    /// hydrated row.
    pub(super) peer_team_message_record_v1: bool,
    /// UPCR-2026-R6982BEFC: durable Chat / Code `work_mode` on sessions.
    pub(super) session_work_mode_v1: bool,
    /// UPCR-2026-R1EFC56A3: `session/chat/create` and chat listings.
    pub(super) session_chat_workspace_v1: bool,
    pub(super) session_turn_commit_v1: bool,
    /// UPCR-2026-057: bounded read-only chunks from a session workspace.
    pub(super) session_files_read_v1: bool,
    pub(super) delivered_text_edit: bool,
    pub(super) delivered_html: bool,
    /// UPCR-2026-067: actual backend/image/tool facts from one session runtime.
    pub(super) session_execution_environment_v1: bool,
    /// UPCR-2026-060: durable Workspace and opaque SessionRef catalog flows.
    pub(super) workspace_session_refs_v1: bool,
    /// UPCR-2026-R9631FCFB: bounded authenticated catalog bootstrap.
    pub(super) catalog_bootstrap_v1: bool,
    /// UPCR-2026-062: profile-scoped MCP connector management.
    pub(super) mcp_connector_manage_v1: bool,
    pub(super) chat_connector_consent: bool,
    /// UPCR-2026-062: OAuth authorization for MCP connectors.
    pub(super) mcp_oauth_v1: bool,
    /// `true` when the client sent at least one feature token via the
    /// `X-Octos-Ui-Features` header or the `ui_feature` / `ui_features`
    /// query parameter (UPCR-2026-007). Distinguishes "no header at all"
    /// (where the server falls back to advertising the full first-slice in
    /// `SessionOpened.capabilities`) from "header sent with all-unknown
    /// tokens" (where the negotiated `supported_features` is empty).
    pub(super) header_present: bool,
    /// True for `octos serve --stdio`. Stdio shares AppUI where possible,
    /// but WebSocket-routed methods must be removed from advertised
    /// capabilities and rejected with typed transport reasons if called.
    pub(super) stdio_transport: bool,
}

impl ConnectionUiFeatures {
    pub(super) fn from_headers_and_query(headers: &HeaderMap, query: Option<&str>) -> Self {
        Self {
            typed_approvals: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_APPROVAL_TYPED_V1),
            pane_snapshots: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_PANE_SNAPSHOTS_V1),
            session_workspace_cwd: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_SESSION_WORKSPACE_CWD_V1,
            ),
            session_sandbox: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_SESSION_SANDBOX_V1),
            harness_task_control: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_HARNESS_TASK_CONTROL_V1,
            ),
            harness_task_artifacts: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_HARNESS_TASK_ARTIFACTS_V1,
            ),
            session_hydrate: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_SESSION_HYDRATE_V1),
            thread_graph: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_THREAD_GRAPH_V1),
            turn_state_get: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_TURN_STATE_GET_V1),
            spawn_complete: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_SPAWN_COMPLETE_V1),
            file_attached: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_FILE_ATTACHED_V1),
            voice_audio: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_VOICE_AUDIO_V1),
            voice_asr_admission_v1: has_ui_feature(
                headers,
                query,
                APPUI_FEATURE_VOICE_ASR_ADMISSION_V1,
            ),
            plan_todos: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_PLAN_TODOS_V1),
            background_activity: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_BACKGROUND_ACTIVITY_V1,
            ),
            projection_envelope_v2: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2,
            ),
            memory_session_scope_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_MEMORY_SESSION_SCOPE_V1,
            ),
            auxiliary_rest_to_ws_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_AUXILIARY_REST_TO_WS_V1,
            ),
            coding_autonomy_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_CODING_AUTONOMY_V1,
            ),
            coding_agent_control_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_CODING_AGENT_CONTROL_V1,
            ),
            coding_goal_runtime_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_CODING_GOAL_RUNTIME_V1,
            ),
            coding_loop_runtime_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_CODING_LOOP_RUNTIME_V1,
            ),
            coding_monitor_runtime_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_CODING_MONITOR_RUNTIME_V1,
            ),
            review_start_v1: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_REVIEW_START_V1),
            context_lifecycle_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_CONTEXT_LIFECYCLE_V1,
            ),
            context_semantic_cache_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_CONTEXT_SEMANTIC_CACHE_V1,
            ),
            context_state_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_CONTEXT_STATE_V1,
            ),
            user_question_v1: has_ui_feature(headers, query, UI_PROTOCOL_FEATURE_USER_QUESTION_V1),
            skill_actions_v1: has_ui_feature(headers, query, APPUI_FEATURE_SKILL_ACTIONS_V1),
            skill_action_jobs_v1: has_ui_feature(
                headers,
                query,
                APPUI_FEATURE_SKILL_ACTION_JOBS_V1,
            ),
            skill_reviewed_install_v1: has_ui_feature(
                headers,
                query,
                APPUI_FEATURE_PROFILE_SKILLS_REVIEWED_INSTALL_V1,
            ),
            turn_steer_dropped_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_TURN_STEER_DROPPED_V1,
            ),
            turn_steer_active_only_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_TURN_STEER_ACTIVE_ONLY_V1,
            ),
            session_append_full_history_retry_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_APPEND_FULL_HISTORY_RETRY_V1,
            ),
            session_append_participant_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_APPEND_PARTICIPANT_V1,
            ),
            peer_team_message_record_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_PEER_TEAM_MESSAGE_RECORD_V1,
            ),
            session_work_mode_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_WORK_MODE_V1,
            ),
            session_chat_workspace_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_CHAT_WORKSPACE_V1,
            ),
            delivered_text_edit: has_ui_feature(headers, query, EDIT_FEATURE),
            delivered_html: has_ui_feature(headers, query, HTML_FEATURE),
            session_turn_commit_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_TURN_COMMIT_V1,
            ),
            session_files_read_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_FILES_READ_V1,
            ),
            session_execution_environment_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_EXECUTION_ENVIRONMENT_V1,
            ),
            workspace_session_refs_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_WORKSPACE_SESSION_REFS_V1,
            ),
            catalog_bootstrap_v1: has_ui_feature(
                headers,
                query,
                UI_PROTOCOL_FEATURE_CATALOG_BOOTSTRAP_V1,
            ),
            chat_connector_consent: has_ui_feature(headers, query, chat_connector::FEATURE),
            mcp_connector_manage_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_MCP_CONNECTOR_MANAGE_V1,
            ),
            mcp_oauth_v1: has_ui_feature(
                headers,
                query,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_MCP_OAUTH_V1,
            ),
            notification_access: false,
            header_present: has_any_ui_feature_token(headers, query),
            stdio_transport: false,
        }
    }

    pub(super) fn stdio_defaults() -> Self {
        Self {
            typed_approvals: true,
            pane_snapshots: true,
            session_workspace_cwd: true,
            session_sandbox: true,
            harness_task_control: true,
            harness_task_artifacts: true,
            session_hydrate: true,
            thread_graph: true,
            turn_state_get: true,
            spawn_complete: true,
            file_attached: true,
            voice_audio: true,
            voice_asr_admission_v1: true,
            plan_todos: true,
            background_activity: true,
            projection_envelope_v2: false,
            auxiliary_rest_to_ws_v1: true,
            memory_session_scope_v1: true,
            coding_autonomy_v1: true,
            coding_agent_control_v1: true,
            coding_goal_runtime_v1: true,
            coding_loop_runtime_v1: true,
            coding_monitor_runtime_v1: true,
            review_start_v1: true,
            context_lifecycle_v1: true,
            // Cache diagnostics are strictly opt-in. Stdio sends a server
            // capability slice before `client_hello`, so enabling this by
            // default would advertise fields the client never negotiated.
            context_semantic_cache_v1: false,
            // Same rule: a client that never sent `client_hello` features
            // cannot be assumed to decode `context/state_reported`.
            context_state_v1: false,
            user_question_v1: true,
            skill_actions_v1: true,
            skill_action_jobs_v1: true,
            skill_reviewed_install_v1: true,
            turn_steer_dropped_v1: true,
            turn_steer_active_only_v1: false,
            session_append_full_history_retry_v1: false,
            session_append_participant_v1: false,
            // A client that never negotiated cannot be assumed to render the
            // record, so stdio defaults keep it off like every other opt-in.
            peer_team_message_record_v1: false,
            // Adds `work_mode` to replies; a stdio client must ask for it.
            session_work_mode_v1: false,
            session_chat_workspace_v1: false,
            delivered_text_edit: false,
            delivered_html: false,
            session_turn_commit_v1: false,
            session_files_read_v1: true,
            session_execution_environment_v1: true,
            // The negotiated session/list result shape is opt-in; legacy stdio
            // clients without a feature list must keep the legacy listing.
            workspace_session_refs_v1: false,
            catalog_bootstrap_v1: false,
            chat_connector_consent: false,
            mcp_connector_manage_v1: true,
            mcp_oauth_v1: true,
            notification_access: false,
            header_present: true,
            stdio_transport: true,
        }
    }

    pub(super) fn from_requested_feature_tokens<I, S>(features: I, stdio_transport: bool) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let requested: HashSet<String> = features
            .into_iter()
            .map(|feature| feature.as_ref().trim().to_owned())
            .filter(|feature| !feature.is_empty())
            .collect();
        let has = |feature: &str| requested.contains(feature);
        Self {
            typed_approvals: has(UI_PROTOCOL_FEATURE_APPROVAL_TYPED_V1),
            pane_snapshots: has(UI_PROTOCOL_FEATURE_PANE_SNAPSHOTS_V1),
            session_workspace_cwd: has(UI_PROTOCOL_FEATURE_SESSION_WORKSPACE_CWD_V1),
            session_sandbox: has(UI_PROTOCOL_FEATURE_SESSION_SANDBOX_V1),
            harness_task_control: has(UI_PROTOCOL_FEATURE_HARNESS_TASK_CONTROL_V1),
            harness_task_artifacts: has(UI_PROTOCOL_FEATURE_HARNESS_TASK_ARTIFACTS_V1),
            session_hydrate: has(UI_PROTOCOL_FEATURE_SESSION_HYDRATE_V1),
            thread_graph: has(UI_PROTOCOL_FEATURE_THREAD_GRAPH_V1),
            turn_state_get: has(UI_PROTOCOL_FEATURE_TURN_STATE_GET_V1),
            spawn_complete: has(UI_PROTOCOL_FEATURE_SPAWN_COMPLETE_V1),
            file_attached: has(UI_PROTOCOL_FEATURE_FILE_ATTACHED_V1),
            voice_audio: has(UI_PROTOCOL_FEATURE_VOICE_AUDIO_V1),
            voice_asr_admission_v1: has(APPUI_FEATURE_VOICE_ASR_ADMISSION_V1),
            plan_todos: has(UI_PROTOCOL_FEATURE_PLAN_TODOS_V1),
            background_activity: has(UI_PROTOCOL_FEATURE_BACKGROUND_ACTIVITY_V1),
            projection_envelope_v2: has(UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2),
            auxiliary_rest_to_ws_v1: has(UI_PROTOCOL_FEATURE_AUXILIARY_REST_TO_WS_V1),
            memory_session_scope_v1: has(UI_PROTOCOL_FEATURE_MEMORY_SESSION_SCOPE_V1),
            coding_autonomy_v1: has(UI_PROTOCOL_FEATURE_CODING_AUTONOMY_V1),
            coding_agent_control_v1: has(UI_PROTOCOL_FEATURE_CODING_AGENT_CONTROL_V1),
            coding_goal_runtime_v1: has(UI_PROTOCOL_FEATURE_CODING_GOAL_RUNTIME_V1),
            coding_loop_runtime_v1: has(UI_PROTOCOL_FEATURE_CODING_LOOP_RUNTIME_V1),
            coding_monitor_runtime_v1: has(UI_PROTOCOL_FEATURE_CODING_MONITOR_RUNTIME_V1),
            review_start_v1: has(UI_PROTOCOL_FEATURE_REVIEW_START_V1),
            context_lifecycle_v1: has(UI_PROTOCOL_FEATURE_CONTEXT_LIFECYCLE_V1),
            context_semantic_cache_v1: has(UI_PROTOCOL_FEATURE_CONTEXT_SEMANTIC_CACHE_V1),
            context_state_v1: has(octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_CONTEXT_STATE_V1),
            user_question_v1: has(UI_PROTOCOL_FEATURE_USER_QUESTION_V1),
            skill_actions_v1: has(APPUI_FEATURE_SKILL_ACTIONS_V1),
            skill_action_jobs_v1: has(APPUI_FEATURE_SKILL_ACTION_JOBS_V1),
            skill_reviewed_install_v1: has(APPUI_FEATURE_PROFILE_SKILLS_REVIEWED_INSTALL_V1),
            turn_steer_dropped_v1: has(UI_PROTOCOL_FEATURE_TURN_STEER_DROPPED_V1),
            turn_steer_active_only_v1: has(UI_PROTOCOL_FEATURE_TURN_STEER_ACTIVE_ONLY_V1),
            session_append_full_history_retry_v1: has(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_APPEND_FULL_HISTORY_RETRY_V1,
            ),
            session_append_participant_v1: has(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_APPEND_PARTICIPANT_V1,
            ),
            peer_team_message_record_v1: has(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_PEER_TEAM_MESSAGE_RECORD_V1,
            ),
            session_work_mode_v1: has(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_WORK_MODE_V1,
            ),
            session_chat_workspace_v1: has(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_CHAT_WORKSPACE_V1,
            ),
            delivered_text_edit: has(EDIT_FEATURE),
            delivered_html: has(HTML_FEATURE),
            session_turn_commit_v1: has(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_TURN_COMMIT_V1,
            ),
            session_files_read_v1: has(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_FILES_READ_V1,
            ),
            session_execution_environment_v1: has(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_EXECUTION_ENVIRONMENT_V1,
            ),
            workspace_session_refs_v1: has(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_WORKSPACE_SESSION_REFS_V1,
            ),
            catalog_bootstrap_v1: has(UI_PROTOCOL_FEATURE_CATALOG_BOOTSTRAP_V1),
            chat_connector_consent: !stdio_transport && has(chat_connector::FEATURE),
            mcp_connector_manage_v1: has(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_MCP_CONNECTOR_MANAGE_V1,
            ),
            mcp_oauth_v1: has(octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_MCP_OAUTH_V1),
            notification_access: false,
            header_present: true,
            stdio_transport,
        }
    }

    /// Build the `UiProtocolCapabilities` payload to advertise on
    /// `SessionOpened` per UPCR-2026-007 § 4 capability negotiation. When
    /// the client sent no feature header at all, the server returns the
    /// `first_server_slice` default so clients can still discover the
    /// surface in-band. When the client sent at least one feature token,
    /// the server returns the intersection of requested features with the
    /// known feature registry — clients see exactly which of their
    /// requests were honoured and never receive a flag they did not ask
    /// for.
    pub(super) fn negotiated_capabilities(self) -> UiProtocolCapabilities {
        if !self.header_present {
            let mut capabilities = UiProtocolCapabilities::first_server_slice();
            turn_commit::hide_capability(&mut capabilities);
            capabilities
                .supported_features
                .retain(|feature| feature != UI_PROTOCOL_FEATURE_CONTEXT_SEMANTIC_CACHE_V1);
            capabilities.supported_features.retain(|feature| {
                feature != octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_CONTEXT_STATE_V1
            });
            return capabilities;
        }
        let mut requested: Vec<&str> = Vec::with_capacity(8);
        if self.typed_approvals {
            requested.push(UI_PROTOCOL_FEATURE_APPROVAL_TYPED_V1);
        }
        if self.pane_snapshots {
            requested.push(UI_PROTOCOL_FEATURE_PANE_SNAPSHOTS_V1);
        }
        if self.session_workspace_cwd {
            requested.push(UI_PROTOCOL_FEATURE_SESSION_WORKSPACE_CWD_V1);
        }
        if self.session_sandbox {
            requested.push(UI_PROTOCOL_FEATURE_SESSION_SANDBOX_V1);
        }
        if self.harness_task_control {
            requested.push(UI_PROTOCOL_FEATURE_HARNESS_TASK_CONTROL_V1);
        }
        if self.harness_task_artifacts {
            requested.push(UI_PROTOCOL_FEATURE_HARNESS_TASK_ARTIFACTS_V1);
        }
        if self.session_hydrate {
            requested.push(UI_PROTOCOL_FEATURE_SESSION_HYDRATE_V1);
        }
        if self.thread_graph {
            requested.push(UI_PROTOCOL_FEATURE_THREAD_GRAPH_V1);
        }
        if self.turn_state_get {
            requested.push(UI_PROTOCOL_FEATURE_TURN_STATE_GET_V1);
        }
        if self.spawn_complete {
            requested.push(UI_PROTOCOL_FEATURE_SPAWN_COMPLETE_V1);
        }
        if self.file_attached {
            requested.push(UI_PROTOCOL_FEATURE_FILE_ATTACHED_V1);
        }
        if self.voice_audio {
            requested.push(UI_PROTOCOL_FEATURE_VOICE_AUDIO_V1);
        }
        if self.voice_asr_admission_v1 {
            requested.push(APPUI_FEATURE_VOICE_ASR_ADMISSION_V1);
        }
        if self.plan_todos {
            requested.push(UI_PROTOCOL_FEATURE_PLAN_TODOS_V1);
        }
        if self.background_activity {
            requested.push(UI_PROTOCOL_FEATURE_BACKGROUND_ACTIVITY_V1);
        }
        if self.projection_envelope_v2 {
            requested.push(UI_PROTOCOL_FEATURE_PROJECTION_ENVELOPE_V2);
        }
        if self.auxiliary_rest_to_ws_v1 {
            requested.push(UI_PROTOCOL_FEATURE_AUXILIARY_REST_TO_WS_V1);
            if self.memory_session_scope_v1 {
                requested.push(UI_PROTOCOL_FEATURE_MEMORY_SESSION_SCOPE_V1);
            }
        }
        if self.coding_autonomy_v1 {
            requested.push(UI_PROTOCOL_FEATURE_CODING_AUTONOMY_V1);
            if self.coding_agent_control_v1 {
                requested.push(UI_PROTOCOL_FEATURE_CODING_AGENT_CONTROL_V1);
            }
            if self.coding_goal_runtime_v1 {
                requested.push(UI_PROTOCOL_FEATURE_CODING_GOAL_RUNTIME_V1);
            }
            if self.coding_loop_runtime_v1 {
                requested.push(UI_PROTOCOL_FEATURE_CODING_LOOP_RUNTIME_V1);
            }
            if self.coding_monitor_runtime_v1 {
                requested.push(UI_PROTOCOL_FEATURE_CODING_MONITOR_RUNTIME_V1);
            }
        }
        if self.context_lifecycle_v1 {
            requested.push(UI_PROTOCOL_FEATURE_CONTEXT_LIFECYCLE_V1);
            if self.context_semantic_cache_v1 {
                requested.push(UI_PROTOCOL_FEATURE_CONTEXT_SEMANTIC_CACHE_V1);
            }
            if self.context_state_v1 {
                requested
                    .push(octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_CONTEXT_STATE_V1);
            }
        }
        if self.review_start_v1 {
            requested.push(UI_PROTOCOL_FEATURE_REVIEW_START_V1);
        }
        if self.user_question_v1 {
            requested.push(UI_PROTOCOL_FEATURE_USER_QUESTION_V1);
        }
        if self.skill_actions_v1 {
            requested.push(APPUI_FEATURE_SKILL_ACTIONS_V1);
        }
        if self.skill_action_jobs_v1 {
            requested.push(APPUI_FEATURE_SKILL_ACTION_JOBS_V1);
        }
        if self.skill_reviewed_install_v1 {
            requested.push(APPUI_FEATURE_PROFILE_SKILLS_REVIEWED_INSTALL_V1);
        }
        if self.turn_steer_dropped_v1 {
            requested.push(UI_PROTOCOL_FEATURE_TURN_STEER_DROPPED_V1);
        }
        if self.turn_steer_active_only_v1 {
            requested.push(UI_PROTOCOL_FEATURE_TURN_STEER_ACTIVE_ONLY_V1);
        }
        if self.session_append_full_history_retry_v1 {
            requested.push(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_APPEND_FULL_HISTORY_RETRY_V1,
            );
        }
        if self.session_append_participant_v1 {
            requested.push(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_APPEND_PARTICIPANT_V1,
            );
        }
        if self.peer_team_message_record_v1 {
            requested.push(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_PEER_TEAM_MESSAGE_RECORD_V1,
            );
        }
        if self.session_work_mode_v1 {
            requested
                .push(octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_WORK_MODE_V1);
        }
        if self.session_chat_workspace_v1 {
            requested.push(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_CHAT_WORKSPACE_V1,
            );
        }
        if self.session_turn_commit_v1 {
            requested
                .push(octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_TURN_COMMIT_V1);
        }
        if self.session_files_read_v1 {
            requested
                .push(octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_FILES_READ_V1);
        }
        if self.session_execution_environment_v1 {
            requested.push(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_SESSION_EXECUTION_ENVIRONMENT_V1,
            );
        }
        if self.workspace_session_refs_v1 {
            requested.push(
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_WORKSPACE_SESSION_REFS_V1,
            );
        }
        if self.catalog_bootstrap_v1 {
            requested.push(UI_PROTOCOL_FEATURE_CATALOG_BOOTSTRAP_V1);
        }
        UiProtocolCapabilities::for_negotiated_features(requested)
    }

    pub(super) fn coding_autonomy_available(self) -> bool {
        !self.header_present || self.coding_autonomy_v1
    }

    pub(super) fn agent_control_available(self) -> bool {
        !self.header_present || (self.coding_autonomy_v1 && self.coding_agent_control_v1)
    }

    pub(super) fn task_artifacts_available(self) -> bool {
        !self.header_present || self.harness_task_artifacts
    }

    pub(super) fn goal_runtime_available(self) -> bool {
        !self.header_present || (self.coding_autonomy_v1 && self.coding_goal_runtime_v1)
    }

    pub(super) fn loop_runtime_available(self) -> bool {
        !self.header_present || (self.coding_autonomy_v1 && self.coding_loop_runtime_v1)
    }

    pub(super) fn monitor_runtime_available(self) -> bool {
        !self.header_present || (self.coding_autonomy_v1 && self.coding_monitor_runtime_v1)
    }

    pub(super) fn review_start_available(self) -> bool {
        !self.header_present || self.review_start_v1
    }

    pub(super) fn context_lifecycle_available(self) -> bool {
        !self.header_present || self.context_lifecycle_v1
    }

    pub(super) fn context_semantic_cache_available(self) -> bool {
        self.context_lifecycle_available() && self.context_semantic_cache_v1
    }

    /// `context.state.v1` needs the parent lifecycle capability AND an
    /// explicit request: unlike the lifecycle baseline it is never implied
    /// by a missing feature header.
    pub(super) fn context_state_available(self) -> bool {
        self.context_lifecycle_available() && self.context_state_v1
    }

    pub(super) fn skill_actions_available(self) -> bool {
        !self.header_present || self.skill_actions_v1
    }

    pub(super) fn skill_action_jobs_available(self) -> bool {
        !self.header_present || self.skill_action_jobs_v1
    }

    pub(super) fn advertised_capabilities(self, state: &AppState) -> UiProtocolCapabilities {
        let mut capabilities = self.negotiated_capabilities();
        if chat_connector::available(state, self) {
            push_capability_feature(
                &mut capabilities.supported_features,
                chat_connector::FEATURE,
            );
            for method in [chat_connector::SET_ACCESS, chat_connector::FORGET_TOOL] {
                capabilities.supported_methods.push(method.to_owned());
            }
        }
        if cfg!(unix) && self.delivered_text_edit && !self.stdio_transport {
            push_capability_feature(&mut capabilities.supported_features, EDIT_FEATURE);
            if self.delivered_html {
                push_capability_feature(&mut capabilities.supported_features, HTML_FEATURE);
            }
        }
        if self.stdio_transport || state.host_managed.is_some() || !cfg!(unix) {
            turn_commit::hide_capability(&mut capabilities);
        }
        if crate::runtime::host_scope::active() {
            push_capability_feature(
                &mut capabilities.supported_features,
                "runtime.host_scoped_profile.v1",
            );
            push_capability_feature(
                &mut capabilities.supported_features,
                "runtime.host_scoped_workspace_io.v1",
            );
            #[cfg(unix)]
            push_capability_feature(
                &mut capabilities.supported_features,
                "runtime.host_scoped_search.v1",
            );
            #[cfg(unix)]
            push_capability_feature(
                &mut capabilities.supported_features,
                "runtime.host_scoped_vision.v1",
            );
            push_capability_feature(
                &mut capabilities.supported_features,
                "runtime.host_patch_worker.v1",
            );
            push_capability_feature(
                &mut capabilities.supported_features,
                "runtime.host_scoped_web.v1",
            );
        }
        push_capability_feature(
            &mut capabilities.supported_features,
            workspace_team::FEATURE,
        );
        push_capability_feature(
            &mut capabilities.supported_features,
            APPUI_FEATURE_PEER_PREPARE_INPUTS,
        );
        push_capability_feature(
            &mut capabilities.supported_features,
            APPUI_FEATURE_PEER_AUTONOMOUS_V1,
        );
        if state.profile_store.is_some() {
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_PROFILE_MANAGE_V1,
            );
        }
        for method in APPUI_EXTRA_METHODS {
            if notification_rpc::METHODS.contains(method) && !self.notification_access {
                continue;
            }
            if matches!(*method, EDIT_OPEN | EDIT_SAVE)
                && !(cfg!(unix) && self.delivered_text_edit && !self.stdio_transport)
            {
                continue;
            }
            if *method == APPUI_METHOD_PROFILE_LOCAL_CREATE
                && !supports_local_solo_profile_create(state)
            {
                continue;
            }
            if matches!(
                *method,
                APPUI_METHOD_PROFILE_LIST
                    | APPUI_METHOD_PROFILE_SET_DEFAULT
                    | APPUI_METHOD_PROFILE_DELETE
            ) && state.profile_store.is_none()
            {
                continue;
            }
            if matches!(
                *method,
                APPUI_METHOD_PROFILE_SET_DEFAULT | APPUI_METHOD_PROFILE_DELETE
            ) && crate::runtime::host_scope::profile().is_some()
            {
                continue;
            }
            // Advertised only where it can run, so a client shows a Stop
            // control exactly when pressing it would stop the server.
            if *method == APPUI_METHOD_SERVER_SHUTDOWN && !supports_server_shutdown(state) {
                continue;
            }
            // #1057: `onboarding/workspace_probe` is a local-solo onboarding
            // helper. Tenant/cloud deployments do not expose it because their
            // workspace lifecycle is owned by their control plane, not by
            // per-session canonicalize/probe calls. Contract
            // WEB-WORKSPACE-BROWSER-CONTRACT-5000 adds the two folder-browsing
            // siblings under exactly the same rule.
            if matches!(
                *method,
                APPUI_METHOD_ONBOARDING_WORKSPACE_PROBE
                    | APPUI_METHOD_ONBOARDING_WORKSPACE_LIST
                    | APPUI_METHOD_ONBOARDING_WORKSPACE_CREATE
            ) && !supports_local_solo_profile_create(state)
            {
                continue;
            }
            if *method == APPUI_METHOD_SESSION_HISTORY_SEARCH
                && !session_history_search::available(state, self)
            {
                continue;
            }
            if is_profile_skill_appui_method(method) && state.profile_store.is_none() {
                continue;
            }
            if matches!(
                *method,
                APPUI_METHOD_SKILL_ACTION_LIST | APPUI_METHOD_SKILL_ACTION_INVOKE
            ) && !self.skill_actions_available()
            {
                continue;
            }
            if matches!(
                *method,
                APPUI_METHOD_SKILL_ACTION_JOB_LIST | APPUI_METHOD_SKILL_ACTION_JOB_READ
            ) && !self.skill_action_jobs_available()
            {
                continue;
            }
            if voice_admission_method_available(method, self) == Some(false) {
                continue;
            }
            if !capabilities
                .supported_methods
                .iter()
                .any(|existing| existing == method)
            {
                capabilities.supported_methods.push((*method).into());
            }
        }
        push_capability_feature(
            &mut capabilities.supported_features,
            APPUI_FEATURE_PERMISSION_PROFILE_V1,
        );
        if self.voice_asr_admission_v1 {
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_VOICE_ASR_ADMISSION_V1,
            );
        }
        push_capability_feature(
            &mut capabilities.supported_features,
            APPUI_FEATURE_RUNTIME_POLICY_STAMP_V1,
        );
        push_capability_feature(
            &mut capabilities.supported_features,
            crate::api::coding_tool_contract::CODING_TOOL_CONTRACT_FEATURE_V1,
        );
        // #972 / M14-B P1: advertise the optional Codex-parity capabilities
        // now that the underlying tools (`view_image`, `tool_search`,
        // `tool_suggest`) are wired through the profile runtime. UPCR-2026-020
        // §3 lets capability-gated fields ride alongside the canonical
        // contract; we omit `image_generation` because no native or skill
        // backend is bound to it.
        push_capability_feature(
            &mut capabilities.supported_features,
            crate::api::coding_tool_contract::CODING_IMAGE_VIEW_CAPABILITY_V1,
        );
        push_capability_feature(
            &mut capabilities.supported_features,
            crate::api::coding_tool_contract::CODING_DYNAMIC_TOOL_SEARCH_CAPABILITY_V1,
        );
        // #1172 — Codex naming-parity aliases. The underlying capabilities
        // ride on `shell` / `exec_command` (for `bash`), `spawn_agent` +
        // `wait_agent` (for `delegate`), and the compile-time browser tool
        // (for `browser`). Advertising them lets a Codex-trained client
        // skip the `tool not found` -> `tool_search` round trip on first
        // call.
        push_capability_feature(
            &mut capabilities.supported_features,
            crate::api::coding_tool_contract::CODING_BASH_CAPABILITY_V1,
        );
        push_capability_feature(
            &mut capabilities.supported_features,
            crate::api::coding_tool_contract::CODING_DELEGATE_CAPABILITY_V1,
        );
        push_capability_feature(
            &mut capabilities.supported_features,
            crate::api::coding_tool_contract::CODING_BROWSER_CAPABILITY_V1,
        );
        if self.context_lifecycle_available() {
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_CONTEXT_LIFECYCLE_V1,
            );
            if self.context_semantic_cache_available() {
                push_capability_feature(
                    &mut capabilities.supported_features,
                    UI_PROTOCOL_FEATURE_CONTEXT_SEMANTIC_CACHE_V1,
                );
            }
            if self.context_state_available() {
                push_capability_feature(
                    &mut capabilities.supported_features,
                    octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_CONTEXT_STATE_V1,
                );
            }
        }
        if state.profile_store.is_some() && self.skill_actions_available() {
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_SKILL_ACTIONS_V1,
            );
        }
        if state.profile_store.is_some() && self.skill_action_jobs_available() {
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_SKILL_ACTION_JOBS_V1,
            );
        }
        // UPCR-2026-R48CB467B: ANNOUNCED wherever the skills surface exists
        // so clients can discover it; CALLING the method still requires the
        // strict per-connection negotiation below.
        if state.profile_store.is_some() {
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_PROFILE_SKILLS_REVIEWED_INSTALL_V1,
            );
        }
        // #965 / UPCR-2026-019 — advertise the M13-A canonical capability
        // names alongside the consolidated `coding.agent_control.v1` so
        // clients that look for the spec strings find them. The methods
        // themselves still gate on `coding.agent_control.v1`, so older
        // clients negotiating only that flag keep working unchanged.
        if self.agent_control_available() {
            push_capability_feature(
                &mut capabilities.supported_features,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_HARNESS_TASK_SUPERVISION_INSPECTION_V1,
            );
            push_capability_feature(
                &mut capabilities.supported_features,
                octos_ui_protocol::ui_protocol::UI_PROTOCOL_FEATURE_HARNESS_TASK_ARTIFACTS_V1,
            );
        }
        if supports_local_solo_profile_create(state) {
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_PROFILE_LOCAL_CREATE_V1,
            );
            // Nameable profiles: advertise that this server honors the optional
            // `requested_id` field (and optional username/email). Additive on
            // top of the v1 flag, so older clients that negotiate only v1 keep
            // working with the legacy `{name, username, email}` shape.
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_PROFILE_LOCAL_CREATE_REQUESTED_ID_V1,
            );
            // Nameable profiles: advertise that this server honors the optional
            // `make_default` field, recording the created profile as the global
            // default. Additive; gates the onboarding make-default prompt.
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_PROFILE_LOCAL_CREATE_DEFAULT_V1,
            );
            // #1057: workspace probe ships next to local-solo onboarding so
            // the TUI can advertise the recovery UX only when the backend
            // can answer canonical-path / workspace-policy questions.
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_ONBOARDING_WORKSPACE_PROBE_V1,
            );
            // WEB-WORKSPACE-BROWSER-CONTRACT-5000: the folder browser ships
            // beside the probe so the web onboarding form only shows Browse /
            // New folder when the backend can actually answer for the
            // server's filesystem.
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_ONBOARDING_WORKSPACE_BROWSE_V1,
            );
            // UPCR-2026-R9F618644: storage accounting and plan-bound
            // cleanup are advertised independently — a server can ship
            // reads without mutation by withholding the cleanup flag.
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_STORAGE_USAGE_V1,
            );
            push_capability_feature(
                &mut capabilities.supported_features,
                APPUI_FEATURE_STORAGE_CLEANUP_V1,
            );
        }
        if self.stdio_transport {
            apply_stdio_auth_bound_capability_policy(&mut capabilities);
        }
        capabilities
    }
}

/// Stage 4 telemetry retained after the Stage 5 deletion gate.
///
/// The legacy persisted-delivery counter was removed with the legacy lane:
/// new server delivery samples cover canonical v2 envelopes only. Connection
/// mode and v2 replay-gap counters remain useful operational signals.
pub(super) fn record_ui_protocol_connection_mode(
    features: ConnectionUiFeatures,
    transport: &'static str,
) {
    let mode = if features.projection_envelope_v2 {
        "v2"
    } else {
        "legacy"
    };
    metrics::counter!(
        "octos_ui_protocol_connection_total",
        "mode" => mode,
        "transport" => transport,
    )
    .increment(1);
}

/// A delivery shape that has a Stage-4 telemetry counter. This is classified
/// before serializing a frame and recorded only after its enqueue succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UiProtocolDeliveryMetric {
    V2Envelope,
}

pub(super) fn ui_protocol_delivery_metric(
    event: &UiProtocolLedgerEvent,
) -> Option<UiProtocolDeliveryMetric> {
    match event {
        UiProtocolLedgerEvent::Notification(UiNotification::EnvelopeV2(_)) => {
            Some(UiProtocolDeliveryMetric::V2Envelope)
        }
        _ => None,
    }
}

#[cfg(test)]
std::thread_local! {
    static UI_PROTOCOL_DELIVERY_METRICS_FOR_TEST: std::cell::RefCell<Vec<UiProtocolDeliveryMetric>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(super) fn record_ui_protocol_delivery_metric(metric: Option<UiProtocolDeliveryMetric>) {
    let Some(metric) = metric else {
        return;
    };

    #[cfg(test)]
    UI_PROTOCOL_DELIVERY_METRICS_FOR_TEST.with(|metrics| metrics.borrow_mut().push(metric));

    match metric {
        UiProtocolDeliveryMetric::V2Envelope => {
            metrics::counter!("octos_ui_protocol_v2_envelope_delivered_total").increment(1);
        }
    }
}

pub(super) fn apply_stdio_auth_bound_capability_policy(capabilities: &mut UiProtocolCapabilities) {
    for method in APPUI_STDIO_AUTH_BOUND_UNAVAILABLE_METHODS {
        capabilities
            .supported_methods
            .retain(|supported| supported != method);
        if capabilities.unsupported_report(method).is_none() {
            capabilities
                .unsupported
                .push(UnsupportedCapabilityReport::method(
                    *method,
                    "unauthenticated stdio transport has no AppUI auth identity",
                ));
        }
    }
}

pub(super) fn is_profile_skill_appui_method(method: &str) -> bool {
    matches!(
        method,
        APPUI_METHOD_PROFILE_SKILLS_LIST
            | APPUI_METHOD_PROFILE_SKILLS_REGISTRY_SEARCH
            | APPUI_METHOD_PROFILE_SKILLS_INSTALL
            | APPUI_METHOD_PROFILE_SKILLS_INSTALL_REVIEWED
            | APPUI_METHOD_PROFILE_SKILLS_REMOVE
            | APPUI_METHOD_SKILL_ACTION_LIST
            | APPUI_METHOD_SKILL_ACTION_INVOKE
            | APPUI_METHOD_SKILL_ACTION_JOB_LIST
            | APPUI_METHOD_SKILL_ACTION_JOB_READ
    )
}

pub(super) fn skill_action_method_available(
    method: &str,
    features: ConnectionUiFeatures,
) -> Option<bool> {
    match method {
        APPUI_METHOD_SKILL_ACTION_LIST | APPUI_METHOD_SKILL_ACTION_INVOKE => {
            Some(features.skill_actions_available())
        }
        APPUI_METHOD_SKILL_ACTION_JOB_LIST | APPUI_METHOD_SKILL_ACTION_JOB_READ => {
            Some(features.skill_action_jobs_available())
        }
        _ => None,
    }
}

pub(super) fn voice_admission_method_available(
    method: &str,
    features: ConnectionUiFeatures,
) -> Option<bool> {
    match method {
        APPUI_METHOD_VOICE_ADMIT | APPUI_METHOD_VOICE_COMMIT_ADMISSION => {
            Some(features.voice_asr_admission_v1)
        }
        _ => None,
    }
}

pub(super) fn skill_action_execution_available(
    action: &octos_agent::plugins::SkillActionDef,
    features: ConnectionUiFeatures,
) -> bool {
    action.execution != octos_agent::plugins::SkillActionExecution::Background
        || features.skill_action_jobs_available()
}

pub(super) fn push_capability_feature(features: &mut Vec<String>, feature: &str) {
    if !features.iter().any(|existing| existing == feature) {
        features.push(feature.to_owned());
    }
}

/// True when the client sent any non-empty `X-Octos-Ui-Features` token
/// through the header or the URL query. Used by UPCR-2026-007 to
/// distinguish "no negotiation attempted" from "negotiation attempted with
/// no honoured tokens".
pub(super) fn has_any_ui_feature_token(headers: &HeaderMap, query: Option<&str>) -> bool {
    let header_has_token = headers
        .get(UI_FEATURES_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split([',', ' '])
                .any(|candidate| !candidate.trim().is_empty())
        });
    if header_has_token {
        return true;
    }
    query
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .filter(|(key, _)| matches!(*key, "ui_feature" | "ui_features" | "x-octos-ui-features"))
        .flat_map(|(_, value)| value.split([',', ' ']))
        .any(|candidate| !candidate.trim().is_empty())
}

pub(super) fn has_ui_feature(headers: &HeaderMap, query: Option<&str>, feature: &str) -> bool {
    headers
        .get(UI_FEATURES_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split([',', ' '])
                .any(|candidate| candidate.trim() == feature)
        })
        || query
            .unwrap_or_default()
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .filter(|(key, _)| matches!(*key, "ui_feature" | "ui_features" | "x-octos-ui-features"))
            .flat_map(|(_, value)| value.split([',', ' ']))
            .any(|candidate| candidate.trim() == feature)
}

#[derive(Default)]
pub(super) struct TaskOutputDeltaTracker {
    pub(super) active_task_id: Option<TaskId>,
    pub(super) offsets: HashMap<TaskId, u64>,
}

impl TaskOutputDeltaTracker {
    pub(super) fn observe_progress_event(
        &mut self,
        session_id: &SessionKey,
        event: &Value,
    ) -> Option<TaskOutputDeltaEvent> {
        let event_type = event.get("type").and_then(Value::as_str);
        if event_type == Some("task_started") {
            self.active_task_id = task_id_field(event);
        }

        let task_id = task_id_field(event).or_else(|| self.active_task_id.clone())?;
        let text = task_output_delta_text(event)?;
        let offset = self.offsets.entry(task_id.clone()).or_insert(0);
        let start_offset = *offset;
        let cursor = OutputCursor {
            offset: start_offset,
        };
        *offset = start_offset.saturating_add(text.len() as u64);

        Some(TaskOutputDeltaEvent {
            session_id: session_id.clone(),
            topic: None,
            task_id,
            cursor,
            text,
        })
    }
}

/// NEW-16 defense-in-depth: per-turn message-index cursor for the
/// `response.messages` persist loop.
///
/// The main fix is the append-only `turn_output_log` upstream in
/// `loop_runner.rs`, but this cursor exists as a second wall. It
/// tracks the highest message-index successfully persisted for each
/// `(session_id, turn_id)` pair. If the same `(turn, index)` is seen
/// twice (e.g. an edge path drove the persist loop into the SAME
/// turn twice), subsequent indexes are skipped.
///
/// Keyed by `(SessionId.0, TurnId.0)` strings so distinct sessions
/// using the same TurnId string cannot collide. Today TurnIds are
/// UUIDs minted server-side (see `TurnId::new` -> `Uuid::new_v4`)
/// so cross-session collisions are vanishingly unlikely, but the
/// composite key keeps the contract explicit.
///
/// Entries carry a `last_touched_at: Instant` and are evicted
/// opportunistically on every read/write that finds them stale
/// (older than `TURN_PERSIST_CURSOR_TTL`). Codex round 3 caught
/// that an immediate end-of-turn GC has two flaws:
///   1. A queued same-`(session, turn)` re-entry serialised on the
///      session lock can be scheduled AFTER the first outer task
///      already evicted the cursor — the guard would miss.
///   2. Cursor entries leak if the outer `run_standalone_turn`
///      future is aborted (connection close, parent task drop)
///      after the persist block inserted the cursor but before
///      the bottom-of-fn GC runs.
///
/// A TTL covers both: the cursor lives long enough for any
/// realistic queued re-entry to observe it (the TTL is far longer
/// than the inter-invocation window), and stale entries get
/// pruned by subsequent persist activity in the SAME session
/// rather than relying on cancellation-safe cleanup paths.
pub(crate) type TurnPersistCursors =
    Arc<TokioMutex<HashMap<(String, String), TurnPersistCursorEntry>>>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct TurnPersistCursorEntry {
    /// Highest-index-already-persisted + 1 (i.e. the NEXT index to
    /// write). For the synthetic final-assistant row, this is
    /// `response.messages.len() + 1`.
    pub(super) next_index: usize,
    pub(super) last_touched_at: std::time::Instant,
}

/// TTL for per-`(session, turn)` cursor entries. 5 minutes is
/// far longer than any realistic per-turn execution time (the
/// agent loop's `DEFAULT_SESSION_TIMEOUT_SECS` is 1800s, and a
/// queued same-turn re-entry would be serialised on the session
/// lock — typically tens of milliseconds at most). Long enough
/// to make the queued-re-entry guard reliable; short enough that
/// abort/panic leaks bound at ~5 minutes per stale entry.
pub(super) const TURN_PERSIST_CURSOR_TTL: Duration = Duration::from_secs(300);

/// Codex round-4 P2: throttle the full `HashMap::retain` scan
/// to at most once per `TURN_PERSIST_CURSOR_PRUNE_INTERVAL`.
/// `retain` is O(capacity), and `HashMap` capacity can stay
/// high after a burst. Without the throttle, thousands of
/// concurrent turns/sec would all serialise behind a full-map
/// scan under the global cursor mutex. When the throttle says
/// "too soon," the read returns immediately and stale entries
/// get evicted on the next eligible scan. Memory growth is
/// bounded by `persist rate * (TTL + PRUNE_INTERVAL)` in the
/// worst case — still O(active turns × constant).
pub(super) const TURN_PERSIST_CURSOR_PRUNE_INTERVAL: Duration = Duration::from_secs(30);

/// Opportunistic prune: remove every entry older than
/// `TURN_PERSIST_CURSOR_TTL`. Called from the persist block
/// itself on every entry/exit, so the map is bounded by
/// "entries created within the last TTL window."
pub(super) fn prune_stale_turn_persist_cursors(
    runtime: &ServerRuntime,
    map: &mut HashMap<(String, String), TurnPersistCursorEntry>,
) {
    let throttle = &runtime.turn_persist_cursor_prune_throttle;
    let now = std::time::Instant::now();
    {
        let mut last_pruned = throttle.lock().unwrap_or_else(|e| e.into_inner());
        match *last_pruned {
            Some(prev) if now.duration_since(prev) < TURN_PERSIST_CURSOR_PRUNE_INTERVAL => {
                // Within the throttle window — skip the full scan.
                return;
            }
            _ => {
                *last_pruned = Some(now);
            }
        }
    }
    map.retain(|_, entry| now.duration_since(entry.last_touched_at) < TURN_PERSIST_CURSOR_TTL);
}
