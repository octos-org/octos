//! Minimal primary/backup LLM provider failover wrapper.
//!
//! When the primary [`LlmProvider`] fails with a retryable error (408/429/499/5xx/529/timeout/network
//! interruption) after its own internal retries, [`FallbackProvider`] transparently switches to
//! each configured backup provider in order and invokes an optional failover callback.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    ContextSnapshot, Error, Event, LlmProvider, Message, Request, SessionControl, ToolSpec,
};

const DEFAULT_ROUTE_COOLDOWN: Duration = Duration::from_secs(60);
const MAX_FALLBACK_CONTEXTS: usize = 128;
const EVICTION_DROP_MAX_ATTEMPTS: usize = 2;
const EVICTION_DROP_RETRY_DELAY: Duration = Duration::from_millis(100);
const EVICTION_DROP_TIMEOUT: Duration = Duration::from_secs(5);
struct PendingSeed {
    snapshot: ContextSnapshot,
    system: String,
    tools: Vec<ToolSpec>,
    sent: Vec<Message>,
}

#[derive(Default)]
struct FallbackContext {
    /// Lazily-created per-route context IDs, indexed by `FallbackProvider::providers`.
    route_ids: Vec<Option<String>>,
    /// Index of the route that last succeeded for this context.
    active_route: Option<usize>,
    /// Deferred cross-process seed applied once the first context-capable route materializes.
    pending_seed: Option<PendingSeed>,
    last_used: u64,
}

/// A provider paired with a human-readable label (e.g. `openai/gpt-4.1`) and an
/// optional per-route `max_output_tokens` ceiling applied on cloned failover requests.
#[derive(Clone)]
pub struct NamedProvider {
    pub label: String,
    pub provider: Arc<dyn LlmProvider>,
    pub max_output_tokens: Option<u32>,
}

impl NamedProvider {
    pub fn new(label: impl Into<String>, provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            label: label.into(),
            provider,
            max_output_tokens: None,
        }
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<u32>) -> Self {
        self.max_output_tokens = max_output_tokens.filter(|&n| n > 0);
        self
    }
}

/// Notification emitted whenever [`FallbackProvider`] switches from one route to the next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackEvent {
    pub from: String,
    pub to: String,
    pub reason: String,
}

type FailoverCallback = Arc<dyn Fn(FallbackEvent) + Send + Sync>;

/// Wraps a primary [`LlmProvider`] and an ordered list of backups.
#[derive(Clone)]
pub struct FallbackProvider {
    providers: Vec<NamedProvider>,
    on_failover: Option<FailoverCallback>,
    cooldown: Duration,
    cooldown_until: Arc<Mutex<Vec<Option<Instant>>>>,
    contexts: Arc<Mutex<HashMap<String, FallbackContext>>>,
    work_groups: Arc<Mutex<HashMap<String, usize>>>,
    context_tick: Arc<AtomicU64>,
    eviction_drop_failures: Arc<AtomicU64>,
}

