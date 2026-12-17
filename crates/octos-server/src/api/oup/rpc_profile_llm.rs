//! Profile LLM selection, upsert/delete/test RPCs, and live runtime transitions.

use super::*;

/// Whether this server can accept authenticated-admin onboarding on a
/// standalone (`DeploymentMode::Local`) deployment without `--solo`
/// (e.g. behind an nginx/Docker same-origin reverse proxy, N190).
pub(super) fn supports_admin_local_onboarding(state: &AppState) -> bool {
    state.deployment_mode == crate::config::DeploymentMode::Local
        && state.profile_store.is_some()
        && state.user_store.is_some()
        && state.host_managed.is_none()
        && crate::runtime::host_scope::profile().is_none()
}

pub(super) fn is_authenticated_admin_identity(
    state: &AppState,
    identity: Option<&AuthIdentity>,
) -> bool {
    match identity {
        Some(AuthIdentity::Admin) => true,
        Some(AuthIdentity::User {
            id,
            role: crate::user_store::UserRole::Admin,
            ..
        }) => state
            .user_store
            .as_ref()
            .and_then(|store| store.get(id).ok().flatten())
            .is_none_or(|user| user.role == crate::user_store::UserRole::Admin),
        _ => false,
    }
}

pub(super) fn supports_profile_onboarding_for_connection(
    state: &AppState,
    connection_identity: Option<&AuthIdentity>,
    connection_is_external: bool,
    session_ingress: bool,
) -> bool {
    if supports_local_solo_profile_create(state) {
        return true;
    }
    !connection_is_external
        && !session_ingress
        && supports_admin_local_onboarding(state)
        && is_authenticated_admin_identity(state, connection_identity)
}

/// Gate `profile/llm/{upsert,test,select,delete,fetch_models}` and compute the
/// effective profile scope:
/// - `--stdio` or `--solo`: allowed with existing `connection_profile_id`.
/// - Authenticated admin (`AuthIdentity::Admin` or live `UserRole::Admin`, not
///   external/ingress): allowed across profiles (`None`, still subject to
///   `host_scope`), so an admin user session can onboard a freshly created
///   profile.
/// - Unauthenticated or non-admin on a non-solo server: rejected with
///   `permission_denied` so the solo security boundary is never relaxed.
pub(super) fn authorize_profile_llm_mutation<'a>(
    state: &AppState,
    method: &str,
    connection_identity: Option<&AuthIdentity>,
    connection_profile_id: Option<&'a str>,
    connection_is_external: bool,
    session_ingress: bool,
    stdio_transport: bool,
) -> Result<Option<&'a str>, RpcError> {
    if stdio_transport || supports_local_solo_profile_create(state) {
        return Ok(connection_profile_id);
    }
    if !connection_is_external
        && !session_ingress
        && is_authenticated_admin_identity(state, connection_identity)
    {
        return Ok(None);
    }
    Err(RpcError::permission_denied(format!(
        "{method} requires local solo mode or an authenticated admin"
    ))
    .with_data(json!({
        "kind": "profile_llm_admin_required",
        "recoverable": true,
    })))
}

pub(super) fn create_or_get_local_profile_for_connection(
    state: &AppState,
    connection_identity: Option<&AuthIdentity>,
    connection_is_external: bool,
    session_ingress: bool,
    params: octos_ui_protocol::ui_protocol::ProfileLocalCreateParams,
) -> Result<octos_ui_protocol::ui_protocol::ProfileLocalCreateResult, RpcError> {
    if !supports_profile_onboarding_for_connection(
        state,
        connection_identity,
        connection_is_external,
        session_ingress,
    ) {
        return Err(local_profile_permission_error(
            "profile_local_unsupported",
            "profile/local/create requires local solo mode or an authenticated admin",
            state,
        ));
    }
    let mode = if supports_local_solo_profile_create(state) {
        "solo"
    } else {
        "local"
    };
    create_or_get_local_profile_inner(state, params, mode)
}

pub(super) async fn dispatch_profile_llm_mutation(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_identity: Option<&AuthIdentity>,
    connection_profile_id: Option<&str>,
    connection_is_external: bool,
    session_ingress: bool,
    stdio_transport: bool,
) -> Result<Value, RpcError> {
    let scoped = authorize_profile_llm_mutation(
        state,
        request.method.as_str(),
        connection_identity,
        connection_profile_id,
        connection_is_external,
        session_ingress,
        stdio_transport,
    )?;
    match request.method.as_str() {
        APPUI_METHOD_PROFILE_LLM_UPSERT => raw_profile_llm_upsert(state, request, scoped).await,
        APPUI_METHOD_PROFILE_LLM_TEST => raw_profile_llm_test(state, request, scoped).await,
        APPUI_METHOD_PROFILE_LLM_SELECT => raw_profile_llm_select(state, request, scoped).await,
        APPUI_METHOD_PROFILE_LLM_DELETE => raw_profile_llm_delete(state, request, scoped).await,
        _ => raw_profile_llm_fetch_models(state, request, scoped).await,
    }
}

/// Resolve the target profile for the profile-LLM raw methods, rejecting
/// cross-profile targets on authenticated (profile-scoped) connections —
/// profile A's credential must never rewire, probe, or spend against
/// profile B's configured providers.
pub(crate) fn raw_scoped_llm_profile_id(
    requested_profile_id: Option<String>,
    requested_session_id: Option<&SessionKey>,
    connection_profile_id: Option<&str>,
) -> Result<String, RpcError> {
    if let Some(host_profile) = crate::runtime::host_scope::profile() {
        if connection_profile_id.is_some_and(|id| id != host_profile) {
            return Err(RpcError::permission_denied(
                "profile is outside the host scope",
            ));
        }
        return raw_scoped_llm_profile_id_inner(
            requested_profile_id,
            requested_session_id,
            Some(host_profile),
        );
    }
    raw_scoped_llm_profile_id_inner(
        requested_profile_id,
        requested_session_id,
        connection_profile_id,
    )
}

pub(super) fn raw_scoped_llm_profile_id_inner(
    requested_profile_id: Option<String>,
    requested_session_id: Option<&SessionKey>,
    connection_profile_id: Option<&str>,
) -> Result<String, RpcError> {
    let explicit_profile = nonempty(requested_profile_id);
    let session_profile =
        requested_session_id.and_then(|session_id| session_id.profile_id().map(ToOwned::to_owned));
    if let (Some(explicit), Some(from_session)) =
        (explicit_profile.as_deref(), session_profile.as_deref())
    {
        if explicit != from_session {
            return Err(RpcError::permission_denied(
                "session_id profile does not match profile_id",
            )
            .with_data(json!({
                "kind": "auth_scope_violation",
                "requested_profile_id": explicit,
                "session_profile_id": from_session,
            })));
        }
    }
    let requested = explicit_profile.or(session_profile);
    if let Some(connection_profile_id) = connection_profile_id {
        if requested
            .as_deref()
            .is_some_and(|requested| requested != connection_profile_id)
        {
            return Err(RpcError::permission_denied(
                "profile_id is outside the authenticated profile",
            )
            .with_data(json!({
                "kind": "auth_scope_violation",
                "connection_profile_id": connection_profile_id,
                "requested_profile_id": requested,
            })));
        }
        return Ok(connection_profile_id.to_owned());
    }
    Ok(requested.unwrap_or_else(|| MAIN_PROFILE_ID.to_string()))
}

