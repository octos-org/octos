//! Multiplexed full-duplex async `OaspClient` over WebSocket or Unix Domain Socket.

use crate::error::{OaspError, Result, RpcError};
use crate::protocol::{
    CtxDropParams, CtxDropResult, CtxForkParams, CtxForkResult, CtxHintParams, CtxHintResult,
    CtxInspectResult, CtxPinParams, CtxPinResult, CtxUnpinResult, EngineState, GroupCancelResult,
    GroupCreateParams, GroupCreateResult, GroupEvent, GroupSealResult, GroupStatusResult,
    HelloParams, HelloResult, KvResidencyEvent, TaskAttachResult, TaskCancelResult, TaskEvent,
    TaskReprioritizeParams, TaskReprioritizeResult, TaskSubmitParams, TaskSubmitResult,
};
use crate::transport::{OaspEndpoint, connect_frames};
use futures::{SinkExt, Stream, StreamExt};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};

enum PendingRpc {
    Standard(oneshot::Sender<std::result::Result<Value, RpcError>>),
    TaskStream(
        oneshot::Sender<std::result::Result<(Value, mpsc::UnboundedReceiver<TaskEvent>), RpcError>>,
    ),
}

enum OutboundCmd {
    Rpc {
        id: u64,
        frame: String,
        pending: PendingRpc,
    },
    Notify {
        frame: String,
    },
    Close,
}

/// Async stream of `task/event` notifications for a single OASP task.
pub struct TaskStream {
    task_id: String,
    rx: mpsc::UnboundedReceiver<TaskEvent>,
}

impl TaskStream {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    pub async fn next_event(&mut self) -> Option<TaskEvent> {
        self.rx.recv().await
    }

    /// Drain events until the terminal event (`task.completed`, `task.failed`,
    /// `task.cancelled`, or `task.deadline_missed`) arrives.
    pub async fn wait_terminal(&mut self) -> Result<TaskEvent> {
        while let Some(ev) = self.rx.recv().await {
            if ev.is_terminal() {
                return Ok(ev);
            }
        }
        Err(OaspError::Closed)
    }
}

impl Stream for TaskStream {
    type Item = TaskEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// Handle returned by [`OaspClient::task_submit`], pairing the admission receipt
/// with the live `TaskStream` (subscribed atomically before the next frame is read).
pub struct TaskHandle {
    pub submit: TaskSubmitResult,
    pub events: TaskStream,
}

impl TaskHandle {
    pub fn task_id(&self) -> &str {
        &self.submit.task_id
    }
}

/// Handle returned by [`OaspClient::task_attach`], pairing the replay/handoff
/// receipt with the ordered `TaskStream` (replayed events followed by live events).
pub struct TaskAttachHandle {
    pub attach: TaskAttachResult,
    pub events: TaskStream,
}

/// Multiplexed full-duplex client for `OASP/1.0-draft`.
///
/// Cloneable (`Arc`-backed): multiple agent turns or peer tasks can share a
/// single WebSocket or Unix Domain Socket connection concurrently.
#[derive(Clone)]
pub struct OaspClient {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    endpoint: OaspEndpoint,
    hello: HelloResult,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    rpc_timeout: Duration,
    cmd_tx: mpsc::UnboundedSender<OutboundCmd>,
    engine_state_tx: broadcast::Sender<EngineState>,
    group_event_tx: broadcast::Sender<GroupEvent>,
    kv_residency_tx: broadcast::Sender<KvResidencyEvent>,
}

impl OaspClient {
    /// Connect to an OASP server (WebSocket or Unix Domain Socket) and perform
    /// the mandatory `oasp/hello` capability negotiation handshake.
    pub async fn connect(endpoint: OaspEndpoint, hello_params: HelloParams) -> Result<Self> {
        Self::connect_with_timeout(endpoint, hello_params, Duration::from_secs(60)).await
    }

