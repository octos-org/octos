use super::*;

/// Issue #3494 (UPCR-2026-071): rotate a host-owned app peer's host token.
/// Serialized inside the same host-peer staging lock as `peer/prepare`, so
/// concurrent rotates produce exactly one winner; a torn write or a wrong
/// old token fails closed with the previous digest intact. The new token is
/// returned once in the result and never written to tool args, logs, events
/// or approvals.
/// Issue #3494 (UPCR-2026-071) `peer/host/rotate`: the authenticated owner
/// of a host-owned app peer rotates its host token. The old token is
/// validated before minting; the new token appears in the result ONCE and
/// is never logged; the old digest is invalidated atomically.
pub(super) const APPUI_METHOD_PEER_HOST_ROTATE: &str = "peer/host/rotate";

pub(super) async fn raw_peer_host_rotate(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    _connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    #[derive(Deserialize)]
    struct Params {
        name: String,
        old_token: String,
        #[serde(default)]
        session_id: Option<SessionKey>,
        #[serde(default)]
        profile_id: Option<String>,
    }
    let params: Params = parse_raw_params(request)?;
    let profile_id = nonempty(params.profile_id)
        .ok_or_else(|| RpcError::invalid_params("profile_id is required"))?;
    let originator = params
        .session_id
        .ok_or_else(|| RpcError::invalid_params("session_id is required"))?;
    let (_, data_dir) = resolve_profile_data_dir(state, Some(&profile_id))?;
    let peers_root = data_dir.join("peers");
    let slug = resolve_peer_name_to_slug(&peers_root, &params.name).ok_or_else(|| {
        host_peer_error(
            "peer_not_found",
            format!("peer '{}' is not staged", params.name),
        )
    })?;
    let dir = staged_peer_dir(&peers_root, &slug)
        .ok_or_else(|| host_peer_error("peer_not_found", format!("peer '{slug}' is not staged")))?;
    let staging_lock = state.server_runtime().host_peer_staging_lock(&peers_root);
    let _serialize = staging_lock.lock().await;
    // Re-read under the lock: a loser of a concurrent rotate sees the
    // winner's digest here and its old token no longer matches.
    let mut binding = crate::peers::app_binding::read_host_binding_in(&dir).ok_or_else(|| {
        host_peer_error(
            "peer_binding_mismatch",
            format!("peer '{slug}' exists but is not a host-owned app peer"),
        )
    })?;
    peer_send_input_authorized(&peers_root, &slug, &originator.0).map_err(|_| {
        RpcError::permission_denied(format!("peer '{slug}' is owned by another session"))
            .with_data(json!({ "kind": "peer_originator_mismatch" }))
    })?;
    if !crate::peers::app_binding::host_token_matches(&binding, Some(&params.old_token)) {
        return Err(host_token_error(&slug));
    }
    if peer_is_closed(&peers_root, &slug) {
        return Err(host_peer_error(
            "peer_closed",
            format!("peer '{slug}' was closed; stage a new peer under a new name"),
        ));
    }
    let (token, digest) =
        crate::peers::app_binding::mint_host_token().map_err(RpcError::internal_error)?;
    binding.token_sha256 = digest;
    crate::peers::app_binding::write_host_binding_in(&dir, &binding).map_err(|err| {
        RpcError::internal_error(format!("failed to persist the rotated host token: {err}"))
            .with_data(json!({ "kind": "peer_binding_write_failed" }))
    })?;
    Ok(json!({
        "slug": slug,
        "profile_id": profile_id,
        // One-time display: the only place the new token appears.
        "token": token,
    }))
}
