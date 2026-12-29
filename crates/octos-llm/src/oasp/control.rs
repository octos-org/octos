use std::time::Duration;

use futures::future::BoxFuture;
use oasp_sdk::{
    CtxAnchorDropParams, CtxAnchorPrefetchParams, CtxForkParams, CtxHintParams, CtxHintState,
    CtxPinParams, GroupCreateParams, GroupPolicy, KvTier, PROFILE_SEMANTIC_V1, SemanticAnchor,
    SemanticAutoConfig, SemanticBoundary, SemanticBoundaryKind, TaskReprioritizeParams, WarmMode,
    WorkloadClass as SdkWorkloadClass,
};
use serde_json::Value;

use super::wire::{
    encode_tools, estimate_messages_tokens, estimate_system_tools_tokens, map_sdk_error,
};
use super::{Held, MAX_SYSTEM_ROOTS, OaspProvider, SystemRoot};
use crate::{
    AnchorInfo, ContextSnapshot, EngineLoadSnapshot, Error, Message, SessionControl, ToolSpec,
    WorkGroupPolicy, WorkGroupSpec, WorkloadClass,
};

fn anchor_to_info(anchor: &SemanticAnchor) -> AnchorInfo {
    AnchorInfo {
        boundary_id: anchor.boundary_id.clone(),
        ctx_id: anchor.ctx_id.clone(),
        token_pos: anchor.token_pos,
        kind: anchor
            .kind
            .as_ref()
            .and_then(|k| serde_json::to_value(k).ok())
            .and_then(|v| v.as_str().map(ToOwned::to_owned)),
        tier: anchor
            .tier
            .as_ref()
            .and_then(|t| serde_json::to_value(t).ok())
            .and_then(|v| v.as_str().map(ToOwned::to_owned)),
        has_state: anchor.has_state,
    }
}

fn map_workload_class(class: WorkloadClass) -> SdkWorkloadClass {
    match class {
        WorkloadClass::Interactive => SdkWorkloadClass::Interactive,
        WorkloadClass::Control => SdkWorkloadClass::Control,
        WorkloadClass::Agent => SdkWorkloadClass::Agent,
        WorkloadClass::Batch => SdkWorkloadClass::Batch,
        WorkloadClass::Background => SdkWorkloadClass::Background,
    }
}

