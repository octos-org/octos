//! OASP/1.0-draft LLM provider backed by `oasp-sdk` (WebSocket or Unix Domain Socket).
//!
//! Features:
//! - Persistent full-duplex multiplexed connection via [`oasp_sdk::OaspClient`]
//! - Transparent reconnect on closed socket or engine epoch rollover
//! - Multi-peer-safe stateful prefix continuation (`ctx_id` + incremental `delta`)
//!   with automatic full-history fallback on `-32010` (`ContextNotFound`)
//! - Native streaming of text, reasoning, and tool calls (`tool_call_start`/
//!   `tool_call_args` and local `tool_call` frames)

use async_trait::async_trait;
use eyre::Result;
use futures::StreamExt;
use oasp_sdk::{
    CachePolicy, ClientInfo, CtxHintParams, CtxHintState, DEFAULT_PROFILES, GenerationParams,
    HelloParams, OaspClient, OaspEndpoint, OaspError, OaspErrorCode, ReasoningEffort as OaspEffort,
    Schedule, TaskEvent, TaskSubmitParams, TelemetryConfig, WorkloadClass,
};
use octos_core::{Message, MessageRole, ToolCall};
use serde_json::{Value, json};
use std::collections::{HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use crate::config::{CacheRetention, ChatConfig, ReasoningEffort, ToolChoice};
use crate::error::{LlmError, LlmErrorKind};
use crate::provider::{ApiStyle, LlmProvider};
use crate::types::{
    CacheLane, ChatResponse, ChatStream, ProviderMetadata, StopReason, StreamEvent, TokenUsage,
    ToolSpec,
};

const MAX_CONTINUATION_ENTRIES: usize = 128;

#[derive(Clone, Debug)]
struct ContinuationAnchor {
    ctx_id: String,
    engine_epoch_id: String,
    touched: Instant,
}

#[derive(Clone)]
struct PendingContinuation {
    client: OaspClient,
    store: Arc<Mutex<HashMap<PrefixKey, ContinuationAnchor>>>,
    engine_epoch_id: String,
    prefix_key_before_assistant: PrefixKey,
}

impl PendingContinuation {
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
                },
            );
        }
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
    endpoint: OaspEndpoint,
    model: String,
    provider_label: String,
    rpc_timeout: Duration,
    default_class: WorkloadClass,
    default_priority: Option<u8>,
    client: Arc<Mutex<Option<OaspClient>>>,
    continuations: Arc<Mutex<HashMap<PrefixKey, ContinuationAnchor>>>,
    discovered_context_window: AtomicU32,
}

impl OaspProvider {
    pub fn new(endpoint: OaspEndpoint, model: impl Into<String>) -> Self {
        Self {
            endpoint,
            model: model.into(),
            provider_label: "oasp".to_string(),
            rpc_timeout: Duration::from_secs(300),
            default_class: WorkloadClass::Agent,
            default_priority: None,
            client: Arc::new(Mutex::new(None)),
            continuations: Arc::new(Mutex::new(HashMap::new())),
            discovered_context_window: AtomicU32::new(0),
        }
    }

