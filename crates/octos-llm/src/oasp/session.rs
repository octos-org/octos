//! OASP L1 scheduling translation, task-local execution scope, and session
//! lifecycle handle (`ctx.fork`, `ctx.inspect`, `ctx.pin`/`unpin`, `ctx.hint`,
//! `ctx.drop`, `task.reprioritize`, and engine telemetry).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use oasp_sdk::{
    Acl, CacheOnComplete, ClientInfo, CtxDropResult, CtxForkParams, CtxForkResult, CtxHintParams,
    CtxHintResult, CtxHintState, CtxInspectResult, CtxPinParams, CtxPinResult, CtxUnpinResult,
    DEFAULT_PROFILES, DeadlinePolicy, EngineState, HelloParams, KvResidencyEvent, KvTier,
    OaspClient, OaspEndpoint, OaspError, OaspHttpClient, OaspKvStatsResponse, PinSpec, Schedule,
    TaskCancelResult, TaskReprioritizeParams, TaskReprioritizeResult, TelemetryConfig, WarmMode,
    WorkloadClass,
};
use tokio::sync::{Mutex, broadcast};

use crate::config::{
    CacheRetention, CallDeadlinePolicy, CallSchedule, ChatConfig, WorkloadClassHint,
};

use super::ContinuationAnchor;
use super::prefix::PrefixKey;

/// RAII guard that sends `task.cancel` when an in-flight OASP task is dropped
/// before reaching a terminal event (turn cancel, Ctrl+C, steering, timeout).
pub(super) struct OaspCancelGuard {
    client: OaspClient,
    task_id: String,
    reason: &'static str,
    armed: bool,
}

impl OaspCancelGuard {
    pub(super) fn new(client: OaspClient, task_id: String, reason: &'static str) -> Self {
        Self {
            client,
            task_id,
            reason,
            armed: true,
        }
    }

    pub(super) fn update_client(&mut self, client: OaspClient) {
        self.client = client;
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OaspCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        if self.client.is_closed() || self.task_id.is_empty() {
            return;
        }
        let client = self.client.clone();
        let task_id = self.task_id.clone();
        let reason = self.reason;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(err) = client.task_cancel(&task_id, Some(reason)).await {
                    tracing::debug!(task_id = %task_id, reason, error = %err, "OASP task.cancel failed");
                }
            });
        }
    }
}

/// Shared connection state enabling both `OaspProvider` and spawned stream tasks
/// to reconnect and coalesce handshakes over one persistent `OaspClient`.
#[derive(Clone)]
pub(super) struct OaspConnector {
    pub(super) endpoint: OaspEndpoint,
    pub(super) model: Arc<str>,
    pub(super) rpc_timeout: Duration,
    pub(super) telemetry: TelemetryConfig,
    pub(super) client: Arc<Mutex<Option<OaspClient>>>,
    pub(super) discovered_context_window: Arc<AtomicU32>,
    pub(super) latest_engine_state: Arc<std::sync::Mutex<Option<EngineState>>>,
    pub(super) latest_kv_residency: Arc<std::sync::Mutex<HashMap<String, KvResidencyEvent>>>,
}

type OaspResult<T> = std::result::Result<T, OaspError>;

impl OaspConnector {
    pub(super) async fn client(&self) -> OaspResult<OaspClient> {
        let mut guard = self.client.lock().await;
        if let Some(existing) = guard.as_ref()
            && !existing.is_closed()
        {
            return Ok(existing.clone());
        }
        let hello = HelloParams {
            protocol: oasp_sdk::OASP_PROTOCOL_VERSION.to_string(),
            client: Some(ClientInfo {
                name: "octos-llm".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            }),
            profiles: DEFAULT_PROFILES.iter().map(|s| (*s).to_string()).collect(),
            binary_transports: Vec::new(),
            telemetry: Some(self.telemetry.clone()),
        };
        let connected =
            OaspClient::connect_with_timeout(self.endpoint.clone(), hello, self.rpc_timeout)
                .await?;
        if let Some(win) = connected
            .hello()
            .models
            .iter()
            .find(|m| m.id == self.model.as_ref())
            .or_else(|| connected.hello().models.first())
            .and_then(|m| m.context_window)
            && win > 0
        {
            self.discovered_context_window
                .store(win.min(u64::from(u32::MAX)) as u32, Ordering::Relaxed);
        }
        if let Some(initial_state) = connected.hello().engine_state.clone() {
            *self
                .latest_engine_state
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(initial_state);
        }
        self.spawn_telemetry_watchers(&connected);
        *guard = Some(connected.clone());
        Ok(connected)
    }