    pub async fn connect_with_timeout(
        endpoint: OaspEndpoint,
        hello_params: HelloParams,
        rpc_timeout: Duration,
    ) -> Result<Self> {
        let (mut sink, mut stream) = connect_frames(&endpoint).await?;
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<OutboundCmd>();
        let (engine_state_tx, _) = broadcast::channel::<EngineState>(64);
        let (group_event_tx, _) = broadcast::channel::<GroupEvent>(128);
        let (kv_residency_tx, _) = broadcast::channel::<KvResidencyEvent>(128);
        let closed = Arc::new(AtomicBool::new(false));

        let closed_bg = Arc::clone(&closed);
        let engine_tx_bg = engine_state_tx.clone();
        let group_tx_bg = group_event_tx.clone();
        let kv_tx_bg = kv_residency_tx.clone();

        tokio::spawn(async move {
            let mut pending: HashMap<u64, PendingRpc> = HashMap::new();
            let mut task_streams: HashMap<String, mpsc::UnboundedSender<TaskEvent>> =
                HashMap::new();
            let mut early_events: HashMap<String, VecDeque<TaskEvent>> = HashMap::new();

            loop {
                tokio::select! {
                    maybe_cmd = cmd_rx.recv() => {
                        match maybe_cmd {
                            Some(OutboundCmd::Rpc { id, frame, pending: p }) => {
                                pending.insert(id, p);
                                if let Err(e) = sink.send(frame).await {
                                    tracing::debug!(error = %e, "OASP sink send failed");
                                    break;
                                }
                            }
                            Some(OutboundCmd::Notify { frame }) => {
                                if let Err(e) = sink.send(frame).await {
                                    tracing::debug!(error = %e, "OASP notify send failed");
                                    break;
                                }
                            }
                            Some(OutboundCmd::Close) | None => {
                                let _ = sink.close().await;
                                break;
                            }
                        }
                    }
                    maybe_frame = stream.next() => {
                        let raw = match maybe_frame {
                            Some(Ok(text)) => text,
                            Some(Err(e)) => {
                                tracing::debug!(error = %e, "OASP stream read failed");
                                break;
                            }
                            None => break,
                        };
                        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                            tracing::warn!(frame_len = raw.len(), "ignoring non-JSON OASP frame");
                            continue;
                        };

                        if let Some(id) = val.get("id").and_then(Value::as_u64) {
                            let Some(waiter) = pending.remove(&id) else {
                                continue;
                            };
                            if let Some(err_val) = val.get("error") {
                                let rpc_err = serde_json::from_value::<RpcError>(err_val.clone())
                                    .unwrap_or_else(|_| RpcError {
                                        code: -32000,
                                        message: err_val.to_string(),
                                        data: None,
                                    });
                                match waiter {
                                    PendingRpc::Standard(tx) => { let _ = tx.send(Err(rpc_err)); }
                                    PendingRpc::TaskStream(tx) => { let _ = tx.send(Err(rpc_err)); }
                                }
                            } else {
                                let res = val.get("result").cloned().unwrap_or(Value::Null);
                                match waiter {
                                    PendingRpc::Standard(tx) => { let _ = tx.send(Ok(res)); }
                                    PendingRpc::TaskStream(tx) => {
                                        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
                                        if let Some(tid) = res.get("task_id").and_then(Value::as_str) {
                                            if let Some(mut buffered) = early_events.remove(tid) {
                                                let mut finished = false;
                                                while let Some(ev) = buffered.pop_front() {
                                                    if ev.is_terminal() {
                                                        finished = true;
                                                    }
                                                    let _ = ev_tx.send(ev);
                                                }
                                                if !finished {
                                                    task_streams.insert(tid.to_string(), ev_tx);
                                                }
                                            } else {
                                                task_streams.insert(tid.to_string(), ev_tx);
                                            }
                                        }
                                        let _ = tx.send(Ok((res, ev_rx)));
                                    }
                                }
                            }
                            continue;
                        }

                        // Server-pushed JSON-RPC notification
                        let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = val.get("params").cloned().unwrap_or(Value::Null);
                        match method {
                            "task/event" => {
                                match serde_json::from_value::<TaskEvent>(params) {
                                    Ok(ev) => {
                                        let tid = ev.task_id.clone();
                                        let terminal = ev.is_terminal();
                                        if let Some(tx) = task_streams.get(&tid) {
                                            let send_ok = tx.send(ev).is_ok();
                                            if terminal || !send_ok {
                                                task_streams.remove(&tid);
                                            }
                                        } else if !tid.is_empty() {
                                            let q = early_events.entry(tid).or_default();
                                            if q.len() < 256 {
                                                q.push_back(ev);
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        tracing::debug!(error = %e, "failed to decode task/event");
                                    }
                                }
                            }
                            "engine/state" => {
                                if let Ok(st) = serde_json::from_value::<EngineState>(params) {
                                    let _ = engine_tx_bg.send(st);
                                }
                            }
                            "group/event" => {
                                if let Ok(ge) = serde_json::from_value::<GroupEvent>(params) {
                                    let _ = group_tx_bg.send(ge);
                                }
                            }
                            "kv/residency" => {
                                if let Ok(kr) = serde_json::from_value::<KvResidencyEvent>(params) {
                                    let _ = kv_tx_bg.send(kr);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }

            closed_bg.store(true, Ordering::Release);
            drop(pending);
            drop(task_streams);
        });

        // Perform initial `oasp/hello` handshake on id=1.
        let hello_val = Self::send_rpc_raw(
            &cmd_tx,
            1,
            "oasp/hello",
            serde_json::to_value(&hello_params)?,
            rpc_timeout,
        )
        .await?;
        let hello: HelloResult = serde_json::from_value(hello_val)?;

        Ok(Self {
            inner: Arc::new(ClientInner {
                endpoint,
                hello,
                next_id: AtomicU64::new(2),
                closed,
                rpc_timeout,
                cmd_tx,
                engine_state_tx,
                group_event_tx,
                kv_residency_tx,
            }),
        })
    }

    pub fn endpoint(&self) -> &OaspEndpoint {
        &self.inner.endpoint
    }

    pub fn hello(&self) -> &HelloResult {
        &self.inner.hello
    }

    pub fn engine_epoch_id(&self) -> &str {
        &self.inner.hello.engine_epoch_id
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    pub fn subscribe_engine_state(&self) -> broadcast::Receiver<EngineState> {
        self.inner.engine_state_tx.subscribe()
    }

    pub fn subscribe_group_events(&self) -> broadcast::Receiver<GroupEvent> {
        self.inner.group_event_tx.subscribe()
    }

    pub fn subscribe_kv_residency(&self) -> broadcast::Receiver<KvResidencyEvent> {
        self.inner.kv_residency_tx.subscribe()
    }

    pub fn close(&self) {
        let _ = self.inner.cmd_tx.send(OutboundCmd::Close);
    }

    async fn send_rpc_raw(
        cmd_tx: &mpsc::UnboundedSender<OutboundCmd>,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        let (tx, rx) = oneshot::channel();
        cmd_tx
            .send(OutboundCmd::Rpc {
                id,
                frame,
                pending: PendingRpc::Standard(tx),
            })
            .map_err(|_| OaspError::Closed)?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(rpc_err))) => Err(OaspError::Rpc(rpc_err)),
            Ok(Err(_)) => Err(OaspError::Closed),
            Err(_) => Err(OaspError::Timeout),
        }
    }

    async fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let val = Self::send_rpc_raw(
            &self.inner.cmd_tx,
            id,
            method,
            params,
            self.inner.rpc_timeout,
        )
        .await?;
        Ok(serde_json::from_value(val)?)
    }

    async fn call_with_task_stream<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(T, mpsc::UnboundedReceiver<TaskEvent>)> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        let (tx, rx) = oneshot::channel();
        self.inner
            .cmd_tx
            .send(OutboundCmd::Rpc {
                id,
                frame,
                pending: PendingRpc::TaskStream(tx),
            })
            .map_err(|_| OaspError::Closed)?;
        match tokio::time::timeout(self.inner.rpc_timeout, rx).await {
            Ok(Ok(Ok((val, ev_rx)))) => Ok((serde_json::from_value(val)?, ev_rx)),
            Ok(Ok(Err(rpc_err))) => Err(OaspError::Rpc(rpc_err)),
            Ok(Err(_)) => Err(OaspError::Closed),
            Err(_) => Err(OaspError::Timeout),
        }
    }

    // ---- Telemetry ----

    pub async fn engine_state(&self) -> Result<EngineState> {
        self.call("engine/state.get", json!({})).await
    }

    // ---- Context Tree (`ctx.*`) ----

    pub async fn ctx_fork(&self, params: CtxForkParams) -> Result<CtxForkResult> {
        self.call("ctx.fork", serde_json::to_value(params)?).await
    }

    pub async fn ctx_inspect(&self, ctx_id: &str) -> Result<CtxInspectResult> {
        self.call("ctx.inspect", json!({ "ctx_id": ctx_id })).await
    }

    pub async fn ctx_pin(&self, params: CtxPinParams) -> Result<CtxPinResult> {
        self.call("ctx.pin", serde_json::to_value(params)?).await
    }

    pub async fn ctx_unpin(&self, ctx_id: &str) -> Result<CtxUnpinResult> {
        self.call("ctx.unpin", json!({ "ctx_id": ctx_id })).await
    }

    pub async fn ctx_hint(&self, params: CtxHintParams) -> Result<CtxHintResult> {
        self.call("ctx.hint", serde_json::to_value(params)?).await
    }

    /// Fire-and-forget `ctx.hint` JSON-RPC notification (no round-trip wait).
    pub fn ctx_hint_notify(&self, params: CtxHintParams) -> Result<()> {
        let frame = json!({
            "jsonrpc": "2.0",
            "method": "ctx.hint",
            "params": serde_json::to_value(params)?,
        })
        .to_string();
        self.inner
            .cmd_tx
            .send(OutboundCmd::Notify { frame })
            .map_err(|_| OaspError::Closed)
    }

    pub async fn ctx_drop(&self, ctx_id: &str, cascade: bool) -> Result<CtxDropResult> {
        let params = CtxDropParams {
            ctx_id: ctx_id.to_string(),
            cascade,
        };
        self.call("ctx.drop", serde_json::to_value(params)?).await
    }

    // ---- Tasks (`task.*`) ----

    pub async fn task_submit(&self, params: TaskSubmitParams) -> Result<TaskHandle> {
        let (submit, rx): (TaskSubmitResult, _) = self
            .call_with_task_stream("task.submit", serde_json::to_value(params)?)
            .await?;
        let task_id = submit.task_id.clone();
        Ok(TaskHandle {
            submit,
            events: TaskStream { task_id, rx },
        })
    }

    pub async fn task_attach(&self, task_id: &str, after_seq: u64) -> Result<TaskAttachHandle> {
        let (attach, rx): (TaskAttachResult, _) = self
            .call_with_task_stream(
                "task.attach",
                json!({ "task_id": task_id, "after_seq": after_seq }),
            )
            .await?;
        let tid = attach.task_id.clone();
        Ok(TaskAttachHandle {
            attach,
            events: TaskStream { task_id: tid, rx },
        })
    }

    pub async fn task_reprioritize(
        &self,
        params: TaskReprioritizeParams,
    ) -> Result<TaskReprioritizeResult> {
        self.call("task.reprioritize", serde_json::to_value(params)?)
            .await
    }

    pub async fn task_cancel(
        &self,
        task_id: &str,
        reason: Option<&str>,
    ) -> Result<TaskCancelResult> {
        let mut params = json!({ "task_id": task_id });
        if let Some(r) = reason {
            params["reason"] = json!(r);
        }
        self.call("task.cancel", params).await
    }

    // ---- Groups (`group.*`) ----

    pub async fn group_create(&self, params: GroupCreateParams) -> Result<GroupCreateResult> {
        self.call("group.create", serde_json::to_value(params)?)
            .await
    }

    pub async fn group_seal(&self, group_id: &str) -> Result<GroupSealResult> {
        self.call("group.seal", json!({ "group_id": group_id }))
            .await
    }

    pub async fn group_status(&self, group_id: &str) -> Result<GroupStatusResult> {
        self.call("group.status", json!({ "group_id": group_id }))
            .await
    }

    pub async fn group_cancel(
        &self,
        group_id: &str,
        reason: Option<&str>,
    ) -> Result<GroupCancelResult> {
        let mut params = json!({ "group_id": group_id });
        if let Some(r) = reason {
            params["reason"] = json!(r);
        }
        self.call("group.cancel", params).await
    }
}
