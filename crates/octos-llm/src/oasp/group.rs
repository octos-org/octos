//! OASP L1 correlated task groups (`oasp.group.v1`: `all`, `race`, `quorum(k)`)
//! and shared-prefix `ctx.fork` fan-out orchestration.

use std::future::Future;

use futures::stream::{FuturesUnordered, StreamExt};
use oasp_sdk::{
    CtxForkParams, CtxForkResult, GroupCancelResult, GroupCreateParams, GroupCreateResult,
    GroupEvent, GroupPolicy, GroupSealResult, GroupStatusResult, OaspError, Schedule, WarmMode,
    WorkloadClass,
};
use tokio::sync::broadcast;

use super::session::{
    OaspConnector, OaspSessionHandle, OaspTaskScope, next_idempotency_key, with_oasp_task_scope,
};

type OaspResult<T> = std::result::Result<T, OaspError>;

/// RAII drop guard that issues best-effort `group.cancel` when a correlated
/// batch/race/quorum future is cancelled before reaching completion.
struct OaspGroupCancelGuard {
    group: OaspGroupHandle,
    reason: &'static str,
    armed: bool,
}

impl OaspGroupCancelGuard {
    fn new(group: OaspGroupHandle, reason: &'static str) -> Self {
        Self {
            group,
            reason,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OaspGroupCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let group = self.group.clone();
        let reason = self.reason;
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if let Err(err) = group.cancel(Some(reason)).await {
                    tracing::debug!(group_id = %group.group_id(), reason, error = %err, "OASP group.cancel failed");
                }
            });
        }
    }
}

/// Handle to a server-managed OASP task group (`group.create` / `group.seal` /
/// `group.status` / `group.cancel` / `group/event`).
#[derive(Clone)]
pub struct OaspGroupHandle {
    connector: OaspConnector,
    create: GroupCreateResult,
}

impl OaspGroupHandle {
    pub fn group_id(&self) -> &str {
        &self.create.group_id
    }

    pub fn create_result(&self) -> &GroupCreateResult {
        &self.create
    }

    pub fn shared_ctx_id(&self) -> Option<&str> {
        self.create.shared_ctx_id.as_deref()
    }

    pub async fn seal(&self) -> OaspResult<GroupSealResult> {
        self.connector
            .client()
            .await?
            .group_seal(&self.create.group_id)
            .await
    }

    pub async fn status(&self) -> OaspResult<GroupStatusResult> {
        self.connector
            .client()
            .await?
            .group_status(&self.create.group_id)
            .await
    }

    pub async fn cancel(&self, reason: Option<&str>) -> OaspResult<GroupCancelResult> {
        self.connector
            .client()
            .await?
            .group_cancel(&self.create.group_id, reason)
            .await
    }

    pub async fn subscribe_events(&self) -> OaspResult<broadcast::Receiver<GroupEvent>> {
        Ok(self.connector.client().await?.subscribe_group_events())
    }

    /// Wait for the terminal `group.satisfied` or `group.failed` notification
    /// for this group, recovering via `group.status` if the broadcast lagged.
    pub async fn wait_terminal(
        &self,
        events: &mut broadcast::Receiver<GroupEvent>,
    ) -> OaspResult<GroupEvent> {
        loop {
            match events.recv().await {
                Ok(ev) if ev.group_id == self.create.group_id => {
                    if matches!(ev.event_type.as_str(), "group.satisfied" | "group.failed") {
                        return Ok(ev);
                    }
                }
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let st = self.status().await?;
                    if st.satisfied
                        || matches!(st.state.as_str(), "satisfied" | "failed" | "cancelled")
                    {
                        let completed = Some(st.completed);
                        let required = st.expected_members;
                        return Ok(GroupEvent {
                            event_type: if st.satisfied || st.state == "satisfied" {
                                "group.satisfied".to_string()
                            } else {
                                "group.failed".to_string()
                            },
                            group_id: st.group_id,
                            policy: Some(st.policy),
                            reason: (!st.satisfied).then_some(st.state),
                            completed,
                            required,
                            winner_task_ids: st.winner_task_ids,
                            cancelled_task_ids: Vec::new(),
                            ts_ms: 0,
                        });
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return Err(OaspError::Closed),
            }
        }
    }

    /// Build an [`OaspTaskScope`] bound to this group and (by default) its
    /// `shared_ctx_id`.
    pub fn member_scope(
        &self,
        ctx_id: Option<String>,
        skip_prefix_messages: usize,
    ) -> OaspTaskScope {
        OaspTaskScope {
            group_id: Some(self.create.group_id.clone()),
            ctx_id: ctx_id.or_else(|| self.create.shared_ctx_id.clone()),
            skip_prefix_messages,
            ..Default::default()
        }
    }

    /// Execute one group member future with its [`OaspTaskScope`] active.
    pub async fn run_member<F, T>(
        &self,
        ctx_id: Option<String>,
        skip_prefix_messages: usize,
        fut: F,
    ) -> T
    where
        F: Future<Output = T>,
    {
        with_oasp_task_scope(self.member_scope(ctx_id, skip_prefix_messages), fut).await
    }
}

impl OaspSessionHandle {
    /// Create a correlated task group, subscribing to `group/event` *before*
    /// `group.create` returns so fast terminal notifications cannot race.
    pub async fn create_group(
        &self,
        mut params: GroupCreateParams,
    ) -> OaspResult<(OaspGroupHandle, broadcast::Receiver<GroupEvent>)> {
        params
            .idempotency_key
            .get_or_insert_with(next_idempotency_key);
        if params.acl.is_none() {
            params.acl = self.default_acl.clone();
        }
        let client = self.client().await?;
        let events = client.subscribe_group_events();
        let create = client.group_create(params).await?;
        let handle = OaspGroupHandle {
            connector: self.connector.clone(),
            create,
        };
        Ok((handle, events))
    }

