use super::super::super::durable_delivery::emit_rule_decision;
use super::*;
use octos_ui_protocol::ui_protocol::{ApprovalRespondParams, ApprovalRespondResult};
pub(super) const EXACT: &str = "exact";

pub(in super::super::super) async fn request_card(
    requester: &UiProtocolApprovalRequester,
    request: ToolApprovalRequest,
    workspace: &str,
    rule: &ResourceRule,
) -> ToolApprovalDecision {
    use octos_agent::ToolApprovalRequester;
    if requester.ws.is_external() || !requester.features.typed_approvals {
        return requester.request_approval(request).await;
    }
    let mut event = approval_event_from_tool_request(
        request,
        requester.session_id.clone(),
        ApprovalId::new(),
        requester.turn_id.clone(),
        requester.features,
    );
    let details = event
        .typed_details
        .get_or_insert_with(|| ApprovalTypedDetails {
            kind: "resource".into(),
            ..Default::default()
        });
    details.resource_rules = Some(wire::Choices {
        can_persist: true,
        narrowest_scope: EXACT.into(),
        scopes: vec![wire::Choice {
            id: EXACT.into(),
            label: summary(rule),
        }],
    });
    let offer = crate::ui_stores::approvals::WorkspaceRuleOffer {
        workspace: workspace.into(),
        rule: rule.clone(),
    };
    requester
        .request_event(event, true, None, Some(offer))
        .await
}

pub(in super::super::super) async fn respond(
    ws: &WsConnection,
    state: &Arc<AppState>,
    profile: Option<&str>,
    request: &RpcRequest<Value>,
) -> Result<Value> {
    use crate::ui_stores::approvals::ApprovalRespondPersistError;
    let params: ApprovalRespondParams = parse(request)?;
    let ctx: wire::List = parse(request)?;
    let c: wire::Commit = serde_json::from_value(request.params["rule_commit"].clone())
        .map_err(|_| reason("invalid_commit", "Invalid rule commit"))?;
    if ws.is_external()
        || params.decision != ApprovalDecision::Approve
        || params.approval_scope.as_deref() != Some("request")
        || c.idempotency_key.is_empty()
        || c.idempotency_key.len() > 128
    {
        return Err(denied());
    }
    let w = Workspace::open(
        ws,
        state,
        profile,
        &params.session_id,
        ctx.session_ref.as_deref(),
    )?;
    w.check(&c.workspace_id)?;
    let revision = c.expected_revision.parse().map_err(|_| stale())?;
    let identity = (params.session_id.to_string(), params.approval_id.0);
    let store = w.settings.database().map_err(storage)?;
    let prior_receipt = || -> Result<_> {
        let applied = store
            .applied(
                &w.settings.key,
                &c.idempotency_key,
                revision,
                c.preview_token,
            )
            .map_err(storage)?
            .transpose()
            .map_err(rejected)?;
        if applied
            .as_ref()
            .is_some_and(|a| a.approved_request.as_ref() != Some(&identity))
        {
            return Err(rejected(Conflict::IdempotencyKey));
        }
        Ok(applied)
    };
    let approvals = &state.server_runtime().contracts.approvals;
    let rule = approvals.pending_rule(&params.session_id, &params.approval_id, &w.settings.key);
    let permissions = effective_permissions_for_session(state, &params.session_id, profile).await?;
    let mut saved = None;
    let mut audit = None;
    let validate_preview = |rule: &ResourceRule| -> Result<()> {
        let tickets = ws.rule_previews.lock().map_err(storage)?;
        let ticket = tickets
            .iter()
            .find(|t| {
                t.token == c.preview_token
                    && t.owner == w.owner
                    && t.key == w.settings.key
                    && t.session == params.session_id
                    && t.created.elapsed() < Duration::from_secs(300)
            })
            .ok_or_else(expired)?;
        if ticket.revision != revision {
            return Err(stale());
        }
        if !matches!(&ticket.change, Change::Create(r, Source::Approval(id)) if r == rule && *id == identity.1)
        {
            return Err(denied());
        }
        Ok(())
    };
    let response = approvals.respond_from(params.clone(), false, |outcome| {
        let rule = rule.ok_or_else(denied)?;
        if unavailable(&rule, &permissions).is_some() {
            return Err(denied());
        }
        if prior_receipt()?.is_none() {
            validate_preview(&rule)?;
        }
        let prepared = store
            .prepare_approval(
                &w.settings.key,
                &c.idempotency_key,
                revision,
                c.preview_token,
                identity.clone(),
                rule,
            )
            .map_err(storage)?
            .map_err(rejected)?;
        let event = crate::api::ui_protocol_approvals::build_decided_event(
            &params,
            outcome,
            profile.unwrap_or_default(),
            Utc::now(),
        );
        let name = outcome
            .context
            .as_ref()
            .map(|context| context.tool_name.clone());
        saved = Some(receipt(&w, &c, &prepared.applied));
        if prepared.record.is_some() {
            emit_rule_decision(ws, &w.ledger, &event, name.as_deref(), prepared).map_err(
                |error| {
                    RpcError::internal_error(format!(
                        "approval/decided durable append failed: {error:?}"
                    ))
                },
            )?;
            audit = Some((event, name));
        } else {
            prepared.commit().map_err(storage)?;
        }
        Ok(())
    });
    let outcome = match response {
        Ok(outcome) => outcome,
        Err(ApprovalRespondPersistError::Rpc(error)) => {
            use octos_ui_protocol::ui_protocol::rpc_error_codes::{
                APPROVAL_NOT_PENDING, UNKNOWN_APPROVAL_ID,
            };
            // A terminal request (or an evicted one) can replay its committed receipt.
            // A live pending request must pass through the persistence callback above.
            if (error.code == UNKNOWN_APPROVAL_ID
                || (error.code == APPROVAL_NOT_PENDING
                    && error
                        .data
                        .as_ref()
                        .is_some_and(|d| d["recorded_decision"] == "approve")))
                && let Some(applied) = prior_receipt()?
            {
                let mut answer = json!(ApprovalRespondResult::accepted(params.approval_id));
                answer["rule_receipt"] = receipt(&w, &c, &applied);
                return Ok(answer);
            }
            return Err(error);
        }
        Err(ApprovalRespondPersistError::Persist(error)) => return Err(error),
    };
    if let (Some((event, name)), Some(sessions)) = (audit, state.sessions.as_ref()) {
        let dir = sessions.lock().await.data_dir();
        audit_approval_decided(
            &state.server_runtime().contracts,
            &dir,
            &event,
            name.as_deref(),
        );
    }
    let mut answer = json!(outcome.result);
    answer["rule_receipt"] = saved.ok_or_else(|| storage("missing rule commit"))?;
    Ok(answer)
}