pub(super) async fn raw_profile_llm_upsert(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileLlmUpsertParams = parse_llm_selection_params(request)?;
    let profile_id =
        raw_scoped_llm_profile_id(params.profile_id.clone(), None, connection_profile_id)?;
    let store = profile_store(state)?;
    let mut profile = store
        .get(&profile_id)
        .map_err(|err| RpcError::internal_error(format!("failed to read profile: {err}")))?
        .unwrap_or_else(|| default_profile(&profile_id));

    let family_id = nonempty(params.selection.family_id)
        .ok_or_else(|| RpcError::invalid_params("selection.family_id is required"))?;
    let model_id = nonempty(params.selection.model_id)
        .ok_or_else(|| RpcError::invalid_params("selection.model_id is required"))?;
    let route = crate::profiles::LlmRouteConfig {
        route_id: nonempty(params.selection.route.route_id),
        label: nonempty(params.selection.route.label),
        base_url: nonempty(params.selection.route.base_url),
        api_key_env: nonempty(params.selection.route.api_key_env)
            .or_else(|| dashboard_family_api_key_env(&family_id)),
        api_type: nonempty(params.selection.route.api_type).or_else(|| Some("openai".into())),
    };
    // Issue #3494: a pasted key is persisted only as a scoped keychain
    // marker (masked/no-op keeps the existing secret; no plaintext
    // fallback). On failure the profile is untouched.
    let mut secret_guard: Option<rpc_profile_secrets::ScopedSecretGuard> = None;
    if let (Some(api_key_env), Some(api_key)) = (
        route.api_key_env.as_ref(),
        secret_from_value(params.api_key),
    ) {
        let (stored, guard) = rpc_profile_secrets::persist_pasted_key_as_marker(
            &mut profile.config.env_vars,
            api_key_env,
            &api_key,
            &profile_id,
        )?;
        if stored {
            secret_guard = guard;
        }
    }

    // #2166 typed inference schema: the upsert payload is the COMPLETE
    // inference configuration for the addressed selection — every optional
    // field is `absent ≡ null ≡ inherit` (a re-upsert without it CLEARS a
    // prior override), an explicit value is an override. Rejected/unknown
    // fields never reach this point (parse_llm_selection_params).
    let mut selection = crate::profiles::LlmModelSelectionConfig {
        family_id: Some(family_id),
        model_id: Some(model_id),
        route: Some(route),
        model_hints: params.selection.model_hints,
        // Validated to 1..=u32::MAX by `validate_llm_inference_fields`
        // (parse_llm_selection_params runs it before this point).
        context_window: params.selection.context_window.map(|value| value.0 as u32),
        temperature: params.selection.temperature.map(|value| value as f32),
        top_p: params.selection.top_p.map(|value| value as f32),
        reasoning_effort: params.selection.reasoning_effort,
        ..Default::default()
    };
    // #2166: routing/QoS metadata that is deliberately OUTSIDE the AppUI
    // schema (`cost_per_m`, `strong` — owned by routing research / QoS) must
    // not be silently destroyed by an endpoint edit: carry the prior
    // same-address values forward instead of resetting them.
    let prior_same_address = profile.config.llm.as_ref().and_then(|llm| {
        llm.fallbacks
            .iter()
            .chain(llm.primary.iter())
            .find(|existing| same_llm_selection_address(existing, &selection))
    });
    if let Some(prior) = prior_same_address {
        selection.cost_per_m = prior.cost_per_m;
        selection.strong = prior.strong;
    }

    let mut llm = profile.config.llm.take().unwrap_or_default();
    if params.set_primary || llm.primary.is_none() {
        // set_primary is lossless (mirrors `profile/llm/select`): a replaced
        // primary is demoted into the fallback list, and the promoted
        // selection is de-duplicated out of it. The two decisions use
        // different comparisons (codex P2 ×2):
        // - demote by *address* (family/model/route_id — all the selector can
        //   discriminate): a same-address upsert is an endpoint edit and
        //   replaces outright, or the old endpoint would linger as a fallback
        //   row `profile/llm/select` can never promote;
        // - de-dup by full *identity* (address + base_url): endpoint-distinct
        //   fallbacks are real failover chain entries (`config_from_profile`
        //   threads every fallback's endpoint into the runtime), so only an
        //   exact duplicate of the new primary leaves the list.
        if let Some(old_primary) = llm.primary.take() {
            if !same_llm_selection_address(&old_primary, &selection) {
                upsert_llm_fallback(&mut llm.fallbacks, old_primary);
            }
        }
        llm.fallbacks
            .retain(|fallback| !same_llm_selection_identity(fallback, &selection));
        llm.primary = Some(selection);
    } else {
        upsert_llm_fallback(&mut llm.fallbacks, selection);
    }
    profile.config.llm = Some(llm);
    // Relocate keychain-backed secrets (e.g. a Vertex SA JSON supplied as the
    // route api_key) into the OS keychain before persisting, so this RPC can't
    // write a private key to plaintext profile config.
    // A relocate failure is a failure exit too — restore the just-stored
    // secret so the unchanged profile's marker keeps resolving to the old one.
    if let Err((_, msg)) = crate::api::admin::relocate_keychain_backed_secrets(
        &mut profile.config.env_vars,
        &profile_id,
    ) {
        let mut message = msg;
        if let Some(guard) = secret_guard.take() {
            if let Err(restore_error) = guard.restore_now() {
                message = format!(
                    "{message}; failed to restore the credential store entry: {restore_error}"
                );
            }
        }
        return Err(RpcError::invalid_params(message));
    }
    profile.updated_at = Utc::now();
    if let Err(err) = store.save_with_merge(&mut profile) {
        // Issue #3494: the profile write failed — restore the credential
        // store so the unchanged profile's marker resolves to the old
        // secret, never the pasted one.
        let mut message = format!("failed to save profile: {err}");
        if let Some(guard) = secret_guard.take() {
            if let Err(restore_error) = guard.restore_now() {
                message = format!(
                    "{message}; failed to restore the credential store entry: {restore_error}"
                );
            }
        }
        return Err(RpcError::internal_error(message));
    }
    if let Some(guard) = secret_guard.take() {
        guard.disarm();
    }
    // #2164: a saved-but-still-cached provider chain used to serve the next
    // turn (ensure returned the existing dynamic or startup runtime
    // immediately). Run the shared post-commit transition instead: evict the
    // cached SessionRuntimes + ProfileRuntime (generation-guarded), then
    // rebuild or report restart_required / persisted_but_not_live.
    let transition = commit_profile_llm_runtime_transition(
        state,
        &profile_id,
        Some(profile.updated_at.to_rfc3339()),
    )
    .await;
    let mut result = profile_llm_mutation_result(state, &profile_id, Some(&profile), true);
    stamp_profile_llm_runtime_transition(&mut result, &transition);
    Ok(result)
}

