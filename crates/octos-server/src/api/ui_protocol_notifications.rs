//! Authenticated management of notification subscriptions and deep links.
use super::*;
use crate::api::notification_events::{
    DestinationBinding, NotificationEvents, owner_key, source_key,
};
use octos_store::notification_outbox::{Delivery, NotificationOutbox, SendResult, SetResult};
use octos_ui_protocol::notifications as wire;
use octos_ui_protocol::ui_protocol::rpc_error_codes;

use octos_ui_protocol::ui_protocol::methods::{
    NOTIFICATION_GET, NOTIFICATION_RESOLVE, NOTIFICATION_SET,
};

pub(super) const METHODS: [&str; 3] = [NOTIFICATION_GET, NOTIFICATION_SET, NOTIFICATION_RESOLVE];

pub(super) fn start_cron_run(
    state: &AppState,
    params: &TurnStartParams,
    continuation: &QueuedMasterContinuation,
) -> Option<bool> {
    let Some(id) = continuation.metadata.get("cron_run_id") else {
        return Some(true);
    };
    let Some(service) =
        resolve_session_profile_runtime(state, Some(continuation.profile_id.as_str()))
            .and_then(|runtime| runtime.cron_service.clone())
    else {
        return None;
    };
    let workspace = session_workspace_root_for_profile(
        state.server_runtime(),
        Some(continuation.profile_id.as_str()),
        &params.session_id,
    )
    .and_then(|root| root.canonicalize().ok());
    match service.start_run(id, &params.turn_id.0.to_string(), workspace.as_deref()) {
        Ok(started) => Some(started),
        Err(error) => {
            tracing::warn!(%error, %id, "cannot persist cron run before dispatch");
            None
        }
    }
}

pub(super) fn watch_continuation(
    ws: &WsConnection,
    state: &AppState,
    ledger: &UiProtocolLedger,
    contracts: &Arc<UiProtocolContractStores>,
    params: &TurnStartParams,
    continuation: &QueuedMasterContinuation,
) -> Option<crate::api::notification_events::AdmittedWatch> {
    if !ws.is_external()
        && !ws.session_ingress
        && (continuation.metadata.contains_key("cron_run_id")
            || (state.host_managed.is_none() && params.session_id.topic().is_none()))
    {
        match ledger.notifications.prepare_continuation(
            state,
            contracts,
            &params.session_id,
            &params.turn_id,
            continuation,
        ) {
            Ok(prepared) => prepared.map(|watch| ledger.notifications.activate(watch)),
            Err(error) => {
                tracing::warn!(%error,"cannot identify continuation notification source");
                None
            }
        }
    } else {
        None
    }
}

fn not_found() -> RpcError {
    issue(
        rpc_error_codes::RESOURCE_NOT_FOUND,
        "notification_not_found",
        "Notification resource not found",
    )
}
fn issue(code: i64, kind: &str, message: &str) -> RpcError {
    RpcError::new(code, message).with_data(json!({"kind":kind}))
}
fn storage(error: eyre::Report) -> RpcError {
    tracing::error!(%error,"notification storage unavailable");
    RpcError::internal_error("Notification storage unavailable")
}

pub(super) fn check_owner(
    state: &AppState,
    identity: &AuthIdentity,
    connection_profile: Option<&str>,
    profile: &str,
) -> Result<Option<chrono::DateTime<Utc>>, RpcError> {
    if profile.is_empty() || connection_profile.is_some_and(|scope| scope != profile) {
        return Err(not_found());
    }
    let user = state
        .user_store
        .as_ref()
        .map(|store| store.get(profile))
        .transpose()
        .map_err(storage)?
        .flatten();
    match (identity, user) {
        (AuthIdentity::Admin, None) => Ok(None),
        (AuthIdentity::User { id, .. }, Some(user)) if *id == user.id => Ok(Some(user.created_at)),
        _ => Err(not_found()),
    }
}

pub(super) fn check_owner_generation(
    state: &AppState,
    identity: &AuthIdentity,
    scope: Option<&str>,
    profile: &str,
) -> Result<Option<chrono::DateTime<Utc>>, RpcError> {
    let current = check_owner(state, identity, scope, profile)?;
    if let AuthIdentity::User {
        account_created_at, ..
    } = identity
        && current != *account_created_at
    {
        return Err(not_found());
    }
    Ok(current)
}