    fn spawn_telemetry_watchers(&self, client: &OaspClient) {
        let push_state = self
            .telemetry
            .engine_state_interval_ms
            .is_some_and(|ms| ms > 0);
        let push_kv = self.telemetry.kv_residency_push == Some(true);
        if !push_state && !push_kv {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if push_state {
            let mut rx = client.subscribe_engine_state();
            let slot = Arc::clone(&self.latest_engine_state);
            rt.spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(st) => *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(st),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }
        if push_kv {
            let mut rx = client.subscribe_kv_residency();
            let slot = Arc::clone(&self.latest_kv_residency);
            rt.spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            let mut map = slot.lock().unwrap_or_else(|e| e.into_inner());
                            if map.len() >= 256 && !map.contains_key(&ev.ctx_id) {
                                map.clear();
                            }
                            map.insert(ev.ctx_id.clone(), ev);
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }
    }
}

pub(super) fn next_idempotency_key() -> String {
    static BOOT_MS: OnceLock<u128> = OnceLock::new();
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let boot = *BOOT_MS.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    });
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("octos-{}-{boot}-{seq}", std::process::id())
}

/// Optional per-task OASP metadata scoped via [`with_oasp_task_scope`].
/// Allows parallel children (peers, subagents, hedged branches) to attach
/// `group_id`, a `ctx.fork`-warmed root `ctx_id`, pin TTLs, and ACLs without
/// changing [`crate::LlmProvider`] method signatures.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OaspTaskScope {
    pub group_id: Option<String>,
    pub ctx_id: Option<String>,
    /// Number of leading non-system messages already materialized in `ctx_id`.
    /// When `ctx_id` is applied on the first turn of a branch, only messages
    /// after this count are serialized into `delta`.
    pub skip_prefix_messages: usize,
    pub pin_ttl_ms: Option<u64>,
    pub on_complete: Option<CacheOnComplete>,
    pub acl: Option<Acl>,
    pub schedule_override: Option<Schedule>,
}

tokio::task_local! {
    static OASP_TASK_SCOPE: OaspTaskScope;
}

/// Run `fut` with `scope` attached to all OASP `task.submit` requests issued
/// within this task tree.
pub async fn with_oasp_task_scope<F, T>(scope: OaspTaskScope, fut: F) -> T
where
    F: Future<Output = T>,
{
    OASP_TASK_SCOPE.scope(scope, fut).await
}

/// Read the active [`OaspTaskScope`], if any.
pub fn current_oasp_task_scope() -> Option<OaspTaskScope> {
    OASP_TASK_SCOPE.try_with(Clone::clone).ok()
}

pub(super) fn map_workload_class(hint: WorkloadClassHint) -> WorkloadClass {
    match hint {
        WorkloadClassHint::Interactive => WorkloadClass::Interactive,
        WorkloadClassHint::Control => WorkloadClass::Control,
        WorkloadClassHint::Agent => WorkloadClass::Agent,
        WorkloadClassHint::Batch => WorkloadClass::Batch,
        WorkloadClassHint::Background => WorkloadClass::Background,
    }
}

