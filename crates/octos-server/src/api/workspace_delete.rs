//! Delete the store named by the catalog, independent of the last socket to open the key.
use super::*;
use crate::api::{
    session_mutation_proxy, ui_protocol_reasoning_effort, ui_protocol_transport, webhook_proxy,
    workspace_registry,
};
use octos_ui_protocol::ui_protocol::SessionRefRecord;

pub(super) async fn delete_project(
    state: &Arc<AppState>,
    key: &SessionKey,
    row: &SessionRefRecord,
    multiple: bool,
    gateway: Option<&(String, crate::process_manager::GatewayApiEndpoint)>,
) -> Result<bool, Response> {
    let conflict = || {
        (
            StatusCode::CONFLICT,
            "session stores cannot be distinguished",
        )
            .into_response()
    };
    let unavailable = || {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "session storage unavailable",
        )
            .into_response()
    };
    let Some(workspace_id) = row.workspace_id.as_deref() else {
        return if multiple { Err(conflict()) } else { Ok(false) };
    };
    let workspace = workspace_registry::get_workspace(state, &row.profile_id, workspace_id)
        .map_err(|_| unavailable())?;
    let cwd = std::path::PathBuf::from(workspace.canonical_path);
    if row.storage_kind != "cwd"
        || workspace.archived
        || !workspace.available
        || !workspace.writable
        || dunce::canonicalize(&cwd).ok().as_ref() != Some(&cwd)
        || !workspace_registry::workspace_allowed(state, &cwd)
    {
        return Err((StatusCode::FORBIDDEN, "workspace unavailable").into_response());
    }
    let profile =
        ui_protocol_transport::resolve_session_profile_runtime(state, Some(&row.profile_id))
            .ok_or_else(unavailable)?;
    let root = state
        .session_cache
        .sessions_root_for_hint(&profile, Some(&cwd));
    if root != crate::runtime::session::project_sessions_root(&cwd, &row.profile_id) {
        return if multiple { Err(conflict()) } else { Ok(false) };
    }
    if dunce::canonicalize(&root).ok().as_ref() != Some(&root)
        || shared_session_gateway(gateway, &root, key)?.is_some()
    {
        return Err(conflict());
    }
    let manager = if let Some(runtime) = state
        .session_cache
        .get_cached_with_hint(&profile, key.clone(), Some(cwd))
        .await
    {
        runtime.sessions.clone()
    } else {
        Arc::new(tokio::sync::Mutex::new(
            octos_bus::SessionManager::open(&root).map_err(|_| unavailable())?,
        ))
    };
    let mut manager = session_mutation_proxy::lock_sessions(manager)
        .await
        .map_err(|_| session_mutation_proxy::busy_response())?;
    manager
        .clear_existing(key)
        .await
        .map_err(|_| unavailable())?;
    drop(manager);
    state
        .session_cache
        .invalidate_store(&row.profile_id, key, &root)
        .await;
    ui_protocol_reasoning_effort::clear_reasoning_effort(&root, key).map_err(|_| unavailable())?;
    workspace_registry::finish_delete(state, &row.profile_id, key, Some(&row.session_ref), || {
        crate::runtime::session_permissions::clear_session_permission_scope(
            &profile.data_dir,
            Some(&row.profile_id),
            key,
        )
        .map_err(|_| RpcError::internal_error("could not delete session settings"))?;
        ui_protocol_transport::clear_session_side_metadata(state, &row.profile_id, key);
        Ok(())
    })
    .map_err(|_| unavailable())?;
    Ok(true)
}

