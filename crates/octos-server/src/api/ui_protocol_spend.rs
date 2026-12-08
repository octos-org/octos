//! Owner-facing spend settings and durable model-spend approvals.
use super::*;
use octos_core::spend::{ApprovalSpendBalance, ApprovalSpendDetails, ApprovalSpendScope};
use octos_store::usage_ledger::{
    USAGE_LEDGER_FILE,
    spend::{ProfileSpendLimits, SpendApproval, SpendDecision, SpendScope, SpendSettingsUpdate},
};
use octos_ui_protocol::ui_protocol::{
    ApprovalRespondParams, ApprovalRespondResult, approval_kinds,
};

pub(super) fn accounting(
    profile: &crate::runtime::ProfileRuntime,
    state: &Arc<AppState>,
    ws: &Arc<dyn TurnConnection>,
    ledger: &Arc<UiProtocolLedger>,
    session: &SessionKey,
    turn: &TurnId,
) -> Arc<dyn octos_llm::openai::OpenAiBilling> {
    let limits = profile.config.spend_limits.clone().unwrap_or_default();
    if let Some(team_billing) = crate::api::team_spend::for_interactive_turn(
        state,
        ws.spend_identity(),
        &profile.profile_id,
        session,
        turn,
        limits.model_pricing.clone(),
    ) {
        return team_billing;
    }
    let (state, ws, ledger, wire, id) = (
        state.clone(),
        ws.clone(),
        ledger.clone(),
        session.clone(),
        profile.profile_id.clone(),
    );
    let storage_session = ledger.storage_session_id(session);
    let users = state.user_store.clone();
    let announce = move |approval| -> eyre::Result<()> {
        if let Some(identity) = ws.spend_identity()
            && ws.server_owns_turns()
            && principal(&state, identity, &id)
                .map_err(|e| eyre::eyre!(e.message))?
                .is_some()
            && let Some(event) = event(&wire, approval).map_err(|e| eyre::eyre!(e.message))?
        {
            let _ = send_ledger_event_durable(
                ws.as_ref(),
                &ledger,
                UiProtocolLedgerEvent::Notification(UiNotification::ApprovalRequested(event)),
            );
        }
        Ok(())
    };
    crate::runtime::model_spend::for_turn(
        &limits,
        &profile.profile_id,
        &profile.data_dir,
        storage_session,
        turn.clone(),
        users,
        move |approval| std::future::ready(announce(approval)),
    )
}

fn storage(error: impl std::fmt::Display) -> RpcError {
    tracing::error!(%error, "spend storage unavailable");
    RpcError::internal_error("Spend storage is unavailable")
}

/// Resolve the effective owner again on response: a socket can outlive a role
/// or an account. The account's creation time distinguishes a recreated login.
fn principal(
    state: &AppState,
    identity: &AuthIdentity,
    profile: &str,
) -> Result<Option<String>, RpcError> {
    match identity {
        AuthIdentity::Admin => Ok(Some("admin".into())),
        AuthIdentity::User {
            account_created_at: None,
            ..
        } => Ok(None),
        AuthIdentity::User {
            id,
            role,
            account_created_at: Some(generation),
        } => {
            let Some(users) = &state.user_store else {
                return Ok(None);
            };
            let Some(user) = users.get(id).map_err(storage)? else {
                return Ok(None);
            };
            if *generation != user.created_at
                || (id != profile && !(*role == UserRole::Admin && user.role == UserRole::Admin))
            {
                return Ok(None);
            }
            Ok(Some(
                serde_json::to_string(&(id, generation)).map_err(storage)?,
            ))
        }
    }
}

struct OwnerSession {
    profile: String,
    session: SessionKey,
    dir: PathBuf,
    identity: AuthIdentity,
}

