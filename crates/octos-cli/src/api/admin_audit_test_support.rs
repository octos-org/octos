//! Shared fixtures for admin-audit regression tests (T-0937).

use std::sync::Arc;

use crate::api::AppState;

/// Minimal state with a real user store + audit store under `dir`.
pub(crate) fn audit_test_state(dir: &std::path::Path) -> Arc<AppState> {
    let mut state = AppState::without_services(dir);
    state.user_store = Some(Arc::new(
        crate::user_store::UserStore::open(dir).expect("user store"),
    ));
    state.admin_audit_store = Some(Arc::new(
        octos_store::admin_audit_store::AdminAuditStore::open(dir).expect("audit store"),
    ));
    state.config_path = Some(dir.join("config.json"));
    Arc::new(state)
}

/// Project the audit log to (actor, action, before, after) rows.
pub(crate) fn audited_rows(state: &AppState) -> Vec<serde_json::Value> {
    state
        .admin_audit_store
        .as_ref()
        .expect("audit list")
        .list(octos_store::admin_audit_store::AdminAuditQuery::default())
        .expect("audit list")
        .entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "actor": e.actor,
                "action": e.action,
                "before": e.before_summary,
                "after": e.after_summary,
            })
        })
        .collect()
}
