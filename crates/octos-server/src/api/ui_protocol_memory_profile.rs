//! Shared identity and profile resolution for authenticated memory methods.

use super::*;

/// Resolve an explicit session through the same scope rules as session/open
/// and file reads. Omitting it preserves the auth-bound `/api/my/*` contract.
pub(super) fn resolve_memory_profile_id(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: &AuthIdentity,
    session_id: Option<&str>,
    method: &str,
) -> Result<String, RpcError> {
    let Some(profile_store) = state.profile_store.as_ref() else {
        return Err(RpcError::runtime_not_ready(format!(
            "{method}: profile store not configured on this server"
        )));
    };
    let status_error = |status| {
        rest_status_to_rpc_error(
            method,
            status,
            None,
            &RestResourceContext::resource("profile", ""),
        )
    };
    let Some(session_id) = session_id else {
        return crate::api::auth_handlers::resolve_my_profile_id(
            identity,
            profile_store,
            state,
            headers,
        )
        .map_err(status_error);
    };
    if session_id.trim().is_empty() {
        return Err(RpcError::invalid_params("session_id cannot be empty"));
    }
    let key = SessionKey(session_id.to_owned());
    let routed = crate::api::handlers::routed_profile_id_from_headers(state, headers);
    // User identity wins; a routed admin remains confined to its tenant.
    let profile_id = validate_session_scope(
        state.server_runtime(),
        &key,
        None,
        authenticated_profile_id(identity).or(routed.as_deref()),
    )?
    .ok_or_else(|| RpcError::not_found("session", session_id))?;
    // Unknown raw ids must not fall back to the requester's default memory.
    if session_bound_profile_id(state.server_runtime(), &key).is_none() {
        return Err(RpcError::not_found("session", session_id));
    }
    let profile = profile_store
        .get(&profile_id)
        .map_err(|_| RpcError::internal_error("could not read profile"))?
        .ok_or_else(|| RpcError::not_found("profile", &profile_id))?;
    // App peers have a separate namespace and token contract. This feature
    // supports profile memory only; never substitute the profile's store.
    if crate::peers::app_binding::resolve_session_app_binding(
        &profile_store.resolve_data_dir(&profile).join("peers"),
        &key,
    )
    .is_bound_or_refused()
    {
        return Err(RpcError::invalid_params(
            "session memory belongs to an app namespace",
        ));
    }
    Ok(profile_id)
}

pub(super) async fn resolve_memory_profile_runtime(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: &AuthIdentity,
    session_id: Option<&str>,
    method: &str,
) -> Result<(String, Arc<crate::runtime::ProfileRuntime>), RpcError> {
    let profile_id = resolve_memory_profile_id(state, headers, identity, session_id, method)?;
    // Boxed on purpose: the runtime lookup embeds the whole cold-bootstrap
    // future (`ProfileRuntime::bootstrap_with_host_plugins`), and the three
    // Recall handlers are inlined into the WS and stdio dispatch state
    // machines. Keeping that future on the heap keeps the dispatch futures
    // — which tests await on a 2 MiB thread stack — from growing by three
    // bootstraps.
    match Box::pin(ensure_session_profile_runtime(state, Some(&profile_id))).await? {
        Some(runtime) => Ok((profile_id, runtime)),
        None => Err(runtime_unavailable_error(
            profile_runtime_unavailable_message(state, &profile_id),
        )),
    }
}

pub(super) fn auth_or_error(
    ws: &WsConnection,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: &str,
    method: &str,
) -> Option<AuthIdentity> {
    let Some(identity) = identity.cloned() else {
        if close_on_auth_unavailable {
            let _ = close_ws_with_code(ws, 1008, "auth_expired");
        }
        let _ = send_rpc_error(ws, Some(id.to_string()), auth_unavailable_error(method));
        return None;
    };
    Some(identity)
}