impl FallbackProvider {
    pub fn new(primary: NamedProvider, fallbacks: Vec<NamedProvider>) -> Self {
        let mut providers = Vec::with_capacity(1 + fallbacks.len());
        providers.push(primary);
        providers.extend(fallbacks);
        let len = providers.len();
        Self {
            providers,
            on_failover: None,
            cooldown: DEFAULT_ROUTE_COOLDOWN,
            cooldown_until: Arc::new(Mutex::new(vec![None; len])),
            contexts: Arc::new(Mutex::new(HashMap::new())),
            work_groups: Arc::new(Mutex::new(HashMap::new())),
            context_tick: Arc::new(AtomicU64::new(1)),
            eviction_drop_failures: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Number of remote route-context drops that still failed after bounded retries during LRU eviction.
    pub fn eviction_drop_failures(&self) -> u64 {
        self.eviction_drop_failures.load(Ordering::Relaxed)
    }

    pub fn with_on_failover<F>(mut self, callback: F) -> Self
    where
        F: Fn(FallbackEvent) + Send + Sync + 'static,
    {
        self.on_failover = Some(Arc::new(callback));
        self
    }

    /// Override how long a failed route is skipped before being probed again (default: 60s).
    pub fn with_cooldown(mut self, cooldown: Duration) -> Self {
        self.cooldown = cooldown;
        self
    }

    fn candidate_order(&self) -> Vec<usize> {
        let now = Instant::now();
        let slots = self
            .cooldown_until
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut active = Vec::with_capacity(self.providers.len());
        let mut cooled = Vec::new();
        for (idx, until) in slots.iter().enumerate() {
            if until.is_none_or(|t| now >= t) {
                active.push(idx);
            } else {
                cooled.push(idx);
            }
        }
        active.extend(cooled);
        active
    }

    fn mark_cooldown(&self, idx: usize) {
        if self.cooldown.is_zero() {
            return;
        }
        if let Some(slot) = self
            .cooldown_until
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(idx)
        {
            *slot = Some(Instant::now() + self.cooldown);
        }
    }

    fn clear_cooldown(&self, idx: usize) {
        if let Some(slot) = self
            .cooldown_until
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(idx)
        {
            *slot = None;
        }
    }

    fn next_context_tick(&self) -> u64 {
        self.context_tick.fetch_add(1, Ordering::Relaxed)
    }

    fn next_logical_id() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        format!("fb-ctx-{}", NEXT.fetch_add(1, Ordering::Relaxed))
    }

    async fn insert_context(&self, id: String, mut ctx: FallbackContext) {
        let evicted = {
            let mut map = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
            let mut evicted = Vec::new();
            while map.len() >= MAX_FALLBACK_CONTEXTS {
                let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(removed) = map.remove(&oldest) {
                    evicted.push(removed.route_ids);
                }
            }
            ctx.last_used = self.next_context_tick();
            map.insert(id, ctx);
            evicted
        };
        if evicted.is_empty() {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let providers = self.providers.clone();
            let failures = self.eviction_drop_failures.clone();
            rt.spawn(async move {
                Self::drop_evicted_contexts(&providers, evicted, &failures, true).await;
            });
        } else {
            Self::drop_evicted_contexts(
                &self.providers,
                evicted,
                &self.eviction_drop_failures,
                false,
            )
            .await;
        }
    }

    async fn drop_evicted_contexts(
        providers: &[NamedProvider],
        evicted: Vec<Vec<Option<String>>>,
        failures: &AtomicU64,
        has_tokio: bool,
    ) {
        for route_ids in evicted {
            for (idx, route_ctx) in route_ids.into_iter().enumerate() {
                let Some(route_ctx) = route_ctx else {
                    continue;
                };
                let Some(entry) = providers.get(idx) else {
                    continue;
                };
                let Some(control) = entry.provider.control() else {
                    continue;
                };
                let mut last_err: Option<String> = None;
                for attempt in 0..EVICTION_DROP_MAX_ATTEMPTS {
                    let drop_res = if has_tokio {
                        match tokio::time::timeout(
                            EVICTION_DROP_TIMEOUT,
                            control.drop_context(&route_ctx),
                        )
                        .await
                        {
                            Ok(res) => res.map_err(|e| e.to_string()),
                            Err(_) => Err(format!(
                                "timed out after {}s",
                                EVICTION_DROP_TIMEOUT.as_secs()
                            )),
                        }
                    } else {
                        control
                            .drop_context(&route_ctx)
                            .await
                            .map_err(|e| e.to_string())
                    };
                    match drop_res {
                        Ok(()) => {
                            last_err = None;
                            break;
                        }
                        Err(err) => {
                            last_err = Some(err);
                            if attempt + 1 < EVICTION_DROP_MAX_ATTEMPTS && has_tokio {
                                tokio::time::sleep(EVICTION_DROP_RETRY_DELAY).await;
                            }
                        }
                    }
                }
                if let Some(err) = last_err {
                    failures.fetch_add(1, Ordering::Relaxed);
                    eprintln!(
                        "warning: failed to drop evicted route context `{route_ctx}` on provider `{}` after {EVICTION_DROP_MAX_ATTEMPTS} attempts: {err}",
                        entry.label
                    );
                }
            }
        }
    }

    async fn route_context_id(&self, logical_id: &str, route_idx: usize) -> Option<String> {
        let control = self.providers.get(route_idx)?.provider.control()?;
        {
            let mut map = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.get_mut(logical_id)?;
            entry.last_used = self.next_context_tick();
            if let Some(existing) = entry.route_ids.get(route_idx).and_then(Option::as_ref) {
                return Some(existing.clone());
            }
        }
        let created = control.create_context(None).await.ok()?;
        enum Claim {
            Inserted(Option<PendingSeed>),
            Existing(String),
            Missing,
        }
        let claim = {
            let mut map = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get_mut(logical_id) {
                entry.last_used = self.next_context_tick();
                if let Some(slot) = entry.route_ids.get_mut(route_idx) {
                    if let Some(existing) = slot.as_ref() {
                        Claim::Existing(existing.clone())
                    } else {
                        *slot = Some(created.clone());
                        // Only apply a cross-process seed to the primary route (index 0) whose
                        // endpoint/model was matched by the caller.
                        Claim::Inserted(if route_idx == 0 {
                            entry.pending_seed.take()
                        } else {
                            None
                        })
                    }
                } else {
                    Claim::Missing
                }
            } else {
                Claim::Missing
            }
        };
        match claim {
            Claim::Inserted(seed) => {
                if let Some(seed) = seed {
                    control.seed_context(
                        &created,
                        seed.snapshot,
                        seed.system,
                        seed.tools,
                        seed.sent,
                    );
                }
                Some(created)
            }
            Claim::Existing(existing) => {
                let _ = control.drop_context(&created).await;
                Some(existing)
            }
            Claim::Missing => {
                let _ = control.drop_context(&created).await;
                None
            }
        }
    }

    fn active_route_context(&self, logical_id: &str) -> Option<(usize, String)> {
        let mut map = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.get_mut(logical_id)?;
        entry.last_used = self.next_context_tick();
        if let Some(active) = entry.active_route
            && let Some(id) = entry.route_ids.get(active).and_then(Option::as_ref)
        {
            return Some((active, id.clone()));
        }
        entry
            .route_ids
            .iter()
            .enumerate()
            .find_map(|(idx, id)| id.as_ref().map(|id| (idx, id.clone())))
    }

    async fn drop_route_contexts(
        providers: &[NamedProvider],
        route_ids: Vec<Option<String>>,
    ) -> Result<(), Error> {
        let mut first_error = None;
        for (idx, route_ctx) in route_ids.into_iter().enumerate() {
            let Some(route_ctx) = route_ctx else {
                continue;
            };
            let Some(control) = providers.get(idx).and_then(|p| p.provider.control()) else {
                continue;
            };
            if let Err(err) = control.drop_context(&route_ctx).await
                && first_error.is_none()
            {
                first_error = Some(err);
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    async fn run(self, request: Request, tx: &mpsc::Sender<Result<Event, Error>>) {
        let order = self.candidate_order();
        let logical_context = request.context_id.clone();
        for (pos, &idx) in order.iter().enumerate() {
            let entry = &self.providers[idx];
            let mut route_req = request.clone();
            if let Some(limit) = entry.max_output_tokens.filter(|&n| n > 0) {
                let requested = route_req.options.max_output_tokens;
                route_req.options.max_output_tokens = if requested == 0 {
                    entry
                        .provider
                        .default_max_output_tokens()
                        .filter(|&n| n > 0)
                        .unwrap_or(limit)
                        .min(limit)
                } else {
                    requested.min(limit)
                };
            }
            if let Some(ref logical_id) = logical_context {
                route_req.context_id = self.route_context_id(logical_id, idx).await;
            }
            let sent = route_req.options.max_output_tokens;
            let mut stream = entry.provider.stream(route_req);
            let mut emitted_any = false;
            let mut failed: Option<Error> = None;

            while let Some(item) = stream.next().await {
                match item {
                    Ok(ev) => {
                        if matches!(
                            &ev,
                            Event::Done {
                                reason: crate::StopReason::MaxTokens,
                                ..
                            }
                        ) && entry.max_output_tokens.is_some()
                        {
                            // A long generation can outlast the primary's cooldown.
                            // Keep the observed budget separate from the next route's limit.
                            self.clear_cooldown(idx);
                            let next_limit = self
                                .candidate_order()
                                .first()
                                .and_then(|&next| self.providers[next].max_output_tokens);
                            let data = serde_json::json!({
                                "phase": "route_truncation",
                                "max_output_tokens": sent,
                                "next_route_limit": next_limit,
                            });
                            if tx.send(Ok(Event::Telemetry(data))).await.is_err() {
                                return;
                            }
                        }
                        emitted_any = true;
                        if tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        failed = Some(err);
                        break;
                    }
                }
            }

            let Some(err) = failed else {
                self.clear_cooldown(idx);
                if let Some(ref logical_id) = logical_context
                    && let Some(ctx) = self
                        .contexts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(logical_id)
                {
                    ctx.active_route = Some(idx);
                    ctx.last_used = self.next_context_tick();
                }
                return;
            };

            let next_idx = order.get(pos + 1).copied();
            if let Some(next_idx) = next_idx
                && err.should_failover()
            {
                self.mark_cooldown(idx);
                let next_label = self.providers[next_idx].label.clone();
                if let Some(ref cb) = self.on_failover {
                    cb(FallbackEvent {
                        from: entry.label.clone(),
                        to: next_label,
                        reason: err.to_string(),
                    });
                }
                if emitted_any && tx.send(Ok(Event::Reset)).await.is_err() {
                    return;
                }
                continue;
            }

            let _ = tx.send(Err(err)).await;
            return;
        }
    }
}

impl SessionControl for FallbackProvider {
    fn create_context<'a>(
        &'a self,
        parent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async move {
            let id = Self::next_logical_id();
            let mut route_ids = vec![None; self.providers.len()];
            let mut active_route = None;
            if let Some(parent_id) = parent {
                let parent_snapshot = {
                    let mut map = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
                    map.get_mut(parent_id).map(|entry| {
                        entry.last_used = self.next_context_tick();
                        (entry.route_ids.clone(), entry.active_route)
                    })
                };
                if let Some((parent_routes, parent_active)) = parent_snapshot {
                    for (idx, parent_route_ctx) in parent_routes.into_iter().enumerate() {
                        let Some(parent_route_ctx) = parent_route_ctx else {
                            continue;
                        };
                        let Some(control) =
                            self.providers.get(idx).and_then(|p| p.provider.control())
                        else {
                            continue;
                        };
                        match control.create_context(Some(&parent_route_ctx)).await {
                            Ok(forked) => route_ids[idx] = Some(forked),
                            Err(err) => {
                                if let Err(drop_err) =
                                    Self::drop_route_contexts(&self.providers, route_ids).await
                                {
                                    eprintln!(
                                        "warning: rollback drop after failed fork also failed: {drop_err}"
                                    );
                                }
                                return Err(err);
                            }
                        }
                    }
                    active_route = parent_active;
                }
            }
            self.insert_context(
                id.clone(),
                FallbackContext {
                    route_ids,
                    active_route,
                    pending_seed: None,
                    last_used: 0,
                },
            )
            .await;
            Ok(id)
        })
    }

    fn create_context_with_system_root<'a>(
        &'a self,
        system: &'a str,
        tools: &'a [ToolSpec],
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async move {
            // Only warm the currently preferred route; never skip past a healthy
            // non-OASP primary to eagerly dial and warm a cold backup.
            let Some(&idx) = self.candidate_order().first() else {
                return Ok(None);
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(None);
            };
            let Some(route_ctx) = control
                .create_context_with_system_root(system, tools)
                .await?
            else {
                return Ok(None);
            };
            let id = Self::next_logical_id();
            let mut route_ids = vec![None; self.providers.len()];
            route_ids[idx] = Some(route_ctx);
            self.insert_context(
                id.clone(),
                FallbackContext {
                    route_ids,
                    active_route: Some(idx),
                    pending_seed: None,
                    last_used: 0,
                },
            )
            .await;
            Ok(Some(id))
        })
    }