    pub async fn create_all_group(
        &self,
        expected_members: Option<usize>,
        shared_ctx_id: Option<String>,
        straggler_boost: bool,
        max_concurrency: Option<usize>,
        deadline_ms: Option<u64>,
        default_schedule: Option<Schedule>,
    ) -> OaspResult<(OaspGroupHandle, broadcast::Receiver<GroupEvent>)> {
        let mut params = GroupCreateParams::new(GroupPolicy::All);
        params.expected_members = expected_members;
        params.shared_ctx_id = shared_ctx_id;
        params.straggler_boost = Some(straggler_boost);
        params.max_concurrency = max_concurrency;
        params.deadline_ms = deadline_ms;
        params.default_schedule = default_schedule;
        self.create_group(params).await
    }

    pub async fn create_race_group(
        &self,
        expected_members: Option<usize>,
        shared_ctx_id: Option<String>,
        deadline_ms: Option<u64>,
        default_schedule: Option<Schedule>,
    ) -> OaspResult<(OaspGroupHandle, broadcast::Receiver<GroupEvent>)> {
        let mut params = GroupCreateParams::new(GroupPolicy::Race);
        params.expected_members = expected_members;
        params.shared_ctx_id = shared_ctx_id;
        params.deadline_ms = deadline_ms;
        params.default_schedule = default_schedule;
        self.create_group(params).await
    }

    pub async fn create_quorum_group(
        &self,
        quorum: usize,
        expected_members: Option<usize>,
        shared_ctx_id: Option<String>,
        cancel_on_fail: bool,
        deadline_ms: Option<u64>,
        default_schedule: Option<Schedule>,
    ) -> OaspResult<(OaspGroupHandle, broadcast::Receiver<GroupEvent>)> {
        let mut params = GroupCreateParams::new(GroupPolicy::Quorum(quorum));
        params.expected_members = expected_members;
        params.shared_ctx_id = shared_ctx_id;
        params.cancel_on_fail = Some(cancel_on_fail);
        params.deadline_ms = deadline_ms;
        params.default_schedule = default_schedule;
        self.create_group(params).await
    }

    /// Eagerly fork a shared prefix once via `ctx.fork`, then create a
    /// `GroupPolicy::All` group pinned to that `shared_ctx_id` with batch
    /// scheduling and optional straggler boost. Drops the fork on create error.
    pub async fn fork_and_create_all_group(
        &self,
        mut fork_params: CtxForkParams,
        expected_members: Option<usize>,
        straggler_boost: bool,
        max_concurrency: Option<usize>,
        deadline_ms: Option<u64>,
    ) -> OaspResult<(
        CtxForkResult,
        OaspGroupHandle,
        broadcast::Receiver<GroupEvent>,
    )> {
        fork_params.warm.get_or_insert(WarmMode::Eager);
        let forked = self.ctx_fork(fork_params).await?;
        let batch_sched = Schedule {
            class: Some(WorkloadClass::Batch),
            preemptible: Some(true),
            ..Default::default()
        };
        match self
            .create_all_group(
                expected_members,
                Some(forked.ctx_id.clone()),
                straggler_boost,
                max_concurrency,
                deadline_ms,
                Some(batch_sched),
            )
            .await
        {
            Ok((group, events)) => Ok((forked, group, events)),
            Err(err) => {
                let _ = self.ctx_drop(&forked.ctx_id, true).await;
                Err(err)
            }
        }
    }

    /// Best-effort teardown: cancel any active group members and cascade-drop
    /// its `shared_ctx_id` root if present.
    pub async fn teardown_group_and_prefix(&self, group: &OaspGroupHandle, reason: Option<&str>) {
        let _ = group.cancel(reason).await;
        if let Some(shared) = group.shared_ctx_id() {
            let _ = self.ctx_drop(shared, true).await;
        }
    }