pub(super) fn map_deadline_policy(policy: CallDeadlinePolicy) -> DeadlinePolicy {
    match policy {
        CallDeadlinePolicy::BestEffort => DeadlinePolicy::BestEffort,
        CallDeadlinePolicy::DropIfMissed => DeadlinePolicy::DropIfMissed,
        CallDeadlinePolicy::AbortIfMissed => DeadlinePolicy::AbortIfMissed,
    }
}

pub(super) fn resolve_schedule(
    hint: Option<&CallSchedule>,
    scope: Option<&OaspTaskScope>,
    default_class: WorkloadClass,
    default_priority: Option<u8>,
) -> Schedule {
    let ov = scope.and_then(|s| s.schedule_override.as_ref());
    Schedule {
        class: ov
            .and_then(|o| o.class)
            .or_else(|| hint.and_then(|h| h.class).map(map_workload_class))
            .or(Some(default_class)),
        priority: ov
            .and_then(|o| o.priority)
            .or_else(|| hint.and_then(|h| h.priority))
            .or(default_priority),
        ttft_deadline_ms: ov
            .and_then(|o| o.ttft_deadline_ms)
            .or_else(|| hint.and_then(|h| h.ttft_deadline_ms)),
        deadline_ms: ov.and_then(|o| o.deadline_ms),
        completion_deadline_ms: ov
            .and_then(|o| o.completion_deadline_ms)
            .or_else(|| hint.and_then(|h| h.completion_deadline_ms)),
        deadline_policy: ov.and_then(|o| o.deadline_policy).or_else(|| {
            hint.and_then(|h| h.deadline_policy)
                .map(map_deadline_policy)
        }),
        preemptible: ov
            .and_then(|o| o.preemptible)
            .or_else(|| hint.and_then(|h| h.preemptible)),
        preemption_mode: ov.and_then(|o| o.preemption_mode),
    }
}

pub(super) fn should_write_cache(config: &ChatConfig, class: Option<WorkloadClass>) -> bool {
    if config.cache_retention == CacheRetention::None {
        return false;
    }
    !matches!(
        class,
        Some(WorkloadClass::Control | WorkloadClass::Background)
    )
}

/// Cloneable handle to an underlying [`super::OaspProvider`]'s connection and
/// context-tree state, exposing OASP L1 context lifecycle (`ctx.*`), task
/// reprioritization (`task.reprioritize`), and telemetry subscriptions.
#[derive(Clone)]
pub struct OaspSessionHandle {
    pub(super) connector: OaspConnector,
    pub(super) model: Arc<str>,
    pub(super) continuations: Arc<Mutex<HashMap<PrefixKey, ContinuationAnchor>>>,
    pub(super) latest_ctx_id: Arc<std::sync::Mutex<Option<String>>>,
    pub(super) default_acl: Option<Acl>,
}

impl OaspSessionHandle {
    pub(super) async fn client(&self) -> OaspResult<OaspClient> {
        self.connector.client().await
    }

    pub fn model_id(&self) -> &str {
        &self.model
    }

