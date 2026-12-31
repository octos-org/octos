//! Newline-delimited JSON-RPC 2.0 transport over stdin/stdout (`octos serve --stdio`).
//!
//! Stdout is strictly reserved for compact single-line OUP JSON-RPC 2.0 frames and is owned by a
//! dedicated OS thread (`octos-stdio-writer`). Stdin is read on a dedicated OS thread
//! (`octos-stdio-reader`) using bounded line framing up to [`MAX_TEXT_FRAME_BYTES`].

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr, eyre};
use octos_ui_protocol::{
    AppUiFrame, MAX_TEXT_FRAME_BYTES, RpcError, RpcErrorResponse, RpcNotification, RpcResponse,
    events, methods, parse_text_frame, rpc_error_codes, strip_ndjson_line_ending_bytes,
    to_compact_json,
};
use serde_json::json;
use tokio::sync::{RwLock, broadcast, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::AppState;
use crate::auth::{AuthIdentity, SOLO_USER_ID, ensure_solo_user};

const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
const INBOUND_CHANNEL_CAPACITY: usize = 64;
const EOF_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

enum ReadLineOutcome {
    Eof,
    Line(String),
    Error(RpcError),
}

/// Read one NDJSON line from `reader` without buffering more than `max_bytes + 2` bytes.
///
/// Oversized lines are discarded up to the terminating `\n` (or EOF) and reported as
/// `FRAME_TOO_LARGE`, leaving the stream aligned on the next line.
fn read_bounded_ndjson_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<ReadLineOutcome> {
    let hard_cap = max_bytes.saturating_add(2);
    let mut buf = Vec::new();
    let mut oversized = false;
    let mut saw_any = false;

    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            break;
        }
        saw_any = true;

        let newline_pos = available.iter().position(|&b| b == b'\n');
        let consume_len = match newline_pos {
            Some(pos) => pos + 1,
            None => available.len(),
        };

        if !oversized {
            let chunk = &available[..consume_len];
            if buf.len().saturating_add(chunk.len()) > hard_cap {
                oversized = true;
                buf.clear();
                buf.shrink_to_fit();
            } else {
                buf.extend_from_slice(chunk);
            }
        }

        reader.consume(consume_len);

        if newline_pos.is_some() {
            break;
        }
    }

    if !saw_any {
        return Ok(ReadLineOutcome::Eof);
    }

    if !oversized {
        strip_ndjson_line_ending_bytes(&mut buf);
        if buf.len() > max_bytes {
            oversized = true;
        }
    }

    if oversized {
        return Ok(ReadLineOutcome::Error(
            RpcError::new(
                rpc_error_codes::FRAME_TOO_LARGE,
                format!("text frame exceeds {max_bytes} bytes"),
            )
            .with_data(json!({ "limit_bytes": max_bytes })),
        ));
    }

    match String::from_utf8(buf) {
        Ok(line) => Ok(ReadLineOutcome::Line(line)),
        Err(err) => Ok(ReadLineOutcome::Error(RpcError::parse_error(format!(
            "frame is not valid UTF-8: {err}"
        )))),
    }
}

fn load_stdio_identity(state: &AppState, user_id: &str) -> Result<AuthIdentity, RpcError> {
    match state.store.get_user(user_id) {
        Ok(Some(user)) => Ok(AuthIdentity {
            user,
            is_admin_token: false,
            raw_token: None,
        }),
        Ok(None) => Err(RpcError::permission_denied("solo user no longer exists")),
        Err(_) => Err(RpcError::internal("failed to load solo user")),
    }
}

/// Serve OUP JSON-RPC 2.0 over process `stdin` and `stdout`.
pub async fn serve_stdio(state: Arc<AppState>) -> Result<()> {
    serve_stdio_io(state, BufReader::new(std::io::stdin()), std::io::stdout()).await
}

fn write_frames(mut writer: impl Write, mut frames: mpsc::Receiver<String>) -> std::io::Result<()> {
    while let Some(mut frame) = frames.blocking_recv() {
        frame.push('\n');
        if let Err(err) = writer
            .write_all(frame.as_bytes())
            .and_then(|()| writer.flush())
        {
            if err.kind() == std::io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(err);
        }
    }
    Ok(())
}