/// `profile/llm/delete`: remove one configured model — primary or fallback —
/// addressed by family + model + route (the same address comparison the
/// upsert/select paths use). Deleting the primary promotes the first fallback
/// so the profile keeps a working model whenever one exists; deleting the
/// last model leaves `llm.primary` empty (recoverable via `/model` → Add).
/// A non-matching address returns the unchanged state with `applied: false`.
/// On a successful commit it runs the SAME post-commit transition as
/// select/upsert (#2164): evict the cached runtimes and rebuild — deleting
/// the active primary used to leave the old chain serving the next turn.
pub(super) async fn raw_profile_llm_delete(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileLlmDeleteParams = parse_raw_params(request)?;
    let profile_id =
        raw_scoped_llm_profile_id(params.profile_id.clone(), None, connection_profile_id)?;
    let store = profile_store(state)?;
    let Some(mut profile) = store
        .get(&profile_id)
        .map_err(|err| RpcError::internal_error(format!("failed to read profile: {err}")))?
    else {
        let mut result = profile_llm_mutation_result(state, &profile_id, None, false);
        stamp_profile_llm_runtime_transition(
            &mut result,
            &ProfileLlmRuntimeTransition::unchanged(),
        );
        return Ok(result);
    };

    let family_id = nonempty(Some(params.family_id))
        .ok_or_else(|| RpcError::invalid_params("family_id is required"))?;
    let model_id = nonempty(Some(params.model_id))
        .ok_or_else(|| RpcError::invalid_params("model_id is required"))?;
    let route_id = nonempty(Some(params.route_id))
        .ok_or_else(|| RpcError::invalid_params("route_id is required"))?;
    let target = crate::profiles::LlmModelSelectionConfig {
        family_id: Some(family_id),
        model_id: Some(model_id),
        route: Some(crate::profiles::LlmRouteConfig {
            route_id: Some(route_id),
            ..Default::default()
        }),
        ..Default::default()
    };

    let Some(mut llm) = profile.config.llm.take() else {
        let mut result = profile_llm_mutation_result(state, &profile_id, Some(&profile), false);
        stamp_profile_llm_runtime_transition(
            &mut result,
            &ProfileLlmRuntimeTransition::unchanged(),
        );
        return Ok(result);
    };

    let applied = if llm
        .primary
        .as_ref()
        .is_some_and(|primary| same_llm_selection_address(primary, &target))
    {
        llm.primary = None;
        // Keep the profile on a working model whenever one exists: the first
        // fallback is the failover chain's next-in-line, so it inherits the
        // primary slot.
        if !llm.fallbacks.is_empty() {
            llm.primary = Some(llm.fallbacks.remove(0));
        }
        true
    } else {
        let before = llm.fallbacks.len();
        llm.fallbacks
            .retain(|fallback| !same_llm_selection_address(fallback, &target));
        llm.fallbacks.len() != before
    };
    profile.config.llm = Some(llm);

    if !applied {
        // #2164: a miss persists nothing and must NOT evict a healthy
        // runtime — report the unchanged disposition explicitly.
        let mut result = profile_llm_mutation_result(state, &profile_id, Some(&profile), false);
        stamp_profile_llm_runtime_transition(
            &mut result,
            &ProfileLlmRuntimeTransition::unchanged(),
        );
        return Ok(result);
    }

    profile.updated_at = Utc::now();
    store
        .save_with_merge(&mut profile)
        .map_err(|err| RpcError::internal_error(format!("failed to save profile: {err}")))?;
    // #2164: the shared post-commit transition — deletion used to return
    // `applied: true` while every cached runtime kept serving the deleted
    // model (or the pre-promotion primary) until a restart.
    let transition = commit_profile_llm_runtime_transition(
        state,
        &profile_id,
        Some(profile.updated_at.to_rfc3339()),
    )
    .await;
    let mut result = profile_llm_mutation_result(state, &profile_id, Some(&profile), true);
    stamp_profile_llm_runtime_transition(&mut result, &transition);
    Ok(result)
}

pub(super) fn upsert_llm_fallback(
    fallbacks: &mut Vec<crate::profiles::LlmModelSelectionConfig>,
    selection: crate::profiles::LlmModelSelectionConfig,
) {
    if let Some(existing) = fallbacks
        .iter_mut()
        .find(|fallback| same_llm_selection_identity(fallback, &selection))
    {
        *existing = selection;
    } else {
        fallbacks.push(selection);
    }
}

/// Full selection *identity*: the [`same_llm_selection_address`] (which
/// normalizes a missing route_id to the synthetic `"official"`) plus the
/// endpoint. Two entries that agree on both resolve to the same provider —
/// defined in terms of the address comparison so the two predicates cannot
/// drift on route_id normalization (codex P2 round 3: a raw `Option`
/// comparison here kept a route_id-less fallback alongside an identical
/// `"official"` primary as a redundant retry-chain duplicate).
pub(super) fn same_llm_selection_identity(
    left: &crate::profiles::LlmModelSelectionConfig,
    right: &crate::profiles::LlmModelSelectionConfig,
) -> bool {
    same_llm_selection_address(left, right)
        && left
            .route
            .as_ref()
            .and_then(|route| route.base_url.as_ref())
            == right
                .route
                .as_ref()
                .and_then(|route| route.base_url.as_ref())
}

/// Selection *address* as `profile/llm/select` can discriminate it: family +
/// model + route_id, with a missing route_id normalized to the synthetic
/// `"official"` the TUI sends for default routes. `base_url` is deliberately
/// excluded — the selector cannot address it, so two selections differing
/// only by endpoint are the same switchable row.
pub(super) fn same_llm_selection_address(
    left: &crate::profiles::LlmModelSelectionConfig,
    right: &crate::profiles::LlmModelSelectionConfig,
) -> bool {
    fn route_address(selection: &crate::profiles::LlmModelSelectionConfig) -> &str {
        selection
            .route
            .as_ref()
            .and_then(|route| route.route_id.as_deref())
            .unwrap_or("official")
    }
    left.family_id == right.family_id
        && left.model_id == right.model_id
        && route_address(left) == route_address(right)
}

