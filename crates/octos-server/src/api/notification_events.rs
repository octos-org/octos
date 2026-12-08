//! Observe only durable events of the exact turn admitted for a subscribed session.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use eyre::Result;
use octos_core::SessionKey;
use octos_store::notification_outbox::{
    Delivery, EventKind, GroupApproval, NotificationOutbox, Observation,
};
use octos_ui_protocol::notifications::Source;
use octos_ui_protocol::ui_protocol::{TurnId, UiNotification};

use super::ui_protocol_ledger::{LedgeredUiProtocolEvent, UiProtocolLedger, UiProtocolLedgerEvent};
use super::{AppState, workspace_registry};
use crate::ui_stores::UiProtocolContractStores;

#[derive(Default)]
pub(crate) struct NotificationEvents {
    targets: Mutex<HashMap<String, Arc<DestinationBinding>>>,
    web_url: std::sync::OnceLock<url::Url>,
    stores: Mutex<HashMap<PathBuf, Arc<NotificationOutbox>>>,
    active: Mutex<HashMap<(SessionKey, TurnId), Arc<Watch>>>,
}

struct Watch {
    outbox: Option<Arc<NotificationOutbox>>,
    session: Option<(String, String)>,
    cron: Option<(String, String)>,
    cron_run: Option<(Arc<octos_bus::CronService>, String)>,
    contracts: Arc<UiProtocolContractStores>,
    team_workspace: Option<(Arc<super::team_auth::TeamRuntime>, String)>,
}

/// Dropping the run (including cancellation) releases its admission stamp.
pub(crate) struct PreparedWatch {
    key: (SessionKey, TurnId),
    watch: Arc<Watch>,
}

pub(crate) struct AdmittedWatch {
    events: Arc<NotificationEvents>,
    prepared: PreparedWatch,
}

impl Drop for AdmittedWatch {
    fn drop(&mut self) {
        let mut active = self.events.active.lock().unwrap_or_else(|e| e.into_inner());
        if active
            .get(&self.prepared.key)
            .is_some_and(|w| Arc::ptr_eq(w, &self.prepared.watch))
        {
            active.remove(&self.prepared.key);
        }
    }
}

impl NotificationEvents {
    /// Reads and turns on a profile with no subscriptions must not create a database.
    pub(crate) fn store(
        &self,
        data_dir: &Path,
        create: bool,
    ) -> Result<Option<Arc<NotificationOutbox>>> {
        let path = data_dir.join("notification-outbox.redb");
        let mut stores = self.stores.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(store) = stores.get(&path) {
            return Ok(Some(store.clone()));
        }
        if !create && !path.try_exists()? {
            return Ok(None);
        }
        let store = Arc::new(if create {
            NotificationOutbox::open(&path)?
        } else {
            NotificationOutbox::open_existing(&path)?
        });
        stores.insert(path, store.clone());
        Ok(Some(store))
    }

