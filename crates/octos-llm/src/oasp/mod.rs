//! Thin `octos-llm` adapter over [`oasp_sdk`] (`OASP/1.0-draft`).
//!
//! Speaks `oasp/hello` -> `task.submit` -> `task/event` (`task.delta`, `task.completed`,
//! `task.failed`, `task.cancelled`, `task.deadline_missed`) over WebSocket (`ws://`/`wss://`)
//! or same-host Unix Domain Socket (`unix://...`). One connection carries every task of a
//! provider. A caller that asks for a context ([`SessionControl`]) has later requests sent as
//! that context plus what is new (`ctx_id` + `delta`); `ctx.fork`, `ctx.pin`, `ctx.hint`,
//! `ctx.drop`, `task.cancel`, `task.attach`, and correlated `group.*` operations are delegated
//! to `oasp-sdk`.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use oasp_sdk::{
    ClientInfo, CtxForkParams, EngineState, HelloParams, OaspClient, OaspErrorCode,
    TaskReprioritizeParams, TaskReprioritizeResult, WorkloadClass,
};
pub use oasp_sdk::{
    CtxAnchorDropParams, CtxAnchorDropResult, CtxAnchorListResult, CtxAnchorPrefetchParams,
    CtxAnchorPrefetchResult, GroupCancelResult, GroupCreateParams, GroupCreateResult, GroupEvent,
    GroupPolicy, GroupSealResult, GroupStatusResult, KvTier, OASP_PROTOCOL_VERSION, OaspEndpoint,
    PROFILE_SEMANTIC_V1, SemanticAnchor, SemanticAutoAnchor, SemanticAutoConfig, SemanticBoundary,
    SemanticBoundaryKind, SemanticCheckpoint,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc};
use url::Url;

use crate::{Error, Event, Message, ModelLimits, Request, Role, ToolSpec};

pub const OASP_CODE_PERMISSION_DENIED: i64 = -32003;
pub const OASP_CODE_CONTEXT_NOT_FOUND: i64 = -32010;
pub const OASP_CODE_TASK_NOT_FOUND: i64 = -32011;
pub const OASP_CODE_GROUP_NOT_FOUND: i64 = -32012;
pub const OASP_CODE_GROUP_CLOSED: i64 = -32014;
pub const OASP_CODE_DEADLINE_MISSED: i64 = -32020;
pub const OASP_CODE_UNSUPPORTED_MODALITY: i64 = -32030;
pub const OASP_CODE_CONTEXT_LENGTH_EXCEEDED: i64 = -32015;
pub const OASP_CODE_OVERLOADED_SHED: i64 = -32021;
pub const OASP_CODE_CONTEXT_WINDOW_EXCEEDED: i64 = -32022;
pub const OASP_CODE_CONSTRAINT_INVALID: i64 = -32031;
pub const OASP_CODE_PREEMPTED_UNRECOVERABLE: i64 = -32040;

const RPC_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_HELD_CONTEXTS: usize = 128;
pub(super) const MAX_SYSTEM_ROOTS: usize = 16;

mod control;
mod wire;

pub(crate) use wire::parse_endpoint;
pub use wire::{
    OaspDecoder, build_submit_params, build_submit_params_with_semantics, classify_terminal_error,
    map_rpc_error, normalize_ws_url,
};
use wire::{build_submit_params_typed, map_sdk_error, next_idempotency_key};

/// A server-side context as the caller holds it: the context the last reply
/// left, and the messages it holds, which are the request that reply
/// answered and the reply. A request that begins with exactly those is sent
/// as that context plus what is new.
#[derive(Clone, Default)]
pub(super) struct Held {
    server: Option<String>,
    /// The contexts of the line `server` ends, oldest first: one a reply.
    /// They are dropped one by one, so that a context someone forked from
    /// this line is left alone.
    line: Vec<String>,
    system: String,
    tools: Vec<ToolSpec>,
    sent: Vec<Message>,
    /// Previous server context & sent-message prefix before the latest reply on
    /// this line, allowing mid-turn `ctx.fork` subagents to branch from the last
    /// tool-call-paired prefix instead of including the dangling `subagent` call.
    prev: Option<(String, Vec<Message>)>,
    /// Engine epoch recorded for a cross-process seeded context, verified when
    /// the connection negotiates `oasp/hello`.
    seeded_epoch: Option<String>,
    /// Optional OASP correlated work group attached to this context.
    group_id: Option<String>,
    /// Engine-materialized semantic anchors observed for this context (`oasp.semantic.v1`).
    anchors: Vec<SemanticAnchor>,
    last_used: u64,
}