    pub fn latest_ctx_id(&self) -> Option<String> {
        self.latest_ctx_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn ctx_fork(&self, mut params: CtxForkParams) -> OaspResult<CtxForkResult> {
        params
            .idempotency_key
            .get_or_insert_with(next_idempotency_key);
        params.model.get_or_insert_with(|| self.model.to_string());
        if params.acl.is_none() {
            params.acl = self.default_acl.clone();
        }
        self.client().await?.ctx_fork(params).await
    }

    pub async fn fork_prefix(
        &self,
        parent_ctx_id: Option<String>,
        warm: WarmMode,
        pin: Option<PinSpec>,
        acl: Option<Acl>,
    ) -> OaspResult<CtxForkResult> {
        self.ctx_fork(CtxForkParams {
            parent_ctx_id,
            warm: Some(warm),
            pin,
            acl,
            ..Default::default()
        })
        .await
    }

    pub async fn ctx_inspect(&self, ctx_id: &str) -> OaspResult<CtxInspectResult> {
        self.client().await?.ctx_inspect(ctx_id).await
    }

    pub async fn ctx_pin(
        &self,
        ctx_id: &str,
        tier: Option<KvTier>,
        ttl_ms: Option<u64>,
    ) -> OaspResult<CtxPinResult> {
        self.client()
            .await?
            .ctx_pin(CtxPinParams {
                ctx_id: ctx_id.to_string(),
                tier,
                ttl_ms,
            })
            .await
    }

    pub async fn ctx_unpin(&self, ctx_id: &str) -> OaspResult<CtxUnpinResult> {
        self.client().await?.ctx_unpin(ctx_id).await
    }

    pub async fn ctx_hint(&self, params: CtxHintParams) -> OaspResult<CtxHintResult> {
        self.client().await?.ctx_hint(params).await
    }

    pub async fn hint_notify(
        &self,
        ctx_id: &str,
        state: CtxHintState,
        eta_ms: Option<u64>,
        target_tier: Option<KvTier>,
    ) -> OaspResult<()> {
        self.client().await?.ctx_hint_notify(CtxHintParams {
            ctx_id: ctx_id.to_string(),
            state,
            eta_ms,
            target_tier,
        })
    }

    pub fn spawn_hint_latest(
        &self,
        state: CtxHintState,
        eta_ms: Option<u64>,
        target_tier: Option<KvTier>,
    ) {
        let Some(ctx_id) = self.latest_ctx_id() else {
            return;
        };
        let handle = self.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if let Err(err) = handle.hint_notify(&ctx_id, state, eta_ms, target_tier).await {
                    tracing::debug!(ctx_id = %ctx_id, state = ?state, error = %err, "OASP ctx.hint notify failed");
                }
            });
        }
    }

    pub async fn ctx_drop(&self, ctx_id: &str, cascade: bool) -> OaspResult<CtxDropResult> {
        let res = self.client().await?.ctx_drop(ctx_id, cascade).await?;
        let dropped: HashSet<&str> = res
            .dropped_ids
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(ctx_id))
            .collect();
        self.continuations
            .lock()
            .await
            .retain(|_, anchor| !dropped.contains(anchor.ctx_id.as_str()));
        let mut latest = self.latest_ctx_id.lock().unwrap_or_else(|e| e.into_inner());
        if latest.as_deref().is_some_and(|id| dropped.contains(id)) {
            *latest = None;
        }
        Ok(res)
    }

    pub async fn drop_all_anchors_cascade(&self) -> Vec<String> {
        let ids: HashSet<String> = self
            .continuations
            .lock()
            .await
            .drain()
            .map(|(_, a)| a.ctx_id)
            .collect();
        *self.latest_ctx_id.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.drop_ctx_ids_cascade(ids).await
    }

    async fn drop_ctx_ids_cascade(&self, ids: HashSet<String>) -> Vec<String> {
        if ids.is_empty() {
            return Vec::new();
        }
        let Ok(client) = self.client().await else {
            return Vec::new();
        };
        let mut dropped = Vec::new();
        for ctx_id in ids {
            match client.ctx_drop(&ctx_id, true).await {
                Ok(res) if res.dropped_ids.is_empty() && res.deleted => dropped.push(ctx_id),
                Ok(res) => dropped.extend(res.dropped_ids),
                Err(err) => {
                    tracing::debug!(ctx_id = %ctx_id, error = %err, "OASP ctx.drop(cascade) failed");
                }
            }
        }
        dropped
    }

    pub fn spawn_drop_all_anchors_cascade(&self) {
        // Clear local continuation state synchronously so an immediately
        // following retry request cannot race with the background task and
        // reuse a stale pre-compaction / pre-overflow `ctx_id`.
        *self.latest_ctx_id.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let pre_drained: Option<HashSet<String>> = self
            .continuations
            .try_lock()
            .ok()
            .map(|mut guard| guard.drain().map(|(_, a)| a.ctx_id).collect());
        let handle = self.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let ids = match pre_drained {
                    Some(ids) => ids,
                    None => handle
                        .continuations
                        .lock()
                        .await
                        .drain()
                        .map(|(_, a)| a.ctx_id)
                        .collect(),
                };
                let _ = handle.drop_ctx_ids_cascade(ids).await;
            });
        }
    }

    pub async fn task_reprioritize(
        &self,
        task_id: &str,
        class: Option<WorkloadClass>,
        priority: Option<u8>,
    ) -> OaspResult<TaskReprioritizeResult> {
        let res = self
            .client()
            .await?
            .task_reprioritize(TaskReprioritizeParams {
                task_id: task_id.to_string(),
                class,
                priority,
            })
            .await?;
        if res.clamped {
            tracing::warn!(task_id = %res.task_id, class = ?res.class, priority = res.priority, "OASP server clamped task.reprioritize request");
        }
        Ok(res)
    }

    pub async fn task_cancel(
        &self,
        task_id: &str,
        reason: Option<&str>,
    ) -> OaspResult<TaskCancelResult> {
        self.client().await?.task_cancel(task_id, reason).await
    }

    pub async fn engine_state(&self) -> OaspResult<EngineState> {
        let st = self.client().await?.engine_state().await?;
        *self
            .connector
            .latest_engine_state
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(st.clone());
        Ok(st)
    }

    pub fn cached_engine_state(&self) -> Option<EngineState> {
        self.connector
            .latest_engine_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_overloaded(&self) -> bool {
        let Some(state) = self.cached_engine_state() else {
            return false;
        };
        let replicas = state.effective_replicas();
        let matching: Vec<_> = replicas
            .iter()
            .filter(|r| r.models.is_empty() || r.models.iter().any(|m| m == self.model.as_ref()))
            .collect();
        !matching.is_empty() && matching.iter().all(|r| r.overload)
    }

    pub fn estimated_ttft_ms(&self, class: WorkloadClass) -> Option<u64> {
        let key = match class {
            WorkloadClass::Interactive => "interactive",
            WorkloadClass::Control => "control",
            WorkloadClass::Agent => "agent",
            WorkloadClass::Batch => "batch",
            WorkloadClass::Background => "background",
        };
        let state = self.cached_engine_state()?;
        let replicas = state.effective_replicas();
        replicas
            .iter()
            .filter(|r| r.models.is_empty() || r.models.iter().any(|m| m == self.model.as_ref()))
            .filter_map(|r| r.estimated_ttft_ms.get(key).copied())
            .min()
    }

    pub fn cached_kv_residency(&self, ctx_id: &str) -> Option<KvResidencyEvent> {
        self.connector
            .latest_kv_residency
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(ctx_id)
            .cloned()
    }

    pub fn http_client(&self) -> OaspResult<Option<OaspHttpClient>> {
        OaspHttpClient::from_endpoint(&self.connector.endpoint)
    }

    pub async fn kv_stats(&self) -> OaspResult<Option<OaspKvStatsResponse>> {
        let Some(http) = self.http_client()? else {
            return Ok(None);
        };
        Ok(Some(http.kv_stats().await?))
    }

    pub fn telemetry_metrics_json(&self) -> Option<serde_json::Value> {
        let state = self.cached_engine_state()?;
        let kv_tracked = self
            .connector
            .latest_kv_residency
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        Some(serde_json::json!({
            "protocol": "oasp",
            "model": self.model.as_ref(),
            "overloaded": self.is_overloaded(),
            "tracked_kv_residency_contexts": kv_tracked,
            "engine_state": state,
        }))
    }

    pub async fn subscribe_engine_state(&self) -> OaspResult<broadcast::Receiver<EngineState>> {
        Ok(self.client().await?.subscribe_engine_state())
    }

    pub async fn subscribe_kv_residency(
        &self,
    ) -> OaspResult<broadcast::Receiver<KvResidencyEvent>> {
        Ok(self.client().await?.subscribe_kv_residency())
    }
}