    pub(crate) fn prepare(
        &self,
        state: &AppState,
        contracts: &Arc<UiProtocolContractStores>,
        profile: &str,
        data_dir: &Path,
        session: &SessionKey,
        turn: &TurnId,
    ) -> Result<Option<PreparedWatch>> {
        let outbox = self
            .stores
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&data_dir.join("notification-outbox.redb"))
            .cloned();
        let cwd = super::ui_protocol_transport::session_workspace_root_for_profile(
            state.server_runtime(),
            Some(profile),
            session,
        );
        let team_workspace = cwd.as_deref().and_then(|root| {
            state.team_workspaces.as_ref().and_then(|team| {
                team.store()
                    .workspace_for_path(root)
                    .map(|ws_id| (team.clone(), ws_id))
            })
        });
        if outbox.is_none() && team_workspace.is_none() {
            return Ok(None);
        }
        let session_ref =
            workspace_registry::admitted_session_ref(data_dir, profile, session, cwd.as_deref())?;
        let session_source = session_ref
            .map(|reference| {
                source_key(state, profile, &Source::Session(reference.clone()))
                    .map(|key| (key, reference))
            })
            .transpose()?;
        Ok(Some(PreparedWatch {
            key: (session.clone(), turn.clone()),
            watch: Arc::new(Watch {
                outbox,
                session: session_source,
                cron: None,
                cron_run: None,
                contracts: contracts.clone(),
                team_workspace,
            }),
        }))
    }

    /// Only the scheduler's durable continuation supplies a cron occurrence.
    /// A turn id changes when a continuation resumes after a restart.
    pub(crate) fn prepare_continuation(
        &self,
        state: &AppState,
        contracts: &Arc<UiProtocolContractStores>,
        session: &SessionKey,
        turn: &TurnId,
        continuation: &crate::autonomy::master_continuation_scheduler::QueuedMasterContinuation,
    ) -> Result<Option<PreparedWatch>> {
        use crate::autonomy::agent_orchestrator::{
            CRON_FIRE_EXTERNAL_KIND, CRON_FIRE_GROUP, CRON_FIRE_META_JOB_ID,
        };
        use crate::autonomy::master_continuation_scheduler::MasterContinuationReason;
        let profile = continuation.profile_id.as_str();
        let Some(runtime) =
            super::ui_protocol_transport::resolve_session_profile_runtime(state, Some(profile))
        else {
            return Ok(None);
        };
        let cron_run = runtime
            .cron_service
            .clone()
            .zip(continuation.metadata.get("cron_run_id").cloned());
        let mut prepared =
            match self.prepare(state, contracts, profile, &runtime.data_dir, session, turn)? {
                Some(prepared) => prepared,
                None if cron_run.is_some() => PreparedWatch {
                    key: (session.clone(), turn.clone()),
                    watch: Arc::new(Watch {
                        outbox: None,
                        session: None,
                        cron: None,
                        cron_run: None,
                        contracts: contracts.clone(),
                        team_workspace: None,
                    }),
                },
                None => return Ok(None),
            };
        let watch = Arc::get_mut(&mut prepared.watch).expect("watch has not been activated");
        if watch.outbox.is_some()
            && continuation.group_id.as_str() == CRON_FIRE_GROUP
            && matches!(&continuation.reason, MasterContinuationReason::External(kind) if kind == CRON_FIRE_EXTERNAL_KIND)
            && let Some(job) = continuation.metadata.get(CRON_FIRE_META_JOB_ID)
        {
            let cron_key = source_key(state, profile, &Source::Cron(job.clone()))?;
            let id = cron_run
                .as_ref()
                .map(|(_, id)| id.clone())
                .unwrap_or_else(|| continuation.dedupe_key.as_str().to_owned());
            watch.cron = Some((cron_key, id));
        }
        watch.cron_run = cron_run;
        Ok(Some(prepared))
    }

    pub(crate) fn activate(self: &Arc<Self>, prepared: PreparedWatch) -> AdmittedWatch {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(prepared.key.clone(), prepared.watch.clone());
        AdmittedWatch {
            events: self.clone(),
            prepared,
        }
    }

    pub(crate) fn observe(&self, entry: &LedgeredUiProtocolEvent) -> Result<()> {
        let UiProtocolLedgerEvent::Notification(notification) = &entry.event else {
            return Ok(());
        };
        if entry.external_prompt {
            return Ok(());
        }
        let Some(occurred_at) = entry.recorded_at else {
            return Ok(());
        };
        let (turn, kind, approval) = match notification {
            UiNotification::TurnCompleted(e) => (&e.turn_id, EventKind::TurnCompleted, None),
            UiNotification::TurnError(e) => (&e.turn_id, EventKind::TurnFailed, None),
            UiNotification::ApprovalRequested(e) => (
                &e.turn_id,
                EventKind::ApprovalRequested,
                Some(&e.approval_id),
            ),
            _ => return Ok(()),
        };
        let session = notification.session_id();
        let watch = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(session.clone(), turn.clone()))
            .cloned();
        let Some(watch) = watch else {
            return Ok(());
        };
        use octos_bus::cron_types::CronRunStatus;
        let interrupted =
            matches!(notification, UiNotification::TurnError(event) if event.code == "interrupted");
        if let Some((service, run_id)) = &watch.cron_run {
            let terminal = match notification {
                UiNotification::TurnCompleted(_) => Some((CronRunStatus::Succeeded, None)),
                UiNotification::TurnError(event) => Some((
                    if interrupted {
                        CronRunStatus::Interrupted
                    } else {
                        CronRunStatus::Failed
                    },
                    Some(event.message.chars().take(256).collect()),
                )),
                _ => None,
            };
            if let Some((status, error)) = terminal
                && let Err(failure) = service.finish_run(run_id, &turn.0.to_string(), status, error)
            {
                tracing::warn!(%failure, %run_id, "cannot persist terminal cron outcome");
            }
        }
        if watch.outbox.is_none() && watch.team_workspace.is_none() {
            return Ok(());
        }
        if interrupted || notification.topic().is_some() {
            return Ok(());
        }
        if let Some(id) = approval {
            if watch.session.is_none() {
                return Ok(());
            }
            let store = &watch.contracts.approvals;
            if store.pending_owner(session, id).is_none()
                || store.external_owner(id).is_some()
                || store.host_route_owner(id).is_some()
            {
                return Ok(());
            }
        }
        let approval_id = approval.map(|id| id.0.to_string());
        let occurrence = approval_id.clone().unwrap_or_else(|| turn.0.to_string());
        let event = Observation {
            kind,
            occurrence_id: occurrence,
            occurred_at,
            session_ref: watch
                .session
                .as_ref()
                .map(|(_, reference)| reference.clone()),
            approval_id,
            turn_id: Some(turn.0),
            expires_at: None,
        };
        let now = Utc::now();
        if let Some((source, _)) = &watch.session {
            let group = approval.and_then(|id| watch.contracts.approvals.group(id));
            if let (Some(group), Some((team, team_ws_id))) = (&group, &watch.team_workspace) {
                if let Ok(accounts) = team.store().active_writable_accounts(team_ws_id) {
                    let targets: Vec<_> = {
                        let guard = self.targets.lock().unwrap_or_else(|e| e.into_inner());
                        guard
                            .values()
                            .filter(|t| {
                                t.recipient.available()
                                    && accounts.iter().any(|(uid, _)| uid == &t.profile)
                            })
                            .cloned()
                            .collect()
                    };
                    for target in targets {
                        let mut routed = group.clone();
                        routed.destination_id = target.info.id.clone();
                        let _ = target
                            .outbox
                            .enqueue(source, event.clone(), now, Some(routed));
                    }
                }
            } else if let Some(outbox) = &watch.outbox {
                outbox.enqueue(source, event.clone(), now, group)?;
            }
        }
        if let (Some(outbox), Some((job, occurrence))) = (&watch.outbox, &watch.cron) {
            let mut cron = event;
            match cron.kind {
                EventKind::ApprovalRequested => {}
                EventKind::TurnCompleted => {
                    cron.kind = EventKind::CronCompleted;
                    cron.occurrence_id = occurrence.clone();
                }
                EventKind::TurnFailed => {
                    cron.kind = EventKind::CronFailed;
                    cron.occurrence_id = occurrence.clone();
                }
                _ => return Ok(()),
            }
            outbox.enqueue(job, cron, now, None)?;
        }
        Ok(())
    }

    /// Record an out-of-turn session event (such as a remote push, PR creation,
    /// terminal CI status, or remote write approval) into an existing
    /// notification outbox without creating a database when no subscriptions
    /// exist.
    pub(crate) fn record_session_event(
        &self,
        state: &AppState,
        profile: &str,
        data_dir: &Path,
        session: &SessionKey,
        cwd: Option<&Path>,
        event: SessionNotificationEvent,
    ) -> Result<Option<uuid::Uuid>> {
        if session.topic().is_some() {
            return Ok(None);
        }
        let Some(outbox) = self.store(data_dir, false)? else {
            return Ok(None);
        };
        let Some(reference) =
            workspace_registry::admitted_session_ref(data_dir, profile, session, cwd)?
        else {
            return Ok(None);
        };
        let source = source_key(state, profile, &Source::Session(reference.clone()))?;
        let now = Utc::now();
        let observation = Observation {
            kind: event.kind,
            occurrence_id: event.occurrence_id,
            occurred_at: now,
            session_ref: Some(reference),
            approval_id: event.approval_id,
            turn_id: event.turn_id,
            expires_at: event.expires_at,
        };
        outbox.enqueue(&source, observation, now, None)
    }
}