/// `Err` when the selection's provider requires an API key that resolves
/// nowhere (auth store, profile `env_vars`, keychain, process env — the same
/// chain the runtime bootstrap uses via [`crate::config::Config::
/// get_api_key_with_env`]). Families the registry marks keyless (or unknown
/// families) pass. The caller must not persist a selection this rejects.
pub(super) fn llm_selection_activation_error(
    profile: &crate::profiles::UserProfile,
    selection: &crate::profiles::LlmModelSelectionConfig,
) -> Result<(), RpcError> {
    let model = selection.model_id.as_deref().unwrap_or("model");
    // Effective provider exactly as bootstrap resolves it: the explicit
    // family, else `detect_provider` on the model id (the same fallback
    // `ProfileRuntime::bootstrap` applies to `config_from_profile` output).
    let family = selection
        .family_id
        .as_deref()
        .filter(|family| !family.is_empty())
        .or_else(|| {
            selection
                .model_id
                .as_deref()
                .and_then(crate::config::detect_provider)
        });
    let Some(family) = family else {
        return Err(RpcError::invalid_params(format!(
            "cannot activate {model}: no provider family configured and none detectable \
             from the model id — re-save the selection with an explicit family first"
        ))
        .with_data(json!({ "kind": "llm_provider_unresolved" })));
    };
    // Key requirement mirrors `create_provider_with_api_type`: the `anthropic`
    // protocol override always needs a key (even on registry-keyless families),
    // `custom` always needs one, and `responses` / `responses_ws` honor the
    // registry entry so keyless local/vllm/ollama lanes work without a dummy
    // key. A family the registry doesn't know cannot be constructed at all —
    // reject rather than persist a guaranteed bootstrap failure (codex P1).
    let api_type = selection
        .route
        .as_ref()
        .and_then(|route| route.api_type.as_deref());
    // Mirror `create_provider_with_api_type`'s ORDER exactly: `custom`
    // short-circuits first, then the registry lookup gates everything —
    // including the protocol overrides, which the factory only reaches for
    // a registered entry. An unknown family with `api_type: anthropic` and
    // a key would otherwise validate here yet still fail the factory's
    // lookup at bootstrap (codex P1 round 2).
    let requires_key = if family == "custom" {
        true
    } else {
        let Some(entry) = octos_llm::registry::lookup(family) else {
            return Err(RpcError::invalid_params(format!(
                "cannot activate {family}/{model}: unknown provider family — valid: \
                 custom, {}",
                octos_llm::registry::all_names().join(", ")
            ))
            .with_data(json!({ "kind": "llm_provider_unresolved", "family": family })));
        };
        match api_type {
            Some("anthropic") => true,
            Some("responses" | "responses_ws") => entry.requires_api_key,
            _ => entry.requires_api_key,
        }
    };
    if !requires_key {
        return Ok(());
    }
    let env_override = selection
        .route
        .as_ref()
        .and_then(|route| route.api_key_env.as_deref());
    let config = crate::profiles::config_from_profile(profile, None);
    if config.get_api_key_with_env(family, env_override).is_ok() {
        return Ok(());
    }
    let var = env_override
        .map(String::from)
        .or_else(|| crate::config::Config::provider_default_env_var(family))
        .unwrap_or_else(|| format!("{}_API_KEY", family.to_uppercase()));
    Err(RpcError::invalid_params(format!(
        "cannot activate {family}/{model}: {var} is not set — add the key via the \
         onboarding key step (or `octos auth login`) before selecting it"
    ))
    .with_data(json!({ "kind": "llm_key_missing", "env": var })))
}

pub(super) async fn raw_profile_llm_test(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileLlmUpsertParams = parse_llm_selection_params(request)?;
    let profile_id =
        raw_scoped_llm_profile_id(params.profile_id.clone(), None, connection_profile_id)?;
    let profile = state
        .profile_store
        .as_ref()
        .and_then(|store| store.get(&profile_id).ok().flatten());

    let family_id = nonempty(params.selection.family_id)
        .ok_or_else(|| RpcError::invalid_params("selection.family_id is required"))?;
    let model_id = nonempty(params.selection.model_id)
        .ok_or_else(|| RpcError::invalid_params("selection.model_id is required"))?;
    let route = crate::profiles::LlmRouteConfig {
        route_id: nonempty(params.selection.route.route_id),
        label: nonempty(params.selection.route.label),
        base_url: nonempty(params.selection.route.base_url),
        api_key_env: nonempty(params.selection.route.api_key_env)
            .or_else(|| dashboard_family_api_key_env(&family_id)),
        api_type: nonempty(params.selection.route.api_type).or_else(|| Some("openai".into())),
    };

    let resolved_key = secret_from_value(params.api_key).or_else(|| {
        route.api_key_env.as_ref().and_then(|env_name| {
            // Resolve a keychain marker to the real secret (e.g. a scoped Vertex
            // SA JSON); plain values pass through unchanged.
            let raw = profile.as_ref()?.config.env_vars.get(env_name)?;
            crate::auth::keychain::resolve_value(env_name, raw)
        })
    });
    let api_key = match resolved_key {
        Some(key) => key,
        // Keyless local families (local/ollama/vllm) construct without a
        // key — dead-ending them on "No API key provided" blocked the
        // keyless onboarding test entirely (red-team pass).
        None if octos_llm::registry::is_keyless(&family_id) => String::new(),
        None => {
            let auth_home = crate::config_context::resolve_config_context(None).auth_home;
            let data_dir = state.profile_store.as_ref().map(|s| s.octos_home_dir());
            let detail = crate::config_context::append_misplaced_auth_hint(
                "No API key provided".into(),
                &auth_home,
                data_dir,
            );
            return Ok(profile_llm_test_result(
                state,
                &profile_id,
                profile.as_ref(),
                false,
                "Provider connection failed",
                Some(detail),
            ));
        }
    };

    let provider =
        match build_test_llm_provider(&family_id, &model_id, route.base_url.clone(), &api_key) {
            Ok(provider) => provider,
            Err(error) => {
                return Ok(profile_llm_test_result(
                    state,
                    &profile_id,
                    profile.as_ref(),
                    false,
                    "Provider connection failed",
                    Some(error),
                ));
            }
        };

    let messages = vec![Message {
        role: MessageRole::User,
        content: "Say OK".into(),
        media: vec![],
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
        client_message_id: None,
        thread_id: None,
        timestamp: Utc::now(),
        source: None,
        participant: None,
    }];
    let canonical_family = octos_llm::registry::lookup(&family_id)
        .map(|entry| entry.name)
        .unwrap_or(family_id.as_str());
    let max_tokens = if canonical_family == "gemini" || canonical_family == "vertex" {
        128
    } else {
        16
    };
    let config = octos_llm::ChatConfig {
        max_tokens: Some(max_tokens),
        temperature: Some(0.0),
        ..Default::default()
    };

    match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        provider.chat(&messages, &[], &config),
    )
    .await
    {
        Ok(Ok(_response)) => {
            info!(
                provider = %family_id,
                model = %model_id,
                "AppUI profile/llm/test succeeded"
            );
            Ok(profile_llm_test_result(
                state,
                &profile_id,
                profile.as_ref(),
                true,
                "Provider connection verified",
                None,
            ))
        }
        Ok(Err(error)) => {
            warn!(
                provider = %family_id,
                model = %model_id,
                error = %error,
                "AppUI profile/llm/test failed"
            );
            Ok(profile_llm_test_result(
                state,
                &profile_id,
                profile.as_ref(),
                false,
                "Provider connection failed",
                Some(format!("{error:#}")),
            ))
        }
        Err(_) => {
            warn!(
                provider = %family_id,
                model = %model_id,
                "AppUI profile/llm/test timed out"
            );
            Ok(profile_llm_test_result(
                state,
                &profile_id,
                profile.as_ref(),
                false,
                "Provider connection timed out",
                Some("Request timed out after 30 seconds".into()),
            ))
        }
    }
}

