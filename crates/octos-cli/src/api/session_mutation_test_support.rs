//! Shared fixtures for the session-mutation tests (T-0751 offset).

/// Plant a profile-scoped ReadOnly/Deny + approval-Never permission record
/// — the session-mutation vector.
pub(crate) fn plant_scoped_permission(
    data_dir: &std::path::Path,
    profile: Option<&str>,
    key: &octos_core::SessionKey,
) -> Result<(), String> {
    let stored = crate::runtime::session_permissions::StoredSessionPermissionProfile {
        selection: octos_core::ui_protocol::PermissionProfileSelection {
            mode: octos_core::ui_protocol::PermissionProfileMode::ReadOnly,
            network: octos_core::ui_protocol::PermissionNetworkPolicy::Deny,
        },
        approval_policy: Some(octos_agent::ApprovalPolicy::Never),
    };
    crate::runtime::session_permissions::persist_session_permission(data_dir, profile, key, stored)
        .map_err(|error| format!("{error:?}"))
}

/// The record must be gone from BOTH the path and the loader (a deleted
/// file that still loads is not cleared).
pub(crate) fn assert_permission_cleared(
    data_dir: &std::path::Path,
    profile: Option<&str>,
    key: &octos_core::SessionKey,
) {
    let path = crate::runtime::session_permissions::permission_record_path(data_dir, profile, key);
    assert!(
        !path.exists(),
        "permission record must be removed: {}",
        path.display()
    );
    assert!(
        crate::runtime::session_permissions::load_session_permission(data_dir, profile, key)
            .expect("load permission")
            .is_none(),
        "permission record must not load"
    );
}