struct Resource {
    data_dir: PathBuf,
    key: String,
    session: Option<(String, Option<String>)>,
}

async fn resource(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    connection_profile: Option<&str>,
    profile: &str,
    source: &wire::Source,
) -> Result<Resource, RpcError> {
    check_owner(state, identity, connection_profile, profile)?;
    let data_dir = super::super::handlers::resolve_profile_data_dir_by_id(state, profile)
        .map_err(|_| not_found())?;
    let session = match source {
        wire::Source::Session(reference) => {
            let (id, cwd) = super::super::workspace_registry::notification_session(
                state, &data_dir, profile, reference,
            )
            .ok_or_else(not_found)?;
            Some((id.0, cwd.map(|p| p.to_string_lossy().into_owned())))
        }
        wire::Source::Cron(id) => {
            if !super::super::cron_panel::notification_job_exists(&data_dir, id)
                .await
                .map_err(storage)?
            {
                return Err(not_found());
            }
            None
        }
    };
    Ok(Resource {
        data_dir,
        key: source_key(state, profile, source).map_err(storage)?,
        session,
    })
}

fn view(
    events: &NotificationEvents,
    row: Delivery,
    targets: &[Arc<DestinationBinding>],
) -> wire::DeliveryView {
    let label = targets
        .iter()
        .find(|d| d.info.id == row.destination_id)
        .map(|d| d.info.label.clone())
        .unwrap_or_else(|| "Unavailable".into());
    let error_code = match row.outcome {
        Some(SendResult::ProviderRefused) => Some("provider_refused"),
        Some(SendResult::Disconnected) => Some("destination_unavailable"),
        Some(SendResult::Unconfirmed) => Some("delivery_unconfirmed"),
        _ => None,
    };
    wire::DeliveryView {
        event_id: row.event_id,
        kind: row.event.kind,
        occurred_at: row.event.occurred_at,
        summary: row.event.kind.summary().into(),
        destination_label: label,
        status: row.state,
        updated_at: row.updated_at,
        error_code: error_code.map(str::to_string),
        expires_at: row.event.expires_at,
        open_url: events.link("notification", &row.event_id.to_string()),
    }
}

fn settings(
    events: &NotificationEvents,
    store: Option<&NotificationOutbox>,
    source: &str,
    targets: &[Arc<DestinationBinding>],
) -> Result<Value, RpcError> {
    let setting = store
        .map(|s| s.setting(source))
        .transpose()
        .map_err(storage)?
        .unwrap_or_default();
    let deliveries = store
        .map(|s| s.recent(source))
        .transpose()
        .map_err(storage)?
        .unwrap_or_default();
    Ok(json!(wire::Settings {
        revision: setting.revision.to_string(),
        subscription: setting.subscription,
        destinations: targets
            .iter()
            .filter(|d| d.recipient.available())
            .map(|d| d.info.clone())
            .collect(),
        deliveries: deliveries
            .into_iter()
            .map(|row| view(events, row, targets))
            .collect()
    }))
}

pub(super) async fn dispatch(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    features: ConnectionUiFeatures,
    identity: Option<&AuthIdentity>,
    profile: Option<&str>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    if !features.notification_access
        || ws.is_external()
        || ws.session_ingress
        || state.host_managed.is_some()
    {
        return Err(RpcError::method_not_supported(request.method.as_str()));
    }
    rpc(state, ledger, identity, profile, request).await
}