pub(super) async fn raw_profile_llm_fetch_models(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileLlmUpsertParams = parse_llm_selection_params(request)?;
    let profile_id =
        raw_scoped_llm_profile_id(params.profile_id.clone(), None, connection_profile_id)?;
    let profile = state
        .profile_store
        .as_ref()
        .and_then(|store| store.get(&profile_id).ok().flatten());

    let family_id = nonempty(params.selection.family_id)
        .ok_or_else(|| RpcError::invalid_params("selection.family_id is required"))?;
    let base_url = nonempty(params.selection.route.base_url);
    // The route's protocol override feeds strategy resolution — ignoring it
    // here is what forced Anthropic-protocol families onto the OpenAI/Bearer
    // /v1/models probe.
    let api_type = nonempty(params.selection.route.api_type);
    let api_key_env = nonempty(params.selection.route.api_key_env)
        .or_else(|| dashboard_family_api_key_env(&family_id));

    let api_key = secret_from_value(params.api_key).or_else(|| {
        api_key_env.as_ref().and_then(|env_name| {
            // Resolve a keychain marker to the real secret (e.g. a scoped Vertex
            // SA JSON); plain values pass through unchanged.
            let raw = profile.as_ref()?.config.env_vars.get(env_name)?;
            crate::auth::keychain::resolve_value(env_name, raw)
        })
    });

    let api_key = match api_key {
        Some(key) => key,
        // Keyless local families still get model listing — their /v1/models
        // answers without auth (red-team pass).
        None if octos_llm::registry::is_keyless(&family_id) => String::new(),
        None => {
            return Ok(json!({
                "profile_id": profile_id,
                "family_id": family_id,
                "api_type": api_type,
                "models": [],
                "status": "no_api_key",
                "reason": "no_api_key",
            }));
        }
    };

    // Protocol-aware discovery, shared verbatim with the admin REST
    // `/api/my/provider-models` surface: the strategy resolves from the route
    // (api_type override, then the family's declared protocol — per-model for
    // families like r9s that pick the wire protocol by model name), and the
    // typed outcome keeps "enter the model id manually" distinguishable from
    // "credential/endpoint invalid" — instead of collapsing every failure
    // into an empty list + `provider_unavailable`.
    let route = octos_llm::discovery::resolve_model_discovery(
        Some(&family_id),
        api_type.as_deref(),
        nonempty(params.selection.model_id).as_deref(),
        base_url.as_deref(),
    );
    let outcome = octos_llm::discovery::discover_models(
        &route,
        &api_key,
        base_url.as_deref(),
        Some(&family_id),
    )
    .await;
    let status = outcome.status_label();
    let mut result = json!({
        "profile_id": profile_id,
        "family_id": family_id,
        "api_type": api_type,
        "models": outcome.models().unwrap_or(&[]),
        // Typed status: discovered | unsupported | authentication_failed |
        // endpoint_unreachable | invalid_response | rate_limited.
        "status": status,
    });
    if let Some(message) = outcome.message() {
        // Safe, redacted provider message (never contains the credential).
        result["message"] = Value::String(message.to_string());
        // `reason` mirrors `status` on failures for clients still reading the
        // old collapsed field.
        result["reason"] = Value::String(status.to_string());
    }
    Ok(result)
}

pub(super) fn build_test_llm_provider(
    family_id: &str,
    model_id: &str,
    base_url: Option<String>,
    api_key: &str,
) -> Result<Arc<dyn octos_llm::LlmProvider>, String> {
    let params = octos_llm::registry::CreateParams {
        // Empty means "keyless family" — let the factory apply its own
        // fallback instead of sending an empty Bearer token.
        api_key: (!api_key.is_empty()).then(|| api_key.to_owned()),
        model: Some(model_id.to_owned()),
        base_url: base_url.clone(),
        model_hints: None,
        llm_timeout_secs: None,
        llm_connect_timeout_secs: None,
    };
    match octos_llm::registry::lookup(family_id) {
        Some(entry) => (entry.create)(params).map_err(|error| format!("provider error: {error:#}")),
        None => {
            // OpenAI's own endpoint would receive another family's key.
            let url = base_url
                .as_deref()
                .ok_or_else(|| format!("{family_id} is not a known provider; give its base_url"))?;
            Ok(Arc::new(
                octos_llm::openai::OpenAIProvider::new(api_key, model_id)
                    .with_base_url(url)
                    .with_provider_label(family_id),
            ))
        }
    }
}

pub(super) fn dashboard_family_api_key_env(family_id: &str) -> Option<String> {
    // Key-env now comes from the provider registry (single source of truth),
    // not the retired dashboard providers.json. `lookup` resolves aliases too.
    octos_llm::registry::lookup(family_id)
        .and_then(|entry| entry.api_key_env)
        .map(str::to_owned)
        .and_then(|env| nonempty(Some(env)))
}

pub(super) fn profile_llm_mutation_result(
    state: &AppState,
    profile_id: &str,
    profile: Option<&crate::profiles::UserProfile>,
    applied: bool,
) -> Value {
    let mut result = profile_llm_list_result(state, profile_id, profile);
    if let Value::Object(ref mut object) = result {
        object.insert("applied".into(), Value::Bool(applied));
    }
    result
}