impl OwnerSession {
    fn resolve(
        ws: &WsConnection,
        state: &AppState,
        ledger: &UiProtocolLedger,
        session: &SessionKey,
        routed: Option<&str>,
    ) -> Result<Option<Self>, RpcError> {
        let Some(identity) = ws
            .notification_identity
            .as_ref()
            .filter(|_| ws.server_owns_turns())
        else {
            return Ok(None);
        };
        let Ok(profile) = validate_session_scope(
            state.server_runtime(),
            session,
            None,
            authenticated_profile_id(identity).or(routed),
        ) else {
            // A socket may have access to a transcript without owning its spend.
            return Ok(None);
        };
        let profile = profile.unwrap_or_else(|| MAIN_PROFILE_ID.into());
        if crate::runtime::host_scope::profile().is_some_and(|host| host != profile) {
            return Ok(None);
        }
        let dir = if let Some(runtime) = resolve_session_profile_runtime(state, Some(&profile)) {
            runtime.data_dir.clone()
        } else if let Some(store) = &state.profile_store {
            let Some(row) = store.get(&profile).map_err(storage)? else {
                return Ok(None);
            };
            store.resolve_data_dir(&row)
        } else {
            return Ok(None);
        };
        Ok(Some(Self {
            profile,
            session: ledger.storage_session_id(session),
            dir,
            identity: identity.clone(),
        }))
    }

    fn outstanding(&self, state: &AppState) -> Result<Vec<SpendApproval>, RpcError> {
        if !self
            .dir
            .join(USAGE_LEDGER_FILE)
            .try_exists()
            .map_err(storage)?
        {
            return Ok(Vec::new());
        }
        let approvals = PersistentUsageLedger::open_sync(&self.dir)
            .and_then(|db| db.session_spend_approvals(&self.profile, &self.session.0));
        // Check the connection's generation after taking the snapshot so a
        // replacement account's approvals cannot reach an earlier connection.
        if principal(state, &self.identity, &self.profile)?.is_none() {
            return Ok(Vec::new());
        }
        approvals.map_err(storage)
    }
}

fn event(
    session: &SessionKey,
    approval: SpendApproval,
) -> Result<Option<ApprovalRequestedEvent>, RpcError> {
    let Some(turn) = approval.turn_id else {
        return Ok(None);
    };
    if approval.decision.is_some() {
        return Ok(None);
    }
    let mut blocked = Vec::with_capacity(approval.blocked.len());
    for amount in approval.blocked {
        let scope = match amount.scope {
            SpendScope::Day(utc_date) => ApprovalSpendScope::Daily { utc_date },
            SpendScope::Session => ApprovalSpendScope::Session,
            SpendScope::Job => ApprovalSpendScope::Job {
                job_id: approval
                    .job
                    .clone()
                    .ok_or_else(|| storage("missing job for a scheduled spend approval"))?,
            },
        };
        blocked.push(ApprovalSpendBalance {
            scope,
            limit_microusd: amount.limit,
            charged_microusd: amount.charged,
            reserved_microusd: amount.reserved,
            maximum_extra_microusd: amount.extra,
        });
    }
    let quote = approval.quote;
    let maximum = quote.maximum_microusd;
    // Hosted endpoints can carry credentials in their query, path or userinfo.
    // Keep the exact route in the stored quote for the admission recheck.
    let route = reqwest::Url::parse(&quote.route)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or(quote.route);
    let body = format!(
        "Allow one request to {} on {} for up to USD {}.{:06} at deployment prices? Your provider bill may differ.",
        quote.model,
        route,
        maximum / 1_000_000,
        maximum % 1_000_000
    );
    let mut event = ApprovalRequestedEvent::generic(
        session.clone(),
        approval.id,
        turn,
        "model_request",
        "Continuing this turn can cost money",
        body,
    );
    event.approval_kind = Some(approval_kinds::SPEND.into());
    event.typed_details = Some(ApprovalTypedDetails {
        kind: approval_kinds::SPEND.into(),
        spend: Some(ApprovalSpendDetails {
            route,
            model: quote.model,
            maximum_attempt_microusd: maximum,
            blocked,
        }),
        ..Default::default()
    });
    Ok(Some(event))
}

pub(super) async fn pending(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    session: &SessionKey,
    routed: Option<&str>,
) -> Result<Vec<ApprovalRequestedEvent>, RpcError> {
    let Some(owner) = OwnerSession::resolve(ws, state, ledger, session, routed)? else {
        return Ok(vec![]);
    };
    let session = session.clone();
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        owner
            .outstanding(&state)?
            .into_iter()
            .filter_map(|a| event(&session, a).transpose())
            .collect()
    })
    .await
    .map_err(storage)?
}

/// These terms belong to the owner. Replay them to this socket directly;
/// their durable source is the spend ledger, outside shared event history.
pub(super) async fn replay(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    session: &SessionKey,
    routed: Option<&str>,
) {
    match pending(ws, state, ledger, session, routed).await {
        Ok(events) => {
            for event in events {
                let event =
                    UiProtocolLedgerEvent::Notification(UiNotification::ApprovalRequested(event));
                if send_ledger_event_durable(ws, ledger, event).is_err() {
                    break;
                }
            }
        }
        Err(error) => {
            tracing::warn!(message = %error.message, "could not replay pending spend approvals")
        }
    }
}