impl SessionControl for OaspProvider {
    fn create_context<'a>(
        &'a self,
        parent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async move {
            let id = Self::next_context_id();
            let parent = parent.and_then(|parent| {
                let mut map = self.held.lock().unwrap_or_else(|e| e.into_inner());
                let entry = map.get_mut(parent)?;
                entry.last_used = self.next_held_tick();
                Some(entry.clone())
            });
            let mut held = Held::default();
            // A fresh context needs no call: the first reply creates it.
            if let Some(Held {
                server: Some(server),
                system,
                tools,
                sent,
                prev,
                ..
            }) = parent
            {
                let ends_with_tool_call = sent.last().is_some_and(|m| {
                    m.blocks
                        .iter()
                        .any(|b| matches!(b, crate::Block::ToolCall(_)))
                });
                if ends_with_tool_call {
                    if let Some((prev_server, prev_sent)) = prev {
                        let client = self.client().await.map_err(|(e, _)| e)?;
                        let sem = self.supports_semantic_v1()
                            || client
                                .hello()
                                .accepted_profiles
                                .iter()
                                .any(|p| p == PROFILE_SEMANTIC_V1);
                        let est = estimate_system_tools_tokens(&system, &tools)
                            + estimate_messages_tokens(&prev_sent);
                        let forked = client
                            .ctx_fork(CtxForkParams {
                                parent_ctx_id: Some(prev_server),
                                semantic_boundaries: sem.then(|| {
                                    vec![SemanticBoundary::branch_point(
                                        format!("octos_branch_{id}"),
                                        est,
                                    )]
                                }),
                                semantic_auto: sem.then(SemanticAutoConfig::default_agentic),
                                ..Default::default()
                            })
                            .await
                            .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
                        held = Held {
                            server: Some(forked.ctx_id.clone()),
                            line: vec![forked.ctx_id],
                            system,
                            tools,
                            sent: prev_sent,
                            prev: None,
                            seeded_epoch: None,
                            group_id: None,
                            anchors: forked.anchors,
                            last_used: 0,
                        };
                    } else if let Ok(Some(root_id)) =
                        self.create_context_with_system_root(&system, &tools).await
                    {
                        return Ok(root_id);
                    }
                } else {
                    let client = self.client().await.map_err(|(e, _)| e)?;
                    let sem = self.supports_semantic_v1()
                        || client
                            .hello()
                            .accepted_profiles
                            .iter()
                            .any(|p| p == PROFILE_SEMANTIC_V1);
                    let est = estimate_system_tools_tokens(&system, &tools)
                        + estimate_messages_tokens(&sent);
                    let forked = client
                        .ctx_fork(CtxForkParams {
                            parent_ctx_id: Some(server),
                            semantic_boundaries: sem.then(|| {
                                vec![SemanticBoundary::branch_point(
                                    format!("octos_branch_{id}"),
                                    est,
                                )]
                            }),
                            semantic_auto: sem.then(SemanticAutoConfig::default_agentic),
                            ..Default::default()
                        })
                        .await
                        .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
                    held = Held {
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
                }
            }
            self.insert_held(id.clone(), held).await;
            Ok(id)
        })
    }

    fn create_context_with_system_root<'a>(
        &'a self,
        system: &'a str,
        tools: &'a [ToolSpec],
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async move {
            let client = self.client().await.map_err(|(e, _)| e)?;
            let sem = self.supports_semantic_v1();
            let epoch = client.engine_epoch_id().to_string();
            let cached = {
                let mut roots = self.system_roots.lock().unwrap_or_else(|e| e.into_inner());
                roots
                    .iter_mut()
                    .find(|entry| {
                        entry.engine_epoch_id == epoch
                            && entry.system == system
                            && entry.tools == tools
                    })
                    .map(|entry| {
                        entry.last_used = self.next_held_tick();
                        (entry.server_ctx_id.clone(), entry.boundary_id.clone())
                    })
            };
            let (root_ctx_id, root_anchors) = match cached {
                Some((root_ctx_id, boundary_id)) => {
                    let anchors = boundary_id
                        .map(|bid| {
                            vec![SemanticAnchor {
                                boundary_id: bid,
                                ctx_id: Some(root_ctx_id.clone()),
                                kind: Some(SemanticBoundaryKind::ImmutablePrefix),
                                tier: Some(KvTier::L2),
                                has_state: true,
                                ..Default::default()
                            }]
                        })
                        .unwrap_or_default();
                    (root_ctx_id, anchors)
                }
                None => {
                    let semantic_v1 = sem
                        || client
                            .hello()
                            .accepted_profiles
                            .iter()
                            .any(|p| p == PROFILE_SEMANTIC_V1);
                    let tick = self.next_held_tick();
                    let declared_boundary = semantic_v1.then(|| format!("octos_sys_root_{tick}"));
                    let sys_est = estimate_system_tools_tokens(system, tools);
                    let forked = client
                        .ctx_fork(CtxForkParams {
                            model: Some(self.model.to_string()),
                            instructions: (!system.is_empty()).then(|| system.to_string()),
                            tools: encode_tools(tools),
                            warm: Some(WarmMode::Eager),
                            semantic_boundaries: declared_boundary.as_ref().map(|bid| {
                                vec![
                                    SemanticBoundary::immutable_prefix(bid.clone(), sys_est)
                                        .with_message_index(0),
                                ]
                            }),
                            semantic_auto: semantic_v1.then(SemanticAutoConfig::default_agentic),
                            ..Default::default()
                        })
                        .await
                        .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
                    if forked.ctx_id.is_empty() {
                        return Ok(None);
                    }
                    let root_ctx_id = forked.ctx_id;
                    let materialized_boundary = forked
                        .anchors
                        .first()
                        .map(|a| a.boundary_id.clone())
                        .or(declared_boundary);
                    let mut evicted_roots: Vec<String> = Vec::new();
                    {
                        let mut roots = self.system_roots.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(existing) = roots
                            .iter_mut()
                            .find(|entry| entry.system == system && entry.tools == tools)
                        {
                            let old =
                                std::mem::replace(&mut existing.server_ctx_id, root_ctx_id.clone());
                            if !old.is_empty() && old != root_ctx_id {
                                evicted_roots.push(old);
                            }
                            existing.boundary_id = materialized_boundary;
                            existing.engine_epoch_id = epoch;
                            existing.last_used = tick;
                        } else {
                            while roots.len() >= MAX_SYSTEM_ROOTS {
                                if let Some((oldest_idx, _)) = roots
                                    .iter()
                                    .enumerate()
                                    .min_by_key(|(_, entry)| entry.last_used)
                                {
                                    let removed = roots.swap_remove(oldest_idx);
                                    if !removed.server_ctx_id.is_empty() {
                                        evicted_roots.push(removed.server_ctx_id);
                                    }
                                } else {
                                    break;
                                }
                            }
                            roots.push(SystemRoot {
                                system: system.to_string(),
                                tools: tools.to_vec(),
                                server_ctx_id: root_ctx_id.clone(),
                                boundary_id: materialized_boundary,
                                engine_epoch_id: epoch,
                                last_used: tick,
                            });
                        }
                    }
                    for evicted in evicted_roots {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(5),
                            client.ctx_drop(&evicted, false),
                        )
                        .await;
                    }
                    (root_ctx_id, forked.anchors)
                }
            };
            let id = Self::next_context_id();
            // Keep `line` empty so dropping the child context only drops its
            // own Turn 1..N outputs and never drops the shared system root.
            let held = Held {
                server: Some(root_ctx_id),
                line: Vec::new(),
                system: system.to_string(),
                tools: tools.to_vec(),
                sent: Vec::new(),
                prev: None,
                seeded_epoch: None,
                group_id: None,
                anchors: root_anchors,
                last_used: 0,
            };
            self.insert_held(id.clone(), held).await;
            Ok(Some(id))
        })
    }

    fn drop_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let held = self
                .held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(id);
            if let Some(held) = held.filter(|held| !held.line.is_empty()) {
                let client = self.client().await.map_err(|(e, _)| e)?;
                Self::drop_line(&client, held.line)
                    .await
                    .map_err(|e| self.redact_error(e))?;
            }
            Ok(())
        })
    }

    fn pin_context<'a>(&'a self, id: &'a str, ttl: Duration) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if let Some(server) = self.server(id) {
                let client = self.client().await.map_err(|(e, _)| e)?;
                client
                    .ctx_pin(CtxPinParams {
                        ctx_id: server,
                        tier: None,
                        ttl_ms: Some(ttl.as_millis() as u64),
                    })
                    .await
                    .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
            }
            Ok(())
        })
    }

    fn unpin_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if let Some(server) = self.server(id) {
                let client = self.client().await.map_err(|(e, _)| e)?;
                client
                    .ctx_unpin(&server)
                    .await
                    .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
            }
            Ok(())
        })
    }

    fn hint_tool_wait<'a>(
        &'a self,
        id: &'a str,
        eta: Duration,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if let Some(server) = self.server(id) {
                let client = self.client().await.map_err(|(e, _)| e)?;
                client
                    .ctx_hint(CtxHintParams {
                        ctx_id: server,
                        state: CtxHintState::ToolWait,
                        eta_ms: Some(eta.as_millis() as u64),
                        target_tier: None,
                    })
                    .await
                    .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
            }
            Ok(())
        })
    }

    fn prefetch_context<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let target = {
                let mut map = self.held.lock().unwrap_or_else(|e| e.into_inner());
                map.get_mut(id).and_then(|entry| {
                    let server = entry.server.clone()?;
                    entry.last_used = self.next_held_tick();
                    let boundary_id = entry.anchors.last().map(|a| a.boundary_id.clone());
                    Some((server, boundary_id))
                })
            };
            let Some((server, boundary_id)) = target else {
                return Ok(());
            };
            let client = self.client().await.map_err(|(e, _)| e)?;
            if !self.supports_semantic_v1() {
                return Ok(());
            }
            client
                .ctx_anchor_prefetch(CtxAnchorPrefetchParams {
                    boundary_id,
                    ctx_id: Some(server),
                    target_tier: Some(KvTier::L1),
                    pin_ttl_ms: Some(60_000),
                })
                .await
                .map_err(|e| self.redact_error(map_sdk_error(e).0))?;
            Ok(())
        })
    }

    fn snapshot_context(&self, id: &str) -> Option<ContextSnapshot> {
        let (server_ctx_id, known_messages, system_tools_sha256, seeded_epoch) = {
            let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let entry = held.get(id)?;
            let server = entry.server.clone()?;
            let digest = crate::system_tools_digest(&entry.system, &entry.tools);
            (server, entry.sent.len(), digest, entry.seeded_epoch.clone())
        };
        let engine_epoch_id = self
            .epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .or(seeded_epoch)
            .unwrap_or_default();
        Some(ContextSnapshot {
            server_ctx_id,
            engine_epoch_id,
            known_messages,
            system_tools_sha256,
        })
    }

    fn seed_context(
        &self,
        id: &str,
        snapshot: ContextSnapshot,
        system: String,
        tools: Vec<ToolSpec>,
        sent: Vec<Message>,
    ) {
        if snapshot.server_ctx_id.is_empty()
            || snapshot.known_messages != sent.len()
            || snapshot.system_tools_sha256.is_empty()
            || snapshot.system_tools_sha256 != crate::system_tools_digest(&system, &tools)
        {
            return;
        }
        if let Some(current_epoch) = self
            .epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
            && current_epoch != snapshot.engine_epoch_id
        {
            return;
        }
        let tick = self.next_held_tick();
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let entry = held.entry(id.to_string()).or_default();
        entry.server = Some(snapshot.server_ctx_id);
        entry.line.clear();
        entry.system = system;
        entry.tools = tools;
        entry.sent = sent;
        entry.seeded_epoch = Some(snapshot.engine_epoch_id);
        entry.last_used = tick;
    }

    fn create_work_group_with_spec<'a>(
        &'a self,
        spec: WorkGroupSpec,
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async move {
            let policy = match spec.policy {
                WorkGroupPolicy::All => GroupPolicy::All,
                WorkGroupPolicy::Race => GroupPolicy::Race,
                WorkGroupPolicy::Quorum(k) => GroupPolicy::Quorum(k.max(1)),
            };
            let shared_ctx_id = spec
                .shared_ctx_id
                .as_deref()
                .and_then(|logical| self.server(logical).or_else(|| Some(logical.to_string())));
            let result = self
                .create_group(GroupCreateParams {
                    expected_members: (spec.expected_members > 0).then_some(spec.expected_members),
                    shared_ctx_id,
                    straggler_boost: Some(spec.straggler_boost),
                    max_concurrency: spec.max_concurrency,
                    deadline_ms: spec.deadline_ms,
                    cancel_on_fail: spec.cancel_on_fail.then_some(true),
                    ..GroupCreateParams::new(policy)
                })
                .await?;
            Ok((!result.group_id.is_empty()).then_some(result.group_id))
        })
    }

    fn fork_from_anchor<'a>(
        &'a self,
        boundary_id: &'a str,
        system: String,
        tools: Vec<ToolSpec>,
        sent: Vec<Message>,
    ) -> BoxFuture<'a, Result<Option<String>, Error>> {
        Box::pin(async move {
            let id = OaspProvider::fork_from_anchor(self, boundary_id, system, tools, sent).await?;
            Ok(Some(id))
        })
    }

    fn list_anchors<'a>(
        &'a self,
        id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<AnchorInfo>, Error>> {
        Box::pin(async move {
            let server_ctx = match id {
                Some(req_id) => {
                    // Accept either a logical context id (`ctx-1`) or an already-known
                    // server context id (`ctx_481`); never widen a scoped query to `None`.
                    let resolved = self.server(req_id).or_else(|| {
                        let (allowed, recorded) = self.session_anchors_for_server(req_id);
                        (!recorded.is_empty() || allowed.len() > 1).then(|| req_id.to_string())
                    });
                    match resolved {
                        Some(cid) => Some(cid),
                        None => return Ok(Vec::new()),
                    }
                }
                None => None,
            };
            let res = OaspProvider::list_anchors(self, server_ctx.as_deref()).await?;
            Ok(res.anchors.iter().map(anchor_to_info).collect())
        })
    }

    fn prefetch_anchor<'a>(&'a self, boundary_id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if !self.supports_semantic_v1() {
                return Ok(());
            }
            let _ = OaspProvider::prefetch_anchor(
                self,
                CtxAnchorPrefetchParams {
                    boundary_id: Some(boundary_id.to_string()),
                    ctx_id: None,
                    target_tier: Some(KvTier::L1),
                    pin_ttl_ms: Some(60_000),
                },
            )
            .await?;
            Ok(())
        })
    }

    fn drop_anchor<'a>(
        &'a self,
        boundary_id: &'a str,
        unpin: bool,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let _ = OaspProvider::drop_anchor(
                self,
                CtxAnchorDropParams {
                    boundary_id: boundary_id.to_string(),
                    unpin,
                },
            )
            .await?;
            Ok(())
        })
    }

    fn context_anchors(&self, id: &str) -> Vec<AnchorInfo> {
        OaspProvider::context_anchors(self, id)
            .iter()
            .map(anchor_to_info)
            .collect()
    }

    fn engine_load(&self) -> BoxFuture<'_, Result<Option<EngineLoadSnapshot>, Error>> {
        Box::pin(async move {
            let st = OaspProvider::engine_state(self).await?;
            let replicas = st.effective_replicas();
            if replicas.is_empty() {
                return Ok(None);
            }
            let mut snap = EngineLoadSnapshot::default();
            let mut max_l1: Option<f64> = None;
            for r in &replicas {
                snap.active_slots = snap.active_slots.saturating_add(r.active_slots);
                snap.max_slots = snap.max_slots.saturating_add(r.max_slots);
                snap.waiting_count = snap.waiting_count.saturating_add(r.waiting_count);
                snap.prefill_queue_tokens = snap
                    .prefill_queue_tokens
                    .saturating_add(r.prefill_queue_tokens);
                snap.overload |= r.overload;
                if let Some(kv) = &r.kv_occupancy {
                    max_l1 = Some(max_l1.map_or(kv.l1_pct, |prev| prev.max(kv.l1_pct)));
                }
            }
            snap.l1_occupancy_pct = max_l1;
            Ok(Some(snap))
        })
    }

    fn supports_semantic_v1(&self) -> bool {
        OaspProvider::supports_semantic_v1(self)
    }

    fn bind_context_group(&self, id: &str, group_id: &str) {
        if group_id.is_empty() {
            return;
        }
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = held.get_mut(id) {
            entry.group_id = Some(group_id.to_string());
        }
    }

    fn seal_work_group<'a>(&'a self, group_id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if !group_id.is_empty() {
                let _ = self.seal_group(group_id).await?;
            }
            Ok(())
        })
    }

    fn cancel_work_group<'a>(
        &'a self,
        group_id: &'a str,
        reason: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if !group_id.is_empty() {
                let _ = self.cancel_group(group_id, reason).await?;
            }
            Ok(())
        })
    }

    fn work_group_status<'a>(
        &'a self,
        group_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Value>, Error>> {
        Box::pin(async move {
            if group_id.is_empty() {
                return Ok(None);
            }
            let status = self.group_status(group_id).await?;
            Ok(serde_json::to_value(status).ok())
        })
    }

    fn reprioritize_task<'a>(
        &'a self,
        task_id: &'a str,
        class: Option<WorkloadClass>,
        priority: Option<u8>,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if task_id.is_empty() {
                return Ok(());
            }
            let _ = OaspProvider::reprioritize_task(
                self,
                TaskReprioritizeParams {
                    task_id: task_id.to_string(),
                    class: class.map(map_workload_class),
                    priority,
                },
            )
            .await?;
            Ok(())
        })
    }
}