pub(crate) struct SessionNotificationEvent {
    pub kind: EventKind,
    pub occurrence_id: String,
    pub approval_id: Option<String>,
    pub turn_id: Option<uuid::Uuid>,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Bind the subscription to this incarnation of its owner and profile.
pub(crate) fn source_key(state: &AppState, profile: &str, source: &Source) -> Result<String> {
    Ok(serde_json::to_string(&(
        owner_key(state, profile)?,
        source,
    ))?)
}

/// An enabled binding can be revoked while the server is running.
#[async_trait::async_trait]
pub(crate) trait PrivateRecipient: Send + Sync {
    fn available(&self) -> bool;
    fn group_installation(&self) -> Option<(octos_store::im_group_bindings::Installation, String)> {
        None
    }
    async fn send(&self, text: &str) -> octos_store::notification_outbox::SendResult;
}

pub(crate) struct DestinationBinding {
    pub info: octos_ui_protocol::notifications::Destination,
    pub recipient: Arc<dyn PrivateRecipient>,
    pub profile: String,
    pub owner_key: String,
    pub outbox: Arc<NotificationOutbox>,
}

impl NotificationEvents {
    pub(crate) fn set_web_url(&self, raw: &str) -> eyre::Result<()> {
        let url = url::Url::parse(raw)?;
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        eyre::ensure!(
            (url.scheme() == "https" || (local && url.scheme() == "http"))
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "notification Web URL requires HTTPS or loopback HTTP, without credentials, query or fragment"
        );
        self.web_url
            .set(url)
            .map_err(|_| eyre::eyre!("notification URL already configured"))
    }