/// Cached server-side system-only root context (`instructions` + `tools`, zero
/// conversation messages) shared across subagents with identical prompts/tools.
pub(super) struct SystemRoot {
    system: String,
    tools: Vec<ToolSpec>,
    server_ctx_id: String,
    boundary_id: Option<String>,
    engine_epoch_id: String,
    last_used: u64,
}

pub(super) enum Reuse {
    /// Continue a server context held by this provider (`ctx_id`, already-sent count).
    Held(String, usize),
    /// Chain Turn 1 off an externally pre-warmed root context (`OASP_SHARED_CTX_ID`).
    Shared(String),
}

impl Reuse {
    pub(super) fn ctx_id(&self) -> &str {
        match self {
            Self::Held(id, _) | Self::Shared(id) => id,
        }
    }

    pub(super) fn known(&self) -> usize {
        match self {
            Self::Held(_, known) => *known,
            Self::Shared(_) => 0,
        }
    }
}

/// What the process sets for every OASP task, whatever asks for it:
///
/// - `OASP_GROUP_ID`: the group the task is submitted to, as a field only.
/// - `OASP_SHARED_CTX_ID`: an externally pre-warmed root context for Turn 1
///   (falls back to a whole request with `instructions` if the server refuses it).
/// - `OASP_SEED` (an integer) and `OASP_TEMPERATURE` (a number not below 0):
///   sampling, in place of what a request carries.
/// - `OASP_SCHEDULE_CLASS` (`control`, `interactive`, `agent`, `batch` or
///   `background`) and `OASP_PRIORITY` (0 to 255): scheduling.
///
/// A variable that is empty is as one not set. One that cannot be read as
/// what it stands for is not applied, as on `main`, and said so on stderr.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Overrides {
    group: Option<String>,
    shared_ctx: Option<String>,
    seed: Option<i64>,
    temperature: Option<f64>,
    class: Option<WorkloadClass>,
    priority: Option<u8>,
}

fn parse_workload_class(raw: &str) -> Option<WorkloadClass> {
    match raw.to_ascii_lowercase().as_str() {
        "control" => Some(WorkloadClass::Control),
        "interactive" => Some(WorkloadClass::Interactive),
        "agent" => Some(WorkloadClass::Agent),
        "batch" => Some(WorkloadClass::Batch),
        "background" => Some(WorkloadClass::Background),
        _ => None,
    }
}

impl Overrides {
    pub(crate) fn from_env() -> Self {
        let (set, ignored) = Self::read(|name| std::env::var(name).ok());
        // Said once: a server makes a provider for every session.
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            for name in ignored {
                eprintln!("{name} is not applied: its value is not one it can take");
            }
        });
        set
    }

    /// What is set, and the names of the variables whose values were not
    /// ones they can take.
    fn read(var: impl Fn(&str) -> Option<String>) -> (Self, Vec<&'static str>) {
        let mut ignored = Vec::new();
        let set = |name: &str| {
            var(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let mut known = |name: &'static str, read: &dyn Fn(&str) -> bool| {
            let value = set(name)?;
            if !read(&value) {
                ignored.push(name);
                return None;
            }
            Some(value)
        };
        let seed = known("OASP_SEED", &|v| v.parse::<i64>().is_ok());
        let temperature = known("OASP_TEMPERATURE", &|v| {
            v.parse::<f64>().is_ok_and(|t| t.is_finite() && t >= 0.0)
        });
        let class = known("OASP_SCHEDULE_CLASS", &|v| {
            parse_workload_class(v).is_some()
        });
        let priority = known("OASP_PRIORITY", &|v| v.parse::<u8>().is_ok());
        let set = Self {
            group: set("OASP_GROUP_ID"),
            shared_ctx: set("OASP_SHARED_CTX_ID"),
            seed: seed.and_then(|v| v.parse().ok()),
            temperature: temperature.and_then(|v| v.parse().ok()),
            class: class.and_then(|v| parse_workload_class(&v)),
            priority: priority.and_then(|v| v.parse().ok()),
        };
        (set, ignored)
    }
}

// Model IDs are scoped to this connection. A different deployment of the
// same model can have a smaller context than the model's catalog entry.
fn advertised_model<'a>(
    hello: &'a oasp_sdk::HelloResult,
    model: &str,
) -> Option<&'a oasp_sdk::ModelInfo> {
    hello
        .models
        .iter()
        .find(|entry| entry.id.eq_ignore_ascii_case(model))
}

fn advertised_output(entry: &oasp_sdk::ModelInfo) -> Option<u32> {
    entry
        .max_output_tokens
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0)
}

