//! OASP/1.0-draft LLM provider backed by `oasp-sdk` (WebSocket or Unix Domain Socket).
//!
//! Features:
//! - Persistent full-duplex multiplexed connection via [`oasp_sdk::OaspClient`]
//! - Transparent reconnect on closed socket or engine epoch rollover, with
//!   idempotent `task.submit` and `task.attach` replay recovery
//! - Automatic in-flight `task.cancel` when a stream or chat future is dropped
//! - Multi-peer-safe stateful prefix continuation (`ctx_id` + incremental `delta`)
//!   with automatic full-history fallback on `-32010` (`ContextNotFound`)
//! - Native streaming of text, reasoning, and tool calls (`tool_call_start`/
//!   `tool_call_args` and local `tool_call` frames)

use async_trait::async_trait;
use eyre::Result;
use futures::StreamExt;
use oasp_sdk::{
    Acl, CachePolicy, CtxHintParams, CtxHintState, GenerationParams, KvTier, OaspClient,
    OaspEndpoint, OaspError, OaspErrorCode, ReasoningEffort as OaspEffort, TaskEvent,
    TaskSubmitParams, TelemetryConfig, WorkloadClass,
};
use octos_core::{Message, MessageRole, ToolCall};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

mod group;
mod multimodal;
mod prefix;
mod session;
mod wire;
pub use group::OaspGroupHandle;
pub use multimodal::{OaspAsrResult, OaspEmbedder, OaspTtsResult};
use prefix::{PrefixKey, RawCallIdMap, RawCallIds, extend_anchor_raw_call_ids};
use session::{OaspCancelGuard, OaspConnector, next_idempotency_key};
pub use session::{
    OaspSessionHandle, OaspTaskScope, current_oasp_task_scope, with_oasp_task_scope,
};
use wire::{build_oasp_input_items, build_wire_tools, extract_instructions};

use crate::config::{CacheRetention, ChatConfig, ReasoningEffort, ResponseFormat, ToolChoice};
use crate::error::{LlmError, LlmErrorKind};
use crate::provider::{ApiStyle, LlmProvider};
use crate::types::{
    CacheLane, ChatResponse, ChatStream, ProviderMetadata, StopReason, StreamEvent, TokenUsage,
    ToolSpec,
};

const MAX_CONTINUATION_ENTRIES: usize = 128;
const MAX_MID_STREAM_REATTACHES: usize = 2;
const ENSURE_READY_TIMEOUT: Duration = Duration::from_secs(5);

// OASP/1.0-draft §13 application error codes are named variants on oasp_sdk::OaspErrorCode.

#[derive(Clone, Debug)]
pub(super) struct ContinuationAnchor {
    pub(super) ctx_id: String,
    engine_epoch_id: String,
    touched: Instant,
    raw_call_ids: RawCallIds,
}

#[derive(Clone)]
struct PendingContinuation {
    client: OaspClient,
    store: Arc<Mutex<HashMap<PrefixKey, ContinuationAnchor>>>,
    raw_call_ids: Arc<std::sync::Mutex<RawCallIdMap>>,
    inherited_raw_call_ids: RawCallIds,
    latest_ctx_id: Arc<std::sync::Mutex<Option<String>>>,
    engine_epoch_id: String,
    prefix_key_before_assistant: PrefixKey,
}

impl PendingContinuation {
    async fn invalidate_epoch(&self, stale_epoch: &str) {
        self.store
            .lock()
            .await
            .retain(|_, anchor| anchor.engine_epoch_id != stale_epoch);
    }

    fn update_client(&mut self, client: OaspClient) {
        self.client = client;
    }

    fn record_raw_call_ids(&self, tool_calls: &[ToolCall]) {
        if !tool_calls.is_empty() {
            self.raw_call_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record(tool_calls);
        }
    }

    async fn record(
        &self,
        output_ctx_id: &str,
        text: &str,
        reasoning: Option<&str>,
        tool_calls: &[ToolCall],
    ) {
        let key = self
            .prefix_key_before_assistant
            .chain_assistant(text, reasoning, tool_calls);
        let raw_call_ids = extend_anchor_raw_call_ids(&self.inherited_raw_call_ids, tool_calls);
        {
            let mut map = self.store.lock().await;
            if map.len() >= MAX_CONTINUATION_ENTRIES
                && let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, v)| v.touched)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
            map.insert(
                key,
                ContinuationAnchor {
                    ctx_id: output_ctx_id.to_string(),
                    engine_epoch_id: self.engine_epoch_id.clone(),
                    touched: Instant::now(),
                    raw_call_ids,
                },
            );
        }
        *self.latest_ctx_id.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(output_ctx_id.to_string());
        // Zero-RTT KV residency hint: when the turn ended with tool calls, tell
        // the OASP engine this context will be resumed after tool execution.
        if !tool_calls.is_empty() {
            send_tool_wait_hint(&self.client, output_ctx_id, 15_000);
        }
    }
}

/// LLM provider speaking `OASP/1.0-draft` over WebSocket (`ws://.../v1/oasp/ws`)
/// or Unix Domain Socket (`unix://~/.ominix/oasp.sock`).
pub struct OaspProvider {
    connector: OaspConnector,
    model: String,
    provider_label: String,
    default_class: WorkloadClass,
    default_priority: Option<u8>,
    default_acl: Option<Acl>,
    default_group_id: Option<String>,
    shared_ctx_id: Option<String>,
    default_seed: Option<i64>,
    temperature_override: Option<f64>,
    continuations: Arc<Mutex<HashMap<PrefixKey, ContinuationAnchor>>>,
    raw_call_ids: Arc<std::sync::Mutex<RawCallIdMap>>,
    latest_ctx_id: Arc<std::sync::Mutex<Option<String>>>,
}