    pub(crate) fn link(&self, parameter: &str, value: &str) -> Option<String> {
        let mut url = self.web_url.get()?.clone();
        url.query_pairs_mut().append_pair(parameter, value);
        Some(url.into())
    }

    pub(crate) fn register(&self, target: DestinationBinding) -> Result<()> {
        use std::collections::hash_map::Entry;
        match self
            .targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(target.info.id.clone())
        {
            Entry::Vacant(entry) => {
                entry.insert(Arc::new(target));
                Ok(())
            }
            Entry::Occupied(_) => eyre::bail!("duplicate notification binding"),
        }
    }

    pub(crate) fn target(&self, id: &str) -> Option<Arc<DestinationBinding>> {
        self.targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub(crate) fn targets(&self, profile: &str, owner_key: &str) -> Vec<Arc<DestinationBinding>> {
        let mut targets: Vec<_> = self
            .targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|d| d.profile == profile && d.owner_key == owner_key)
            .cloned()
            .collect();
        targets.sort_by(|a, b| a.info.id.cmp(&b.info.id));
        targets
    }

    /// Each durable claim precedes the provider write. No retry on an ambiguous ACK.
    pub(crate) async fn deliver_queued(
        &self,
        state: &AppState,
        ledger: &UiProtocolLedger,
    ) -> Result<()> {
        let stores: Vec<_> = self
            .stores
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for store in stores {
            for id in store.queued(64)? {
                let Some(row) = store.claim(id, Utc::now())? else {
                    continue;
                };
                let target = self
                    .targets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&row.destination_id)
                    .cloned();
                let group_live = group_delivery_current(state, ledger, &row).await;
                let result = match (target, self.link("notification", &id.to_string())) {
                    (Some(target), Some(link))
                        if group_live
                            && Arc::ptr_eq(&store, &target.outbox)
                            && owner_key(state, &target.profile)
                                .is_ok_and(|current| current == target.owner_key)
                            && target.recipient.available() =>
                    {
                        let text = format!("{}\n{}", row.event.kind.summary(), link);
                        target.recipient.send(&text).await
                    }
                    _ => octos_store::notification_outbox::SendResult::Disconnected,
                };
                store.finish(id, result, Utc::now())?;
            }
        }
        Ok(())
    }
}

pub(super) fn group_team_workspace(
    state: &AppState,
    binding: &octos_store::im_group_bindings::Binding,
) -> Option<(Arc<super::team_auth::TeamRuntime>, String)> {
    let team = state.team_workspaces.as_ref()?;
    let root = workspace_registry::get_workspace(
        state,
        &binding.workspace.profile,
        &binding.workspace.workspace_id,
    )
    .ok()?;
    let ws_id = team
        .store()
        .workspace_for_path(Path::new(&root.canonical_path))?;
    Some((team.clone(), ws_id))
}