/// Post-commit runtime disposition of a Profile LLM mutation (#2164):
/// `applied` only ever means PERSISTED — this is the separate live-runtime
/// truth, uniform across `profile/llm/select`, `upsert`, and `delete`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProfileRuntimeDisposition {
    /// Dynamic profile: caches evicted and the ProfileRuntime rebuilt from the
    /// committed file — the next turn serves the new provider chain.
    Reloaded,
    /// Dynamic profile: caches evicted, no runtime bootstrapped right now
    /// (disabled profile, or no model left after deleting the last one) — the
    /// next turn deterministically re-derives, reporting typed
    /// runtime-unavailable truth when the selection is gone.
    Deferred,
    /// Startup-pinned profile: the boot snapshot keeps serving until restart.
    RestartRequired,
    /// Dynamic profile: caches evicted but the rebuild FAILED — the next turn
    /// retries the bootstrap (retry/restart recovers). Reported explicitly on
    /// the wire, never collapsed into a warn-only server log.
    PersistedButNotLive,
    /// Nothing was persisted (applied:false): no runtime transition happened,
    /// a healthy runtime stays healthy.
    Unchanged,
}

impl ProfileRuntimeDisposition {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Reloaded => "reloaded",
            Self::Deferred => "deferred",
            Self::RestartRequired => "restart_required",
            Self::PersistedButNotLive => "persisted_but_not_live",
            Self::Unchanged => "unchanged",
        }
    }
}

/// The runtime transition a committed Profile LLM mutation performed, stamped
/// onto the wire result next to `applied` (#2164).
#[derive(Debug, Clone)]
pub(crate) struct ProfileLlmRuntimeTransition {
    pub(super) disposition: ProfileRuntimeDisposition,
    /// Persisted profile revision (`updated_at`) the runtime was — or was
    /// demonstrably not — synced to.
    pub(super) config_revision: Option<String>,
    /// Rebuild failure detail for `persisted_but_not_live`.
    pub(super) error: Option<String>,
}

/// Shared REST/OUP projection of post-save runtime state.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProfileRuntimeStatus {
    pub runtime_disposition: String,
    pub restart_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_error: Option<String>,
}

impl ProfileLlmRuntimeTransition {
    pub(crate) fn wire_status(&self) -> ProfileRuntimeStatus {
        ProfileRuntimeStatus {
            runtime_disposition: self.disposition.as_str().to_string(),
            restart_required: self.disposition == ProfileRuntimeDisposition::RestartRequired,
            config_revision: self.config_revision.clone(),
            effective_from: (self.disposition != ProfileRuntimeDisposition::Unchanged)
                .then(|| "next_turn".to_string()),
            runtime_error: self.error.clone(),
        }
    }

    pub(super) fn unchanged() -> Self {
        Self {
            disposition: ProfileRuntimeDisposition::Unchanged,
            config_revision: None,
            error: None,
        }
    }
}

/// The ONE post-commit transition shared by `profile/llm/select`, `upsert`,
/// and `delete` (#2164): evict every cached SessionRuntime for the profile,
/// bump the dynamic-runtime generation and drop the cached ProfileRuntime,
/// then rebuild it for the next turn, including profiles loaded at startup.
/// Existing turns retain their runtime. A caller whose persistence FAILED must not
/// reach this — a healthy runtime stays healthy.
pub(crate) async fn commit_profile_llm_runtime_transition(
    state: &AppState,
    profile_id: &str,
    config_revision: Option<String>,
) -> ProfileLlmRuntimeTransition {
    // Evict FIRST, generation before removal: `invalidate_profile_runtime`
    // invalidates `session_cache` and bumps the registry generation under the
    // profile's bootstrap lock so an in-flight bootstrap that read the
    // pre-commit file is refused at insert time.
    //
    // In host-scoped mode (or when no `profile_store` is wired), lazy
    // re-bootstrap is intentionally forbidden (`ensure_session_profile_runtime`
    // refuses to reopen ambient profile directories). Never drop the pinned
    // startup runtime in that mode — keep serving it and report
    // `RestartRequired` instead of taking the host-scoped server offline.
    let can_lazy_rebuild =
        state.profile_store.is_some() && crate::runtime::host_scope::profile().is_none();
    if can_lazy_rebuild {
        state.invalidate_profile_runtime(profile_id, false).await;
    } else if state.profiles.contains_startup(profile_id) {
        state.session_cache.invalidate_profile(profile_id).await;
        return ProfileLlmRuntimeTransition {
            disposition: ProfileRuntimeDisposition::RestartRequired,
            config_revision,
            error: None,
        };
    } else {
        state.session_cache.invalidate_profile(profile_id).await;
    }

    match ensure_session_profile_runtime(state, Some(profile_id)).await {
        Ok(Some(_runtime)) => ProfileLlmRuntimeTransition {
            disposition: ProfileRuntimeDisposition::Reloaded,
            config_revision,
            error: None,
        },
        Ok(None) => ProfileLlmRuntimeTransition {
            disposition: ProfileRuntimeDisposition::Deferred,
            config_revision,
            error: None,
        },
        Err(error) => {
            tracing::warn!(
                profile_id = %profile_id,
                error = %error.message,
                "profile LLM mutation saved but runtime rebuild failed; the next turn \
                 retries the bootstrap"
            );
            ProfileLlmRuntimeTransition {
                disposition: ProfileRuntimeDisposition::PersistedButNotLive,
                config_revision,
                error: Some(error.message),
            }
        }
    }
}

/// Stamp the uniform post-commit runtime truth (#2164) onto a profile-LLM
/// mutation result. `applied` stays persistence-only; `restart_required` is
/// always present so clients never parse presence as the signal.
pub(super) fn stamp_profile_llm_runtime_transition(
    result: &mut Value,
    transition: &ProfileLlmRuntimeTransition,
) {
    if let (Value::Object(object), Value::Object(status)) = (
        result,
        serde_json::to_value(transition.wire_status()).expect("runtime status serializes"),
    ) {
        object.extend(status);
    }
}

pub(super) fn sub_provider_json(sp: &crate::config::SubProviderConfig) -> Value {
    json!({
        "key": sp.key,
        "provider": sp.provider,
        "model": sp.model,
        "api_key_env": sp.api_key_env,
        "base_url": sp.base_url,
        "description": sp.description,
        "default_context_window": sp.default_context_window,
        "max_output_tokens": sp.max_output_tokens,
        "api_type": sp.api_type,
    })
}