fn limits_from_hello(
    hello: &oasp_sdk::HelloResult,
    model: &str,
    mut limits: ModelLimits,
) -> ModelLimits {
    let Some(entry) = advertised_model(hello, model) else {
        return limits;
    };
    if let Some(window) = entry
        .context_window
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
    {
        limits.context_window = window;
    }
    if let Some(output) = advertised_output(entry) {
        limits.max_output_tokens = output;
    }
    limits
}

/// OASP over one long-lived `oasp-sdk` connection (WebSocket or Unix Domain Socket):
/// tasks, contexts ([`SessionControl`]), and correlated task groups (`all`/`race`/`quorum`).
/// [`HttpProvider`](crate::HttpProvider) owns one for `Protocol::Oasp` and adds its retries
/// around [`OaspProvider::attempt`].
pub struct OaspProvider {
    endpoint: OaspEndpoint,
    redaction_url: Url,
    api_key: Option<Arc<str>>,
    model: Arc<str>,
    client: AsyncMutex<Option<OaspClient>>,
    epoch: Mutex<Option<String>>,
    semantic_v1: AtomicBool,
    held: Mutex<HashMap<String, Held>>,
    system_roots: Mutex<Vec<SystemRoot>>,
    held_tick: AtomicU64,
    set: Overrides,
}

impl OaspProvider {
    pub(crate) fn new(
        endpoint: OaspEndpoint,
        redaction_url: Url,
        api_key: Option<Arc<str>>,
        model: Arc<str>,
        set: Overrides,
    ) -> Self {
        Self {
            set,
            endpoint,
            redaction_url,
            api_key,
            model,
            client: AsyncMutex::default(),
            epoch: Mutex::default(),
            semantic_v1: AtomicBool::new(false),
            held: Mutex::default(),
            system_roots: Mutex::default(),
            held_tick: AtomicU64::new(1),
        }
    }

    pub(crate) fn with_shared_ctx(&self, ctx_id: String) -> Self {
        let mut set = self.set.clone();
        let trimmed = ctx_id.trim();
        if !trimmed.is_empty() {
            set.shared_ctx = Some(trimmed.to_string());
        }
        Self::new(
            self.endpoint.clone(),
            self.redaction_url.clone(),
            self.api_key.clone(),
            self.model.clone(),
            set,
        )
    }

    pub(super) fn redact_error(&self, error: Error) -> Error {
        crate::redact_error(&self.redaction_url, self.api_key.as_deref(), error)
    }

    pub(super) fn next_held_tick(&self) -> u64 {
        self.held_tick.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn next_context_id() -> String {
        // Unique across providers, so a context is never mistaken for
        // one of another route.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        format!("ctx-{}", NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// Verify any cross-process seeded contexts against the live engine epoch.
    fn reconcile_seeded_epoch(&self, current_epoch: &str) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        for entry in held.values_mut() {
            if let Some(expected) = entry.seeded_epoch.take()
                && expected != current_epoch
            {
                entry.server = None;
                entry.line.clear();
            }
        }
    }

    /// The model requested on this OASP connection.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Use the same connection for capability negotiation and generation.
    /// The stream owns transport errors, retries and route failover.
    pub async fn model_limits(&self) -> ModelLimits {
        let catalog = crate::model_limits(&self.model).unwrap_or_default();
        let Ok(client) = self.client().await else {
            return catalog;
        };
        limits_from_hello(client.hello(), &self.model, catalog)
    }

    /// Return the current engine epoch ID negotiated on `oasp/hello`, if known.
    pub fn engine_epoch_id(&self) -> Option<String> {
        self.epoch.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Return `true` when the connected OASP endpoint accepted `oasp.semantic.v1`.
    pub fn supports_semantic_v1(&self) -> bool {
        self.semantic_v1.load(Ordering::Relaxed)
    }

    /// Return the semantic anchors most recently materialized for logical context `id`.
    pub fn context_anchors(&self, id: &str) -> Vec<SemanticAnchor> {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|h| h.anchors.clone())
            .unwrap_or_default()
    }

    /// Translate an active engine context into the local handle expected by
    /// SessionControl. An older ancestor is not a handle for its successor.
    pub fn logical_context_id(&self, server_id: &str) -> Option<String> {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(_, entry)| entry.server.as_deref() == Some(server_id))
            .map(|(id, _)| id.clone())
    }

    /// Return the set of server `ctx_id`s belonging to the session line that owns
    /// `server_ctx_id`, along with the semantic anchors recorded on that session.
    pub fn session_anchors_for_server(
        &self,
        server_ctx_id: &str,
    ) -> (HashSet<String>, Vec<SemanticAnchor>) {
        let mut allowed = HashSet::new();
        allowed.insert(server_ctx_id.to_string());
        let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        for entry in held.values() {
            if entry.server.as_deref() == Some(server_ctx_id)
                || entry.line.iter().any(|c| c == server_ctx_id)
            {
                for cid in &entry.line {
                    allowed.insert(cid.clone());
                }
                if let Some(ref cur) = entry.server {
                    allowed.insert(cur.clone());
                }
                return (allowed, entry.anchors.clone());
            }
        }
        (allowed, Vec::new())
    }

