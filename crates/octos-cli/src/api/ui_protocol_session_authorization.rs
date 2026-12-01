//! Ownership and session-manager guards shared by authenticated follow-up operations.
use super::*;

/// Authorize an existing-session follow-up and resolve its authoritative store.
/// UPCR-2026-RC81B9296: ownership and existence precede permission reads/writes.
/// `authenticated_profile_id` comes only from the WS AuthIdentity; stdio's
/// last-open profile is a trusted local routing hint, not an authenticated user.
pub(super) struct AuthorizedExistingSession {
    pub(super) profile_id: Option<String>,
    // Hold the authoritative manager through the follow-up read/write so a
    // concurrent DELETE cannot tombstone and clear between the check and SET.
    pub(super) _sessions_guard: tokio::sync::OwnedMutexGuard<octos_bus::SessionManager>,
}

fn preflight_session_record(data_dir: &Path, session_id: &SessionKey) -> Result<(), RpcError> {
    match octos_bus::SessionManager::session_was_deleted_in_data_dir(data_dir, session_id) {
        Ok(true) => return Err(RpcError::unknown_session(session_id.0.clone())),
        Ok(false) => {}
        Err(_) => {
            return Err(runtime_unavailable_error(
                "Session storage is unavailable; please retry",
            ));
        }
    }
    if !octos_bus::SessionManager::session_known_in_data_dir(data_dir, session_id) {
        return Err(RpcError::unknown_session(session_id.0.clone()));
    }
    Ok(())
}

async fn authorize_with_session_manager(
    sessions: Arc<tokio::sync::Mutex<octos_bus::SessionManager>>,
    session_id: &SessionKey,
    active_profile_id: Option<String>,
) -> Result<AuthorizedExistingSession, RpcError> {
    let mut sessions_guard = match crate::api::session_mutation_proxy::lock_sessions(sessions).await
    {
        Ok(guard) => guard,
        Err(_) => {
            return Err(runtime_unavailable_error(
                "Session storage is busy; please retry",
            ));
        }
    };
    match sessions_guard.session_was_deleted(session_id).await {
        Ok(true) => return Err(RpcError::unknown_session(session_id.0.clone())),
        Ok(false) => {}
        Err(_) => {
            return Err(runtime_unavailable_error(
                "Session storage is unavailable; please retry",
            ));
        }
    }
    if !sessions_guard.session_known(session_id) {
        return Err(RpcError::unknown_session(session_id.0.clone()));
    }
    Ok(AuthorizedExistingSession {
        profile_id: active_profile_id,
        _sessions_guard: sessions_guard,
    })
}

pub(super) async fn authorize_existing_session_scope(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    requested_profile_id: Option<&str>,
    authenticated_profile_id: Option<&str>,
    routing_profile_id: Option<&str>,
) -> Result<AuthorizedExistingSession, RpcError> {
    if session_id.0.trim().is_empty() {
        return Err(RpcError::unknown_session(session_id.0.clone()));
    }
    let active_profile_id = validate_follow_up_session_scope(
        session_id,
        requested_profile_id,
        authenticated_profile_id,
    )?
    .or_else(|| routing_profile_id.map(ToOwned::to_owned));
    // The legacy flat store may contain only the base spelling while the
    // canonical per-user store calls the same record `default`. Use one storage
    // identity for preflight, runtime lookup, and the manager existence check.
    let storage_session_id = crate::runtime::session_ownership::raw_storage_identity(session_id);
    let session_id = &storage_session_id;
    if let Some(profile_id) = active_profile_id.as_deref() {
        ensure_known_profile(state, profile_id)?;
    }
    let mut profile_runtime = resolve_session_profile_runtime(state, active_profile_id.as_deref());
    if profile_runtime.is_none()
        && let Some(profile_id) = active_profile_id.as_deref()
        && let Some(store) = state.profile_store.as_ref()
    {
        let profile = store
            .get(profile_id)
            .map_err(|_| runtime_unavailable_error("Profile storage unavailable"))?
            .ok_or_else(|| profile_unresolved_error(profile_id))?;
        if profile.parent_id.is_none() && profile.config.has_llm_selection() {
            // A cold LLM profile may open databases/plugins during bootstrap.
            // Prove the session exists read-only before allowing those effects.
            let data_dir = store.resolve_data_dir(&profile);
            let hint = session_workspaces().runtime_hint(profile_id, session_id);
            let root = match (state.session_cache.sessions_in_cwd(), hint) {
                (true, Some(hint)) => {
                    let canonical = std::fs::canonicalize(&hint).unwrap_or(hint);
                    crate::runtime::session::project_sessions_root(&canonical, profile_id)
                }
                _ => data_dir,
            };
            preflight_session_record(&root, session_id)?;
            profile_runtime = ensure_session_profile_runtime(state, Some(profile_id)).await?;
        }
    }
    if let Some(profile_runtime) = profile_runtime {
        let workspace_profile_id =
            workspace_profile_scope(active_profile_id.as_deref(), session_id);
        let hint = session_workspaces().runtime_hint(&workspace_profile_id, session_id);
        if let Some(runtime) = state
            .session_cache
            .get_cached_with_hint(&profile_runtime, session_id.clone(), hint.clone())
            .await
        {
            return authorize_with_session_manager(
                runtime.sessions.clone(),
                session_id,
                active_profile_id,
            )
            .await;
        }
        // An uncached runtime is constructed only after its exact sessions
        // root proves the record exists. Unknown IDs create no runtime,
        // workspace, discovery record, or policy marker.
        let root = state
            .session_cache
            .sessions_root_for_hint(&profile_runtime, hint.as_deref());
        preflight_session_record(&root, session_id)?;
        let permissions_epoch = state.session_cache.session_generation(session_id);
        let permissions =
            effective_permissions_for_session(state, session_id, active_profile_id.as_deref())
                .await?;
        let runtime = state
            .session_cache
            .get_or_init_with_permissions(
                &profile_runtime,
                session_id.clone(),
                hint,
                permissions,
                permissions_epoch,
            )
            .await
            .map_err(|_| runtime_unavailable_error("Sessions not available"))?;
        return authorize_with_session_manager(
            runtime.sessions.clone(),
            session_id,
            active_profile_id,
        )
        .await;
    }
    // `ensure_session_profile_runtime` returns Ok(None) for the same legacy
    // no-LLM/parent-profile cases that session/open persists in state.sessions.
    // An actual profile/runtime initialization error was returned above.
    let sessions = state
        .sessions
        .clone()
        .ok_or_else(|| runtime_unavailable_error("Sessions not available"))?;
    if let Some(profile_id) = authenticated_profile_id
        && session_id.profile_id().is_none()
    {
        legacy_raw_session_ownership(sessions.clone(), profile_id, session_id, false).await?;
    }
    authorize_with_session_manager(sessions, session_id, active_profile_id).await
}