    pub fn from_url(
        base_url: &str,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Result<Self> {
        let ep = OaspEndpoint::parse(base_url, api_key)
            .map_err(|e| eyre::eyre!("invalid OASP endpoint '{base_url}': {e}"))?;
        Ok(Self::new(ep, model))
    }

    pub fn with_provider_label(mut self, label: impl Into<String>) -> Self {
        self.provider_label = label.into();
        self
    }

    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    pub fn with_schedule(mut self, class: WorkloadClass, priority: Option<u8>) -> Self {
        self.default_class = class;
        self.default_priority = priority;
        self
    }

    pub fn endpoint(&self) -> &OaspEndpoint {
        &self.endpoint
    }

    /// Return an active multiplexed `OaspClient`, connecting or reconnecting as needed.
    pub async fn client(&self) -> std::result::Result<OaspClient, OaspError> {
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
            telemetry: Some(TelemetryConfig {
                engine_state_interval_ms: Some(0),
                kv_residency_push: None,
            }),
        };
        let connected =
            OaspClient::connect_with_timeout(self.endpoint.clone(), hello, self.rpc_timeout)
                .await?;
        if let Some(win) = connected
            .hello()
            .models
            .iter()
            .find(|m| m.id == self.model)
            .or_else(|| connected.hello().models.first())
            .and_then(|m| m.context_window)
            && win > 0
        {
            self.discovered_context_window
                .store(win.min(u64::from(u32::MAX)) as u32, Ordering::Relaxed);
        }
        *guard = Some(connected.clone());
        Ok(connected)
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
                let kind = match rpc.kind() {
                    OaspErrorCode::PermissionDenied => LlmErrorKind::Authentication,
                    OaspErrorCode::InvalidParams | OaspErrorCode::UnsupportedModality => {
                        LlmErrorKind::InvalidRequest {
                            detail: rpc.message.chars().take(200).collect(),
                        }
                    }
                    OaspErrorCode::DeadlineMissed => LlmErrorKind::Timeout,
                    OaspErrorCode::ContextLengthExceeded => LlmErrorKind::ContextOverflow {
                        limit: None,
                        used: None,
                    },
                    OaspErrorCode::UpstreamError | OaspErrorCode::InternalError => {
                        let lower = rpc.message.to_ascii_lowercase();
                        if LlmError::is_context_overflow_message(&rpc.message)
                            || lower.contains("too large")
                        {
                            LlmErrorKind::ContextOverflow {
                                limit: None,
                                used: None,
                            }
                        } else {
                            LlmErrorKind::ServerError { status: 502 }
                        }
                    }
                    _ => LlmErrorKind::Provider {
                        code: Some(rpc.code.to_string()),
                    },
                };
                (kind, format!("OASP RPC {}: {}", rpc.code, rpc.message))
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
        let mut matched_ctx: Option<(String, usize, PrefixKey)> = None;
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
                    matched_ctx = Some((anchor.ctx_id.clone(), split, key.clone()));
                    break;
                }
            }
        }

        let scope_root = config.media_scope_root.as_deref();
        let (ctx_id, delta_items, matched_key) = if let Some((cid, split, key)) = matched_ctx {
            let start_orig_idx = non_system[split].0;
            let items = build_oasp_input_items(messages, start_orig_idx, scope_root);
            tracing::debug!(
                ctx_id = %cid,
                delta_messages = non_system.len() - split,
                total_messages = non_system.len(),
                "OASP incremental continuation active"
            );
            (Some(cid), items, Some(key))
        } else {
            let items = build_oasp_input_items(messages, 0, scope_root);
            (None, items, None)
        };

        let cache_write = config.cache_retention != CacheRetention::None;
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
            temperature: config.temperature,
            top_p: config
                .sampling_params
                .as_ref()
                .and_then(|s| s.get("top_p"))
                .and_then(Value::as_f64)
                .map(|v| v as f32),
            seed: None,
            stop: (!config.stop_sequences.is_empty()).then(|| config.stop_sequences.clone()),
            reasoning_effort: config.reasoning_effort.map(map_effort),
            tools: (!wire_tools.is_empty()).then_some(wire_tools),
            tool_choice: map_tool_choice(&config.tool_choice),
            output_constraint: None,
        };

        let params = TaskSubmitParams {
            idempotency_key: None,
            modality: Some(oasp_sdk::Modality::Llm),
            model: Some(self.model.clone()),
            ctx_id,
            instructions,
            delta: Some(Value::Array(delta_items)),
            group_id: None,
            schedule: Some(Schedule {
                class: Some(self.default_class),
                priority: self.default_priority,
                ..Default::default()
            }),
            cache: Some(CachePolicy {
                read: Some(cache_write),
                write: Some(cache_write),
                pin_ttl_ms: None,
                on_complete: None,
                semantic_boundaries,
            }),
            generation: Some(generation),
            acl: None,
        };

        let pending = PendingContinuation {
            client: client.clone(),
            store: Arc::clone(&self.continuations),
            engine_epoch_id: epoch,
            prefix_key_before_assistant: prefix_keys.pop().unwrap(),
        };
        (params, pending, matched_key)
    }

    async fn submit_with_recovery(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        config: &ChatConfig,
    ) -> Result<(oasp_sdk::TaskHandle, PendingContinuation)> {
        let client = self
            .client()
            .await
            .map_err(|e| eyre::Report::new(self.map_oasp_error(e)))?;
        let (params, pending, matched_key) = self
            .build_submit_plan(&client, messages, tools, config, true)
            .await;
        match client.task_submit(params).await {
            Ok(handle) => Ok((handle, pending)),
            Err(err) if err.is_context_not_found() && matched_key.is_some() => {
                if let Some(key) = matched_key {
                    self.continuations.lock().await.remove(&key);
                }
                tracing::info!(
                    model = %self.model,
                    "OASP cached ctx_id expired (-32010); retrying with full history"
                );
                let (full_params, full_pending, _) = self
                    .build_submit_plan(&client, messages, tools, config, false)
                    .await;
                let handle = client
                    .task_submit(full_params)
                    .await
                    .map_err(|e| eyre::Report::new(self.map_oasp_error(e)))?;
                Ok((handle, full_pending))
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
        let (mut handle, pending) = self.submit_with_recovery(messages, tools, config).await?;
        let mut streamed_text = String::new();
        let mut streamed_reasoning = String::new();
        let mut tool_calls_map: Vec<(String, String, String, String)> = Vec::new();
        let mut terminal: Option<TaskEvent> = None;

        while let Some(ev) = handle.events.next_event().await {
            match ev.event_type.as_str() {
                "task.delta" => match ev.kind.as_deref() {
                    Some("text") => {
                        if let Some(d) = ev.delta.as_deref() {
                            streamed_text.push_str(d);
                        }
                    }
                    Some("reasoning") => {
                        if let Some(d) = ev.delta.as_deref() {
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
                            && let Some(entry) = tool_calls_map
                                .iter_mut()
                                .find(|(iid, _, _, _)| iid == item_id)
                        {
                            entry.3.push_str(delta);
                        }
                    }
                    Some("tool_call") => {
                        let item_id = ev.item_id.unwrap_or_default();
                        let call_id = ev.call_id.unwrap_or_else(|| item_id.clone());
                        tool_calls_map.push((
                            item_id,
                            call_id,
                            ev.name.unwrap_or_default(),
                            ev.arguments.unwrap_or_default(),
                        ));
                    }
                    _ => {}
                },
                "task.completed" | "task.failed" | "task.cancelled" | "task.deadline_missed" => {
                    terminal = Some(ev);
                    break;
                }
                _ => {}
            }
        }

        let Some(done) = terminal else {
            return Err(eyre::Report::new(self.map_oasp_error(OaspError::Closed)));
        };

        if done.event_type != "task.completed" {
            let msg = oasp_terminal_error_msg(&done);
            let kind = if done.event_type == "task.deadline_missed" {
                LlmErrorKind::Timeout
            } else if done.is_context_length_exceeded()
                || LlmError::is_context_overflow_message(&msg)
            {
                LlmErrorKind::ContextOverflow {
                    limit: None,
                    used: None,
                }
            } else {
                LlmErrorKind::ServerError { status: 502 }
            };
            return Err(eyre::Report::new(
                LlmError::new(kind, msg)
                    .with_provider(self.lane_label())
                    .with_api_style(ApiStyle::Oasp),
            ));
        }

        let from_text = done.completed_text();
        let final_text = if !from_text.is_empty() {
            from_text
        } else {
            streamed_text
        };
        let from_reason = done.completed_reasoning();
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

        if let Some(out_ctx) = done.output_ctx_id.as_deref() {
            let reasoning = (!final_reasoning.is_empty()).then_some(final_reasoning.as_str());
            pending
                .record(out_ctx, &final_text, reasoning, &tool_calls)
                .await;
        }

        let stop_reason = oasp_stop_reason(!tool_calls.is_empty(), done.status.as_ref());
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
        let (handle, pending) = self.submit_with_recovery(messages, tools, config).await?;
        let stream = async_stream_from_task(handle.events, pending);
        Ok(Box::pin(stream))
    }

    fn context_window(&self) -> u32 {
        let discovered = self.discovered_context_window.load(Ordering::Relaxed);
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
        let endpoint = self.endpoint.http_origin();
        ProviderMetadata::new(self.provider_label.clone(), self.model.clone(), endpoint)
            .with_cache_lane(CacheLane::Residual)
    }

    fn supports_semantic_checkpoint_hints(&self) -> bool {
        true
    }

    fn api_style(&self) -> Option<ApiStyle> {
        Some(ApiStyle::Oasp)
    }
}

fn async_stream_from_task(
    mut events: oasp_sdk::TaskStream,
    pending: PendingContinuation,
) -> impl futures::Stream<Item = StreamEvent> + Send {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
    tokio::spawn(async move {
        let mut tool_index_by_item_id: HashMap<String, usize> = HashMap::new();
        let mut next_tool_index: usize = 0;
        let mut acc_text = String::new();
        let mut acc_reasoning = String::new();
        let mut emitted_tools: Vec<(String, String, String)> = Vec::new();
        let mut finished = false;

        while let Some(ev) = events.next().await {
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
                        if let Some(delta) = ev.delta
                            && !delta.is_empty()
                        {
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
                        let call_id = ev
                            .call_id
                            .or(ev.item_id)
                            .unwrap_or_else(|| format!("call_{next_tool_index}"));
                        let name = ev.name.unwrap_or_default();
                        let args = ev.arguments.unwrap_or_default();
                        let idx = next_tool_index;
                        next_tool_index += 1;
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
                    _ => {}
                },
                "task.completed" => {
                    finished = true;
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
                        let fallback = ev.completed_reasoning();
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
                    let stop = oasp_stop_reason(!final_calls.is_empty(), ev.status.as_ref());
                    let _ = tx.send(StreamEvent::Done(stop));
                    break;
                }
                "task.failed" | "task.cancelled" | "task.deadline_missed" => {
                    finished = true;
                    let _ = tx.send(StreamEvent::Error(oasp_terminal_error_msg(&ev)));
                    break;
                }
                _ => {}
            }
        }
        if !finished {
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

fn oasp_stop_reason(has_tool_calls: bool, status: Option<&Value>) -> StopReason {
    if has_tool_calls {
        StopReason::ToolUse
    } else if status.and_then(Value::as_str) == Some("incomplete") {
        StopReason::MaxTokens
    } else {
        StopReason::EndTurn
    }
}

fn oasp_terminal_error_msg(ev: &TaskEvent) -> String {
    let msg = ev
        .message
        .clone()
        .or_else(|| ev.reason.clone())
        .unwrap_or_else(|| format!("OASP task ended with {}", ev.event_type));
    if ev.is_context_length_exceeded() && !LlmError::is_context_overflow_message(&msg) {
        format!("context_length_exceeded: {msg}")
    } else {
        msg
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

fn extract_instructions(messages: &[Message]) -> Option<String> {
    let parts: Vec<&str> = messages
        .iter()
        .filter(|m| m.role == MessageRole::System && !m.content.is_empty())
        .map(|m| m.content.as_str())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn build_wire_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.input_schema,
                "strict": false,
            })
        })
        .collect()
}

fn build_oasp_input_items(
    all_messages: &[Message],
    start_index: usize,
    scope_root: Option<&Path>,
) -> Vec<Value> {
    let mut input = Vec::new();
    let mut pending_media: Vec<Value> = Vec::new();
    let mut pending_notes: Vec<String> = Vec::new();

    for (index, msg) in all_messages.iter().enumerate().skip(start_index) {
        if msg.role == MessageRole::System {
            continue;
        }
        if msg.role == MessageRole::Assistant
            && msg.content.is_empty()
            && msg.tool_calls.as_ref().is_none_or(|tc| tc.is_empty())
        {
            continue;
        }
        if msg.role != MessageRole::Tool && !pending_media.is_empty() {
            input.push(media_turn_item(&mut pending_media, &mut pending_notes));
        }
        match msg.role {
            MessageRole::Tool => {
                // Preserve exact tool_call_id verbatim so it matches upstream call_id.
                let call_id = msg.tool_call_id.as_deref().unwrap_or("unknown").to_string();
                let shown = crate::tool_media::for_tool_row(all_messages, index, false, true);
                let mut output = crate::tool_media::with_note(&msg.content, shown.note.as_deref());
                let mut rendered = Vec::new();
                for path in &shown.images {
                    match crate::vision::encode_image(path, scope_root) {
                        Ok((mime, data)) => {
                            pending_media.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{mime};base64,{data}"),
                            }));
                            rendered.push(path.clone());
                        }
                        Err(_) => {
                            output = crate::tool_media::with_note(
                                &output,
                                Some(&crate::tool_media::unreadable_note(path)),
                            );
                        }
                    }
                }
                if !rendered.is_empty() {
                    pending_notes.push(crate::tool_media::shown_note(&call_id, &rendered));
                }
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
            }
            MessageRole::User => {
                let mut parts = Vec::new();
                if !msg.content.is_empty() {
                    parts.push(json!({"type": "input_text", "text": msg.content}));
                }
                for path in &msg.media {
                    if crate::vision::is_image(path)
                        && let Ok((mime, data)) = crate::vision::encode_image(path, scope_root)
                    {
                        parts.push(json!({
                            "type": "input_image",
                            "image_url": format!("data:{mime};base64,{data}"),
                        }));
                    }
                }
                if parts.len() == 1 && parts[0]["type"] == "input_text" {
                    input.push(json!({"role": "user", "content": msg.content}));
                } else if !parts.is_empty() {
                    input.push(json!({"role": "user", "content": parts}));
                }
            }
            MessageRole::Assistant => {
                if let Some(reasoning) = msg.reasoning_content.as_deref().filter(|s| !s.is_empty())
                {
                    input.push(json!({
                        "type": "reasoning",
                        "content": [{"type": "reasoning_text", "text": reasoning}],
                    }));
                }
                if !msg.content.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": msg.content}],
                    }));
                }
                if let Some(tcs) = msg.tool_calls.as_ref() {
                    for tc in tcs {
                        let args = serde_json::to_string(&tc.arguments)
                            .unwrap_or_else(|_| "{}".to_string());
                        input.push(json!({
                            "type": "function_call",
                            "call_id": tc.id,
                            "name": tc.name,
                            "arguments": args,
                        }));
                    }
                }
            }
            MessageRole::System => {}
        }
    }
    if !pending_media.is_empty() {
        input.push(media_turn_item(&mut pending_media, &mut pending_notes));
    }
    input
}