pub(super) async fn respond(
    ws: &WsConnection,
    state: &Arc<AppState>,
    ledger: &UiProtocolLedger,
    routed: Option<&str>,
    params: &ApprovalRespondParams,
) -> Result<Option<ApprovalRespondResult>, RpcError> {
    let Some(owner) = OwnerSession::resolve(ws, state, ledger, &params.session_id, routed)? else {
        return Ok(None);
    };
    let approval_id = params.approval_id.clone();
    let state_for_read = state.clone();
    let candidate = tokio::task::spawn_blocking(move || {
        let found = owner
            .outstanding(&state_for_read)?
            .into_iter()
            .any(|a| a.id == approval_id && a.turn_id.is_some());
        Ok::<_, RpcError>(found.then_some(owner))
    })
    .await
    .map_err(storage)??;
    let Some(owner) = candidate else {
        return Ok(None);
    };
    if !matches!(
        params.approval_scope.as_deref(),
        None | Some("request" | "approve_once")
    ) {
        return Err(RpcError::invalid_params(
            "A spending decision applies to one request only",
        ));
    }
    let allow = match params.decision {
        ApprovalDecision::Approve => true,
        ApprovalDecision::Deny => false,
        ApprovalDecision::Unknown(_) => {
            return Err(RpcError::invalid_params("Unknown spending decision"));
        }
    };
    let link = notification_rpc::approval_link(
        state,
        ledger,
        Some(&owner.identity),
        Some(&owner.profile),
        params,
    )
    .await?;
    let _session = authorize_existing_session_scope(
        state,
        &params.session_id,
        None,
        authenticated_profile_id(&owner.identity),
        Some(&owner.profile),
        false,
    )
    .await?;
    let state = state.clone();
    let id = params.approval_id.clone();
    tokio::task::spawn_blocking(move || {
        let denied = || {
            RpcError::permission_denied(
                "Only the profile owner or an administrator can decide spend",
            )
        };
        let db = PersistentUsageLedger::open_sync(&owner.dir).map_err(storage)?;
        db.decide_spend_if(&owner.profile, &owner.session.0, &id, |approval| {
            let turn = approval.turn_id.as_ref().ok_or_else(denied)?;
            let actor = principal(&state, &owner.identity, &owner.profile)?.ok_or_else(denied)?;
            if let Some(link) = &link {
                link.check(&state, Some(turn))?;
            }
            Ok::<_, RpcError>(if allow {
                SpendDecision::Approved { principal: actor }
            } else {
                SpendDecision::Denied
            })
        })
        .map_err(storage)??;
        crate::runtime::model_spend::DECISIONS.send_replace(());
        Ok(Some(ApprovalRespondResult::accepted(id)))
    })
    .await
    .map_err(storage)?
}

pub(super) const FEATURE: &str = "spend.limits.v1";
pub(super) const GET: &str = "spend/limits/get";
pub(super) const SET: &str = "spend/limits/set";

pub(super) fn advertise(capabilities: &mut UiProtocolCapabilities) {
    push_capability_feature(&mut capabilities.supported_features, FEATURE);
    capabilities
        .supported_methods
        .extend([GET.to_owned(), SET.to_owned()]);
}

fn denied() -> RpcError {
    RpcError::permission_denied("Spend settings require the profile owner or an administrator")
}