pub(super) async fn rpc(
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    identity: Option<&AuthIdentity>,
    connection_profile: Option<&str>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    let identity = identity.ok_or_else(not_found)?;
    let events = &ledger.notifications;
    if request.method == NOTIFICATION_RESOLVE {
        let p: wire::ResolveParams = serde_json::from_value(request.params.clone())
            .map_err(|_| RpcError::invalid_params("Expected an event ID"))?;
        return resolve(state, ledger, identity, connection_profile, p.event_id)
            .await
            .map(|(r, _)| json!(r));
    }
    let (p, change) = if request.method == NOTIFICATION_SET {
        let p: wire::SetParams = serde_json::from_value(request.params.clone())
            .map_err(|_| RpcError::invalid_params("Invalid notification subscription"))?;
        (
            wire::GetParams {
                profile_id: p.profile_id,
                source: p.source,
            },
            Some((p.revision, p.subscription)),
        )
    } else {
        (
            serde_json::from_value(request.params.clone())
                .map_err(|_| RpcError::invalid_params("Invalid notification source"))?,
            None,
        )
    };
    let resource = resource(
        state,
        identity,
        connection_profile,
        &p.profile_id,
        &p.source,
    )
    .await?;
    let targets = events.targets(
        &p.profile_id,
        &owner_key(state, &p.profile_id).map_err(storage)?,
    );
    let mut store = events.store(&resource.data_dir, false).map_err(storage)?;
    if let Some((revision, sub)) = change {
        let revision = revision
            .parse::<u64>()
            .map_err(|_| RpcError::invalid_params("Invalid notification revision"))?;
        if let Some(s) = &sub {
            if s.events.is_empty() || !s.events.iter().all(|k| p.source.permits(*k)) {
                return Err(RpcError::invalid_params("Invalid events for this source"));
            }
            let available = targets
                .iter()
                .any(|d| d.info.id == s.destination_id && d.recipient.available());
            if !available
                || events
                    .link("notification", &uuid::Uuid::nil().to_string())
                    .is_none()
            {
                return Err(issue(
                    rpc_error_codes::INVALID_PARAMS,
                    "notification_destination_unavailable",
                    "Notification destination unavailable",
                ));
            }
        }
        if sub.is_some() && store.is_none() {
            store = events.store(&resource.data_dir, true).map_err(storage)?;
        }
        if let Some(s) = &store
            && matches!(
                s.set(&resource.key, revision, sub, Utc::now())
                    .map_err(storage)?,
                SetResult::Conflict
            )
        {
            return Err(issue(
                rpc_error_codes::INVALID_PARAMS,
                "notification_conflict",
                "Subscription changed; read it again",
            ));
        }
    }
    settings(events, store.as_deref(), &resource.key, &targets)
}

async fn resolve(
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    identity: &AuthIdentity,
    scope: Option<&str>,
    id: uuid::Uuid,
) -> Result<(wire::Resolution, Delivery), RpcError> {
    for profile in super::super::workspace_registry::scoped_profile_ids(state, scope) {
        if check_owner(state, identity, scope, &profile).is_err() {
            continue;
        }
        let Ok(dir) = super::super::handlers::resolve_profile_data_dir_by_id(state, &profile)
        else {
            continue;
        };
        let Some(store) = ledger.notifications.store(&dir, false).map_err(storage)? else {
            continue;
        };
        let Some(row) = store.get(id).map_err(storage)? else {
            continue;
        };
        let mut resolved_profile = profile.clone();
        let mut team_owner_profile = None;
        if let Some(group) = &row.group {
            check_owner_generation(state, identity, scope, &profile)?;
            if !super::super::notification_events::group_delivery_current(state, ledger, &row).await
            {
                return Err(not_found());
            }
            if let Some(binding) =
                super::super::notification_events::group_approval_binding(state, ledger, group)
                    .await
                && let Some((team, team_ws_id)) =
                    super::super::notification_events::group_team_workspace(state, &binding)
            {
                team.authorize_workspace(
                    state,
                    Some(identity),
                    &team_ws_id,
                    crate::api::team_auth::TeamAction::Approve,
                )?;
                resolved_profile = binding.workspace.profile.clone();
                team_owner_profile = Some(binding.workspace.profile);
            }
        }
        let Ok((_, source)) = serde_json::from_str::<(String, wire::Source)>(&row.source) else {
            return Err(not_found());
        };
        let session = if let Some(owner_profile) = team_owner_profile {
            if row.source != source_key(state, &owner_profile, &source).map_err(storage)? {
                return Err(not_found());
            }
            let owner_dir =
                super::super::handlers::resolve_profile_data_dir_by_id(state, &owner_profile)
                    .map_err(|_| not_found())?;
            let reference = match (&source, row.event.session_ref.as_ref()) {
                (wire::Source::Session(reference), _) => Some(reference.as_str()),
                (_, Some(reference)) => Some(reference.as_str()),
                _ => None,
            };
            reference.and_then(|r| {
                super::super::workspace_registry::notification_session(
                    state,
                    &owner_dir,
                    &owner_profile,
                    r,
                )
                .map(|(s, cwd)| (s.0, cwd.map(|p| p.to_string_lossy().into_owned())))
            })
        } else {
            let bound = resource(state, identity, scope, &profile, &source).await?;
            if row.source != bound.key {
                return Err(not_found());
            }
            match (bound.session, row.event.session_ref.as_ref()) {
                (Some(session), _) => Some(session),
                (None, Some(reference)) => {
                    let session_source = wire::Source::Session(reference.clone());
                    resource(state, identity, scope, &profile, &session_source)
                        .await?
                        .session
                }
                (None, None) => None,
            }
        };
        let (session, cwd) = session.map_or((None, None), |(s, cwd)| (Some(s), cwd));
        if let Some(approval) = &row.event.approval_id {
            if row.event.expires_at.is_none_or(|t| t <= Utc::now()) {
                return Err(issue(
                    rpc_error_codes::INVALID_PARAMS,
                    "notification_expired",
                    "Notification expired",
                ));
            }
            let id = octos_ui_protocol::ui_protocol::ApprovalId(
                uuid::Uuid::parse_str(approval).map_err(|_| not_found())?,
            );
            let contracts = state.server_runtime().contracts.clone();
            if !session.as_ref().is_some_and(|s| {
                contracts
                    .approvals
                    .pending_owner(&SessionKey(s.clone()), &id)
                    .is_some()
            }) || contracts.approvals.external_owner(&id).is_some()
                || contracts.approvals.host_route_owner(&id).is_some()
            {
                return Err(issue(
                    rpc_error_codes::INVALID_PARAMS,
                    "notification_settled",
                    "Approval no longer pending",
                ));
            }
        }
        return Ok((
            wire::Resolution {
                profile_id: resolved_profile,
                source,
                session_id: session,
                cwd,
                approval_id: row.event.approval_id.clone(),
                expires_at: row.event.expires_at,
            },
            row,
        ));
    }
    Err(not_found())
}