impl OaspProvider {
    pub fn new(endpoint: OaspEndpoint, model: impl Into<String>) -> Self {
        let model = model.into();
        let connector = OaspConnector {
            endpoint,
            model: Arc::from(model.as_str()),
            rpc_timeout: Duration::from_secs(300),
            telemetry: TelemetryConfig {
                engine_state_interval_ms: Some(0),
                kv_residency_push: None,
            },
            client: Arc::new(Mutex::new(None)),
            discovered_context_window: Arc::new(AtomicU32::new(0)),
            latest_engine_state: Arc::new(std::sync::Mutex::new(None)),
            latest_kv_residency: Arc::new(std::sync::Mutex::new(HashMap::new())),
        };
        Self {
            connector,
            model,
            provider_label: "oasp".to_string(),
            default_class: WorkloadClass::Agent,
            default_priority: None,
            default_acl: None,
            default_group_id: None,
            shared_ctx_id: None,
            default_seed: None,
            temperature_override: None,
            continuations: Arc::new(Mutex::new(HashMap::new())),
            raw_call_ids: Arc::new(std::sync::Mutex::new(RawCallIdMap::default())),
            latest_ctx_id: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn from_url(
        base_url: &str,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Result<Self> {
        // `OaspEndpoint::parse` already redacts URL credentials and query tokens.
        let ep = OaspEndpoint::parse(base_url, api_key)
            .map_err(|e| eyre::eyre!("invalid OASP endpoint: {e}"))?;
        Ok(Self::new(ep, model))
    }

    pub fn with_provider_label(mut self, label: impl Into<String>) -> Self {
        self.provider_label = label.into();
        self
    }

    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.connector.rpc_timeout = timeout;
        self
    }

    pub fn with_schedule(mut self, class: WorkloadClass, priority: Option<u8>) -> Self {
        self.default_class = class;
        self.default_priority = priority;
        self
    }

    pub fn with_group_id(mut self, group_id: impl Into<String>) -> Self {
        let gid = group_id.into();
        self.default_group_id = (!gid.trim().is_empty()).then_some(gid);
        self
    }

    pub fn with_shared_ctx_id(mut self, ctx_id: impl Into<String>) -> Self {
        let cid = ctx_id.into();
        self.shared_ctx_id = (!cid.trim().is_empty()).then_some(cid);
        self
    }

    pub fn with_seed(mut self, seed: i64) -> Self {
        self.default_seed = Some(seed);
        self
    }

    pub fn with_temperature_override(mut self, temperature: f64) -> Self {
        self.temperature_override = Some(temperature);
        self
    }

    /// Apply optional process-level OASP group-racing & scheduling overrides from env vars:
    /// - `OASP_GROUP_ID`: fallback `group_id` when no in-process `OaspTaskScope` specifies one
    /// - `OASP_SHARED_CTX_ID`: pre-warmed Turn-1 root `ctx_id` (falls back to full history on `-32010`)
    /// - `OASP_SEED`: default sampling seed (`i64`) when `sampling_params.seed` is unset
    /// - `OASP_TEMPERATURE`: sampling temperature override (`f64`)
    /// - `OASP_SCHEDULE_CLASS`: `control` | `interactive` | `agent` | `batch` | `background`
    /// - `OASP_PRIORITY`: scheduling priority (`0..=255`)
    pub fn with_env_overrides(mut self) -> Self {
        if let Ok(v) = std::env::var("OASP_GROUP_ID") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                self.default_group_id = Some(trimmed.to_string());
            }
        }
        if let Ok(v) = std::env::var("OASP_SHARED_CTX_ID") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                self.shared_ctx_id = Some(trimmed.to_string());
            }
        }
        if let Ok(v) = std::env::var("OASP_SEED")
            && let Ok(seed) = v.trim().parse::<i64>()
        {
            self.default_seed = Some(seed);
        }
        if let Ok(v) = std::env::var("OASP_TEMPERATURE")
            && let Ok(temp) = v.trim().parse::<f64>()
            && temp.is_finite()
            && temp >= 0.0
        {
            self.temperature_override = Some(temp);
        }
        if let Ok(v) = std::env::var("OASP_SCHEDULE_CLASS") {
            match v.trim().to_ascii_lowercase().as_str() {
                "control" => self.default_class = WorkloadClass::Control,
                "interactive" => self.default_class = WorkloadClass::Interactive,
                "agent" => self.default_class = WorkloadClass::Agent,
                "batch" => self.default_class = WorkloadClass::Batch,
                "background" => self.default_class = WorkloadClass::Background,
                _ => {}
            }
        }
        if let Ok(v) = std::env::var("OASP_PRIORITY")
            && let Ok(prio) = v.trim().parse::<u8>()
        {
            self.default_priority = Some(prio);
        }
        self
    }

    pub fn with_principal(
        mut self,
        principal: impl Into<String>,
        max_priority: Option<u8>,
    ) -> Self {
        self.connector.endpoint = self
            .connector
            .endpoint
            .with_principal(principal, max_priority);
        self
    }

    pub fn with_default_acl(mut self, acl: Acl) -> Self {
        self.default_acl = Some(acl);
        self
    }

    pub fn with_telemetry(mut self, telemetry: TelemetryConfig) -> Self {
        self.connector.telemetry = telemetry;
        self
    }

    pub fn session_handle(&self) -> OaspSessionHandle {
        OaspSessionHandle {
            connector: self.connector.clone(),
            model: Arc::clone(&self.connector.model),
            continuations: Arc::clone(&self.continuations),
            latest_ctx_id: Arc::clone(&self.latest_ctx_id),
            default_acl: self.default_acl.clone(),
        }
    }

    pub fn endpoint(&self) -> &OaspEndpoint {
        &self.connector.endpoint
    }

    /// Return an active multiplexed `OaspClient`, connecting or reconnecting as needed.
    pub async fn client(&self) -> std::result::Result<OaspClient, OaspError> {
        self.connector.client().await
    }

    /// Emit a best-effort `ctx.hint(tool_wait)` notification on any active
    /// context handle so the OASP engine keeps KV warm while tools execute.
    pub async fn hint_tool_wait(&self, ctx_id: &str, eta_ms: u64) {
        if let Ok(client) = self.client().await {
            send_tool_wait_hint(&client, ctx_id, eta_ms);
        }
    }

    fn lane_label(&self) -> String {
        format!("{}/{}", self.provider_label, self.model)
    }

    fn map_oasp_error(&self, err: OaspError) -> LlmError {
        let label = self.lane_label();
        if let OaspError::HttpStatus { status, body } = err {
            return LlmError::from_status_with_label(status, &body, label)
                .with_api_style(ApiStyle::Oasp);
        }
        let (kind, msg) = match err {
            OaspError::HttpStatus { .. } => unreachable!(),
            OaspError::Rpc(rpc) => {
                let mut msg = format!("OASP RPC {}: {}", rpc.code, rpc.message);
                let kind = if rpc.kind() == OaspErrorCode::ReplayCursorExpired {
                    if let Some((earliest, latest)) = rpc.replay_bounds() {
                        msg.push_str(&format!(" (earliest_seq={earliest}, latest_seq={latest})"));
                    }
                    LlmErrorKind::StreamError
                } else {
                    let kind = LlmError::from_oasp_terminal(
                        Some(rpc.code),
                        "task.failed",
                        false,
                        false,
                        &rpc.message,
                    )
                    .kind;
                    match kind {
                        LlmErrorKind::ContextOverflow { .. }
                            if rpc.kind() == OaspErrorCode::ContextLengthExceeded =>
                        {
                            let field = |k: &str| {
                                rpc.data
                                    .as_ref()?
                                    .get(k)?
                                    .as_u64()
                                    .and_then(|v| u32::try_from(v).ok())
                            };
                            LlmErrorKind::ContextOverflow {
                                limit: field("context_window"),
                                used: field("token_count"),
                            }
                        }
                        LlmErrorKind::RateLimited { .. } => {
                            let retry_after_secs =
                                rpc.retry_after_ms().map(|ms| ms.div_ceil(1000).max(1));
                            LlmErrorKind::RateLimited { retry_after_secs }
                        }
                        other => other,
                    }
                };
                (kind, msg)
            }
            OaspError::Timeout => (LlmErrorKind::Timeout, "OASP request timed out".into()),
            OaspError::Closed => (LlmErrorKind::Network, "OASP connection closed".into()),
            OaspError::Transport(msg) => (LlmErrorKind::Network, msg),
            OaspError::Json(e) => (LlmErrorKind::StreamError, e.to_string()),
            OaspError::Protocol(msg) => (
                LlmErrorKind::InvalidRequest {
                    detail: msg.chars().take(200).collect(),
                },
                msg,
            ),
        };
        LlmError::new(kind, msg)
            .with_provider(label)
            .with_api_style(ApiStyle::Oasp)
    }

    async fn build_submit_plan(
        &self,
        client: &OaspClient,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
        allow_continuation: bool,
    ) -> (TaskSubmitParams, PendingContinuation, Option<PrefixKey>) {
        let instructions = extract_instructions(messages);
        let wire_tools = build_wire_tools(tools);
        let tools_json = serde_json::to_string(&wire_tools).unwrap_or_default();
        let non_system: Vec<(usize, &Message)> = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role != MessageRole::System)
            .collect();

        // Build exact structural prefix keys over non-system messages.
        let base_key = PrefixKey::root(&self.model, instructions.as_deref(), &tools_json);
        let mut prefix_keys = Vec::with_capacity(non_system.len() + 1);
        prefix_keys.push(base_key);
        for (_, msg) in &non_system {
            let next = prefix_keys.last().unwrap().extend(msg);
            prefix_keys.push(next);
        }

        let epoch = client.engine_epoch_id().to_string();
        let mut matched_ctx: Option<(String, usize, PrefixKey, RawCallIds)> = None;
        if allow_continuation
            && config.cache_retention != CacheRetention::None
            && non_system.len() > 1
        {
            let mut map = self.continuations.lock().await;
            // Search from longest strict prefix backwards for an active anchor.
            for split in (1..non_system.len()).rev() {
                let key = &prefix_keys[split];
                if let Some(anchor) = map.get_mut(key)
                    && anchor.engine_epoch_id == epoch
                {
                    anchor.touched = Instant::now();
                    matched_ctx = Some((
                        anchor.ctx_id.clone(),
                        split,
                        key.clone(),
                        Arc::clone(&anchor.raw_call_ids),
                    ));
                    break;
                }
            }
        }

        let scope = current_oasp_task_scope();
        let scope_root = config.media_scope_root.as_deref();
        let inherited_raw_call_ids = matched_ctx
            .as_ref()
            .map(|(_, _, _, raw)| Arc::clone(raw))
            .unwrap_or_else(|| {
                self.raw_call_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .snapshot()
            });
        let (ctx_id, delta_items, matched_key, effective_instructions) =
            if let Some((cid, split, key, _)) = matched_ctx {
                let start_orig_idx = non_system[split].0;
                let items = build_oasp_input_items(
                    messages,
                    start_orig_idx,
                    scope_root,
                    &inherited_raw_call_ids,
                );
                tracing::debug!(
                    ctx_id = %cid,
                    delta_messages = non_system.len() - split,
                    total_messages = non_system.len(),
                    "OASP incremental continuation active"
                );
                (Some(cid), items, Some(key), None)
            } else if allow_continuation
                && let Some(scoped_ctx) = scope.as_ref().and_then(|s| s.ctx_id.as_ref())
            {
                let skip = scope.as_ref().map_or(0, |s| s.skip_prefix_messages);
                let start_orig_idx = non_system
                    .get(skip)
                    .map_or(messages.len(), |(orig_idx, _)| *orig_idx);
                let items = build_oasp_input_items(
                    messages,
                    start_orig_idx,
                    scope_root,
                    &inherited_raw_call_ids,
                );
                (Some(scoped_ctx.clone()), items, None, None)
            } else if allow_continuation && let Some(ref shared_cid) = self.shared_ctx_id {
                let items =
                    build_oasp_input_items(messages, 0, scope_root, &inherited_raw_call_ids);
                tracing::debug!(
                    shared_ctx_id = %shared_cid,
                    delta_messages = items.len(),
                    "OASP chaining Turn 1 off shared_ctx_id"
                );
                (Some(shared_cid.clone()), items, None, None)
            } else {
                let items =
                    build_oasp_input_items(messages, 0, scope_root, &inherited_raw_call_ids);
                (None, items, None, instructions)
            };

        let schedule = session::resolve_schedule(
            config.schedule.as_ref(),
            scope.as_ref(),
            self.default_class,
            self.default_priority,
        );
        let cache_write = session::should_write_cache(config, schedule.class);
        let semantic_boundaries = config
            .prompt_cache_context
            .as_ref()
            .filter(|c| !c.semantic_boundaries.is_empty())
            .map(|c| {
                c.semantic_boundaries
                    .iter()
                    .filter_map(|cp| serde_json::to_value(cp).ok())
                    .collect::<Vec<_>>()
            });

        let generation = GenerationParams {
            max_output_tokens: config.max_tokens,
            temperature: self
                .temperature_override
                .or(config.temperature.map(f64::from)),
            top_p: config
                .sampling_params
                .as_ref()
                .and_then(|s| s.get("top_p"))
                .and_then(Value::as_f64),
            top_k: config
                .sampling_params
                .as_ref()
                .and_then(|s| s.get("top_k"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
            seed: config
                .sampling_params
                .as_ref()
                .and_then(|s| s.get("seed"))
                .and_then(Value::as_i64)
                .or(self.default_seed),
            stop: (!config.stop_sequences.is_empty()).then(|| config.stop_sequences.clone()),
            reasoning_effort: config.reasoning_effort.map(map_effort),
            tools: (!wire_tools.is_empty()).then_some(wire_tools),
            tool_choice: map_tool_choice(&config.tool_choice),
            output_constraint: map_response_format(config.response_format.as_ref()),
        };

        let params = TaskSubmitParams {
            idempotency_key: Some(next_idempotency_key()),
            modality: Some(oasp_sdk::Modality::Llm),
            model: Some(self.model.clone()),
            ctx_id,
            instructions: effective_instructions,
            delta: Some(Value::Array(delta_items)),
            group_id: scope
                .as_ref()
                .and_then(|s| s.group_id.clone())
                .or_else(|| self.default_group_id.clone()),
            schedule: Some(schedule),
            cache: Some(CachePolicy {
                read: Some(true),
                write: Some(cache_write),
                pin_ttl_ms: scope.as_ref().and_then(|s| s.pin_ttl_ms),
                on_complete: scope.as_ref().and_then(|s| s.on_complete),
                semantic_boundaries,
            }),
            generation: Some(generation),
            acl: scope
                .as_ref()
                .and_then(|s| s.acl.clone())
                .or_else(|| self.default_acl.clone()),
        };

        let pending = PendingContinuation {
            client: client.clone(),
            store: Arc::clone(&self.continuations),
            raw_call_ids: Arc::clone(&self.raw_call_ids),
            inherited_raw_call_ids,
            latest_ctx_id: Arc::clone(&self.latest_ctx_id),
            engine_epoch_id: epoch,
            prefix_key_before_assistant: prefix_keys.pop().unwrap(),
        };
        (params, pending, matched_key)
    }

    async fn submit_and_finalize(
        &self,
        client: &OaspClient,
        params: TaskSubmitParams,
    ) -> std::result::Result<oasp_sdk::TaskHandle, OaspError> {
        let handle = client.task_submit(params).await?;
        finalize_submitted_handle(client, handle, &self.model).await
    }

    async fn submit_with_recovery(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<(oasp_sdk::TaskHandle, PendingContinuation, OaspClient)> {
        let client = self
            .client()
            .await
            .map_err(|e| eyre::Report::new(self.map_oasp_error(e)))?;
        let (params, pending, matched_key) = self
            .build_submit_plan(&client, messages, tools, config, true)
            .await;
        match self.submit_and_finalize(&client, params.clone()).await {
            Ok(handle) => Ok((handle, pending, client)),
            Err(err)
                if err.rpc_code() == Some(OaspErrorCode::TaskNotFound)
                    || ((err.is_context_not_found() || is_context_overflow_error(&err))
                        && params.ctx_id.is_some()) =>
            {
                if let Some(key) = matched_key {
                    self.continuations.lock().await.remove(&key);
                }
                tracing::info!(
                    model = %self.model,
                    error = %err,
                    "OASP continuation rejected (expired ctx or context overflow); retrying with full history"
                );
                let (full_params, full_pending, _) = self
                    .build_submit_plan(&client, messages, tools, config, false)
                    .await;
                let handle = self
                    .submit_and_finalize(&client, full_params)
                    .await
                    .map_err(|e| eyre::Report::new(self.map_oasp_error(e)))?;
                Ok((handle, full_pending, client))
            }
            Err(OaspError::Closed | OaspError::Transport(_)) => {
                let reconnected = self
                    .client()
                    .await
                    .map_err(|e| eyre::Report::new(self.map_oasp_error(e)))?;
                let (retry_params, retry_pending) =
                    if reconnected.engine_epoch_id() == pending.engine_epoch_id {
                        let mut p = pending;
                        p.update_client(reconnected.clone());
                        (params, p)
                    } else {
                        pending.invalidate_epoch(&pending.engine_epoch_id).await;
                        let (full_params, full_pending, _) = self
                            .build_submit_plan(&reconnected, messages, tools, config, false)
                            .await;
                        (full_params, full_pending)
                    };
                let handle = self
                    .submit_and_finalize(&reconnected, retry_params)
                    .await
                    .map_err(|e| eyre::Report::new(self.map_oasp_error(e)))?;
                Ok((handle, retry_pending, reconnected))
            }
            Err(err) => Err(eyre::Report::new(self.map_oasp_error(err))),
        }
    }
}

#[async_trait]
impl LlmProvider for OaspProvider {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatResponse> {
        let (handle, mut pending, mut active_client) =
            self.submit_with_recovery(messages, tools, config).await?;
        let task_id = handle.task_id().to_string();
        let mut events = handle.events;
        let mut cancel_guard =
            OaspCancelGuard::new(active_client.clone(), task_id.clone(), "client_cancelled");
        let mut streamed_text = String::new();
        let mut streamed_reasoning = String::new();
        let mut tool_calls_map: Vec<(String, String, String, String)> = Vec::new();
        let mut terminal: Option<TaskEvent> = None;
        let mut last_seq: u64 = 0;
        let mut reattaches: usize = 0;

        loop {
            while let Some(ev) = events.next_event().await {
                if ev.seq > 0 {
                    if ev.seq <= last_seq {
                        continue;
                    }
                    last_seq = ev.seq;
                }
                match ev.event_type.as_str() {
                    "task.delta" => match ev.kind.as_deref() {
                        Some("text") => {
                            if let Some(d) = ev.delta.as_deref() {
                                streamed_text.push_str(d);
                            }
                        }
                        Some("reasoning") => {
                            if let Some(d) = oasp_reasoning_delta(&ev) {
                                streamed_reasoning.push_str(d);
                            }
                        }
                        Some("tool_call_start") => {
                            if let Some(fc) = ev.item.as_ref().and_then(parse_function_call_start) {
                                tool_calls_map.push(fc);
                            }
                        }
                        Some("tool_call_args") => {
                            if let Some(item_id) = ev.item_id.as_deref()
                                && let Some(delta) = ev.delta.as_deref()
                                && let Some(entry) =
                                    tool_calls_map.iter_mut().find(|(iid, cid, ..)| {
                                        (!iid.is_empty() && iid == item_id)
                                            || (!cid.is_empty() && cid == item_id)
                                    })
                            {
                                entry.3.push_str(delta);
                            }
                        }
                        Some("tool_call") => {
                            let item_id = ev.item_id.unwrap_or_default();
                            let call_id = ev
                                .call_id
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| item_id.clone());
                            let name = ev.name.unwrap_or_default();
                            let args = ev.arguments.unwrap_or_default();
                            let existing = tool_calls_map.iter_mut().find(|(iid, cid, ..)| {
                                (!item_id.is_empty() && iid == &item_id)
                                    || (!call_id.is_empty() && cid == &call_id)
                            });
                            if let Some(slot) = existing {
                                if !item_id.is_empty() {
                                    slot.0 = item_id;
                                }
                                if !call_id.is_empty() {
                                    slot.1 = call_id;
                                }
                                if !name.is_empty() {
                                    slot.2 = name;
                                }
                                if !args.is_empty() {
                                    slot.3 = args;
                                }
                            } else {
                                tool_calls_map.push((item_id, call_id, name, args));
                            }
                        }
                        _ => {}
                    },
                    "task.completed"
                    | "task.failed"
                    | "task.cancelled"
                    | "task.deadline_missed" => {
                        cancel_guard.disarm();
                        terminal = Some(ev);
                        break;
                    }
                    _ => {}
                }
            }
            if terminal.is_some() {
                break;
            }
            if !active_client.is_closed() || reattaches >= MAX_MID_STREAM_REATTACHES {
                break;
            }
            reattaches += 1;
            match try_reattach_task(&self.connector, &mut pending, &task_id, last_seq).await {
                Ok((new_client, attached)) => {
                    active_client = new_client.clone();
                    cancel_guard.update_client(new_client);
                    events = attached;
                }
                Err(err) => {
                    cancel_guard.disarm();
                    return Err(eyre::Report::new(self.map_oasp_error(err)));
                }
            }
        }

        let Some(done) = terminal else {
            return Err(eyre::Report::new(self.map_oasp_error(OaspError::Closed)));
        };

        if done.event_type != "task.completed" {
            let msg = terminal_event_message(&done);
            let err = LlmError::from_oasp_terminal(
                done.code,
                &done.event_type,
                done.is_overloaded_shed(),
                done.is_context_length_exceeded(),
                &msg,
            )
            .with_provider(self.lane_label())
            .with_api_style(ApiStyle::Oasp);
            return Err(eyre::Report::new(err));
        }

        log_completed_telemetry(&self.model, &task_id, &done);

        let from_text = done.completed_text();
        let final_text = if !from_text.is_empty() {
            from_text
        } else {
            streamed_text
        };
        let from_reason = oasp_completed_reasoning(&done);
        let final_reasoning = if !from_reason.is_empty() {
            from_reason
        } else {
            streamed_reasoning
        };

        let mut tool_calls = parse_output_tool_calls(done.output.as_deref());
        if tool_calls.is_empty() {
            tool_calls = materialize_tool_calls(
                tool_calls_map
                    .into_iter()
                    .map(|(_, id, name, args)| (id, name, args)),
            );
        }

        pending.record_raw_call_ids(&tool_calls);
        if let Some(out_ctx) = done.output_ctx_id.as_deref() {
            let reasoning = (!final_reasoning.is_empty()).then_some(final_reasoning.as_str());
            pending
                .record(out_ctx, &final_text, reasoning, &tool_calls)
                .await;
        }

        let stop_reason = oasp_stop_reason(!tool_calls.is_empty(), done.is_incomplete());
        let usage = map_usage(done.usage.as_ref());
        Ok(ChatResponse {
            content: (!final_text.is_empty()).then_some(final_text),
            reasoning_content: (!final_reasoning.is_empty()).then_some(final_reasoning),
            tool_calls,
            stop_reason,
            usage,
            provider_index: None,
        })
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<ChatStream> {
        let (handle, pending, active_client) =
            self.submit_with_recovery(messages, tools, config).await?;
        let task_id = handle.task_id().to_string();
        let stream = async_stream_from_task(
            task_id,
            handle.events,
            pending,
            self.connector.clone(),
            active_client,
        );
        Ok(Box::pin(stream))
    }

    async fn ensure_ready(&self) {
        if self
            .connector
            .discovered_context_window
            .load(Ordering::Relaxed)
            > 0
        {
            return;
        }
        match tokio::time::timeout(ENSURE_READY_TIMEOUT, self.connector.client()).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                tracing::debug!(
                    model = %self.model,
                    error = %err,
                    "OASP ensure_ready handshake deferred"
                );
            }
            Err(_) => {
                tracing::debug!(
                    model = %self.model,
                    timeout_secs = ENSURE_READY_TIMEOUT.as_secs(),
                    "OASP ensure_ready handshake timed out"
                );
            }
        }
    }

    fn context_window(&self) -> u32 {
        let discovered = self
            .connector
            .discovered_context_window
            .load(Ordering::Relaxed);
        if discovered > 0 {
            return discovered;
        }
        crate::context::context_window_tokens(&self.model)
    }

    fn max_output_tokens(&self) -> u32 {
        crate::context::max_output_tokens(&self.model)
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn provider_name(&self) -> &str {
        &self.provider_label
    }

    fn provider_metadata(&self) -> ProviderMetadata {
        let endpoint = self.connector.endpoint.http_origin();
        ProviderMetadata::new(self.provider_label.clone(), self.model.clone(), endpoint)
            .with_cache_lane(CacheLane::Residual)
    }

    fn supports_semantic_checkpoint_hints(&self) -> bool {
        true
    }

    fn hint_context_prefetch(&self) {
        self.session_handle()
            .spawn_hint_latest(CtxHintState::Prefetch, Some(0), Some(KvTier::L1));
    }

    fn drop_context_anchors(&self) {
        self.session_handle().spawn_drop_all_anchors_cascade();
    }

    fn oasp_session(&self) -> Option<OaspSessionHandle> {
        Some(self.session_handle())
    }

    fn export_metrics(&self) -> Option<Value> {
        self.session_handle().telemetry_metrics_json()
    }

    fn api_style(&self) -> Option<ApiStyle> {
        Some(ApiStyle::Oasp)
    }
}