    /// The SDK client, reconnecting when the previous link has closed.
    /// When the engine restarts (`engine_epoch_id` changes), all cached server
    /// continuation handles and warmed system roots are invalidated immediately.
    pub(super) async fn client(&self) -> Result<OaspClient, (Error, Option<Duration>)> {
        let mut slot = self.client.lock().await;
        if let Some(client) = slot.as_ref().filter(|c| !c.is_closed()) {
            self.reconcile_seeded_epoch(client.engine_epoch_id());
            return Ok(client.clone());
        }
        let hello = HelloParams {
            client: Some(ClientInfo {
                name: "octos-llm".into(),
                version: env!("CARGO_PKG_VERSION").into(),
            }),
            ..HelloParams::default()
        };
        let client = OaspClient::connect_with_timeout(self.endpoint.clone(), hello, RPC_TIMEOUT)
            .await
            .map_err(|e| {
                let (err, retry) = map_sdk_error(e);
                (self.redact_error(err), retry)
            })?;
        let has_semantic_v1 = client
            .hello()
            .accepted_profiles
            .iter()
            .any(|p| p == PROFILE_SEMANTIC_V1);
        self.semantic_v1.store(has_semantic_v1, Ordering::Relaxed);
        let new_epoch = client.engine_epoch_id();
        let epoch_changed = if !new_epoch.is_empty() {
            let mut epoch_slot = self.epoch.lock().unwrap_or_else(|e| e.into_inner());
            let changed = epoch_slot.as_deref().is_some_and(|prev| prev != new_epoch);
            *epoch_slot = Some(new_epoch.to_string());
            changed
        } else {
            false
        };
        if epoch_changed {
            {
                let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
                for entry in held.values_mut() {
                    entry.server = None;
                    entry.line.clear();
                    entry.prev = None;
                    entry.seeded_epoch = None;
                    entry.anchors.clear();
                }
            }
            self.system_roots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        self.reconcile_seeded_epoch(new_epoch);
        *slot = Some(client.clone());
        Ok(client)
    }

    /// List semantic anchors registered on the OASP engine (`ctx.anchors`),
    /// optionally scoped to one server `ctx_id`. When `ctx_id` is `Some`,
    /// filters the response strictly to that context's session line so an
    /// engine returning unfiltered anchors never leaks cluster-wide entries.
    pub async fn list_anchors(&self, ctx_id: Option<&str>) -> Result<CtxAnchorListResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        let mut res = client
            .ctx_anchors(ctx_id)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
        if let Some(cid) = ctx_id {
            self.retain_session_anchors(cid, &mut res.anchors);
        }
        Ok(res)
    }

    fn retain_session_anchors(&self, cid: &str, anchors: &mut Vec<SemanticAnchor>) {
        let (line, recorded) = self.session_anchors_for_server(cid);
        // Engines can identify an anchor by the response that created it
        // instead of the output context. Match that pair from this session's
        // checkpoint, never a shared boundary name from another response.
        let owners: HashSet<_> = recorded
            .iter()
            .map(|a| (a.ctx_id.as_deref(), a.boundary_id.as_str()))
            .collect();
        anchors.retain(|a| match a.ctx_id.as_deref() {
            Some(owner) => {
                line.contains(owner) || owners.contains(&(Some(owner), a.boundary_id.as_str()))
            }
            None => recorded
                .iter()
                .any(|known| known.boundary_id == a.boundary_id),
        });
        // In particular an empty engine list stays empty after an eviction.
    }

