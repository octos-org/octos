//! Owner-facing recovery and response for durable model-spend approvals.
use super::*;
use octos_core::spend::{ApprovalSpendBalance, ApprovalSpendDetails, ApprovalSpendScope};
use octos_core::ui_protocol::{ApprovalRespondParams, ApprovalRespondResult, approval_kinds};
use octos_store::usage_ledger::{
    USAGE_LEDGER_FILE,
    spend::{SpendApproval, SpendDecision, SpendScope},
};

pub(super) fn accounting(
    profile: &crate::runtime::ProfileRuntime,
    state: &Arc<AppState>,
    ws: &Arc<dyn TurnConnection>,
    ledger: &Arc<UiProtocolLedger>,
    session: &SessionKey,
    turn: &TurnId,
) -> Option<Arc<dyn octos_llm::openai::OpenAiBilling>> {
    let limits = profile
        .config
        .spend_limits
        .as_ref()
        .filter(|p| p.capped())?;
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
    Some(crate::runtime::model_spend::for_turn(
        limits,
        &profile.profile_id,
        &profile.data_dir,
        storage_session,
        turn.clone(),
        users,
        move |approval| std::future::ready(announce(approval)),
    ))
}

fn storage(error: impl std::fmt::Display) -> RpcError {
    tracing::error!(%error, "spend approval storage unavailable");
    RpcError::internal_error("Spend approval storage is unavailable")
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
        let Ok(profile) =
            validate_session_scope(session, None, authenticated_profile_id(identity).or(routed))
        else {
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