pub(super) fn sub_providers_list_result(
    state: &AppState,
    profile_id: &str,
    profile: Option<&crate::profiles::UserProfile>,
) -> Value {
    let sub_providers: Vec<Value> = profile
        .map(|p| {
            p.config
                .sub_providers
                .iter()
                .map(sub_provider_json)
                .collect()
        })
        .unwrap_or_default();
    json!({
        "profile_id": profile_id,
        "sub_providers": sub_providers,
        "runtime_policy_stamp": runtime_policy_stamp_for_profile(state, profile_id, None, profile).unwrap_or_default(),
    })
}

pub(super) fn sub_providers_mutation_result(
    state: &AppState,
    profile_id: &str,
    profile: Option<&crate::profiles::UserProfile>,
    applied: bool,
) -> Value {
    let mut result = sub_providers_list_result(state, profile_id, profile);
    if let Value::Object(ref mut object) = result {
        // `applied` means PERSISTED, not live: the isolated research router is
        // built at ProfileRuntime bootstrap, so a persisted change only takes
        // effect on the next serve restart. Surface `restart_required` so the
        // client never presents a persisted change as already-live.
        object.insert("applied".into(), Value::Bool(applied));
        object.insert("restart_required".into(), Value::Bool(applied));
    }
    result
}

/// `profile/sub_providers/list`: read the profile's named provider lanes.
pub(super) fn raw_profile_sub_providers_list(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileParams = parse_raw_params(request)?;
    let profile_id = raw_scoped_llm_profile_id(
        params.profile_id.clone(),
        params.session_id.as_ref(),
        connection_profile_id,
    )?;
    let store = profile_store(state)?;
    let profile = store
        .get(&profile_id)
        .map_err(|err| RpcError::internal_error(format!("failed to read profile: {err}")))?;
    Ok(sub_providers_list_result(
        state,
        &profile_id,
        profile.as_ref(),
    ))
}