pub(super) fn settings_owner<'a>(
    ws: &'a WsConnection,
    state: &AppState,
    headers: &HeaderMap,
    opened_profile: Option<&str>,
) -> Result<(&'a AuthIdentity, String), RpcError> {
    let identity = ws
        .notification_identity
        .as_ref()
        .filter(|_| ws.server_owns_turns())
        .ok_or_else(denied)?;
    let store = state.profile_store.as_ref().ok_or_else(denied)?;
    let routed = crate::api::handlers::routed_profile_id_from_headers(state, headers);
    let profile = routed
        .or_else(|| {
            authenticated_profile_id(identity)
                .or(opened_profile)
                .map(str::to_owned)
        })
        .or_else(|| store.default_profile())
        .unwrap_or_else(|| crate::api::auth_handlers::ADMIN_PROFILE_ID.to_owned());
    if crate::runtime::host_scope::profile().is_some_and(|host| host != profile)
        || principal(state, identity, &profile)?.is_none()
    {
        return Err(denied());
    }
    Ok((identity, profile))
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Target {
    Profile {},
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GetParams {
    #[serde(rename = "target")]
    _target: Target,
    session_ref: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetParams {
    #[serde(rename = "target")]
    _target: Target,
    expected_revision: u64,
    limits: ProfileSpendLimits,
}

pub(super) async fn settings(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    opened_profile: Option<&str>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    let (identity, profile) = settings_owner(ws, state, headers, opened_profile)?;
    let (session_ref, update) = if request.method == GET {
        (parse_raw_params::<GetParams>(request)?.session_ref, None)
    } else {
        let p: SetParams = parse_raw_params(request)?;
        if !p.limits.valid() || p.expected_revision > ((1 << 53) - 1) {
            return Err(RpcError::invalid_params(
                "Amounts and revisions must be nonnegative JSON safe integers",
            ));
        }
        (None, Some((p.expected_revision, p.limits)))
    };
    let session = if let Some(reference) = session_ref {
        let record =
            crate::api::workspace_registry::resolve_session_ref(state, Some(&profile), &reference)?;
        let runtime = Box::pin(ensure_session_profile_runtime(state, Some(&profile)))
            .await?
            .ok_or_else(|| RpcError::runtime_not_ready("Session profile is unavailable"))?;
        let cwd = record
            .workspace
            .as_ref()
            .map(|w| std::path::Path::new(&w.canonical_path));
        let root = state.session_cache.sessions_root_for_hint(&runtime, cwd);
        Some(match session_storage_scope(&root, &runtime.data_dir) {
            Some(scope) => format!("{}\0~cwd-{scope}", record.session_id),
            None => record.session_id,
        })
    } else {
        None
    };
    let (dir, deployment) =
        if let Some(runtime) = resolve_session_profile_runtime(state, Some(&profile)) {
            (runtime.data_dir.clone(), None)
        } else {
            let store = state.profile_store.as_ref().ok_or_else(denied)?;
            if profile == crate::api::auth_handlers::ADMIN_PROFILE_ID
                && matches!(identity, AuthIdentity::Admin)
            {
                crate::api::auth_handlers::resolve_my_profile_id(identity, store, state, headers)
                    .map_err(|_| denied())?;
            }
            let row = store
                .get(&profile)
                .map_err(storage)?
                .ok_or_else(|| RpcError::not_found("profile", &profile))?;
            let limits = store
                .resolve_runtime_profile(&row)
                .config
                .spend_limits
                .unwrap_or_default();
            (store.resolve_data_dir(&row), Some(limits))
        };
    let identity = identity.clone();
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        let db = PersistentUsageLedger::open_sync(dir).map_err(storage)?;
        if let Some(limits) = deployment {
            db.configure_profile_spend(
                &profile,
                limits.daily_microusd,
                limits.per_session_microusd,
            )
            .map_err(storage)?;
        }
        let confirmed = db
            .profile_spend_settings(&profile, session.as_deref(), update, || {
                principal(&state, &identity, &profile)
                    .map(|v| v.is_some())
                    .map_err(|e| eyre::eyre!(e.message))
            })
            .map_err(|error| {
                match error
                    .downcast_ref::<std::io::Error>()
                    .map(std::io::Error::kind)
                {
                    Some(std::io::ErrorKind::WouldBlock) => RpcError::new(
                        octos_ui_protocol::ui_protocol::rpc_error_codes::RESOURCE_CONFLICT,
                        "Retry after the current unmetered model call finishes",
                    ),
                    _ => storage(error),
                }
            })?;
        let (receipt, stale) = match confirmed {
            SpendSettingsUpdate::Denied => return Err(denied()),
            SpendSettingsUpdate::Confirmed(receipt) => (receipt, false),
            SpendSettingsUpdate::Stale(receipt) => (receipt, true),
        };
        let rev = receipt.revision;
        let mut value = serde_json::to_value(receipt).map_err(storage)?;
        value["target"] = json!({"kind":"profile"});
        if stale {
            let mut err = RpcError::version_conflict("spend_limits", &profile, rev.to_string());
            err.data.get_or_insert_with(|| json!({}))["current"] = value;
            return Err(err);
        }
        Ok(value)
    })
    .await
    .map_err(storage)?
}