pub(super) struct ApprovalLink {
    profile: String,
    source: String,
    session_ref: String,
    session: SessionKey,
    turn: uuid::Uuid,
    deadline: chrono::DateTime<Utc>,
}

pub(super) async fn approval_link(
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    identity: Option<&AuthIdentity>,
    scope: Option<&str>,
    params: &octos_ui_protocol::ui_protocol::ApprovalRespondParams,
) -> Result<Option<ApprovalLink>, RpcError> {
    let Some(id) = params.notification_event_id else {
        return Ok(None);
    };
    let identity = identity.ok_or_else(not_found)?;
    let (resolved, row) = resolve(state, ledger, identity, scope, id).await?;
    if resolved.session_id.as_deref() != Some(params.session_id.0.as_str())
        || row.event.kind != wire::EventKind::ApprovalRequested
        || row
            .event
            .approval_id
            .as_deref()
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            != Some(params.approval_id.0)
    {
        return Err(not_found());
    }
    Ok(Some(ApprovalLink {
        profile: resolved.profile_id,
        source: row.source,
        session: params.session_id.clone(),
        session_ref: row.event.session_ref.ok_or_else(not_found)?,
        turn: row.event.turn_id.ok_or_else(not_found)?,
        deadline: row.event.expires_at.ok_or_else(not_found)?,
    }))
}

impl ApprovalLink {
    /// Called inside the pending decision's write lock, before persisting or waking the tool.
    pub(super) fn check(
        &self,
        state: &AppState,
        turn: Option<&octos_ui_protocol::ui_protocol::TurnId>,
    ) -> Result<(), RpcError> {
        let (owner, _) = serde_json::from_str::<(String, wire::Source)>(&self.source)
            .map_err(|_| not_found())?;
        let dir = super::super::handlers::resolve_profile_data_dir_by_id(state, &self.profile)
            .map_err(|_| not_found())?;
        let (session, _) = super::super::workspace_registry::notification_session(
            state,
            &dir,
            &self.profile,
            &self.session_ref,
        )
        .ok_or_else(not_found)?;
        if turn.map(|t| t.0) != Some(self.turn)
            || session != self.session
            || owner_key(state, &self.profile).map_err(storage)? != owner
        {
            return Err(not_found());
        }
        if Utc::now() >= self.deadline {
            return Err(issue(
                rpc_error_codes::INVALID_PARAMS,
                "notification_expired",
                "Notification expired",
            ));
        }
        Ok(())
    }
}
