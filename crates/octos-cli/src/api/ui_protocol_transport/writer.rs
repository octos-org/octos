use super::{WsMessage, browser_view::PendingFrame, ws_liveness_ping_interval};
use futures::SinkExt;
use tokio::sync::mpsc;

/// Dedicated writer-task loop: drains the channel into the actual sink.
///
/// Exits on the first sink error (peer gone) or once all senders drop.
/// We deliberately do not hold a lock across `sink.send().await` — the
/// channel is the lock-free coordination point.
pub(super) async fn run(
    mut sink: impl futures::Sink<WsMessage> + Unpin,
    mut rx: mpsc::Receiver<WsMessage>,
    mut frames: tokio::sync::watch::Receiver<Option<PendingFrame>>,
) {
    let mut ping_interval = tokio::time::interval(ws_liveness_ping_interval());
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // First tick fires immediately; skip it so we don't ship a heartbeat
    // before any real frame.
    ping_interval.tick().await;
    loop {
        tokio::select! {
            biased;
            // A busy data queue must still let passive clients answer our Ping.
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
                let ping = WsMessage::Ping(Vec::new().into());
                let payload =
                    "{\"jsonrpc\":\"2.0\",\"method\":\"server/heartbeat\",\"params\":{}}";
                let heartbeat = WsMessage::Text(payload.into());
                if sink.send(ping).await.is_err() || sink.send(heartbeat).await.is_err() {
                    break;
                }
            }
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
            Ok(()) = frames.changed() => {
                let frame = frames.borrow_and_update().clone().and_then(|p| p.into_message());
                if let Some(frame) = frame && sink.send(frame).await.is_err() { break; }
            }
        }
    }
    // Best-effort close — ignore errors; peer may already be gone.
    let _ = sink.close().await;
}