async fn finalize_submitted_handle(
    client: &OaspClient,
    mut handle: oasp_sdk::TaskHandle,
    model: &str,
) -> std::result::Result<oasp_sdk::TaskHandle, OaspError> {
    if handle.submit.effective_schedule.clamped {
        tracing::warn!(
            model,
            task_id = %handle.submit.task_id,
            class = ?handle.submit.effective_schedule.class,
            priority = handle.submit.effective_schedule.priority,
            "OASP server clamped task schedule to principal ceiling"
        );
    }
    if handle.submit.deduplicated {
        let attached = client.task_attach(&handle.submit.task_id, 0).await?;
        tracing::info!(
            model,
            task_id = %handle.submit.task_id,
            replayed = attached.attach.replayed,
            "OASP deduplicated task.submit; attached stream from seq 0"
        );
        handle.events = attached.events;
    }
    Ok(handle)
}

async fn try_reattach_task(
    connector: &OaspConnector,
    pending: &mut PendingContinuation,
    task_id: &str,
    last_seq: u64,
) -> std::result::Result<(OaspClient, oasp_sdk::TaskStream), OaspError> {
    let reconnected = connector.client().await?;
    if reconnected.engine_epoch_id() != pending.engine_epoch_id {
        let old_epoch = pending.engine_epoch_id.clone();
        pending.invalidate_epoch(&old_epoch).await;
        return Err(OaspError::Transport(format!(
            "OASP engine restarted (epoch {old_epoch} -> {}); cannot reattach task {task_id}",
            reconnected.engine_epoch_id()
        )));
    }
    let attached = reconnected
        .task_attach(task_id, last_seq)
        .await
        .map_err(|err| {
            if err.rpc_code() == Some(OaspErrorCode::TaskNotFound) {
                OaspError::Transport(format!(
                    "OASP task {task_id} is gone on the server (-32011); cannot reattach"
                ))
            } else {
                err
            }
        })?;
    pending.update_client(reconnected.clone());
    tracing::info!(
        task_id,
        after_seq = last_seq,
        replayed = attached.attach.replayed,
        state = %attached.attach.state,
        "OASP stream reattached after transport disconnect"
    );
    Ok((reconnected, attached.events))
}