fn media_turn_item(media: &mut Vec<Value>, notes: &mut Vec<String>) -> Value {
    let mut parts = std::mem::take(media);
    parts.push(json!({
        "type": "input_text",
        "text": std::mem::take(notes).join("\n"),
    }));
    json!({"role": "user", "content": parts})
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MessageKey {
    role: String,
    content: String,
    reasoning: Option<String>,
    tool_call_id: Option<String>,
    tool_calls: Vec<(String, String)>,
    media: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PrefixNode {
    Root {
        model: String,
        instructions: Option<String>,
        tools_json: String,
    },
    Step {
        prev: Arc<PrefixNode>,
        message: MessageKey,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PrefixKey {
    tag: u64,
    node: Arc<PrefixNode>,
}

impl Hash for PrefixKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.tag.hash(state);
    }
}

impl PrefixKey {
    fn root(model: &str, instructions: Option<&str>, tools_json: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        "oasp-v1".hash(&mut hasher);
        model.hash(&mut hasher);
        instructions.hash(&mut hasher);
        tools_json.hash(&mut hasher);
        Self {
            tag: hasher.finish(),
            node: Arc::new(PrefixNode::Root {
                model: model.to_string(),
                instructions: instructions.map(str::to_string),
                tools_json: tools_json.to_string(),
            }),
        }
    }

    fn extend(&self, msg: &Message) -> Self {
        // Align with octos-agent streaming normalization (strip_think_tags trims
        // leading/trailing whitespace and removes inline <think> blocks before the
        // assistant message is pushed back into `messages`).
        let (normalized_content, extracted_think) = crate::types::strip_think_tags(&msg.content);
        let reasoning = msg
            .reasoning_content
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(extracted_think.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let message = MessageKey {
            role: msg.role.as_str().to_string(),
            content: normalized_content,
            reasoning,
            tool_call_id: msg.tool_call_id.as_deref().map(normalize_call_id),
            tool_calls: msg
                .tool_calls
                .as_ref()
                .map(|tcs| {
                    tcs.iter()
                        .map(|tc| (normalize_call_id(&tc.id), tc.name.clone()))
                        .collect()
                })
                .unwrap_or_default(),
            media: msg.media.clone(),
        };
        let mut hasher = DefaultHasher::new();
        self.tag.hash(&mut hasher);
        message.hash(&mut hasher);
        Self {
            tag: hasher.finish(),
            node: Arc::new(PrefixNode::Step {
                prev: Arc::clone(&self.node),
                message,
            }),
        }
    }

    fn chain_assistant(
        &self,
        text: &str,
        reasoning: Option<&str>,
        tool_calls: &[ToolCall],
    ) -> Self {
        let mut msg = Message::assistant(text);
        msg.reasoning_content = reasoning.filter(|r| !r.is_empty()).map(str::to_string);
        if !tool_calls.is_empty() {
            msg.tool_calls = Some(tool_calls.to_vec());
        }
        self.extend(&msg)
    }
}

fn normalize_call_id(id: &str) -> String {
    id.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}