    /// Proactively promote a semantic anchor from L2/L3 into L1 HBM (`ctx.anchor.prefetch`).
    pub async fn prefetch_anchor(
        &self,
        params: CtxAnchorPrefetchParams,
    ) -> Result<CtxAnchorPrefetchResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .ctx_anchor_prefetch(params)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Drop (and optionally unpin) a semantic anchor by `boundary_id` (`ctx.anchor.drop`).
    pub async fn drop_anchor(
        &self,
        params: CtxAnchorDropParams,
    ) -> Result<CtxAnchorDropResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        let boundary_id = params.boundary_id.clone();
        let result = client
            .ctx_anchor_drop(params)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
        if result.ok || result.deleted {
            for held in self
                .held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values_mut()
            {
                held.anchors.retain(|a| a.boundary_id != boundary_id);
            }
        }
        Ok(result)
    }

    /// Fork a new logical context directly from a registered semantic `boundary_id`
    /// (`ctx.fork` with `parent_ctx_id` / `anchor_id`), returning a logical `context_id`
    /// ready for subsequent `Request`s.
    pub async fn fork_from_anchor(
        &self,
        boundary_id: &str,
        system: String,
        tools: Vec<ToolSpec>,
        sent: Vec<Message>,
    ) -> Result<String, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        let forked = client
            .ctx_fork(CtxForkParams {
                parent_ctx_id: Some(boundary_id.to_string()),
                anchor_id: Some(boundary_id.to_string()),
                model: Some(self.model.to_string()),
                semantic_auto: self
                    .supports_semantic_v1()
                    .then(SemanticAutoConfig::default_agentic),
                ..Default::default()
            })
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
        let id = Self::next_context_id();
        let held = Held {
            server: Some(forked.ctx_id.clone()),
            line: vec![forked.ctx_id],
            system,
            tools,
            sent,
            prev: None,
            seeded_epoch: None,
            group_id: None,
            anchors: forked.anchors,
            last_used: 0,
        };
        self.insert_held(id.clone(), held).await;
        Ok(id)
    }

    /// Create an OASP correlated task group (`all`, `race`, or `quorum`).
    pub async fn create_group(
        &self,
        params: GroupCreateParams,
    ) -> Result<GroupCreateResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .group_create(params)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Seal a group so no further members can join.
    pub async fn seal_group(&self, group_id: &str) -> Result<GroupSealResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .group_seal(group_id)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Query the current status of a task group.
    pub async fn group_status(&self, group_id: &str) -> Result<GroupStatusResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .group_status(group_id)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Cancel all active tasks in a group.
    pub async fn cancel_group(
        &self,
        group_id: &str,
        reason: Option<&str>,
    ) -> Result<GroupCancelResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .group_cancel(group_id, reason)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Subscribe to server-pushed `group/event` notifications on the live connection.
    pub async fn subscribe_group_events(&self) -> Result<broadcast::Receiver<GroupEvent>, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        Ok(client.subscribe_group_events())
    }

    /// Query live engine slot occupancy, waiting queue, and KV pressure (`engine/state.get`).
    pub async fn engine_state(&self) -> Result<EngineState, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .engine_state()
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Reprioritize an in-flight OASP task (`task.reprioritize`).
    pub async fn reprioritize_task(
        &self,
        params: TaskReprioritizeParams,
    ) -> Result<TaskReprioritizeResult, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        client
            .task_reprioritize(params)
            .await
            .map_err(|e| self.redact_error(map_sdk_error(e).0))
    }

    /// Return the negotiated OASP capability profiles from `oasp/hello`.
    pub async fn accepted_profiles(&self) -> Result<Vec<String>, Error> {
        let client = self.client().await.map_err(|(e, _)| e)?;
        Ok(client.hello().accepted_profiles.clone())
    }

    /// The server context this request continues: either one this provider
    /// already holds (with the count of messages already on the server), or an
    /// externally pre-warmed root context (`OASP_SHARED_CTX_ID`) on Turn 1.
    fn reuse(&self, request: &Request) -> Option<Reuse> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = request.context_id.as_ref()
            && let Some(entry) = held.get_mut(id)
        {
            if let Some(server) = entry.server.clone() {
                let known = entry.sent.len();
                if entry.system == request.system
                    && entry.tools == request.tools
                    && request.messages.len() > known
                    && request.messages[..known] == entry.sent[..]
                {
                    entry.last_used = self.next_held_tick();
                    return Some(Reuse::Held(server, known));
                }
            }
            if entry.line.is_empty()
                && let Some(shared) = self.set.shared_ctx.clone()
            {
                entry.last_used = self.next_held_tick();
                return Some(Reuse::Shared(shared));
            }
            return None;
        }
        if request.context_id.is_none()
            && request.messages.len() == 1
            && let Some(shared) = self.set.shared_ctx.clone()
        {
            return Some(Reuse::Shared(shared));
        }
        None
    }

    /// Run one task to its end, forwarding what it yields. A request that
    /// continues a held context is sent as that context and the new
    /// messages; when the server will not take it that way, it is sent whole.
    pub(crate) async fn attempt(
        &self,
        request: &Request,
        tx: &mpsc::Sender<Result<Event, Error>>,
    ) -> Result<(), (Error, Option<Duration>)> {
        // Ensure the connection (and its negotiated `engine_epoch_id`) is up to
        // date BEFORE deciding whether to reuse a cached server context so a
        // server restart immediately drops stale continuation handles.
        let client = self
            .client()
            .await
            .map_err(|(error, retry)| (self.redact_error(error), retry))?;
        let Some(reuse) = self.reuse(request) else {
            return self.run(client, request, None, tx).await.map_err(
                |(error, retry, forwarded)| {
                    let redacted = self.redact_error(error);
                    let final_err = if forwarded && redacted.is_retryable() {
                        Error::StreamAborted(redacted.to_string())
                    } else {
                        redacted
                    };
                    (final_err, retry)
                },
            );
        };
        let reused_system_root = match &reuse {
            Reuse::Held(server, 0) => Some(server.clone()),
            _ => None,
        };
        let (error, retry, forwarded) = match self.run(client, request, Some(reuse), tx).await {
            Ok(()) => return Ok(()),
            Err(failed) => failed,
        };
        if forwarded {
            let redacted = self.redact_error(error);
            let final_err = if redacted.is_retryable() {
                Error::StreamAborted(redacted.to_string())
            } else {
                redacted
            };
            return Err((final_err, retry));
        }
        // Transient overload/transport errors and auth/group refusals do not mean the
        // held server context is gone: preserve warm KV cache for the retry.
        // In contrast, a 502 (e.g. generic OASP RPC -32000 from an evicted/corrupted
        // continued context) or 404/400 before any output was forwarded clears the
        // held continuation and retries once as a whole request.
        let preserve_held = matches!(
            error,
            Error::Interrupted(_)
                | Error::StreamIdle
                | Error::Http {
                    status: 401 | 408 | 409 | 429 | 503,
                    ..
                }
        );
        if preserve_held {
            return Err((self.redact_error(error), retry));
        }
        // For context overflow or server refusal of the continued context, clear the
        // held continuation before returning or retrying whole so the next attempt
        // does not lean on that context.
        if let Some(id) = &request.context_id
            && let Some(held) = self
                .held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(id)
        {
            // Its line is kept by name, to be freed when a reply replaces it.
            *held = Held {
                line: std::mem::take(&mut held.line),
                group_id: held.group_id.clone(),
                last_used: self.next_held_tick(),
                ..Held::default()
            };
        }
        if error.context_overflow() {
            return Err((self.redact_error(error), retry));
        }
        if let Some(stale_root) = reused_system_root {
            self.system_roots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|entry| entry.server_ctx_id != stale_root);
        }
        let client = self
            .client()
            .await
            .map_err(|(error, retry)| (self.redact_error(error), retry))?;
        self.run(client, request, None, tx)
            .await
            .map_err(|(error, retry, forwarded)| {
                let redacted = self.redact_error(error);
                let final_err = if forwarded && redacted.is_retryable() {
                    Error::StreamAborted(redacted.to_string())
                } else {
                    redacted
                };
                (final_err, retry)
            })
    }

    /// The error comes with an optional server-specified retry delay and whether
    /// anything had been forwarded before it.
    async fn run(
        &self,
        mut client: OaspClient,
        request: &Request,
        reuse: Option<Reuse>,
        tx: &mpsc::Sender<Result<Event, Error>>,
    ) -> Result<(), (Error, Option<Duration>, bool)> {
        let before = |(error, retry)| (error, retry, false);
        let submit_epoch = client.engine_epoch_id().to_string();
        let semantic_v1 = client
            .hello()
            .accepted_profiles
            .iter()
            .any(|p| p == PROFILE_SEMANTIC_V1);
        let mut params = build_submit_params_typed(
            &self.model,
            request,
            &self.set,
            reuse.as_ref(),
            Some(next_idempotency_key()),
            semantic_v1 || self.supports_semantic_v1(),
        );
        // A truncation retry can raise the request budget, and a failover
        // can switch deployments after the caller chose its turn budget.
        if let Some(cap) = advertised_model(client.hello(), &self.model).and_then(advertised_output)
            && let Some(max) = params
                .generation
                .as_mut()
                .and_then(|g| g.max_output_tokens.as_mut())
        {
            *max = (*max).min(cap);
        }
        if let Some(ctx_group) = request.context_id.as_deref().and_then(|id| {
            self.held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .and_then(|entry| entry.group_id.clone())
        }) {
            params.group_id = Some(ctx_group);
        }
        let requested_max_output = params
            .generation
            .as_ref()
            .and_then(|g| g.max_output_tokens)
            .unwrap_or(0);
        // How much is sent for this reply: the JSON of the params of
        // task.submit, which on a continued context hold only what is new.
        let sent = serde_json::to_string(&params).map(|s| s.len()).unwrap_or(0);
        let handle = client
            .task_submit(params)
            .await
            .map_err(|e| before(map_sdk_error(e)))?;
        let task = handle.submit.task_id.clone();
        // Stops the task when this future is dropped before the task ended,
        // as it is when nobody listens to the stream any more.
        let mut running = Running {
            client: client.clone(),
            task: task.clone(),
            live: true,
        };
        let mut incoming = if handle.submit.deduplicated && !task.is_empty() {
            client
                .task_attach(&task, 0)
                .await
                .map_err(|e| before(map_sdk_error(e)))?
                .events
        } else {
            handle.events
        };

        let (mut decoder, mut out, mut forwarded, mut attached) = (
            OaspDecoder::with_max_output(requested_max_output),
            Vec::new(),
            false,
            false,
        );
        // The context the task left, from its last event.
        let mut left = None;
        let mut left_anchors: Vec<SemanticAnchor> = Vec::new();
        loop {
            let next = tokio::time::timeout(RPC_TIMEOUT, incoming.next_event()).await;
            let event = match next {
                Err(_) => {
                    let error = if forwarded {
                        Error::StreamIdle
                    } else {
                        Error::Interrupted("OASP stream read timed out".into())
                    };
                    return Err((error, None, forwarded));
                }
                Ok(Some(event)) => event,
                // The connection went away. The task may still be running:
                // ask once, on a new connection, for the events after the last.
                Ok(None) if !attached && !task.is_empty() => {
                    attached = true;
                    client = self
                        .client()
                        .await
                        .map_err(|(error, retry)| (error, retry, forwarded))?;
                    let reconnect_epoch = client.engine_epoch_id();
                    if !submit_epoch.is_empty()
                        && !reconnect_epoch.is_empty()
                        && reconnect_epoch != submit_epoch
                    {
                        running.live = false;
                        let msg = format!(
                            "OASP engine restarted ({submit_epoch} -> {reconnect_epoch}) during stream"
                        );
                        let err = if forwarded {
                            Error::StreamAborted(msg)
                        } else {
                            Error::Interrupted(msg)
                        };
                        return Err((err, None, forwarded));
                    }
                    running.client = client.clone();
                    match client.task_attach(&task, decoder.last_seq).await {
                        Ok(reattached) => {
                            incoming = reattached.events;
                            continue;
                        }
                        Err(sdk_err) => {
                            if sdk_err.rpc_code() == Some(OaspErrorCode::TaskNotFound) {
                                // Server lost the in-flight task across reconnect (-32011).
                                // If output was already streamed, bubble up as non-retryable
                                // StreamAborted so policy degrades parameters instead of blindly
                                // replaying the same request on the transport layer.
                                running.live = false;
                                let msg = format!("OASP task missing on attach: {sdk_err}");
                                let err = if forwarded {
                                    Error::StreamAborted(msg)
                                } else {
                                    Error::Interrupted(msg)
                                };
                                return Err((err, None, forwarded));
                            }
                            let (mapped, retry) = map_sdk_error(sdk_err);
                            let err = if forwarded && mapped.is_retryable() {
                                Error::StreamAborted(mapped.to_string())
                            } else {
                                mapped
                            };
                            return Err((err, retry, forwarded));
                        }
                    }
                }
                Ok(None) => {
                    let message = "OASP stream closed before task.completed";
                    let err = if forwarded {
                        Error::StreamAborted(message.into())
                    } else {
                        Error::Interrupted(message.into())
                    };
                    return Err((err, None, forwarded));
                }
            };
            let pushed = decoder.push_event(&event, &mut out);
            // An event the decoder ends on, well or badly, ended the task.
            if matches!(pushed, Ok(true) | Err(_)) {
                running.live = false;
            }
            let done = pushed.map_err(|e| (e, None, forwarded))?;
            if done {
                // Telemetry is sent only after the remote task has ended.
                let context = event.output_ctx_id.as_deref();
                left = context.map(str::to_string);
                let checkpoint = event
                    .usage
                    .as_ref()
                    .and_then(|u| u.semantic_checkpoint.clone());
                if let Some(ref cp) = checkpoint
                    && !cp.anchors.is_empty()
                {
                    left_anchors = cp.anchors.clone();
                }
                let timing_val = event
                    .timing
                    .as_ref()
                    .and_then(|t| serde_json::to_value(t).ok())
                    .unwrap_or(Value::Null);
                let mut telemetry = json!({
                    "task_id": task,
                    "output_ctx_id": context,
                    "continued_ctx_id": reuse.as_ref().map(Reuse::ctx_id),
                    "messages_sent": request.messages.len() - reuse.as_ref().map_or(0, Reuse::known),
                    "max_output_tokens": requested_max_output,
                    "model": self.model(),
                    "reattached": attached,
                    "request_bytes": sent,
                    "timing": timing_val,
                });
                if let Some(ref cp) = checkpoint
                    && let Some(obj) = telemetry.as_object_mut()
                {
                    obj.insert(
                        "semantic_checkpoint".into(),
                        json!({
                            "restored_boundary_id": cp.restored_boundary_id,
                            "restored_prefix_tokens": cp.restored_prefix_tokens,
                            "re_prefill_tokens": cp.re_prefill_tokens,
                            "anchor_count": cp.anchors.len(),
                        }),
                    );
                }
                if tx.send(Ok(Event::Telemetry(telemetry))).await.is_err() {
                    return Ok(());
                }
            }
            for item in out.drain(..) {
                // The context now holds the request and this reply.
                if let (Event::Done { blocks, .. }, Some(id)) = (&item, &request.context_id)
                    && let Some(server) = left.take()
                    && let Some(held) = self
                        .held
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(id)
                {
                    // A reply to a whole request starts a new line; the one
                    // it replaces, as after a rewritten history, is freed.
                    if reuse.is_none() {
                        self.free(client.clone(), std::mem::take(&mut held.line));
                        held.prev = None;
                    } else if let Some(prev_server) = held.server.clone() {
                        held.prev = Some((prev_server, held.sent.clone()));
                    }
                    held.line.push(server.clone());
                    held.server = Some(server);
                    held.system.clone_from(&request.system);
                    held.tools.clone_from(&request.tools);
                    held.sent.clone_from(&request.messages);
                    held.sent.push(Message {
                        role: Role::Assistant,
                        blocks: blocks.clone(),
                    });
                    held.seeded_epoch = None;
                    if reuse.is_none() || !left_anchors.is_empty() {
                        held.anchors = std::mem::take(&mut left_anchors);
                    }
                    held.last_used = self.next_held_tick();
                }
                if matches!(
                    item,
                    Event::TextDelta(_)
                        | Event::ReasoningDelta(_)
                        | Event::ToolCall(_)
                        | Event::Done { .. }
                ) {
                    forwarded = true;
                }
                if tx.send(Ok(item)).await.is_err() {
                    // This return and the outer send.closed() branch both drop
                    // Running. It cancels a live task exactly once.
                    return Ok(());
                }
            }
            if done {
                return Ok(());
            }
        }
    }
}