/// Serve OUP JSON-RPC 2.0 over arbitrary buffered reader and writer streams.
///
/// The writer runs on a dedicated OS thread (`octos-stdio-writer`) and flushes after every
/// newline-delimited JSON frame. The reader runs on a dedicated OS thread (`octos-stdio-reader`)
/// with bounded frame sizing.
pub async fn serve_stdio_io<R, W>(state: Arc<AppState>, reader: R, writer: W) -> Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    let user = match state.store.get_user(SOLO_USER_ID)? {
        Some(existing) if state.store.get_profile(&existing.id)?.is_some() => existing,
        _ => ensure_solo_user(&state, None, None)?.user,
    };
    let identity = AuthIdentity {
        user,
        is_admin_token: false,
        raw_token: None,
    };

    let (out_tx, out_rx) = mpsc::channel::<String>(OUTBOUND_CHANNEL_CAPACITY);
    let (finished, writer_done) = oneshot::channel();
    std::thread::Builder::new()
        .name("octos-stdio-writer".into())
        .spawn(move || {
            let _ = finished.send(write_frames(writer, out_rx));
        })
        .wrap_err("failed to spawn octos-stdio-writer thread")?;

    let (in_tx, mut in_rx) = mpsc::channel::<Result<String, RpcError>>(INBOUND_CHANNEL_CAPACITY);
    let _reader_thread = std::thread::Builder::new()
        .name("octos-stdio-reader".into())
        .spawn(move || {
            let mut reader = reader;
            loop {
                match read_bounded_ndjson_line(&mut reader, MAX_TEXT_FRAME_BYTES) {
                    Ok(ReadLineOutcome::Eof) => break,
                    Ok(ReadLineOutcome::Line(line)) => {
                        if in_tx.blocking_send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Ok(ReadLineOutcome::Error(err)) => {
                        if in_tx.blocking_send(Err(err)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        if err.kind() != std::io::ErrorKind::BrokenPipe {
                            tracing::warn!(error = %err, "stdio reader failed");
                        }
                        break;
                    }
                }
            }
        })
        .wrap_err("failed to spawn octos-stdio-reader thread")?;

    let subscribed_sessions: Arc<RwLock<HashSet<String>>> = Arc::new(RwLock::new(HashSet::new()));
    let connection_id = format!("stdio_{}", uuid::Uuid::now_v7().simple());
    let (direct_tx, mut direct_rx) =
        mpsc::unbounded_channel::<RpcNotification<serde_json::Value>>();
    state
        .peers
        .host_tools
        .attach_connection(&connection_id, direct_tx);

    // Event forwarder: forward subscribed session events and direct host-tool pushes as NDJSON.
    let mut event_rx = state.hub.subscribe_events();
    let subs_for_events = subscribed_sessions.clone();
    let out_for_events = out_tx.clone();
    let state_for_events = state.clone();
    let user_id_for_events = identity.user.id.clone();

    let forwarder = tokio::spawn(async move {
        loop {
            tokio::select! {
                direct = direct_rx.recv() => {
                    match direct {
                        Some(notif) => {
                            if let Ok(text) = to_compact_json(&notif)
                                && out_for_events.send(text).await.is_err()
                            {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                ev = event_rx.recv() => match ev {
                    Ok(be) => {
                        if subs_for_events.read().await.contains(&be.session_id) {
                            if load_stdio_identity(&state_for_events, &user_id_for_events).is_err() {
                                subs_for_events.write().await.clear();
                                continue;
                            }
                            if let Ok(text) = to_compact_json(&be.notification)
                                && out_for_events.send(text).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let notif = RpcNotification::new(
                            events::PROTOCOL_REPLAY_LOSSY,
                            json!({ "skipped": skipped, "action": "session/hydrate" }),
                        );
                        if let Ok(text) = to_compact_json(&notif)
                            && out_for_events.send(text).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });

    // Request dispatch loop: exit cleanly on stdin EOF, broken stdout, `server/shutdown`, or
    // external shutdown signal.
    let mut shutdown_rx = state.shutdown_tx.as_ref().map(|tx| tx.subscribe());
    let mut in_flight = JoinSet::new();
    let mut drain_in_flight = false;

    loop {
        if shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            break;
        }

        let incoming = tokio::select! {
            biased;
            _ = out_tx.closed() => {
                break;
            }
            should_stop = async {
                match shutdown_rx.as_mut() {
                    Some(rx) => rx.changed().await.is_err() || *rx.borrow(),
                    None => std::future::pending().await,
                }
            } => {
                if should_stop {
                    break;
                }
                continue;
            }
            _ = in_flight.join_next(), if !in_flight.is_empty() => {
                continue;
            }
            msg = in_rx.recv() => msg,
        };

        let Some(incoming) = incoming else {
            drain_in_flight = true;
            break;
        };

        let line = match incoming {
            Ok(line) => line,
            Err(err) => {
                if let Ok(raw) = to_compact_json(&RpcErrorResponse::new(None, err))
                    && out_tx.send(raw).await.is_err()
                {
                    break;
                }
                continue;
            }
        };

        let frame = match parse_text_frame(&line) {
            Ok(frame) => frame,
            Err(err) => {
                if let Ok(raw) = to_compact_json(&RpcErrorResponse::new(None, err))
                    && out_tx.send(raw).await.is_err()
                {
                    break;
                }
                continue;
            }
        };

        let AppUiFrame::Request(req) = frame else {
            continue;
        };

        let req_sid = req
            .params
            .get("session_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let method = req.method;
        let req_id = req.id;
        let params = req.params;

        // Handle `server/shutdown` inline so the RPC response is guaranteed to be queued on
        // `out_tx` before the stdio loop exits and flushes the writer thread.
        if method == methods::SERVER_SHUTDOWN {
            let shutdown_result = match load_stdio_identity(&state, &identity.user.id) {
                Ok(fresh_identity) => {
                    crate::rpc::dispatch(&state, &fresh_identity, &method, params).await
                }
                Err(err) => Err(err),
            };
            let (should_exit, reply_text) = match shutdown_result {
                Ok(result) => (
                    true,
                    to_compact_json(&RpcResponse::new(req_id, result)).ok(),
                ),
                Err(err) => (
                    false,
                    to_compact_json(&RpcErrorResponse::new(Some(req_id), err)).ok(),
                ),
            };
            if let Some(raw) = reply_text
                && out_tx.send(raw).await.is_err()
            {
                break;
            }
            if should_exit {
                break;
            }
            continue;
        }

        let state_cl = state.clone();
        let user_id_cl = identity.user.id.clone();
        let out_cl = out_tx.clone();
        let subs_cl = subscribed_sessions.clone();
        let conn_cl = connection_id.clone();

        in_flight.spawn(async move {
            let fresh_identity = match load_stdio_identity(&state_cl, &user_id_cl) {
                Ok(id) => id,
                Err(err) => {
                    subs_cl.write().await.clear();
                    if let Ok(raw) = to_compact_json(&RpcErrorResponse::new(Some(req_id), err)) {
                        let _ = out_cl.send(raw).await;
                    }
                    return;
                }
            };
            let reply_text = match crate::rpc::dispatch_with_connection(
                &state_cl,
                &fresh_identity,
                Some(&conn_cl),
                &method,
                params,
            )
            .await
            {
                Ok(result) => {
                    let mut subs = subs_cl.write().await;
                    crate::ws::update_authorized_subscriptions_from_rpc(
                        &state_cl,
                        &fresh_identity,
                        &mut subs,
                        &method,
                        req_sid,
                        &result,
                    );
                    drop(subs);
                    to_compact_json(&RpcResponse::new(req_id, result)).ok()
                }
                Err(err) => to_compact_json(&RpcErrorResponse::new(Some(req_id), err)).ok(),
            };
            if let Some(raw) = reply_text {
                let _ = out_cl.send(raw).await;
            }
        });
    }

    drop(in_rx);

    if drain_in_flight && !in_flight.is_empty() {
        let _ = tokio::time::timeout(EOF_DRAIN_TIMEOUT, async {
            loop {
                tokio::select! {
                    _ = out_tx.closed() => break,
                    next = in_flight.join_next() => {
                        if next.is_none() {
                            break;
                        }
                    }
                }
            }
        })
        .await;
    }

    in_flight.abort_all();
    while in_flight.join_next().await.is_some() {}

    state.peers.host_tools.detach_connection(&connection_id);
    state.hub.interrupt_all_turns().await;
    forwarder.abort();
    let _ = forwarder.await;
    drop(out_tx);

    // The dedicated writer reports after its final flush. A stalled pipe must
    // not hold shutdown open or require another OS thread just to join it.
    let writer_result = match tokio::time::timeout(EOF_DRAIN_TIMEOUT, writer_done).await {
        Ok(Ok(result)) => result.wrap_err("octos-stdio-writer I/O error"),
        Ok(Err(_)) => Err(eyre!("octos-stdio-writer thread panicked")),
        Err(_) => Err(eyre!("timed out draining octos-stdio-writer")),
    };

    state.backend.shutdown().await;
    writer_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use octos_store::Store;
    use octos_ui_protocol::{
        ApprovalDecision, JSON_RPC_VERSION, RpcRequest, ToolStatusItem,
        UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION, UI_PROTOCOL_V2, UI_PROTOCOL_V2_SCHEMA_VERSION,
    };
    use serde_json::Value;

    use crate::ServerConfig;
    use crate::backend::{StubTurnBackend, TurnBackend, TurnEvent, TurnHandle, TurnRequest};

    fn make_solo_state(backend: Arc<dyn TurnBackend>) -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws);
        let state = AppState::new(cfg, store, backend);
        (dir, state)
    }

    fn write_frame<W: Write>(writer: &mut W, line: &str) {
        writer.write_all(line.as_bytes()).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
    }

    fn write_request<W: Write>(writer: &mut W, id: &str, method: &str, params: Value) {
        let req = RpcRequest::new(id, method, params);
        let raw = to_compact_json(&req).unwrap();
        write_frame(writer, &raw);
    }

    async fn read_json_line(
        reader: &Arc<std::sync::Mutex<BufReader<std::io::PipeReader>>>,
    ) -> Value {
        let reader = reader.clone();
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut locked = reader.lock().unwrap();
                let mut line = String::new();
                let n = locked.read_line(&mut line).unwrap();
                assert!(n > 0, "unexpected EOF while reading stdio response");
                serde_json::from_str::<Value>(line.trim_end_matches(['\r', '\n'])).unwrap()
            }),
        )
        .await
        .expect("timed out waiting for stdio frame")
        .unwrap()
    }

    struct BlockingTurnBackend {
        started: Arc<tokio::sync::Notify>,
        cancelled: Arc<AtomicBool>,
        shutdown_calls: Arc<AtomicUsize>,
    }

    impl BlockingTurnBackend {
        fn new() -> Self {
            Self {
                started: Arc::new(tokio::sync::Notify::new()),
                cancelled: Arc::new(AtomicBool::new(false)),
                shutdown_calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait]
    impl TurnBackend for BlockingTurnBackend {
        async fn start_turn(
            &self,
            req: TurnRequest,
            events: mpsc::Sender<TurnEvent>,
        ) -> Result<TurnHandle> {
            let handle = TurnHandle::new(req.turn_id);
            let task_handle = handle.clone();
            let started = self.started.clone();
            let cancelled = self.cancelled.clone();
            tokio::spawn(async move {
                let _ = events.send(TurnEvent::Started).await;
                started.notify_one();
                task_handle.cancelled().await;
                cancelled.store(true, Ordering::SeqCst);
                let _ = events
                    .send(TurnEvent::Error {
                        message: "turn interrupted".into(),
                        tool_calls: Vec::new(),
                        usage: None,
                    })
                    .await;
            });
            Ok(handle)
        }

        async fn respond_approval(
            &self,
            _session_id: &str,
            _request_id: &str,
            _decision: ApprovalDecision,
        ) -> Result<()> {
            Ok(())
        }

        async fn respond_user_question(
            &self,
            _session_id: &str,
            _request_id: &str,
            _answers: Value,
        ) -> Result<()> {
            Ok(())
        }

        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }

        async fn shutdown(&self) {
            self.shutdown_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn read_bounded_ndjson_line_enforces_limit_and_recovers() {
        let limit = 16;
        let mut raw = Vec::new();
        // Exact boundary with CRLF is accepted.
        raw.extend_from_slice(b"0123456789abcdef\r\n");
        // One byte over limit is rejected without losing the following line.
        raw.extend_from_slice(b"0123456789abcdefX\n");
        // Multi-chunk oversized line is discarded cleanly.
        raw.extend_from_slice(&[b'z'; 128]);
        raw.push(b'\n');
        // Invalid UTF-8 line is rejected without breaking the loop.
        raw.extend_from_slice(&[0xff, 0xfe, b'\n']);
        // Following valid line is read intact.
        raw.extend_from_slice(b"{\"ok\":true}\n");

        let mut reader = BufReader::with_capacity(8, Cursor::new(raw));

        match read_bounded_ndjson_line(&mut reader, limit).unwrap() {
            ReadLineOutcome::Line(line) => assert_eq!(line, "0123456789abcdef"),
            _ => panic!("expected exact-limit line"),
        }
        match read_bounded_ndjson_line(&mut reader, limit).unwrap() {
            ReadLineOutcome::Error(err) => assert_eq!(err.code, rpc_error_codes::FRAME_TOO_LARGE),
            _ => panic!("expected FRAME_TOO_LARGE for limit + 1"),
        }
        match read_bounded_ndjson_line(&mut reader, limit).unwrap() {
            ReadLineOutcome::Error(err) => assert_eq!(err.code, rpc_error_codes::FRAME_TOO_LARGE),
            _ => panic!("expected FRAME_TOO_LARGE for large line"),
        }
        match read_bounded_ndjson_line(&mut reader, limit).unwrap() {
            ReadLineOutcome::Error(err) => assert_eq!(err.code, rpc_error_codes::PARSE_ERROR),
            _ => panic!("expected PARSE_ERROR for invalid UTF-8"),
        }
        match read_bounded_ndjson_line(&mut reader, limit).unwrap() {
            ReadLineOutcome::Line(line) => assert_eq!(line, "{\"ok\":true}"),
            _ => panic!("expected valid line after errors"),
        }
        assert!(matches!(
            read_bounded_ndjson_line(&mut reader, limit).unwrap(),
            ReadLineOutcome::Eof
        ));
    }

    #[tokio::test]
    async fn stdio_full_ndjson_roundtrip_streaming_turn_and_unsubscribe() {
        let (_dir, state) = make_solo_state(Arc::new(StubTurnBackend::new()));
        let (srv_in, mut cli_out) = std::io::pipe().unwrap();
        let (cli_in, srv_out) = std::io::pipe().unwrap();
        let cli_in = Arc::new(std::sync::Mutex::new(BufReader::new(cli_in)));

        let srv_state = state.clone();
        let server_task = tokio::spawn(async move {
            serve_stdio_io(srv_state, BufReader::new(srv_in), srv_out).await
        });

        // 1. Capabilities check
        write_request(
            &mut cli_out,
            "1",
            methods::CONFIG_CAPABILITIES_LIST,
            json!({}),
        );
        let caps = read_json_line(&cli_in).await;
        assert_eq!(caps["id"], "1");
        assert_eq!(caps["result"]["capabilities"]["protocol"], UI_PROTOCOL_V2);
        assert_eq!(
            caps["result"]["capabilities"]["schema_version"],
            UI_PROTOCOL_V2_SCHEMA_VERSION
        );
        assert_eq!(
            caps["result"]["capabilities"]["version"]["protocol"],
            UI_PROTOCOL_V2
        );
        assert_eq!(
            caps["result"]["capabilities"]["version"]["schema_version"],
            UI_PROTOCOL_V2_SCHEMA_VERSION
        );
        assert_eq!(
            caps["result"]["capabilities"]["version"]["jsonrpc"],
            JSON_RPC_VERSION
        );
        assert_eq!(
            caps["result"]["capabilities"]["capabilities_schema_version"],
            UI_PROTOCOL_CAPABILITIES_SCHEMA_VERSION
        );
        let supported = caps["result"]["capabilities"]["supported_methods"]
            .as_array()
            .unwrap();
        assert!(
            supported
                .iter()
                .any(|m| m.as_str() == Some(methods::SERVER_SHUTDOWN))
        );

        write_request(&mut cli_out, "1b", methods::SERVER_INSTANCE_GET, json!({}));
        let inst = read_json_line(&cli_in).await;
        assert_eq!(inst["id"], "1b");
        assert_eq!(inst["result"]["protocol"], UI_PROTOCOL_V2);

        // 2. Open session
        write_request(&mut cli_out, "2", methods::SESSION_OPEN, json!({}));
        let opened = read_json_line(&cli_in).await;
        assert_eq!(opened["id"], "2");
        let sid = opened["result"]["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        // 3. Start streaming turn and collect notifications
        write_request(
            &mut cli_out,
            "3",
            methods::TURN_START,
            json!({ "session_id": sid, "input": "ping" }),
        );
        let mut saw_turn_resp = false;
        let mut saw_started = false;
        let mut saw_delta = false;
        let mut saw_completed = false;
        for _ in 0..12 {
            let v = read_json_line(&cli_in).await;
            if v.get("id").and_then(Value::as_str) == Some("3") {
                assert!(v["result"]["turn_id"].as_str().is_some());
                saw_turn_resp = true;
            }
            match v.get("method").and_then(Value::as_str) {
                Some(events::TURN_STARTED) => saw_started = true,
                Some(events::MESSAGE_DELTA) => {
                    assert!(
                        v["params"]["payload"]["delta"]
                            .as_str()
                            .unwrap_or("")
                            .contains("Echo: ping")
                    );
                    saw_delta = true;
                }
                Some(events::TURN_COMPLETED) => saw_completed = true,
                _ => {}
            }
            if saw_turn_resp && saw_started && saw_delta && saw_completed {
                break;
            }
        }
        assert!(
            saw_turn_resp && saw_started && saw_delta && saw_completed,
            "missing expected turn lifecycle frames: resp={saw_turn_resp} started={saw_started} delta={saw_delta} completed={saw_completed}"
        );

        // 4. Delete session and verify unsubscription
        write_request(
            &mut cli_out,
            "4",
            methods::SESSION_DELETE,
            json!({ "session_id": sid }),
        );
        let deleted = read_json_line(&cli_in).await;
        assert_eq!(deleted["id"], "4");
        assert_eq!(deleted["result"]["ok"], true);

        // Open a second session so we can emit to both and confirm only sid2 is forwarded.
        write_request(&mut cli_out, "5", methods::SESSION_OPEN, json!({}));
        let opened2 = read_json_line(&cli_in).await;
        assert_eq!(opened2["id"], "5");
        let sid2 = opened2["result"]["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        state
            .hub
            .emit_session_event(&sid, None, events::WARNING, json!({ "message": "stale" }));
        state
            .hub
            .emit_session_event(&sid2, None, events::WARNING, json!({ "message": "live" }));

        let notif = read_json_line(&cli_in).await;
        assert_eq!(notif["method"], events::WARNING);
        assert_eq!(notif["params"]["session_id"], sid2);
        assert_eq!(notif["params"]["payload"]["message"], "live");

        // 5. Close stdin (EOF) -> server exits cleanly
        drop(cli_out);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("serve_stdio_io did not exit on stdin EOF")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_rejects_oversized_and_invalid_json_and_continues() {
        let (_dir, state) = make_solo_state(Arc::new(StubTurnBackend::new()));
        let (srv_in, mut cli_out_writer) = std::io::pipe().unwrap();
        let (cli_in, srv_out) = std::io::pipe().unwrap();
        let cli_in = Arc::new(std::sync::Mutex::new(BufReader::new(cli_in)));

        let server_task =
            tokio::spawn(
                async move { serve_stdio_io(state, BufReader::new(srv_in), srv_out).await },
            );

        // 1. Oversized frame (> MAX_TEXT_FRAME_BYTES)
        let oversized = "x".repeat(MAX_TEXT_FRAME_BYTES + 128);
        cli_out_writer = tokio::task::spawn_blocking(move || {
            write_frame(&mut cli_out_writer, &oversized);
            cli_out_writer
        })
        .await
        .unwrap();

        let err_oversized = read_json_line(&cli_in).await;
        assert_eq!(err_oversized["jsonrpc"], "2.0");
        assert!(err_oversized.get("id").is_none());
        assert_eq!(
            err_oversized["error"]["code"],
            rpc_error_codes::FRAME_TOO_LARGE
        );

        // 2. Invalid JSON frame
        write_frame(&mut cli_out_writer, "{not valid json");
        let err_parse = read_json_line(&cli_in).await;
        assert_eq!(err_parse["jsonrpc"], "2.0");
        assert!(err_parse.get("id").is_none());
        assert_eq!(err_parse["error"]["code"], rpc_error_codes::PARSE_ERROR);

        // 3. Subsequent valid request still succeeds
        write_request(
            &mut cli_out_writer,
            "after-errors",
            methods::CONFIG_CAPABILITIES_LIST,
            json!({}),
        );
        let ok = read_json_line(&cli_in).await;
        assert_eq!(ok["id"], "after-errors");
        assert_eq!(ok["result"]["capabilities"]["protocol"], UI_PROTOCOL_V2);
        assert_eq!(
            ok["result"]["capabilities"]["version"]["protocol"],
            UI_PROTOCOL_V2
        );
        assert_eq!(
            ok["result"]["capabilities"]["version"]["schema_version"],
            UI_PROTOCOL_V2_SCHEMA_VERSION
        );

        drop(cli_out_writer);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("serve_stdio_io did not exit on stdin EOF")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_server_shutdown_responds_and_exits_cleanly() {
        let backend = Arc::new(BlockingTurnBackend::new());
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), true, ws);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let state = AppState::with_shutdown(cfg, store, backend.clone(), shutdown_tx);
        let (srv_in, mut cli_out) = std::io::pipe().unwrap();
        let (cli_in, srv_out) = std::io::pipe().unwrap();
        let cli_in = Arc::new(std::sync::Mutex::new(BufReader::new(cli_in)));

        let server_task =
            tokio::spawn(
                async move { serve_stdio_io(state, BufReader::new(srv_in), srv_out).await },
            );

        // Keep `cli_out` open to verify `server/shutdown` responds and exits without waiting for EOF.
        write_request(&mut cli_out, "sd-1", methods::SERVER_SHUTDOWN, json!({}));
        let resp = read_json_line(&cli_in).await;
        assert_eq!(resp["id"], "sd-1");
        assert_eq!(resp["result"]["ok"], true);
        assert!(*shutdown_rx.borrow());

        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("serve_stdio_io did not exit on server/shutdown")
            .unwrap()
            .unwrap();
        assert_eq!(backend.shutdown_calls.load(Ordering::SeqCst), 1);

        drop(cli_out);
    }

    #[tokio::test]
    async fn stdio_cancels_active_turn_and_reaps_backend_on_stdin_eof() {
        let backend = Arc::new(BlockingTurnBackend::new());
        let (_dir, state) = make_solo_state(backend.clone());
        let (srv_in, mut cli_out) = std::io::pipe().unwrap();
        let (cli_in, srv_out) = std::io::pipe().unwrap();
        let cli_in = Arc::new(std::sync::Mutex::new(BufReader::new(cli_in)));

        let server_task =
            tokio::spawn(
                async move { serve_stdio_io(state, BufReader::new(srv_in), srv_out).await },
            );

        write_request(&mut cli_out, "1", methods::SESSION_OPEN, json!({}));
        let opened = read_json_line(&cli_in).await;
        let sid = opened["result"]["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let started = backend.started.notified();
        write_request(
            &mut cli_out,
            "2",
            methods::TURN_START,
            json!({ "session_id": sid, "input": "wait forever" }),
        );
        tokio::time::timeout(Duration::from_secs(5), started)
            .await
            .expect("turn did not start");
        let mut saw_resp = false;
        let mut saw_started = false;
        for _ in 0..4 {
            let v = read_json_line(&cli_in).await;
            if v.get("id").and_then(Value::as_str) == Some("2") {
                saw_resp = true;
            }
            if v.get("method").and_then(Value::as_str) == Some(events::TURN_STARTED) {
                saw_started = true;
            }
            if saw_resp && saw_started {
                break;
            }
        }
        assert!(saw_resp && saw_started);

        // Closing stdin interrupts active turns and shuts down the backend cleanly.
        drop(cli_out);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("serve_stdio_io did not exit after stdin EOF")
            .unwrap()
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while !backend.cancelled.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("active turn was not cancelled on stdin EOF");
        assert_eq!(backend.shutdown_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stdio_turn_interrupt_cancels_active_turn() {
        let backend = Arc::new(BlockingTurnBackend::new());
        let (_dir, state) = make_solo_state(backend.clone());
        let (srv_in, mut cli_out) = std::io::pipe().unwrap();
        let (cli_in, srv_out) = std::io::pipe().unwrap();
        let cli_in = Arc::new(std::sync::Mutex::new(BufReader::new(cli_in)));

        let server_task =
            tokio::spawn(
                async move { serve_stdio_io(state, BufReader::new(srv_in), srv_out).await },
            );

        write_request(&mut cli_out, "1", methods::SESSION_OPEN, json!({}));
        let opened = read_json_line(&cli_in).await;
        let sid = opened["result"]["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        write_request(
            &mut cli_out,
            "2",
            methods::TURN_START,
            json!({ "session_id": sid, "input": "long work" }),
        );
        let mut saw_start_resp = false;
        let mut saw_started = false;
        for _ in 0..4 {
            let v = read_json_line(&cli_in).await;
            if v.get("id").and_then(Value::as_str) == Some("2") {
                saw_start_resp = true;
            }
            if v.get("method").and_then(Value::as_str) == Some(events::TURN_STARTED) {
                saw_started = true;
            }
            if saw_start_resp && saw_started {
                break;
            }
        }
        assert!(saw_start_resp && saw_started);

        write_request(
            &mut cli_out,
            "3",
            methods::TURN_INTERRUPT,
            json!({ "session_id": sid }),
        );
        let mut saw_interrupt_resp = false;
        let mut saw_turn_error = false;
        for _ in 0..6 {
            let v = read_json_line(&cli_in).await;
            if v.get("id").and_then(Value::as_str) == Some("3") {
                assert_eq!(v["result"]["interrupted"], true);
                saw_interrupt_resp = true;
            }
            if v.get("method").and_then(Value::as_str) == Some(events::TURN_ERROR) {
                saw_turn_error = true;
            }
            if saw_interrupt_resp && saw_turn_error {
                break;
            }
        }
        assert!(saw_interrupt_resp && saw_turn_error);
        assert!(backend.cancelled.load(Ordering::SeqCst));

        drop(cli_out);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("serve_stdio_io did not exit on stdin EOF")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_reports_flush_failure_and_still_shuts_down_the_backend() {
        struct FailedFlush;

        impl Write for FailedFlush {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("flush failed"))
            }
        }

        let backend = Arc::new(BlockingTurnBackend::new());
        let (_dir, state) = make_solo_state(backend.clone());
        let mut input = Vec::new();
        write_request(
            &mut input,
            "1",
            methods::CONFIG_CAPABILITIES_LIST,
            json!({}),
        );
        let error = serve_stdio_io(state, Cursor::new(input), FailedFlush)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("flush failed"));
        assert_eq!(backend.shutdown_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stdio_exits_cleanly_on_broken_stdout_pipe() {
        let backend = Arc::new(BlockingTurnBackend::new());
        let (_dir, state) = make_solo_state(backend.clone());
        let (srv_in, mut cli_out) = std::io::pipe().unwrap();
        let (cli_in, srv_out) = std::io::pipe().unwrap();

        let server_task =
            tokio::spawn(
                async move { serve_stdio_io(state, BufReader::new(srv_in), srv_out).await },
            );

        // Close client's stdout reader before sending a request; writer sees BrokenPipe and exits.
        drop(cli_in);
        write_request(
            &mut cli_out,
            "1",
            methods::CONFIG_CAPABILITIES_LIST,
            json!({}),
        );

        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("serve_stdio_io did not exit on broken stdout pipe")
            .unwrap()
            .unwrap();
        assert_eq!(backend.shutdown_calls.load(Ordering::SeqCst), 1);
        drop(cli_out);
    }
}