    /// Execute `tasks` concurrently inside a `GroupPolicy::All` group with
    /// `straggler_boost = true` and `Batch` default scheduling, preserving
    /// input order. Falls back to direct execution if group creation fails.
    pub async fn run_all_batch<F, T>(
        &self,
        max_concurrency: Option<usize>,
        shared_ctx_id: Option<String>,
        skip_prefix_messages: usize,
        tasks: Vec<F>,
    ) -> Vec<T>
    where
        F: Future<Output = T>,
    {
        let limit = max_concurrency.unwrap_or(tasks.len()).max(1);
        let batch_sched = Schedule {
            class: Some(WorkloadClass::Batch),
            preemptible: Some(true),
            ..Default::default()
        };
        match self
            .create_all_group(
                Some(tasks.len()),
                shared_ctx_id,
                true,
                max_concurrency,
                None,
                Some(batch_sched),
            )
            .await
        {
            Ok((group, _events)) => {
                let mut guard = OaspGroupCancelGuard::new(group.clone(), "client_batch_dropped");
                let out: Vec<T> = futures::stream::iter(tasks.into_iter().map(|fut| {
                    let g = group.clone();
                    async move { g.run_member(None, skip_prefix_messages, fut).await }
                }))
                .buffered(limit)
                .collect()
                .await;
                guard.disarm();
                out
            }
            Err(err) => {
                tracing::debug!(error = %err, "OASP group.create(all) failed; running batch locally");
                futures::stream::iter(tasks).buffered(limit).collect().await
            }
        }
    }

    /// Execute `tasks` concurrently inside a `GroupPolicy::Race` group; returns
    /// the first `Ok(T)` while the OASP engine cancels losing siblings in-slot.
    pub async fn run_race<F, T, E>(
        &self,
        shared_ctx_id: Option<String>,
        skip_prefix_messages: usize,
        tasks: Vec<F>,
    ) -> std::result::Result<T, Vec<E>>
    where
        F: Future<Output = std::result::Result<T, E>>,
    {
        if tasks.is_empty() {
            return Err(Vec::new());
        }
        let group = self
            .create_race_group(Some(tasks.len()), shared_ctx_id, None, None)
            .await
            .ok()
            .map(|(g, _)| g);
        let mut guard = group
            .as_ref()
            .map(|g| OaspGroupCancelGuard::new(g.clone(), "client_race_dropped"));
        let mut pending: FuturesUnordered<_> = tasks
            .into_iter()
            .map(|fut| {
                let g = group.clone();
                async move {
                    match g {
                        Some(group) => group.run_member(None, skip_prefix_messages, fut).await,
                        None => fut.await,
                    }
                }
            })
            .collect();
        let mut errors = Vec::new();
        while let Some(res) = pending.next().await {
            match res {
                Ok(val) => {
                    if let Some(g) = guard.as_mut() {
                        g.disarm();
                    }
                    return Ok(val);
                }
                Err(err) => errors.push(err),
            }
        }
        if let Some(g) = guard.as_mut() {
            g.disarm();
        }
        Err(errors)
    }

    /// Execute `tasks` concurrently inside a `GroupPolicy::Quorum(quorum)` group
    /// with `cancel_on_fail = true`; returns once `quorum` succeed or fails
    /// fast once `quorum` becomes unreachable.
    pub async fn run_quorum<F, T, E>(
        &self,
        quorum: usize,
        shared_ctx_id: Option<String>,
        skip_prefix_messages: usize,
        tasks: Vec<F>,
    ) -> std::result::Result<Vec<T>, Vec<E>>
    where
        F: Future<Output = std::result::Result<T, E>>,
    {
        let total = tasks.len();
        if quorum == 0 {
            return Ok(Vec::new());
        }
        if total < quorum {
            return Err(Vec::new());
        }
        let group = self
            .create_quorum_group(quorum, Some(total), shared_ctx_id, true, None, None)
            .await
            .ok()
            .map(|(g, _)| g);
        let mut guard = group
            .as_ref()
            .map(|g| OaspGroupCancelGuard::new(g.clone(), "client_quorum_dropped"));
        let mut pending: FuturesUnordered<_> = tasks
            .into_iter()
            .map(|fut| {
                let g = group.clone();
                async move {
                    match g {
                        Some(group) => group.run_member(None, skip_prefix_messages, fut).await,
                        None => fut.await,
                    }
                }
            })
            .collect();
        let mut winners = Vec::with_capacity(quorum);
        let mut errors = Vec::new();
        let mut remaining = total;
        while let Some(res) = pending.next().await {
            remaining -= 1;
            match res {
                Ok(val) => {
                    winners.push(val);
                    if winners.len() >= quorum {
                        if let Some(g) = guard.as_mut() {
                            g.disarm();
                        }
                        return Ok(winners);
                    }
                }
                Err(err) => {
                    errors.push(err);
                    if winners.len() + remaining < quorum {
                        break;
                    }
                }
            }
        }
        if let Some(g) = guard.as_mut() {
            g.disarm();
        }
        if let Some(g) = group {
            let _ = g.cancel(Some("quorum_unreachable")).await;
        }
        Err(errors)
    }
}