pub(super) fn team_profile_can_write(
    state: &AppState,
    team: &super::team_auth::TeamRuntime,
    team_ws_id: &str,
    profile: &str,
) -> bool {
    let Some(user) = state
        .user_store
        .as_ref()
        .and_then(|users| users.get(profile).ok().flatten())
    else {
        return false;
    };
    team.store()
        .resolve_grant(&user.id, user.created_at.timestamp_millis(), team_ws_id)
        .ok()
        .flatten()
        .is_some_and(|grant| grant.seat.can_write())
}

pub(super) fn team_group_driver_current(
    state: &AppState,
    team: &super::team_auth::TeamRuntime,
    team_ws_id: &str,
    binding: &octos_store::im_group_bindings::Binding,
    sender_id: &str,
) -> bool {
    binding
        .member_users
        .get(sender_id)
        .is_some_and(|user_id| team_profile_can_write(state, team, team_ws_id, user_id))
}

pub(super) async fn group_approval_binding(
    state: &AppState,
    ledger: &UiProtocolLedger,
    group: &GroupApproval,
) -> Option<octos_store::im_group_bindings::Binding> {
    let binding = ledger
        .group_bindings()
        .await
        .ok()?
        .current(&group.group, &group.claim)
        .ok()??;
    if owner_key(state, &binding.workspace.profile).ok()? != binding.workspace.owner {
        return None;
    }
    if let Some((team, team_ws_id)) = group_team_workspace(state, &binding) {
        return team_group_driver_current(
            state,
            &team,
            &team_ws_id,
            &binding,
            &group.claim.sender_id,
        )
        .then_some(binding);
    }
    (binding.destination.id == group.destination_id).then_some(binding)
}

pub(super) async fn group_delivery_current(
    state: &AppState,
    ledger: &UiProtocolLedger,
    delivery: &Delivery,
) -> bool {
    let Some(group) = &delivery.group else {
        return true;
    };
    let Some(id) = delivery
        .event
        .approval_id
        .as_deref()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
    else {
        return false;
    };
    let Some(binding) = group_approval_binding(state, ledger, group).await else {
        return false;
    };
    let pending = state
        .server_runtime()
        .contracts
        .approvals
        .group(&octos_ui_protocol::ui_protocol::ApprovalId(id));
    if let Some((team, team_ws_id)) = group_team_workspace(state, &binding) {
        let Some(target) = ledger.notifications.target(&delivery.destination_id) else {
            return false;
        };
        return pending
            .as_ref()
            .is_some_and(|p| p.group == group.group && p.claim == group.claim)
            && target.recipient.available()
            && owner_key(state, &target.profile).is_ok_and(|cur| cur == target.owner_key)
            && team_profile_can_write(state, &team, &team_ws_id, &target.profile);
    }
    pending.as_ref() == Some(group)
        && ledger
            .notifications
            .targets(&binding.workspace.profile, &binding.workspace.owner)
            .into_iter()
            .any(|target| {
                target.info.id == group.destination_id
                    && target.recipient.available()
                    && target.recipient.group_installation()
                        == Some((
                            binding.destination.installation.clone(),
                            binding.destination.sender_id.clone(),
                        ))
            })
}

pub(crate) fn owner_key(state: &AppState, profile: &str) -> Result<String> {
    let account_created_at = match &state.user_store {
        Some(store) => store.get(profile)?.map(|user| user.created_at),
        None => None,
    };
    owner_key_for_account(state, profile, account_created_at)
}

pub(super) fn owner_key_for_account(
    state: &AppState,
    profile: &str,
    account_created_at: Option<DateTime<Utc>>,
) -> Result<String> {
    let generation = state
        .profile_store
        .as_ref()
        .map(|s| s.get(profile))
        .transpose()?
        .flatten()
        .ok_or_else(|| eyre::eyre!("notification profile has no durable identity"))?
        .created_at;
    let owner = (profile, generation, account_created_at);
    Ok(serde_json::to_string(&owner)?)
}