    fn drop_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let removed = self
                .contexts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(id);
            if let Some(entry) = removed {
                Self::drop_route_contexts(&self.providers, entry.route_ids).await?;
            }
            Ok(())
        })
    }

    fn pin_context<'a>(&'a self, id: &'a str, ttl: Duration) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let Some((route_idx, route_ctx)) = self.active_route_context(id) else {
                return Ok(());
            };
            let Some(control) = self
                .providers
                .get(route_idx)
                .and_then(|p| p.provider.control())
            else {
                return Ok(());
            };
            control.pin_context(&route_ctx, ttl).await
        })
    }

    fn unpin_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let Some((route_idx, route_ctx)) = self.active_route_context(id) else {
                return Ok(());
            };
            let Some(control) = self
                .providers
                .get(route_idx)
                .and_then(|p| p.provider.control())
            else {
                return Ok(());
            };
            control.unpin_context(&route_ctx).await
        })
    }

    fn hint_tool_wait<'a>(
        &'a self,
        id: &'a str,
        eta: Duration,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let Some((route_idx, route_ctx)) = self.active_route_context(id) else {
                return Ok(());
            };
            let Some(control) = self
                .providers
                .get(route_idx)
                .and_then(|p| p.provider.control())
            else {
                return Ok(());
            };
            control.hint_tool_wait(&route_ctx, eta).await
        })
    }

    fn prefetch_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let Some((route_idx, route_ctx)) = self.active_route_context(id) else {
                return Ok(());
            };
            let Some(control) = self
                .providers
                .get(route_idx)
                .and_then(|p| p.provider.control())
            else {
                return Ok(());
            };
            control.prefetch_context(&route_ctx).await
        })
    }

    fn snapshot_context(&self, id: &str) -> Option<ContextSnapshot> {
        // Cross-process snapshots are bound to the primary route's endpoint/model,
        // so refuse to export a backup route's context ID after failover.
        let primary_ctx = {
            let mut map = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.get_mut(id)?;
            entry.last_used = self.next_context_tick();
            match entry.active_route {
                Some(0) => entry.route_ids.first().and_then(Option::as_ref).cloned(),
                Some(_) => return None,
                None => {
                    if let Some(cid) = entry.route_ids.first().and_then(Option::as_ref) {
                        Some(cid.clone())
                    } else {
                        return entry.pending_seed.as_ref().map(|s| s.snapshot.clone());
                    }
                }
            }
        }?;
        let control = self.providers.first()?.provider.control()?;
        control.snapshot_context(&primary_ctx)
    }

    fn seed_context(
        &self,
        id: &str,
        snapshot: ContextSnapshot,
        system: String,
        tools: Vec<ToolSpec>,
        sent: Vec<Message>,
    ) {
        let primary_ctx = {
            let mut map = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get_mut(id) else {
                return;
            };
            entry.last_used = self.next_context_tick();
            if entry.active_route.is_some_and(|idx| idx != 0) {
                return;
            }
            if let Some(cid) = entry.route_ids.first().and_then(Option::as_ref) {
                Some(cid.clone())
            } else {
                entry.pending_seed = Some(PendingSeed {
                    snapshot,
                    system,
                    tools,
                    sent,
                });
                return;
            }
        };
        if let Some(route_ctx) = primary_ctx
            && let Some(control) = self.providers.first().and_then(|p| p.provider.control())
        {
            control.seed_context(&route_ctx, snapshot, system, tools, sent);
        }
    }

    fn fork_from_anchor<'a>(
        &'a self,
        boundary_id: &'a str,
        system: String,
        tools: Vec<ToolSpec>,
        sent: Vec<Message>,
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async move {
            let Some(&idx) = self.candidate_order().first() else {
                return Ok(None);
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(None);
            };
            let Some(route_ctx) = control
                .fork_from_anchor(boundary_id, system, tools, sent)
                .await?
            else {
                return Ok(None);
            };
            let id = Self::next_logical_id();
            let mut route_ids = vec![None; self.providers.len()];
            route_ids[idx] = Some(route_ctx);
            self.insert_context(
                id.clone(),
                FallbackContext {
                    route_ids,
                    active_route: Some(idx),
                    pending_seed: None,
                    last_used: 0,
                },
            )
            .await;
            Ok(Some(id))
        })
    }

    fn list_anchors<'a>(
        &'a self,
        id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<crate::AnchorInfo>, Error>> {
        Box::pin(async move {
            let (idx, route_ctx) = match id.and_then(|logical| self.active_route_context(logical)) {
                Some((i, ctx)) => (i, Some(ctx)),
                None => match self.candidate_order().first().copied() {
                    Some(i) => (i, None),
                    None => return Ok(Vec::new()),
                },
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(Vec::new());
            };
            control.list_anchors(route_ctx.as_deref()).await
        })
    }

    fn prefetch_anchor<'a>(&'a self, boundary_id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let Some(&idx) = self.candidate_order().first() else {
                return Ok(());
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(());
            };
            control.prefetch_anchor(boundary_id).await
        })
    }

    fn drop_anchor<'a>(
        &'a self,
        boundary_id: &'a str,
        unpin: bool,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let Some(&idx) = self.candidate_order().first() else {
                return Ok(());
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(());
            };
            control.drop_anchor(boundary_id, unpin).await
        })
    }

    fn context_anchors(&self, id: &str) -> Vec<crate::AnchorInfo> {
        let Some((route_idx, route_ctx)) = self.active_route_context(id) else {
            return Vec::new();
        };
        self.providers
            .get(route_idx)
            .and_then(|p| p.provider.control())
            .map(|c| c.context_anchors(&route_ctx))
            .unwrap_or_default()
    }

    fn engine_load(&self) -> BoxFuture<'_, Result<Option<crate::EngineLoadSnapshot>, Error>> {
        Box::pin(async move {
            let Some(&idx) = self.candidate_order().first() else {
                return Ok(None);
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(None);
            };
            control.engine_load().await
        })
    }

    fn supports_semantic_v1(&self) -> bool {
        self.candidate_order()
            .first()
            .and_then(|&idx| self.providers.get(idx))
            .and_then(|p| p.provider.control())
            .is_some_and(SessionControl::supports_semantic_v1)
    }

    fn create_work_group_with_spec<'a>(
        &'a self,
        spec: crate::WorkGroupSpec,
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async move {
            let Some(&idx) = self.candidate_order().first() else {
                return Ok(None);
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(None);
            };
            let mut spec = spec;
            if let Some(ref logical) = spec.shared_ctx_id
                && let Some((route_idx, route_ctx)) = self.active_route_context(logical)
                && route_idx == idx
            {
                spec.shared_ctx_id = Some(route_ctx);
            }
            let group_id = control.create_work_group_with_spec(spec).await?;
            if let Some(ref gid) = group_id {
                let mut groups = self.work_groups.lock().unwrap_or_else(|e| e.into_inner());
                if groups.len() >= 256
                    && let Some(stale) = groups.keys().next().cloned()
                {
                    groups.remove(&stale);
                }
                groups.insert(gid.clone(), idx);
            }
            Ok(group_id)
        })
    }

    fn bind_context_group(&self, id: &str, group_id: &str) {
        let Some((route_idx, route_ctx)) = self.active_route_context(id) else {
            return;
        };
        if let Some(control) = self
            .providers
            .get(route_idx)
            .and_then(|p| p.provider.control())
        {
            control.bind_context_group(&route_ctx, group_id);
        }
    }

    fn seal_work_group<'a>(&'a self, group_id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let route_idx = self
                .work_groups
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(group_id)
                .copied()
                .or_else(|| self.candidate_order().first().copied());
            let Some(idx) = route_idx else {
                return Ok(());
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(());
            };
            control.seal_work_group(group_id).await
        })
    }

    fn cancel_work_group<'a>(
        &'a self,
        group_id: &'a str,
        reason: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let route_idx = self
                .work_groups
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(group_id)
                .or_else(|| self.candidate_order().first().copied());
            let Some(idx) = route_idx else {
                return Ok(());
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(());
            };
            control.cancel_work_group(group_id, reason).await
        })
    }

    fn work_group_status<'a>(
        &'a self,
        group_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<serde_json::Value>, Error>> {
        Box::pin(async move {
            let route_idx = self
                .work_groups
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(group_id)
                .copied()
                .or_else(|| self.candidate_order().first().copied());
            let Some(idx) = route_idx else {
                return Ok(None);
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(None);
            };
            control.work_group_status(group_id).await
        })
    }

    fn reprioritize_task<'a>(
        &'a self,
        task_id: &'a str,
        class: Option<crate::WorkloadClass>,
        priority: Option<u8>,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let Some(&idx) = self.candidate_order().first() else {
                return Ok(());
            };
            let Some(control) = self.providers.get(idx).and_then(|p| p.provider.control()) else {
                return Ok(());
            };
            control.reprioritize_task(task_id, class, priority).await
        })
    }
}

impl LlmProvider for FallbackProvider {
    fn model_limits(&self) -> BoxFuture<'_, Option<crate::ModelLimits>> {
        // Use the same cooldown order as the stream without opening standby routes.
        self.providers[self.candidate_order()[0]]
            .provider
            .model_limits()
    }

    fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, Error>> {
        let runner = self.clone();
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            tokio::select! {
                _ = tx.closed() => {}
                _ = runner.run(request, &tx) => {}
            }
        });
        ReceiverStream::new(rx).boxed()
    }

    /// Context lifecycle across whichever primary or backup routes support
    /// [`SessionControl`], materialized lazily per route on first use.
    fn control(&self) -> Option<&dyn SessionControl> {
        self.providers
            .iter()
            .any(|p| p.provider.control().is_some())
            .then_some(self)
    }
}

#[cfg(test)]
mod tests;
