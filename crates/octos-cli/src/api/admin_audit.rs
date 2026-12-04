use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use super::AppState;
use super::router::AuthIdentity;
use crate::admin_audit_store::{
    AdminAuditPage, AdminAuditQuery, AdminAuditRecordInput, parse_audit_datetime,
};

#[derive(Debug, Deserialize)]
pub struct AdminAuditListParams {
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub target_id: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

impl AdminAuditListParams {
    fn into_query(self) -> Result<AdminAuditQuery, String> {
        Ok(AdminAuditQuery {
            actor: non_empty(self.actor),
            action: non_empty(self.action),
            target_id: non_empty(self.target_id),
            from: self
                .from
                .as_deref()
                .map(|value| parse_audit_datetime(value, false))
                .transpose()?,
            to: self
                .to
                .as_deref()
                .map(|value| parse_audit_datetime(value, true))
                .transpose()?,
            limit: self
                .limit
                .unwrap_or_else(|| AdminAuditQuery::default().limit),
            offset: self.offset.unwrap_or_default(),
        })
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub async fn list_audit(
    State(state): State<Arc<AppState>>,
    Query(params): Query<AdminAuditListParams>,
) -> Result<Json<AdminAuditPage>, (StatusCode, String)> {
    let store = state.admin_audit_store.as_ref().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "admin audit store not configured".to_string(),
    ))?;
    let query = params
        .into_query()
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let page = store
        .list(query)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(page))
}

pub(crate) fn actor_from_identity(identity: Option<&AuthIdentity>) -> String {
    match identity {
        Some(AuthIdentity::Admin) => "admin-token".to_string(),
        Some(AuthIdentity::User { id, role, .. }) => {
            let role = match role {
                crate::user_store::UserRole::Admin => "admin",
                crate::user_store::UserRole::User => "user",
            };
            format!("user:{id}:{role}")
        }
        None => "admin-unauthenticated".to_string(),
    }
}

pub(crate) fn summary_value<T: Serialize>(value: &T) -> Option<Value> {
    serde_json::to_value(value).ok()
}

/// T-0937 rework (alan0x): two-phase audit for irreversible admin changes.
/// The INTENT is persisted BEFORE the change; a failed intent refuses the
/// change (fail-closed — no unaudited mutation). The OUTCOME entry is
/// written after; if it fails, the durable intent keeps the change
/// attributable and recoverable on restart.
pub(crate) fn record_admin_intent(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    action: &str,
    target_id: impl Into<String>,
    before_summary: Option<Value>,
) -> eyre::Result<()> {
    record_admin_action(
        state,
        identity,
        action,
        target_id,
        before_summary,
        Some(serde_json::json!({ "phase": "intent" })),
    )
}

/// The outcome half of a two-phase audit. A failure here never strands the
/// change unaudited (the intent is already durable) — log and continue.
pub(crate) fn record_admin_outcome(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    action: &str,
    target_id: impl Into<String>,
    mut after_summary: Value,
) {
    after_summary["phase"] = serde_json::json!("completed");
    if let Err(error) = record_admin_action(
        state,
        identity,
        action,
        target_id,
        None,
        Some(after_summary),
    ) {
        tracing::error!(error = %error, "admin audit completion write failed (intent is durable)");
    }
}

/// The aborted half of a two-phase audit: a known change failure must not
/// be indistinguishable from an interrupted operation (alan0x). Non-fatal —
/// the intent is already durable.
pub(crate) fn record_admin_abort(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    action: &str,
    target_id: impl Into<String>,
    reason: &str,
) {
    let _ = record_admin_action(
        state,
        identity,
        action,
        target_id,
        None,
        Some(serde_json::json!({ "phase": "aborted", "reason": reason })),
    );
}

pub(crate) fn record_admin_action(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    action: &str,
    target_id: impl Into<String>,
    before_summary: Option<Value>,
    after_summary: Option<Value>,
) -> eyre::Result<()> {
    let Some(store) = state.admin_audit_store.as_ref() else {
        return Ok(());
    };
    store.record(AdminAuditRecordInput {
        actor: actor_from_identity(identity),
        action: action.to_string(),
        target_id: target_id.into(),
        before_summary,
        after_summary,
    })?;
    Ok(())
}