/// A task in flight. Dropped while still live, it asks the server to stop it.
struct Running {
    client: OaspClient,
    task: String,
    live: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.live || self.task.is_empty() {
            return;
        }
        let (client, task) = (self.client.clone(), std::mem::take(&mut self.task));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = client.task_cancel(&task, None).await;
            });
        }
    }
}

impl OaspProvider {
    /// Drop a line of contexts on the server, without waiting for the
    /// answer; a request does not wait for it and does not fail with it.
    pub(super) fn free(&self, client: OaspClient, line: Vec<String>) {
        if line.is_empty() {
            return;
        }
        tokio::spawn(async move {
            let _ = Self::drop_line(&client, line).await;
        });
    }

    /// Drop the contexts of a line strictly newest-to-oldest so each child is
    /// removed before its parent (avoiding `"ctx has children"` rejections).
    /// A refusal on one context does not stop dropping older ones; the first
    /// refusal is returned to the caller.
    pub(super) async fn drop_line(client: &OaspClient, line: Vec<String>) -> Result<(), Error> {
        let mut first_error = None;
        for context in line.into_iter().rev() {
            if let Err(err) = client.ctx_drop(&context, false).await
                && first_error.is_none()
            {
                first_error = Some(map_sdk_error(err).0);
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// The server context a caller's context stands for, once a reply has left one.
    pub(super) fn server(&self, id: &str) -> Option<String> {
        let mut map = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let held = map.get_mut(id)?;
        let server = held.server.clone()?;
        held.last_used = self.next_held_tick();
        Some(server)
    }

    pub(super) async fn insert_held(&self, id: String, mut held: Held) {
        let evicted = {
            let mut map = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let mut evicted = Vec::new();
            while map.len() >= MAX_HELD_CONTEXTS {
                let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(removed) = map.remove(&oldest)
                    && !removed.line.is_empty()
                {
                    evicted.push(removed.line);
                }
            }
            held.last_used = self.next_held_tick();
            map.insert(id, held);
            evicted
        };
        if !evicted.is_empty()
            && let Some(client) = self
                .client
                .lock()
                .await
                .as_ref()
                .filter(|c| !c.is_closed())
                .cloned()
        {
            for line in evicted {
                self.free(client.clone(), line);
            }
        }
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_runtime;
#[cfg(test)]
mod tests_semantic;