fn log_completed_telemetry(model: &str, task_id: &str, ev: &TaskEvent) {
    let kv_tier = ev.usage.as_ref().and_then(|u| u.kv_tier.as_ref());
    if let Some(timing) = ev.timing.as_ref() {
        tracing::debug!(
            model,
            task_id,
            ttft_ms = timing.ttft_ms,
            decode_ms = timing.decode_ms,
            total_ms = timing.total_ms,
            tok_per_s = timing.tok_per_s,
            kv_tier = ?kv_tier,
            "OASP task completed"
        );
    } else if kv_tier.is_some() {
        tracing::debug!(model, task_id, kv_tier = ?kv_tier, "OASP task completed");
    }
}

fn async_stream_from_task(
    task_id: String,
    mut events: oasp_sdk::TaskStream,
    mut pending: PendingContinuation,
    connector: OaspConnector,
    mut active_client: OaspClient,
) -> impl futures::Stream<Item = StreamEvent> + Send {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
    tokio::spawn(async move {
        let mut cancel_guard = OaspCancelGuard::new(
            active_client.clone(),
            task_id.clone(),
            "client_stream_dropped",
        );
        let mut tool_index_by_item_id: HashMap<String, usize> = HashMap::new();
        let mut next_tool_index: usize = 0;
        let mut acc_text = String::new();
        let mut acc_reasoning = String::new();
        let mut emitted_tools: Vec<(String, String, String)> = Vec::new();
        let mut finished = false;
        let mut last_seq: u64 = 0;
        let mut reattaches: usize = 0;

        loop {
            let maybe_ev = tokio::select! {
                biased;
                _ = tx.closed() => return,
                ev = events.next() => ev,
            };

            let Some(ev) = maybe_ev else {
                if finished {
                    break;
                }
                if active_client.is_closed() && reattaches < MAX_MID_STREAM_REATTACHES {
                    reattaches += 1;
                    let reattach_fut =
                        try_reattach_task(&connector, &mut pending, &task_id, last_seq);
                    let reattach_res = tokio::select! {
                        biased;
                        _ = tx.closed() => return,
                        res = reattach_fut => res,
                    };
                    match reattach_res {
                        Ok((new_client, attached)) => {
                            active_client = new_client.clone();
                            cancel_guard.update_client(new_client);
                            events = attached;
                            continue;
                        }
                        Err(err) => {
                            cancel_guard.disarm();
                            let _ = tx.send(StreamEvent::Error(format!(
                                "OASP stream closed before task.completed (reattach failed: {err})"
                            )));
                            return;
                        }
                    }
                }
                break;
            };

            if ev.seq > 0 {
                if ev.seq <= last_seq {
                    continue;
                }
                last_seq = ev.seq;
            }

            match ev.event_type.as_str() {
                "task.delta" => match ev.kind.as_deref() {
                    Some("text") => {
                        if let Some(delta) = ev.delta
                            && !delta.is_empty()
                        {
                            acc_text.push_str(&delta);
                            if tx.send(StreamEvent::TextDelta(delta)).is_err() {
                                return;
                            }
                        }
                    }
                    Some("reasoning") => {
                        if let Some(delta) = oasp_reasoning_delta(&ev) {
                            let delta = delta.to_string();
                            acc_reasoning.push_str(&delta);
                            if tx.send(StreamEvent::ReasoningDelta(delta)).is_err() {
                                return;
                            }
                        }
                    }
                    Some("tool_call_start") => {
                        if let Some((item_id, call_id, name, init_args)) =
                            ev.item.as_ref().and_then(parse_function_call_start)
                        {
                            let idx = next_tool_index;
                            next_tool_index += 1;
                            if !item_id.is_empty() {
                                tool_index_by_item_id.insert(item_id, idx);
                            }
                            emitted_tools.push((call_id.clone(), name.clone(), init_args.clone()));
                            if tx
                                .send(StreamEvent::ToolCallDelta {
                                    index: idx,
                                    id: Some(call_id),
                                    name: Some(name),
                                    arguments_delta: init_args,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Some("tool_call_args") => {
                        if let Some(item_id) = ev.item_id.as_deref()
                            && let Some(&idx) = tool_index_by_item_id.get(item_id)
                            && let Some(delta) = ev.delta
                        {
                            if let Some(slot) = emitted_tools.get_mut(idx) {
                                slot.2.push_str(&delta);
                            }
                            if tx
                                .send(StreamEvent::ToolCallDelta {
                                    index: idx,
                                    id: None,
                                    name: None,
                                    arguments_delta: delta,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Some("tool_call") => {
                        // `tool_call` may be the final full snapshot of a call already
                        // opened by `tool_call_start` / `tool_call_args`. Merge it into
                        // the existing slot and emit only arguments not yet streamed.
                        let iid = ev.item_id.unwrap_or_default();
                        let cid = ev.call_id.filter(|s| !s.is_empty());
                        let name = ev.name.unwrap_or_default();
                        let args = ev.arguments.unwrap_or_default();
                        let found = (!iid.is_empty())
                            .then(|| tool_index_by_item_id.get(&iid).copied())
                            .flatten()
                            .or_else(|| {
                                cid.as_deref().and_then(|c| {
                                    emitted_tools.iter().position(|(scid, _, _)| scid == c)
                                })
                            });
                        if let Some(idx) = found {
                            let prev_id = emitted_tools[idx].0.clone();
                            let prev_name = emitted_tools[idx].1.clone();
                            let prev_args = emitted_tools[idx].2.clone();
                            let emit_id = if prev_id.is_empty() {
                                cid.clone()
                            } else {
                                None
                            };
                            let emit_name = if prev_name.is_empty() && !name.is_empty() {
                                Some(name.clone())
                            } else {
                                None
                            };
                            let suffix = if args.starts_with(&prev_args) {
                                args[prev_args.len()..].to_string()
                            } else {
                                String::new()
                            };
                            if !iid.is_empty() {
                                tool_index_by_item_id.insert(iid, idx);
                            }
                            if let Some(c) = cid {
                                emitted_tools[idx].0 = c;
                            }
                            if !name.is_empty() {
                                emitted_tools[idx].1 = name;
                            }
                            emitted_tools[idx].2 = if args.is_empty() { prev_args } else { args };
                            if (!suffix.is_empty() || emit_id.is_some() || emit_name.is_some())
                                && tx
                                    .send(StreamEvent::ToolCallDelta {
                                        index: idx,
                                        id: emit_id,
                                        name: emit_name,
                                        arguments_delta: suffix,
                                    })
                                    .is_err()
                            {
                                return;
                            }
                        } else {
                            let call_id = cid
                                .or_else(|| (!iid.is_empty()).then(|| iid.clone()))
                                .unwrap_or_else(|| format!("call_{next_tool_index}"));
                            let idx = next_tool_index;
                            next_tool_index += 1;
                            if !iid.is_empty() {
                                tool_index_by_item_id.insert(iid, idx);
                            }
                            emitted_tools.push((call_id.clone(), name.clone(), args.clone()));
                            if tx
                                .send(StreamEvent::ToolCallDelta {
                                    index: idx,
                                    id: Some(call_id),
                                    name: Some(name),
                                    arguments_delta: args,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    _ => {}
                },
                "task.completed" => {
                    finished = true;
                    cancel_guard.disarm();
                    log_completed_telemetry(&connector.model, &task_id, &ev);
                    // Fallback: emit any function_call present in `output` that wasn't streamed.
                    let output_calls = parse_output_tool_calls(ev.output.as_deref());
                    if emitted_tools.is_empty() && !output_calls.is_empty() {
                        for tc in &output_calls {
                            let idx = next_tool_index;
                            next_tool_index += 1;
                            let args = serde_json::to_string(&tc.arguments).unwrap_or_default();
                            emitted_tools.push((tc.id.clone(), tc.name.clone(), args.clone()));
                            let _ = tx.send(StreamEvent::ToolCallDelta {
                                index: idx,
                                id: Some(tc.id.clone()),
                                name: Some(tc.name.clone()),
                                arguments_delta: args,
                            });
                        }
                    }
                    let final_text = if !acc_text.is_empty() {
                        acc_text.clone()
                    } else {
                        let fallback = ev.completed_text();
                        if !fallback.is_empty() {
                            let _ = tx.send(StreamEvent::TextDelta(fallback.clone()));
                        }
                        fallback
                    };
                    let final_reasoning = if !acc_reasoning.is_empty() {
                        acc_reasoning.clone()
                    } else {
                        let fallback = oasp_completed_reasoning(&ev);
                        if !fallback.is_empty() {
                            let _ = tx.send(StreamEvent::ReasoningDelta(fallback.clone()));
                        }
                        fallback
                    };
                    let final_calls = if !output_calls.is_empty() {
                        output_calls
                    } else {
                        materialize_tool_calls(emitted_tools.into_iter())
                    };
                    pending.record_raw_call_ids(&final_calls);
                    if let Some(out_ctx) = ev.output_ctx_id.as_deref() {
                        let reasoning =
                            (!final_reasoning.is_empty()).then_some(final_reasoning.as_str());
                        pending
                            .record(out_ctx, &final_text, reasoning, &final_calls)
                            .await;
                    }
                    if ev.usage.is_some() {
                        let _ = tx.send(StreamEvent::Usage(map_usage(ev.usage.as_ref())));
                    }
                    let stop = oasp_stop_reason(!final_calls.is_empty(), ev.is_incomplete());
                    let _ = tx.send(StreamEvent::Done(stop));
                    break;
                }
                "task.failed" | "task.cancelled" | "task.deadline_missed" => {
                    finished = true;
                    cancel_guard.disarm();
                    let _ = tx.send(StreamEvent::Error(LlmError::format_oasp_terminal(
                        ev.code,
                        &ev.event_type,
                        ev.is_overloaded_shed(),
                        ev.is_context_length_exceeded(),
                        &terminal_event_message(&ev),
                    )));
                    break;
                }
                _ => {}
            }
        }
        if !finished {
            cancel_guard.disarm();
            let _ = tx.send(StreamEvent::Error(
                "OASP stream closed before task.completed".into(),
            ));
        }
    });
    tokio_stream_from_rx(rx)
}

fn send_tool_wait_hint(client: &OaspClient, ctx_id: &str, eta_ms: u64) {
    let _ = client.ctx_hint_notify(CtxHintParams {
        ctx_id: ctx_id.to_string(),
        state: CtxHintState::ToolWait,
        eta_ms: Some(eta_ms),
        target_tier: Some(oasp_sdk::KvTier::L1),
    });
}

fn materialize_tool_calls(items: impl Iterator<Item = (String, String, String)>) -> Vec<ToolCall> {
    items
        .map(|(id, name, raw_args)| ToolCall {
            id,
            name,
            arguments: serde_json::from_str(&raw_args).unwrap_or_else(|_| json!({})),
            metadata: None,
        })
        .collect()
}

fn str_field<'a>(item: &'a Value, key: &str) -> &'a str {
    item.get(key).and_then(Value::as_str).unwrap_or("")
}

fn parse_function_call_start(item: &Value) -> Option<(String, String, String, String)> {
    (str_field(item, "type") == "function_call").then(|| {
        let item_id = str_field(item, "id").to_string();
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or(&item_id)
            .to_string();
        (
            item_id,
            call_id,
            str_field(item, "name").to_string(),
            str_field(item, "arguments").to_string(),
        )
    })
}

fn oasp_reasoning_delta(ev: &TaskEvent) -> Option<&str> {
    ev.delta
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| ev.reasoning_content.as_deref().filter(|s| !s.is_empty()))
}

fn oasp_completed_reasoning(ev: &TaskEvent) -> String {
    match ev.reasoning_content.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => ev.completed_reasoning(),
    }
}

fn is_context_overflow_error(err: &OaspError) -> bool {
    if err.is_context_length_exceeded() {
        return true;
    }
    let msg = match err {
        OaspError::Rpc(rpc) => rpc.message.as_str(),
        OaspError::HttpStatus { body, .. } => body.as_str(),
        _ => return false,
    };
    LlmError::is_context_overflow_message(msg) || msg.to_ascii_lowercase().contains("too large")
}

fn oasp_stop_reason(has_tool_calls: bool, incomplete: bool) -> StopReason {
    if incomplete {
        StopReason::MaxTokens
    } else if has_tool_calls {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    }
}

fn terminal_event_message(ev: &TaskEvent) -> String {
    ev.message
        .clone()
        .or_else(|| ev.reason.clone())
        .unwrap_or_else(|| format!("OASP task ended with {}", ev.event_type))
}

fn map_response_format(rf: Option<&ResponseFormat>) -> Option<Value> {
    match rf? {
        ResponseFormat::Text => None,
        ResponseFormat::JsonObject => Some(json!({ "type": "json_object" })),
        ResponseFormat::JsonSchema {
            name,
            schema,
            strict,
        } => Some(json!({
            "type": "json_schema",
            "name": name,
            "schema": schema,
            "strict": strict,
        })),
    }
}

fn tokio_stream_from_rx(
    rx: tokio::sync::mpsc::UnboundedReceiver<StreamEvent>,
) -> impl futures::Stream<Item = StreamEvent> + Send {
    futures::stream::unfold(
        rx,
        |mut rx| async move { rx.recv().await.map(|ev| (ev, rx)) },
    )
}

fn map_effort(effort: ReasoningEffort) -> OaspEffort {
    match effort {
        ReasoningEffort::Disabled => OaspEffort::None,
        ReasoningEffort::Low => OaspEffort::Low,
        ReasoningEffort::Medium => OaspEffort::Medium,
        ReasoningEffort::High => OaspEffort::High,
        ReasoningEffort::Max => OaspEffort::Max,
    }
}

fn map_tool_choice(choice: &ToolChoice) -> Option<Value> {
    match choice {
        ToolChoice::Auto => None,
        ToolChoice::None => Some(json!("none")),
        ToolChoice::Required => Some(json!("required")),
        ToolChoice::Specific { name } => Some(json!({"type": "function", "name": name})),
    }
}

fn map_usage(usage: Option<&oasp_sdk::TaskUsage>) -> TokenUsage {
    let Some(u) = usage else {
        return TokenUsage::default();
    };
    let cached = u.input_tokens_details.cached_tokens as u32;
    let cache_write = u.input_tokens_details.cache_write_tokens as u32;
    let raw_in = u.input_tokens as u32;
    TokenUsage {
        input_tokens: raw_in.saturating_sub(cached).saturating_sub(cache_write),
        output_tokens: u.output_tokens as u32,
        reasoning_tokens: u.output_tokens_details.reasoning_tokens as u32,
        cache_read_tokens: cached,
        cache_write_tokens: cache_write,
        ..Default::default()
    }
}

fn parse_output_tool_calls(output: Option<&[Value]>) -> Vec<ToolCall> {
    output
        .unwrap_or_default()
        .iter()
        .filter(|item| str_field(item, "type") == "function_call")
        .filter_map(|item| {
            let name = str_field(item, "name");
            if name.is_empty() {
                return None;
            }
            let id = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let arguments = match item.get("arguments") {
                Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                Some(v) if v.is_object() => v.clone(),
                _ => json!({}),
            };
            Some(ToolCall {
                id,
                name: name.to_string(),
                arguments,
                metadata: None,
            })
        })
        .collect()
}

#[cfg(test)]
#[cfg(unix)]
mod group_override_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    #[tokio::test]
    async fn oasp_provider_propagates_group_shared_ctx_seed_and_non_retriable_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("oasp_group_overrides.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let captured_submits: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let submits_bg = Arc::clone(&captured_submits);

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            let mut turn = 0usize;
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req.get("id").cloned().unwrap_or(Value::Null);
                match req["method"].as_str().unwrap_or("") {
                    "oasp/hello" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocol": "oasp/1.0-draft",
                                "engine_epoch_id": "ep_group_override",
                                "principal_id": "unix:test",
                                "accepted_profiles": ["oasp.core.v1", "oasp.group.v1"],
                                "limits": {
                                    "replay_capacity_events": 128,
                                    "replay_ttl_ms": 300000,
                                    "idempotency_ttl_ms": 900000,
                                    "max_class": "interactive",
                                    "max_priority": 255
                                },
                                "models": [{"id": "glm-5.3", "modality": "llm", "context_window": 92800}]
                            }
                        });
                        w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                    }
                    "task.submit" => {
                        turn += 1;
                        submits_bg.lock().await.push(req["params"].clone());
                        let raw = req["params"].to_string();
                        if raw.contains("group closed") {
                            let err = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {"code": -32014, "message": "group 'grp_race_1' is closed"}
                            });
                            w.write_all(format!("{err}\n").as_bytes()).await.unwrap();
                            continue;
                        }
                        if raw.contains("force overflow") && req["params"].get("ctx_id").is_some() {
                            let err = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {"code": -32015, "message": "context_length_exceeded"}
                            });
                            w.write_all(format!("{err}\n").as_bytes()).await.unwrap();
                            continue;
                        }
                        let tid = format!("tsk_ov_{turn}");
                        let out_ctx = format!("ctx_ov_{turn}");
                        let ack = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "task_id": tid,
                                "state": "queued",
                                "deduplicated": false,
                                "effective_schedule": {
                                    "class": "interactive",
                                    "priority": 210,
                                    "preemptible": false,
                                    "clamped": false
                                }
                            }
                        });
                        w.write_all(format!("{ack}\n").as_bytes()).await.unwrap();
                        let done = json!({
                            "jsonrpc": "2.0",
                            "method": "task/event",
                            "params": {
                                "task_id": tid,
                                "seq": 1,
                                "type": "task.completed",
                                "status": "completed",
                                "output_ctx_id": out_ctx,
                                "output": [{
                                    "type": "message",
                                    "role": "assistant",
                                    "content": [{"type": "output_text", "text": format!("reply {turn}")}]
                                }]
                            }
                        });
                        w.write_all(format!("{done}\n").as_bytes()).await.unwrap();
                    }
                    _ => {}
                }
            }
        });

        let endpoint = OaspEndpoint::parse(&format!("unix://{}", sock.display()), None).unwrap();
        let provider = OaspProvider::new(endpoint, "glm-5.3")
            .with_group_id("grp_race_1")
            .with_shared_ctx_id("ctx_shared_root")
            .with_seed(777)
            .with_temperature_override(0.65)
            .with_schedule(WorkloadClass::Interactive, Some(210));

        let mut messages = vec![
            Message::system("system instructions already in shared_ctx"),
            Message::user("solve benchmark"),
        ];

        let r1 = provider
            .chat(&messages, &[], &ChatConfig::default())
            .await
            .unwrap();
        assert_eq!(r1.content.as_deref(), Some("reply 1"));

        messages.push(Message::assistant("reply 1"));
        messages.push(Message::user("follow up"));
        let r2 = provider
            .chat(&messages, &[], &ChatConfig::default())
            .await
            .unwrap();
        assert_eq!(r2.content.as_deref(), Some("reply 2"));

        messages.push(Message::assistant("reply 2"));
        messages.push(Message::user("group closed probe"));
        let err = provider
            .chat(&messages, &[], &ChatConfig::default())
            .await
            .unwrap_err();
        let llm_err = err.downcast_ref::<LlmError>().expect("LlmError");
        assert!(matches!(llm_err.kind, LlmErrorKind::InvalidRequest { .. }));
        assert!(!llm_err.is_retryable());
        messages.pop();
        messages.push(Message::user("continue after refusal"));
        let r4 = provider
            .chat(&messages, &[], &ChatConfig::default())
            .await
            .unwrap();
        assert_eq!(r4.content.as_deref(), Some("reply 4"));

        let submits = captured_submits.lock().await;
        assert_eq!(submits.len(), 4);
        assert_eq!(submits[0]["group_id"], "grp_race_1");
        assert_eq!(submits[0]["ctx_id"], "ctx_shared_root");
        assert!(submits[0].get("instructions").is_none());
        assert_eq!(submits[0]["generation"]["seed"], 777);
        assert!((submits[0]["generation"]["temperature"].as_f64().unwrap() - 0.65).abs() < 1e-4);
        assert_eq!(submits[0]["schedule"]["class"], "interactive");
        assert_eq!(submits[0]["schedule"]["priority"], 210);
        assert_eq!(submits[0]["cache"]["read"], true);
        assert_eq!(submits[0]["cache"]["write"], true);

        assert_eq!(submits[1]["group_id"], "grp_race_1");
        assert_eq!(submits[1]["ctx_id"], "ctx_ov_1");
        assert_eq!(submits[2]["ctx_id"], "ctx_ov_2");
        assert_eq!(submits[3]["ctx_id"], "ctx_ov_2");
        drop(submits);

        assert!(provider.session_handle().latest_ctx_id().is_some());
        provider.drop_context_anchors();
        assert!(provider.session_handle().latest_ctx_id().is_none());
        assert!(provider.continuations.try_lock().unwrap().is_empty());

        // Explicit scoped ctx_id continuation carries only non-system input and
        // omits instructions; cache read stays enabled when cache writes are off.
        let r5 = with_oasp_task_scope(
            OaspTaskScope {
                ctx_id: Some("ctx_explicit_root".to_string()),
                ..Default::default()
            },
            provider.chat(&messages, &[], &ChatConfig::default()),
        )
        .await
        .unwrap();
        assert_eq!(r5.content.as_deref(), Some("reply 5"));
        let cfg_no_write = ChatConfig {
            cache_retention: CacheRetention::None,
            ..Default::default()
        };
        messages.push(Message::assistant("reply 5"));
        messages.push(Message::user("no cache write"));
        let r6 = provider.chat(&messages, &[], &cfg_no_write).await.unwrap();
        assert_eq!(r6.content.as_deref(), Some("reply 6"));
        messages.push(Message::assistant("reply 6"));
        messages.push(Message::user("force overflow retry"));
        let r8 = with_oasp_task_scope(
            OaspTaskScope {
                ctx_id: Some("ctx_overflow_root".to_string()),
                ..Default::default()
            },
            provider.chat(&messages, &[], &ChatConfig::default()),
        )
        .await
        .unwrap();
        assert_eq!(r8.content.as_deref(), Some("reply 8"));
        let submits = captured_submits.lock().await;
        assert_eq!(submits.len(), 8);
        assert_eq!(submits[4]["ctx_id"], "ctx_explicit_root");
        assert!(submits[4].get("instructions").is_none());
        assert_eq!(submits[5]["cache"]["read"], true);
        assert_eq!(submits[5]["cache"]["write"], false);
        assert!(submits[6]["ctx_id"].is_string());
        assert!(submits[7].get("ctx_id").is_none());
        assert!(submits[7].get("instructions").is_some());

        server.abort();
    }

    #[test]
    fn terminal_and_stream_error_kinds_follow_protocol_codes() {
        let check = |code: i32, ty: &str, msg: &str| {
            let e = LlmError::from_oasp_terminal(Some(code), ty, false, false, msg);
            let s = LlmError::format_oasp_terminal(Some(code), ty, false, false, msg);
            assert_eq!(e.kind, LlmError::from_oasp_stream_message(&s).unwrap().kind);
            e.kind
        };
        assert!(matches!(
            check(-32021, "task.cancelled", "shed"),
            LlmErrorKind::RateLimited { .. }
        ));
        assert!(matches!(
            check(-32003, "task.failed", "denied"),
            LlmErrorKind::Authentication
        ));
        assert!(matches!(
            check(-32022, "task.failed", "full"),
            LlmErrorKind::ContextOverflow { .. }
        ));
        assert!(matches!(
            check(-32602, "task.failed", "prompt too large"),
            LlmErrorKind::ContextOverflow { .. }
        ));
        assert!(matches!(
            check(-32014, "task.failed", "closed"),
            LlmErrorKind::InvalidRequest { .. }
        ));
        assert!(matches!(
            check(-32099, "task.failed", "upstream"),
            LlmErrorKind::ServerError { status: 502 }
        ));
        let deadline =
            LlmError::format_oasp_terminal(None, "task.deadline_missed", false, false, "late");
        assert!(matches!(
            LlmError::from_oasp_stream_message(&deadline).unwrap().kind,
            LlmErrorKind::Timeout
        ));
        let cancel =
            LlmError::format_oasp_terminal(None, "task.cancelled", false, false, "group won");
        assert!(cancel.starts_with("OASP task cancelled:"));
        assert!(
            !LlmError::from_oasp_stream_message(&cancel)
                .unwrap()
                .is_retryable()
        );
        let plain = LlmError::format_oasp_terminal(None, "task.failed", false, false, "boom");
        assert!(plain.starts_with("OASP server error:"));
        assert!(matches!(
            LlmError::from_oasp_stream_message(&plain).unwrap().kind,
            LlmErrorKind::ServerError { status: 502 }
        ));
        let too_large =
            LlmError::format_oasp_terminal(None, "task.failed", false, false, "input too large");
        assert!(matches!(
            LlmError::from_oasp_stream_message(&too_large).unwrap().kind,
            LlmErrorKind::ContextOverflow { .. }
        ));
        let overloaded = LlmError::format_oasp_terminal(None, "task.failed", true, false, "busy");
        assert!(matches!(
            LlmError::from_oasp_stream_message(&overloaded)
                .unwrap()
                .kind,
            LlmErrorKind::RateLimited { .. }
        ));
        assert!(matches!(
            check(-32020, "task.deadline_missed", "late"),
            LlmErrorKind::Timeout
        ));
    }

    #[tokio::test]
    async fn oasp_stream_merges_tool_call_snapshot_and_reads_reasoning_content() {
        use futures::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("oasp_stream.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            let mut turn = 0usize;
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req.get("id").cloned().unwrap_or(Value::Null);
                if req["method"] == "oasp/hello" {
                    let resp = json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {
                            "protocol": "oasp/1.0-draft", "engine_epoch_id": "ep_stream",
                            "principal_id": "unix:test", "accepted_profiles": ["oasp.core.v1"],
                            "limits": {"replay_capacity_events": 128, "replay_ttl_ms": 300000,
                                "idempotency_ttl_ms": 900000, "max_class": "interactive", "max_priority": 255},
                            "models": [{"id": "glm-5.3", "modality": "llm", "context_window": 92800}]
                        }
                    });
                    w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                    continue;
                }
                if req["method"] != "task.submit" {
                    continue;
                }
                turn += 1;
                let tid = format!("tsk_stream_{turn}");
                let ack = json!({"jsonrpc": "2.0", "id": id, "result": {
                    "task_id": tid, "state": "queued", "deduplicated": false,
                    "effective_schedule": {"class": "interactive", "priority": 200,
                        "preemptible": false, "clamped": false}
                }});
                w.write_all(format!("{ack}\n").as_bytes()).await.unwrap();
                let events: Vec<Value> = if turn == 1 {
                    vec![
                        json!({"jsonrpc": "2.0", "method": "task/event", "params": {"task_id": tid, "seq": 1, "type": "task.delta", "kind": "reasoning", "reasoning_content": "think-a"}}),
                        json!({"jsonrpc": "2.0", "method": "task/event", "params": {"task_id": tid, "seq": 2, "type": "task.delta", "kind": "tool_call_start", "item": {"type": "function_call", "id": "it_1", "call_id": "call_1", "name": "lookup", "arguments": "{\"q\":"}}}),
                        json!({"jsonrpc": "2.0", "method": "task/event", "params": {"task_id": tid, "seq": 3, "type": "task.delta", "kind": "tool_call_args", "item_id": "it_1", "delta": "\"x\"}"}}),
                        json!({"jsonrpc": "2.0", "method": "task/event", "params": {"task_id": tid, "seq": 4, "type": "task.delta", "kind": "tool_call", "item_id": "it_1", "call_id": "call_1", "name": "lookup", "arguments": "{\"q\":\"x\"}"}}),
                        json!({"jsonrpc": "2.0", "method": "task/event", "params": {"task_id": tid, "seq": 5, "type": "task.completed", "status": "incomplete", "finish_reason": "length", "output_ctx_id": "ctx_stream_1", "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "partial"}]}]}}),
                    ]
                } else {
                    vec![
                        json!({"jsonrpc": "2.0", "method": "task/event", "params": {"task_id": tid, "seq": 1, "type": "task.completed", "status": "completed", "output_ctx_id": "ctx_stream_2", "reasoning_content": "final-reason", "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}]}}),
                    ]
                };
                for ev in events {
                    w.write_all(format!("{ev}\n").as_bytes()).await.unwrap();
                }
            }
        });

        let endpoint = OaspEndpoint::parse(&format!("unix://{}", sock.display()), None).unwrap();
        let provider = OaspProvider::new(endpoint, "glm-5.3");
        let mut stream = provider
            .chat_stream(&[Message::user("hi")], &[], &ChatConfig::default())
            .await
            .unwrap();
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut tools: Vec<(Option<String>, Option<String>, String)> = Vec::new();
        let mut done = None;
        while let Some(ev) = stream.next().await {
            match ev {
                StreamEvent::TextDelta(d) => text.push_str(&d),
                StreamEvent::ReasoningDelta(d) => reasoning.push_str(&d),
                StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_delta,
                } => {
                    while tools.len() <= index {
                        tools.push((None, None, String::new()));
                    }
                    if let Some(id) = id {
                        tools[index].0 = Some(id);
                    }
                    if let Some(name) = name {
                        tools[index].1 = Some(name);
                    }
                    tools[index].2.push_str(&arguments_delta);
                }
                StreamEvent::Done(reason) => done = Some(reason),
                StreamEvent::Error(e) => panic!("stream error: {e}"),
                _ => {}
            }
        }
        assert_eq!(reasoning, "think-a");
        assert_eq!(text, "partial");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].0.as_deref(), Some("call_1"));
        assert_eq!(tools[0].1.as_deref(), Some("lookup"));
        assert_eq!(tools[0].2, "{\"q\":\"x\"}");
        assert_eq!(done, Some(StopReason::MaxTokens));
        assert_eq!(
            provider.session_handle().latest_ctx_id().as_deref(),
            Some("ctx_stream_1")
        );

        let mut stream = provider
            .chat_stream(&[Message::user("second")], &[], &ChatConfig::default())
            .await
            .unwrap();
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut done = None;
        while let Some(ev) = stream.next().await {
            match ev {
                StreamEvent::TextDelta(d) => text.push_str(&d),
                StreamEvent::ReasoningDelta(d) => reasoning.push_str(&d),
                StreamEvent::Done(reason) => done = Some(reason),
                StreamEvent::Error(e) => panic!("stream error: {e}"),
                _ => {}
            }
        }
        assert_eq!(reasoning, "final-reason");
        assert_eq!(text, "done");
        assert_eq!(done, Some(StopReason::EndTurn));
        assert_eq!(
            provider.session_handle().latest_ctx_id().as_deref(),
            Some("ctx_stream_2")
        );
        server.abort();
    }

    #[test]
    fn map_oasp_error_classifies_context_overflow_messages_across_rpc_codes() {
        let endpoint = OaspEndpoint::parse("http://127.0.0.1:8088", None).unwrap();
        let provider = OaspProvider::new(endpoint, "DeepSeek-V4.1-Flash");
        for (code, message) in [
            (-32015, "context length exceeded"),
            (-32022, "window exceeded"),
            (
                -32602,
                "Prompt has 110496 tokens, which exceeds max_model_len=110464",
            ),
            (
                -32603,
                "upstream failed: context_length_exceeded (110496 > 110464)",
            ),
        ] {
            let err = provider.map_oasp_error(OaspError::Rpc(oasp_sdk::RpcError {
                code,
                message: message.to_string(),
                data: None,
            }));
            assert!(
                matches!(err.kind, LlmErrorKind::ContextOverflow { .. }),
                "expected ContextOverflow for code={code} message={message:?}, got {:?}",
                err.kind
            );
        }
    }
}