pub(crate) async fn delete_session(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    id: &str,
    reference: Option<&str>,
) -> Response {
    // #995 follow-up — authorize routed profile against identity
    // before using it as `SessionManager` routing context. Pre-fix a
    // forged `X-Profile-Id: <victim>` would delete victim's sessions
    // on a TRUSTED hop.
    let routed_profile_id =
        match authorized_routed_profile_id_from_headers(state, headers, identity) {
            Ok(pid) => pid,
            Err(response) => return response,
        };
    let (candidates, canonical) =
        match session_mutation_key_candidates(state, headers, identity, id).await {
            Ok(target) => target,
            Err(response) => return response,
        };
    let gateway = match session_mutation_gateway(state, headers, identity, id, canonical).await {
        Ok(gateway) => gateway,
        Err(response) => return response,
    };
    let mut deleted = false;
    let mut delegated = false;

    // #924 BLOCK 3: route each candidate through the profile-aware
    // SessionManager resolver — turn persistence writes to the
    // profile's `SessionRuntime.sessions`, so deletes MUST hit the
    // same store. The legacy code locked only `state.sessions`, which
    // did not contain profile-scoped runtime sessions.
    for key in candidates {
        let _sample_lock = if crate::runtime::chat_workspace::sample_mode(&key).is_some() {
            let lock = crate::runtime::chat_workspace::lock_samples().await;
            if ui_protocol_transport::session_has_active_turn(state, &key).await {
                return (StatusCode::CONFLICT, "sample session has a running turn").into_response();
            }
            Some(lock)
        } else {
            None
        };
        // Preserve the lookup precedence and invalidate only this profile/key.
        // Other profiles may have an independently cached copy of the same key.
        let candidate_profile_id = key
            .profile_id()
            .map(ToOwned::to_owned)
            .or_else(|| routed_profile_id.clone())
            .or_else(|| {
                ui_protocol_transport::session_bound_profile_id(state.server_runtime(), &key)
            })
            .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned());
        let (row, multiple) = match workspace_registry::delete_target(
            state,
            &candidate_profile_id,
            &key,
            reference,
        ) {
            Ok(target) => target,
            Err(error) => return (StatusCode::CONFLICT, error.message).into_response(),
        };
        let selected = row.as_ref().map(|row| row.session_ref.as_str());
        let finish = || {
            workspace_registry::finish_delete(state, &candidate_profile_id, &key, selected, || {
                Ok(())
            })
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.message).into_response())
        };
        if let Some(row) = &row {
            match delete_project(state, &key, row, multiple, gateway.as_ref()).await {
                Ok(true) => return StatusCode::NO_CONTENT.into_response(),
                Err(response) => return response,
                Ok(false) => {}
            }
        }
        ui_protocol_transport::restore_session_chat_folder(state, &key);
        let Some(sessions) = ui_protocol_transport::resolve_session_transcript_manager(
            state,
            None,
            routed_profile_id.as_deref(),
            &key,
        )
        .await
        else {
            if canonical {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "session store is unavailable",
                )
                    .into_response();
            }
            let permission_data_dir = ui_protocol_transport::resolve_session_profile_runtime(
                state,
                Some(&candidate_profile_id),
            )
            .map(|runtime| runtime.data_dir.clone())
            .or_else(|| {
                let store = state.profile_store.as_ref()?;
                let profile = store.get(&candidate_profile_id).ok().flatten()?;
                Some(store.resolve_data_dir(&profile))
            });
            if let Some(data_dir) = permission_data_dir
                && let Err(error) =
                    crate::runtime::session_permissions::clear_session_permission_scope(
                        &data_dir,
                        Some(&candidate_profile_id),
                        &key,
                    )
            {
                tracing::warn!(session_key = %key, error = %error.detail, "failed to clear durable session permission without runtime");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not delete session settings",
                )
                    .into_response();
            }
            state
                .session_cache
                .invalidate(&candidate_profile_id, &key)
                .await;
            ui_protocol_transport::clear_session_side_metadata(state, &candidate_profile_id, &key);
            if let Err(response) = finish() {
                return response;
            }
            continue;
        };
        let mut sess = match session_mutation_proxy::lock_sessions(sessions).await {
            Ok(guard) => guard,
            Err(_) => return session_mutation_proxy::busy_response(),
        };
        match shared_session_gateway(gateway.as_ref(), &sess.data_dir(), &key) {
            Err(response) => return response,
            Ok(Some(endpoint)) => {
                delegated = true;
                let permission_data_dir = ui_protocol_transport::resolve_session_profile_runtime(
                    state,
                    Some(&candidate_profile_id),
                )
                .map(|runtime| runtime.data_dir.clone())
                .unwrap_or_else(|| sess.data_dir());
                let root = sess.data_dir();
                let response = session_mutation_proxy::delegate(
                    state.clone(),
                    sess,
                    key.clone(),
                    endpoint,
                    None,
                    Some((candidate_profile_id.clone(), permission_data_dir)),
                )
                .await;
                if !response.status().is_success() {
                    return response;
                }
                deleted = true;
                state
                    .session_cache
                    .invalidate_store(&candidate_profile_id, &key, &root)
                    .await;
                state
                    .session_cache
                    .invalidate(&candidate_profile_id, &key)
                    .await;
                ui_protocol_transport::clear_session_side_metadata(
                    state,
                    &candidate_profile_id,
                    &key,
                );
                if let Err(response) = finish() {
                    return response;
                }
                continue; // The worker also cleared the sidecar before replying.
            }
            Ok(None) => {}
        }
        // A chat's folder goes before its transcript and its record after it,
        // so a folder that cannot be removed leaves the whole chat, and
        // deleting it again retries (UPCR-2026-R1EFC56A3).
        // BH3GEI r4: derive by record roots + key hash — a broken/missing
        // folder or an already-removed record (delete retry) must not skip
        // the store.
        let chat_snapshot_dirs =
            crate::runtime::chat_workspace::chat_snapshot_dirs(&sess.data_dir(), &key);
        if let Err(error) = ui_protocol_transport::remove_session_chat_folder(state, &key) {
            tracing::warn!(session_key = %key, %error, "failed to remove the chat workspace");
            return chat_workspace_not_deleted();
        }
        // T-0793 (N12 P1): the chat's snapshot store keeps plaintext copies
        // OUTSIDE the chat folder and must not survive the delete. Chat
        // folders are per-session, so only this session's snapshot dir goes
        // — never another session's or workspace's store. (Code sessions
        // share a workspace's snapshot store by design; that boundary is
        // recorded in the task.)
        for dir in chat_snapshot_dirs {
            if dir.is_dir()
                && let Err(error) = std::fs::remove_dir_all(&dir)
            {
                tracing::warn!(session_key = %key, %error, "failed to remove the chat snapshot store");
                return chat_workspace_not_deleted();
            }
        }
        let existed = match sess.clear_existing(&key).await {
            Ok(existed) => existed,
            Err(e) => {
                tracing::error!(session_key = %key, error = %e, "delete session from profile-scoped store failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not delete session",
                )
                    .into_response();
            }
        };
        // `SessionManager::clear` removes only the chat JSONL. The
        // per-session reasoning/thinking effort lives in a sidecar
        // (`<topic>.reasoning_effort.json`) next to it, keyed off the same
        // `data_dir`. Clear it for every candidate INDEPENDENTLY of whether a
        // chat JSONL loaded: a sidecar can outlive its JSONL — an older delete
        // that left it behind, or a `session/open` that wrote the sidecar for
        // an otherwise-fresh key before any message was persisted. Without this
        // unlink a deleted session's stale effort is resurrected on the next
        // `session/open` of the same key. The helper reuses
        // `reasoning_effort_path` so the encoding matches, and is
        // idempotent (missing file = `Ok(())`).
        let data_dir = sess.data_dir();
        if let Err(error) = ui_protocol_transport::remove_session_chat_record(state, &key) {
            tracing::warn!(session_key = %key, %error, "failed to remove the chat record");
            return chat_workspace_not_deleted();
        }
        let permission_data_dir = ui_protocol_transport::resolve_session_profile_runtime(
            state,
            Some(&candidate_profile_id),
        )
        .map(|runtime| runtime.data_dir.clone())
        .unwrap_or_else(|| data_dir.clone());
        if let Err(error) = crate::runtime::session_permissions::clear_session_permission_scope(
            &permission_data_dir,
            Some(&candidate_profile_id),
            &key,
        ) {
            tracing::warn!(session_key = %key, error = %error.detail, "failed to clear durable session permission");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not delete session settings",
            )
                .into_response();
        }
        if let Err(e) = ui_protocol_reasoning_effort::clear_reasoning_effort(&data_dir, &key) {
            tracing::warn!(
                session_key = %key,
                error = %e,
                "failed to clear per-session reasoning_effort sidecar on delete"
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not delete session settings",
            )
                .into_response();
        }
        deleted |= existed;
        // Cache hits take the manager lock when refreshing transcript weight.
        // Release it before acquiring the cache's write lock.
        drop(sess);
        state
            .session_cache
            .invalidate_store(&candidate_profile_id, &key, &data_dir)
            .await;
        if let Err(response) = finish() {
            return response;
        }
        state
            .session_cache
            .invalidate(&candidate_profile_id, &key)
            .await;
        ui_protocol_transport::clear_session_side_metadata(state, &candidate_profile_id, &key);
    }

    if let Some((profile_id, endpoint)) = gateway.filter(|_| !canonical && !delegated) {
        let path = format!("/sessions/{}", encode_api_session_path_id(id));
        let response =
            webhook_proxy::api_delete_proxy(state, endpoint.port, &path, endpoint.token.as_deref())
                .await;
        if !response.status().is_success() {
            if !deleted {
                return response;
            }
            tracing::warn!(profile = %profile_id, status = %response.status(),
                "gateway deletion synchronization failed after local success");
        }
    }

    StatusCode::NO_CONTENT.into_response()
}