#[derive(Debug, Deserialize)]
pub(super) struct RawSnapshotListParams {
    pub(super) session_id: SessionKey,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawSnapshotRestoreParams {
    pub(super) session_id: SessionKey,
    pub(super) snapshot_id: String,
}

/// Resolve the snapshot context for a session: the profile's opt-in +
/// keep-last policy (from the bootstrapped [`ProfileRuntime`]), the profile
/// data dir the snapshot git-dirs live under, and the session's workspace
/// root. Listing works even when the opt-in is currently off (snapshots from
/// an earlier enabled run remain restorable).
pub(crate) fn snapshot_context_for_session(
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    session_id: &SessionKey,
) -> Result<(bool, Option<octos_agent::SnapshotManager>), RpcError> {
    let profile_id = raw_scoped_llm_profile_id(None, Some(session_id), connection_profile_id)?;
    let parent_root =
        session_workspace_root_for_profile(state.server_runtime(), Some(&profile_id), session_id)
            .or_else(|| session_workspace_root_for_state(state, session_id));
    snapshot_context_with_root(state, &profile_id, session_id, parent_root)
}

fn snapshot_context_for_ws_session(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    session_id: &SessionKey,
) -> Result<(bool, Option<octos_agent::SnapshotManager>), RpcError> {
    if let Ok(Some(op)) = ws.resolve_open_store(state, connection_profile_id, session_id, None) {
        let parent_root = op.workspace.as_ref().map(|w| w.root.clone()).or_else(|| {
            session_workspace_root_for_profile(
                state.server_runtime(),
                Some(&op.profile),
                &op.wire_id,
            )
        });
        return snapshot_context_with_root(state, &op.profile, &op.wire_id, parent_root);
    }
    snapshot_context_for_session(state, connection_profile_id, session_id)
}

fn snapshot_context_with_root(
    state: &Arc<AppState>,
    profile_id: &str,
    session_id: &SessionKey,
    parent_root: Option<PathBuf>,
) -> Result<(bool, Option<octos_agent::SnapshotManager>), RpcError> {
    let storage = snapshot_toggle::resolve_profile_snapshot_storage(state, profile_id).ok();
    let Some(parent_root) = parent_root else {
        let enabled = storage
            .as_ref()
            .and_then(|(_, cfg)| cfg.as_ref())
            .is_some_and(|cfg| cfg.enabled);
        return Ok((enabled, None));
    };
    let Some((data_dir, profile_cfg)) = storage else {
        return Ok((false, None));
    };
    let workspace_root =
        session_worktree::effective_git_root(state, profile_id, &parent_root, session_id);
    if path_overlaps_chat_folders(state, &workspace_root) {
        return Ok((false, None));
    }
    let cfg = crate::runtime::snapshot_toggle::effective_snapshot_config(
        &data_dir,
        &workspace_root,
        profile_cfg.as_ref(),
    );
    let manager = crate::runtime::snapshot_toggle::build_workspace_snapshot_manager(
        &data_dir,
        workspace_root,
        &cfg,
    );
    Ok((cfg.enabled, manager))
}

/// Render one wire row per retained snapshot, newest first.
pub(super) fn snapshot_rows(manager: &octos_agent::SnapshotManager) -> Vec<Value> {
    manager
        .list_snapshots()
        .unwrap_or_default()
        .into_iter()
        .map(|info| {
            // Turn-level undo points are labelled `pre-turn <turn_id>`; surface
            // the id as a typed field so clients can map a round to its undo
            // point without parsing prose. Older `pre-tool:` and `pre-restore`
            // labels simply omit it.
            let turn_id = info
                .label
                .strip_prefix("pre-turn ")
                .map(str::trim)
                .filter(|id| !id.is_empty());
            let mut row = json!({
                "id": info.id.as_str(),
                "label": info.label,
                "timestamp_unix": info.timestamp_unix,
            });
            if let Some(turn_id) = turn_id {
                row["turn_id"] = json!(turn_id);
            }
            row
        })
        .collect()
}

/// `snapshot/list` (#1768): the session workspace's undo points.
pub(super) fn raw_snapshot_list(
    ws: &WsConnection,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawSnapshotListParams = parse_raw_params(request)?;
    let (enabled, manager) =
        snapshot_context_for_ws_session(ws, state, connection_profile_id, &params.session_id)?;
    let (available, snapshots) = match manager.as_ref() {
        Some(manager) => (true, snapshot_rows(manager)),
        None => (false, Vec::new()),
    };
    Ok(json!({
        "session_id": params.session_id,
        "enabled": enabled,
        "available": available,
        "snapshots": snapshots,
    }))
}

/// `snapshot/restore` (#1768): roll the session workspace back to a
/// snapshot. Refused while the session has an in-flight turn — restoring
/// under a running agent would yank files out from under its tools. The
/// restore itself takes a pre-restore snapshot first, so it is undoable.
pub(super) async fn raw_snapshot_restore(
    ws: &WsConnection,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawSnapshotRestoreParams = parse_raw_params(request)?;
    let active = active_turn_sessions(&state.server_runtime().active_turns).await;
    if active.contains(&params.session_id) {
        return Err(RpcError::invalid_params(
            "cannot restore while a turn is running in this session — interrupt it first",
        )
        .with_data(json!({ "reason": "turn_running" })));
    }
    let (_enabled, manager) =
        snapshot_context_for_ws_session(ws, state, connection_profile_id, &params.session_id)?;
    let Some(manager) = manager else {
        return Err(RpcError::invalid_params(
            "snapshots are not available for this session (no workspace, or git is not installed)",
        ));
    };
    let snapshot_id = octos_agent::SnapshotId::new(params.snapshot_id.clone());
    // Git work is blocking; keep it off the reactor.
    let manager = std::sync::Arc::new(manager);
    let restore_manager = std::sync::Arc::clone(&manager);
    tokio::task::spawn_blocking(move || restore_manager.restore(&snapshot_id))
        .await
        .map_err(|err| RpcError::internal_error(format!("restore task failed: {err}")))?
        .map_err(|err| {
            // T-0467: a typed edit-conflict carries a structured reason and the
            // workspace-RELATIVE paths (no absolute paths/credentials), so the
            // client stops matching on error text. The message keeps the full
            // chain (and the file names) for older clients.
            match err.downcast_ref::<octos_agent::SnapshotEditConflict>() {
                Some(conflict) => RpcError::invalid_params(format!("restore failed: {err:#}"))
                    .with_data(json!({
                        "reason": "files_edited",
                        "paths": conflict.paths,
                    })),
                None => RpcError::invalid_params(format!("restore failed: {err:#}")),
            }
        })?;
    Ok(json!({
        "session_id": params.session_id,
        "restored": params.snapshot_id,
        "snapshots": snapshot_rows(&manager),
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct RawPeerPrepareParams {
    /// Host workflow that consumes the peer's completion receipts.
    #[serde(default)]
    pub(super) workflow_run: Option<String>,
    #[serde(default)]
    pub(super) inputs: Option<Value>,
    /// The durable task contract for the peer session.
    pub(super) brief: String,
    /// Optional cumulative token allowance for each staged peer. Omitted
    /// preserves the existing unrestricted peer behavior.
    #[serde(default)]
    pub(super) token_budget: Option<u64>,
    /// Fleet size (#1801 v2): stage N peers from ONE brief (identical brief
    /// files, suffixed slugs, per-peer worktrees when `worktree`). The
    /// client varies each kickoff (lens/index) — reproducible spawn
    /// conditions are the point of a shared brief. Default 1, max 8.
    #[serde(default)]
    pub(super) n: Option<u32>,
    /// Optional human title — seeds the slug (else the brief's first words).
    /// Legacy (unnamed) fleet path only; ignored when `names` is given.
    #[serde(default)]
    pub(super) title: Option<String>,
    /// Required-when-present peer NAMES: one per fleet member (`len == n`).
    /// Each is the peer's primary address — non-empty, unique within the list
    /// AND against existing peers (case-insensitive), and must derive a usable
    /// slug. When omitted the legacy unnamed (title-seeded, auto-suffixed) path
    /// is used.
    #[serde(default)]
    pub(super) names: Option<Vec<String>>,
    /// Create a git worktree (branch `peer/<slug>`) under the profile data
    /// dir and return it as the peer's cwd — the blast-radius fence.
    #[serde(default)]
    pub(super) worktree: bool,
    /// Explicit workspace override. Defaults to the calling session's root.
    #[serde(default)]
    pub(super) cwd: Option<String>,
    /// The calling session — supplies the default workspace root and scopes
    /// profile resolution exactly like `snapshot/*`.
    #[serde(default)]
    pub(super) session_id: Option<SessionKey>,
    #[serde(default)]
    pub(super) profile_id: Option<String>,
    /// UPCR-2026-034 — `peer_handoff` parity: an optional model LANE key
    /// naming a configured `sub_provider`. A valid lane is recorded for the
    /// peer; an unknown lane is reported in `model_note` and the peer runs on
    /// the primary model. The result's `model` reports the effective choice.
    #[serde(default)]
    pub(super) model: Option<String>,
    /// UPCR-2026-034 — marks a HOST-OWNED APP PEER and binds it to this
    /// app/account memory namespace. Requires `session_id` (the owning system
    /// agent session, recorded as originator), `cwd` (the app's host-owned
    /// workspace), exactly one name and no worktree. Every session of the
    /// peer then runs only in `cwd` and on the namespace's memory stores.
    #[serde(default)]
    pub(super) memory_namespace: Option<String>,
    /// UPCR-2026-034 — create-or-resume for a host-owned app peer: when the
    /// named peer already exists with the SAME originator, namespace and
    /// workspace, return it (`resumed: true`) instead of refusing the name.
    #[serde(default)]
    pub(super) resume: bool,
    /// UPCR-2026-034 — the host token returned when this host-owned app peer
    /// was created. Required to resume it.
    #[serde(default)]
    pub(super) host_token: Option<String>,
    /// When `true` on an ordinary (non-host-owned) peer, open and start the
    /// peer's initial turn directly on the server via `SessionRuntimeCache`
    /// and emit passive `peer/updated` notifications to attached clients.
    #[serde(default)]
    pub(super) auto_start: Option<bool>,
}

/// UPCR-2026-034 — the profile's peer-model view, resolved as ONE read so the
/// lanes and the primary identity (#2674) cannot straddle a concurrent
/// profile commit: from the bootstrapped runtime when there is one (what
/// turns actually resolve against) and otherwise from the stored profile.
/// The lanes deliberately stay the profile's OWN `sub_providers` (never
/// inherited); the primary identity goes through the store's resolution so a
/// sub-account reports the primary it actually runs on. `None` identity when
/// nothing names a primary, so legacy env-only profiles keep the bare
/// `{"lane": "primary"}` wire shape.
pub(super) fn profile_peer_model_view(
    state: &AppState,
    profile_id: &str,
) -> (
    Vec<crate::config::SubProviderConfig>,
    Option<(String, String)>,
) {
    if let Some(runtime) = resolve_session_profile_runtime(state, Some(profile_id)) {
        return (
            runtime.config.sub_providers.clone(),
            Some((
                runtime.provider_name.clone(),
                runtime.primary_model_id.clone(),
            )),
        );
    }
    profile_store(state)
        .ok()
        .and_then(|store| {
            store.get(profile_id).ok().flatten().map(|profile| {
                let lanes = profile.config.sub_providers.clone();
                let primary =
                    primary_model_identity(&store.resolve_runtime_profile(&profile).config);
                (lanes, primary)
            })
        })
        .unwrap_or_default()
}
