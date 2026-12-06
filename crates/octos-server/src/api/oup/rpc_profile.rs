//! Local/solo profile management, profile CRUD, MCP status, and skill-action metadata helpers.

use super::*;

pub(super) fn nonempty(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

/// Issue #3494: persist a newly pasted provider key as a scoped keychain
/// marker reference — the raw value never lands in the profile JSON.
/// Masked/no-op pasted values mean "keep the existing secret/marker"
/// (returns Ok(false)); a real new secret returns Ok(true) after storing
/// the marker. No plaintext fallback: an unsupported host or a failed
/// store write is a typed error and the caller's profile stays unchanged.
///
/// Returns the pre-existing secret captured from the same scoped account
/// (when the old entry was a marker) so a failed profile save can restore
/// it via `restore_scoped_secret`.
pub(super) fn persist_pasted_key_as_marker(
    env_vars: &mut std::collections::HashMap<String, String>,
    env: &str,
    pasted: &str,
    profile_id: &str,
) -> Result<(bool, Option<String>), RpcError> {
    let pasted = pasted.trim();
    // Masked/no-op pasted values are display echoes of the stored secret —
    // keep whatever is configured instead of persisting the mask.
    if pasted.is_empty() || crate::profiles::is_display_secret_value(pasted) {
        return Ok((false, None));
    }
    if !crate::auth::keychain::is_available() {
        return Err(RpcError::internal_error(format!(
            "{env}: credential store is unavailable on this host ({}); the pasted key cannot be stored",
            crate::auth::keychain::backend_name()
        ))
        .with_data(serde_json::json!({ "kind": "credential_store_unavailable" })));
    }
    let account = crate::auth::keychain::scoped_account(env, profile_id);
    // Capture the current secret so a failed profile save can restore it —
    // the marker stays valid and the keychain must not keep the new secret
    // when the write to disk never happened.
    let prior = match env_vars.get(env) {
        Some(value) if crate::auth::keychain::is_marker(value) => {
            crate::auth::keychain::get_secret(&account).ok().flatten()
        }
        Some(value) => Some(value.clone()),
        None => None,
    };
    crate::auth::keychain::set_secret(&account, pasted).map_err(|error| {
        RpcError::internal_error(format!(
            "failed to store {env} in the credential store: {error}"
        ))
        .with_data(serde_json::json!({ "kind": "credential_store_failed" }))
    })?;
    env_vars.insert(env.to_string(), crate::auth::keychain::marker_for(&account));
    Ok((true, prior))
}

/// Restore a scoped credential after a failed profile save (issue #3494):
/// re-store the pre-change secret (or delete the account when there was
/// none) so the marker in the unchanged profile resolves to the old secret.
pub(super) fn restore_scoped_secret(account: &str, prior: Option<&str>) {
    let result = match prior {
        Some(secret) => crate::auth::keychain::set_secret(account, secret).map(|_| ()),
        None => crate::auth::keychain::delete_secret(account).map(|_| ()),
    };
    if let Err(error) = result {
        tracing::warn!(
            account = %crate::auth::keychain::backend_name(),
            error = %error,
            "failed to restore the credential store entry after a failed profile save",
        );
    }
}

pub(super) fn secret_from_value(value: Option<Value>) -> Option<String> {
    match value? {
        Value::String(secret) => nonempty(Some(secret)),
        Value::Object(mut object) => object
            .remove("value")
            .or_else(|| object.remove("secret"))
            .or_else(|| object.remove("api_key"))
            .and_then(|value| value.as_str().map(str::to_owned))
            .and_then(|value| nonempty(Some(value))),
        _ => None,
    }
}

/// Whether the no-password local-solo profile primitive is available — both
/// the `profile/local/create` WS method (TUI onboarding) and the
/// `/api/auth/solo*` REST endpoints (dashboard).
///
/// SECURITY: this requires the explicit `solo_login_enabled` opt-in, NOT just
/// Local mode. The hosted fleet runs Local mode behind a Caddy reverse proxy,
/// so a proxied client reaches the daemon over loopback; without this gate it
/// could create a top-level Admin user over EITHER transport. Fleet configs
/// never set the opt-in, so solo stays off there; a genuine solo install runs
/// `octos serve --solo` / `OCTOS_SOLO_LOGIN=1`.
pub(crate) fn supports_local_solo_profile_create(state: &AppState) -> bool {
    state.solo_login_enabled
        && state.deployment_mode == crate::config::DeploymentMode::Local
        && state.profile_store.is_some()
        && state.user_store.is_some()
}

/// Whether a UI Protocol client may stop this server (`server/shutdown`).
///
/// Stopping ends the process for EVERY connected client and cancels their
/// running turns, so it rides on the same keystone as the other dangerous
/// local-only actions — an explicit `--solo` opt-in on a Local deployment
/// ([`local_solo_danger_allowed`]) — and additionally needs a serve loop to
/// stop: only HTTP `serve` installs [`AppState::serve_shutdown`]. A fleet or
/// hosted server, where one client stopping the process would take everyone
/// else down, never advertises or accepts it.
pub(crate) fn supports_server_shutdown(state: &AppState) -> bool {
    local_solo_danger_allowed(state) && state.serve_shutdown.is_some()
}

/// `server/shutdown`: stop this `octos serve` exactly as Ctrl+C would.
pub(super) fn handle_server_shutdown(state: &AppState) -> Result<Value, RpcError> {
    let Some(stop) = state
        .serve_shutdown
        .clone()
        .filter(|_| supports_server_shutdown(state))
    else {
        return Err(
            RpcError::invalid_request("server/shutdown is not available on this server")
                .with_data(json!({ "kind": "server_shutdown_unavailable" })),
        );
    };
    tracing::warn!("server/shutdown requested by a UI Protocol client; stopping");
    // Acknowledge first. The stop drains every connection, so flipping the
    // switch synchronously could close this socket before the reply is
    // written. The flip is scheduled 250 ms from handling this request, while
    // the WS loop writes the reply after we return: if this connection's
    // outbound queue is backed up past that, the client may never read the
    // ack. Harmless — the server still stops, and a repeated call is
    // idempotent.
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        stop.send_replace(true);
    });
    Ok(json!({ "stopping": true }))
}

/// Whether this server is a genuine local single-user box that may opt into
/// dangerous permission profiles ("yolo" / `danger_full_access`, approvals
/// `never`, network `allow`).
///
/// SECURITY KEYSTONE (yolo GAP #1): this requires the explicit `--solo`
/// opt-in (`solo_login_enabled`) IN ADDITION TO `deployment_mode == Local`.
/// Bare Local mode is NOT sufficient — a hosted fleet daemon runs Local mode
/// behind a Caddy reverse proxy, so mapping Local unconditionally onto the
/// dangerous `RuntimeMode::Solo` would let a proxied client be talked into
/// full host access even though the daemon's *solo login* is separately
/// gated off. Tying the dangerous-profile relaxation to the SAME opt-in that
/// gates `profile/local/create` (see [`supports_local_solo_profile_create`])
/// removes that asymmetry: a fleet config that never sets `--solo` can reach
/// neither surface. Unlike the solo-login predicate this does NOT require the
/// profile/user stores, because a dangerous session runtime is bootstrapped
/// independently of the no-password login primitive.
pub(super) fn local_solo_danger_allowed(state: &AppState) -> bool {
    state.solo_login_enabled && state.deployment_mode == crate::config::DeploymentMode::Local
}

pub(super) fn local_profile_error(kind: &str, message: impl Into<String>) -> RpcError {
    RpcError::invalid_params(message).with_data(json!({ "kind": kind }))
}

pub(super) fn profile_unresolved_error(profile_id: &str) -> RpcError {
    RpcError::invalid_params(format!(
        "profile '{profile_id}' is not configured for this AppUI session"
    ))
    .with_data(json!({
        "kind": "profile_unresolved",
        "profile_id": profile_id,
        "recoverable": true,
        "recovery": "create or select a local profile before opening the session",
    }))
}

pub(super) fn auth_unavailable_error(method: &str) -> RpcError {
    RpcError::permission_denied(format!("{method}: authenticated user identity required"))
        .with_data(json!({
            "kind": "auth_unavailable",
            "recoverable": true,
            "recovery": "authenticate before calling this method",
        }))
}

pub(super) fn profile_is_known(state: &AppState, profile_id: &str) -> bool {
    state
        .profile_store
        .as_ref()
        .and_then(|store| store.get(profile_id).ok().flatten())
        .is_some()
        || resolve_session_profile_runtime(state, Some(profile_id)).is_some()
        || (profile_id == MAIN_PROFILE_ID && state.profile_store.is_none())
}

pub(super) fn ensure_known_profile(state: &AppState, profile_id: &str) -> Result<(), RpcError> {
    if profile_is_known(state, profile_id) {
        Ok(())
    } else {
        Err(profile_unresolved_error(profile_id))
    }
}

pub(super) fn local_profile_permission_error(
    kind: &str,
    message: impl Into<String>,
    state: &AppState,
) -> RpcError {
    RpcError::permission_denied(message).with_data(json!({
        "kind": kind,
        "runtime_mode": runtime_mode_for_state(state),
    }))
}

pub(super) fn runtime_mode_for_state(state: &AppState) -> &'static str {
    match state.deployment_mode {
        crate::config::DeploymentMode::Local => "solo",
        crate::config::DeploymentMode::Tenant | crate::config::DeploymentMode::Cloud => {
            "multi_tenant"
        }
    }
}

pub(super) fn validate_local_name(name: &str) -> Result<String, RpcError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(local_profile_error(
            "profile_local_invalid_name",
            "name is required",
        ));
    }
    if trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(local_profile_error(
            "profile_local_invalid_name",
            "name must be 1-128 printable characters",
        ));
    }
    Ok(trimmed.to_owned())
}

pub(super) fn validate_local_email(email: &str) -> Result<String, RpcError> {
    let trimmed = email.trim().to_ascii_lowercase();
    let mut parts = trimmed.split('@');
    let local = parts.next().unwrap_or_default();
    let domain = parts.next().unwrap_or_default();
    if local.is_empty()
        || domain.is_empty()
        || parts.next().is_some()
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(local_profile_error(
            "profile_local_invalid_email",
            "email must be a valid address",
        ));
    }
    Ok(trimmed)
}

pub(super) fn normalize_local_username(username: &str) -> Result<String, RpcError> {
    let trimmed = username.trim();
    if trimmed.is_empty() {
        return Err(local_profile_error(
            "profile_local_invalid_username",
            "username is required",
        ));
    }
    let mut normalized = String::with_capacity(trimmed.len());
    let mut last_was_hyphen = false;
    for c in trimmed.chars() {
        if c.is_ascii_alphanumeric() {
            normalized.push(c.to_ascii_lowercase());
            last_was_hyphen = false;
        } else if matches!(c, '-' | '_' | '.') {
            if !last_was_hyphen {
                normalized.push('-');
                last_was_hyphen = true;
            }
        } else {
            return Err(local_profile_error(
                "profile_local_invalid_username",
                "username may contain only ASCII letters, digits, hyphen, underscore, or dot",
            ));
        }
    }
    let normalized = normalized.trim_matches('-').to_owned();
    if normalized.is_empty() || normalized.len() > 64 {
        return Err(local_profile_error(
            "profile_local_invalid_username",
            "normalized username must be 1-64 characters",
        ));
    }
    // The username becomes BOTH the user id and the profile id.
    // Profile ids reject reserved channel names (ambiguous session
    // keys — see profiles::validate_profile_id), so reject here BEFORE
    // any record persists: previously the user record was saved first
    // and only the later profile save failed, leaving a valid user
    // with no usable profile (codex #1613 r5).
    if octos_core::is_reserved_channel_name(&normalized) {
        return Err(local_profile_error(
            "profile_local_invalid_username",
            "username must not be a reserved channel name (e.g. api, slack, line)",
        ));
    }
    Ok(normalized)
}

pub(super) fn user_store(state: &AppState) -> Result<Arc<crate::user_store::UserStore>, RpcError> {
    state
        .user_store
        .clone()
        .ok_or_else(|| runtime_unavailable_error("user store not available"))
}

pub(super) fn profile_metadata_from_file(
    store: &crate::profiles::ProfileStore,
    profile_id: &str,
) -> Result<(Option<String>, Option<String>), RpcError> {
    let path = store.profile_path(profile_id);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((None, None));
        }
        Err(error) => {
            return Err(runtime_unavailable_error(format!(
                "failed to read profile metadata: {error}"
            )));
        }
    };
    let value: Value = serde_json::from_str(&content).map_err(|error| {
        runtime_unavailable_error(format!("failed to parse profile metadata: {error}"))
    })?;
    let username = value
        .get("username")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let email = value
        .get("email")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    Ok((username, email))
}

pub(super) fn write_local_profile_metadata(
    store: &crate::profiles::ProfileStore,
    profile: &crate::profiles::UserProfile,
    username: &str,
    email: &str,
) -> Result<(), RpcError> {
    let path = store.profile_path(&profile.id);
    let mut value = serde_json::to_value(profile).map_err(|error| {
        runtime_unavailable_error(format!("failed to serialize profile metadata: {error}"))
    })?;
    let Some(object) = value.as_object_mut() else {
        return Err(runtime_unavailable_error(
            "serialized profile metadata was not an object",
        ));
    };
    object.insert("username".to_owned(), Value::String(username.to_owned()));
    object.insert("email".to_owned(), Value::String(email.to_owned()));
    let content = serde_json::to_string_pretty(&value).map_err(|error| {
        runtime_unavailable_error(format!("failed to encode profile metadata: {error}"))
    })?;
    std::fs::write(&path, content)
        .map_err(|error| runtime_unavailable_error(format!("failed to write profile: {error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        let _ = std::fs::set_permissions(&path, perms);
    }
    Ok(())
}

pub(super) fn profile_collision_error(profile_id: &str, reason: &str) -> RpcError {
    local_profile_error(
        "profile_local_collision",
        format!("local profile '{profile_id}' already exists with different {reason}"),
    )
    .with_data(json!({
        "kind": "profile_local_collision",
        "profile_id": profile_id,
        "reason": reason,
    }))
}

pub(super) fn ensure_existing_local_profile_matches(
    profile_id: &str,
    user: Option<&crate::user_store::User>,
    profile: Option<&crate::profiles::UserProfile>,
    expected_name: &str,
    expected_email: &str,
) -> Result<(), RpcError> {
    if let Some(user) = user {
        if user.name != expected_name {
            return Err(profile_collision_error(profile_id, "name"));
        }
        if !user.email.eq_ignore_ascii_case(expected_email) {
            return Err(profile_collision_error(profile_id, "email"));
        }
    }
    if let Some(profile) = profile {
        if profile.name != expected_name {
            return Err(profile_collision_error(profile_id, "name"));
        }
    }
    Ok(())
}

/// Maximum profile-id slug length (mirrors `profiles::validate_slug_shape`).
pub(super) const LOCAL_PROFILE_ID_MAX_LEN: usize = 64;

/// Upper bound on the numeric suffix tried when auto-suffixing a requested
/// profile id (`glm`, `glm-2`, …, `glm-10000`). A store with more collisions
/// than this falls back to a uuid-based id, so id assignment always
/// terminates instead of spinning on a pathological store.
pub(super) const MAX_LOCAL_PROFILE_ID_SUFFIX: u32 = 10_000;

/// Normalize a user-requested profile id into slug shape: lowercase ASCII
/// alphanumerics are kept, every other run collapses to a single `-`, edge
/// `-` are trimmed, and the result is capped at 64 bytes. Returns `None` when
/// nothing usable remains, or when the result would collide with a reserved
/// id (a session-key channel name or the synthetic `MAIN_PROFILE_ID`), so the
/// caller falls back to a generated id. The output always satisfies
/// `profiles::validate_profile_id`.
pub(super) fn normalize_requested_profile_id(requested: &str) -> Option<String> {
    let mut slug = String::with_capacity(requested.len());
    let mut last_hyphen = false;
    for c in requested.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
            last_hyphen = false;
        } else if !last_hyphen {
            slug.push('-');
            last_hyphen = true;
        }
    }
    // All bytes are ASCII, so `truncate` never splits a char; trim any hyphen
    // the cut (or the edges) left behind.
    slug.truncate(LOCAL_PROFILE_ID_MAX_LEN);
    let slug = slug.trim_matches('-').to_owned();
    if slug.is_empty()
        || slug == octos_core::MAIN_PROFILE_ID
        || octos_core::is_reserved_channel_name(&slug)
    {
        return None;
    }
    Some(slug)
}

/// The synthesized login-ready email for a no-email local profile:
/// `<id>@solo.local`. The id is already a lowercase slug ≤64 chars, so the
/// local part (= the id) is ≤64 bytes — within lettre's RFC-5321 limit — with
/// no separate email suffix that could overflow it.
pub(super) fn synthesized_local_email(profile_id: &str) -> String {
    format!("{profile_id}@solo.local")
}

/// Snapshot every already-claimed email (lowercased) in ONE `UserStore::list()`
/// pass so the id-selection loop can require a free `<id>@solo.local` via O(1)
/// set membership instead of an O(n) `get_by_email` scan per candidate. Taken
/// under [`LOCAL_PROFILE_CREATE_LOCK`], so no concurrent creator mutates it
/// mid-selection.
pub(super) fn claimed_email_set(
    user_store: &crate::user_store::UserStore,
) -> Result<std::collections::HashSet<String>, RpcError> {
    Ok(user_store
        .list()
        .map_err(|error| runtime_unavailable_error(format!("failed to read users: {error}")))?
        .into_iter()
        .map(|user| user.email.to_lowercase())
        .collect())
}

/// Whether `id` is free to claim, considering BOTH the id itself (reserved /
/// profile file / user record) AND — when `claimed_emails` is `Some` (the
/// no-user-email case) — its synthesized `<id>@solo.local`. Folding the email
/// check in here (against a set snapshotted once) lets the id-selection loop
/// pick an id whose synthesized email is also free, so the final
/// `<id>@solo.local` is unique AND length-safe by construction (local part =
/// id, already ≤64). Normalized slug input assumed; an unreadable user record
/// is treated as taken (fail closed) so assignment never overwrites it.
pub(super) fn local_profile_candidate_is_free(
    id: &str,
    profile_store: &crate::profiles::ProfileStore,
    user_store: &crate::user_store::UserStore,
    claimed_emails: Option<&std::collections::HashSet<String>>,
) -> bool {
    if id == octos_core::MAIN_PROFILE_ID || octos_core::is_reserved_channel_name(id) {
        return false;
    }
    if profile_store.profile_path(id).exists() {
        return false;
    }
    if !matches!(user_store.get(id), Ok(None)) {
        return false;
    }
    match claimed_emails {
        Some(claimed) => !claimed.contains(&synthesized_local_email(id)),
        None => true,
    }
}

/// Assign a unique local profile id from a normalized `base` slug by trying
/// `base`, then `base-2`, `base-3`, … until a free id is found (bounded by
/// [`MAX_LOCAL_PROFILE_ID_SUFFIX`]). When `claimed_emails` is `Some`, a
/// candidate must ALSO have a free `<candidate>@solo.local`, so the id and its
/// synthesized email are chosen together. Returns `None` if the bound is
/// exhausted, so the caller can fall back to a uuid-based id.
pub(super) fn assign_unique_local_profile_id(
    base: &str,
    profile_store: &crate::profiles::ProfileStore,
    user_store: &crate::user_store::UserStore,
    claimed_emails: Option<&std::collections::HashSet<String>>,
) -> Option<String> {
    for n in 1..=MAX_LOCAL_PROFILE_ID_SUFFIX {
        let candidate = if n == 1 {
            base.to_owned()
        } else {
            // Keep `base-N` within the slug budget by trimming the base (not
            // the numeric tag), then drop any hyphen the trim exposed. Because
            // the synthesized email's local part IS this id, staying ≤64 here
            // also keeps `<id>@solo.local` within lettre's local-part limit.
            let tag = format!("-{n}");
            let budget = LOCAL_PROFILE_ID_MAX_LEN.saturating_sub(tag.len());
            let mut trimmed = base.to_owned();
            trimmed.truncate(budget);
            let trimmed = trimmed.trim_end_matches('-');
            if trimmed.is_empty() {
                continue;
            }
            format!("{trimmed}{tag}")
        };
        if local_profile_candidate_is_free(&candidate, profile_store, user_store, claimed_emails) {
            return Some(candidate);
        }
    }
    None
}

/// Generate a guaranteed-unique, slug-valid local profile id when no usable
/// requested id or username is available: derive a slug from `seed` (a display
/// name) when possible, else a uuid-based id. Always collision-free.
pub(super) fn generated_local_profile_id(
    seed: &str,
    profile_store: &crate::profiles::ProfileStore,
    user_store: &crate::user_store::UserStore,
    claimed_emails: Option<&std::collections::HashSet<String>>,
) -> String {
    if let Some(id) = normalize_requested_profile_id(seed).and_then(|base| {
        assign_unique_local_profile_id(&base, profile_store, user_store, claimed_emails)
    }) {
        return id;
    }
    loop {
        // A v7 UUID renders as lowercase hex + hyphens with no leading/trailing
        // hyphen, so `profile-<uuid>` is always slug-valid and well within 64
        // chars. The loop guards the (practically impossible) collision.
        let candidate = format!("profile-{}", uuid::Uuid::now_v7());
        if local_profile_candidate_is_free(&candidate, profile_store, user_store, claimed_emails) {
            return candidate;
        }
    }
}

/// Resolve the display name for a nameable local profile without erroring: the
/// provided `name` when it is a valid 1-128 printable string, else the trimmed
/// original `requested_id` when valid, else the assigned `profile_id`. A
/// profile therefore always ends up with SOME display name.
pub(super) fn resolve_local_display_name(
    params: &octos_ui_protocol::ui_protocol::ProfileLocalCreateParams,
    profile_id: &str,
) -> String {
    let is_displayable = |candidate: &str| {
        let trimmed = candidate.trim();
        !trimmed.is_empty() && trimmed.len() <= 128 && !trimmed.chars().any(char::is_control)
    };
    if is_displayable(&params.name) {
        return params.name.trim().to_owned();
    }
    if let Some(requested) = params.requested_id.as_deref() {
        if is_displayable(requested) {
            return requested.trim().to_owned();
        }
    }
    profile_id.to_owned()
}

/// Resolve the optional owner email: validated when the client provides one,
/// else `None` (a solo local profile does not require an email).
pub(super) fn resolve_optional_local_email(
    params: &octos_ui_protocol::ui_protocol::ProfileLocalCreateParams,
) -> Result<Option<String>, RpcError> {
    if params.email.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(validate_local_email(&params.email)?))
    }
}

/// Create a fresh, uniquely-named local solo profile. Used when the client
/// sends a `requested_id` (normalized + collision-suffixed) or omits the legacy
/// `username` entirely (id derived from the display name, else generated).
/// Unlike the legacy username path this always creates a NEW profile: the
/// assigned id is guaranteed free, so there is never an existing record to
/// reconcile.
///
/// When the client sends NO email we synthesize `<id>@solo.local`. Because the
/// id and its synthesized email must BOTH be unique, the id-selection loop is
/// given a one-shot snapshot of claimed emails and picks the id and its
/// `<id>@solo.local` together — so the synthesized address is unique and
/// length-safe (local part = id, ≤64) by construction, with no per-candidate
/// email rescan. A client-PROVIDED email keeps its hard-error-on-collision
/// behavior and does not influence id selection. A final `get_by_email`
/// revalidation runs immediately before the write to also catch an email
/// claimed by a writer OUTSIDE `LOCAL_PROFILE_CREATE_LOCK` after the snapshot
/// (see the residual-race note at that check).
pub(super) fn create_fresh_local_solo_profile(
    profile_store: &crate::profiles::ProfileStore,
    user_store: &crate::user_store::UserStore,
    params: &octos_ui_protocol::ui_protocol::ProfileLocalCreateParams,
    requested_slug: Option<String>,
) -> Result<octos_ui_protocol::ui_protocol::ProfileLocalCreateResult, RpcError> {
    // Resolve the optional client email up front: when absent we must also pick
    // an id whose synthesized `<id>@solo.local` is free, so snapshot claimed
    // emails ONCE and thread the set through id selection.
    let provided_email = resolve_optional_local_email(params)?;
    let claimed_emails = if provided_email.is_none() {
        Some(claimed_email_set(user_store)?)
    } else {
        None
    };
    let claimed_ref = claimed_emails.as_ref();

    let profile_id = match requested_slug {
        Some(base) => assign_unique_local_profile_id(&base, profile_store, user_store, claimed_ref)
            .unwrap_or_else(|| {
                generated_local_profile_id(&base, profile_store, user_store, claimed_ref)
            }),
        None => {
            generated_local_profile_id(params.name.trim(), profile_store, user_store, claimed_ref)
        }
    };

    let name = resolve_local_display_name(params, &profile_id);
    // The client's email when supplied, else the synthesized `<id>@solo.local`
    // (chosen free from the snapshot during id selection).
    let email_provided = provided_email.is_some();
    let email = provided_email.unwrap_or_else(|| synthesized_local_email(&profile_id));

    // Final email-uniqueness gate, re-read from the live store immediately
    // before the write. Our earlier snapshot (and the id-selection folding) is
    // only consistent w.r.t. other creators that hold LOCAL_PROFILE_CREATE_LOCK;
    // a writer OUTSIDE that lock (e.g. `admin::update_profile`, which sets a
    // user's email directly) could claim `email` AFTER the snapshot. Re-reading
    // here shrinks that cross-writer window to the sub-microsecond gap between
    // this check and `save`.
    //
    // RESIDUAL (accepted): an admin/OTP email-write that lands in that tiny gap
    // can still produce a duplicate top-level email. It is rare and adversarial
    // (an admin setting some user's email to exactly a concurrently-minted
    // `<id>@solo.local`) and self-heals — `resolve_solo_user` resolves by newest
    // `created_at`, and the next create observes the claim. Fully closing it
    // would require enforcing email uniqueness inside `UserStore::save` itself
    // (so admin/OTP writers are covered too), a broader change than this
    // onboarding path warrants; see the codex thread on this file.
    if let Some(existing) = user_store
        .get_by_email(&email)
        .map_err(|error| runtime_unavailable_error(format!("failed to read users: {error}")))?
    {
        if existing.id != profile_id {
            return Err(if email_provided {
                // Client chose a duplicate address → durable conflict.
                profile_collision_error(&profile_id, "email")
            } else {
                // A synthesized address was raced by an outside writer →
                // recoverable: a retry mints a fresh id + `<id>@solo.local`.
                local_profile_error(
                    "profile_local_collision",
                    format!("email '{email}' was claimed during creation; retry"),
                )
                .with_data(json!({
                    "kind": "profile_local_collision",
                    "profile_id": profile_id,
                    "reason": "email",
                    "recoverable": true,
                }))
            });
        }
    }
    let username = profile_id.clone();

    let now = Utc::now();
    let user = crate::user_store::User {
        id: profile_id.clone(),
        email: email.clone(),
        name: name.clone(),
        role: crate::user_store::UserRole::Admin,
        created_at: now,
        last_login_at: None,
    };
    user_store
        .save(&user)
        .map_err(|error| runtime_unavailable_error(format!("failed to save user: {error}")))?;

    // Only fresh onboarding profiles get the coding-ready public image. Keep
    // the global default and every existing/legacy profile path unchanged;
    // administrators can still override the image in the stored config.
    let mut config = crate::profiles::ProfileConfig::default();
    config.sandbox.docker.image = "node:22-bookworm".to_owned();
    let profile = crate::profiles::UserProfile {
        id: profile_id.clone(),
        name: name.clone(),
        public_subdomain: None,
        enabled: true,
        data_dir: None,
        parent_id: None,
        config,
        created_at: now,
        updated_at: now,
    };
    profile_store
        .save(&profile)
        .map_err(|error| runtime_unavailable_error(format!("failed to save profile: {error}")))?;
    write_local_profile_metadata(profile_store, &profile, &username, &email)?;
    persist_default_if_requested(profile_store, params, &profile_id)?;

    Ok(octos_ui_protocol::ui_protocol::ProfileLocalCreateResult {
        profile_id: profile_id.clone(),
        user_id: profile_id,
        name,
        username,
        email,
        created: true,
        runtime_mode: "solo".to_owned(),
    })
}

/// Record the just-created/resolved profile as the machine's global default
/// when the client set `make_default`. A no-op when the flag is absent or
/// false. Called on every `profile/local/create` success path so "make default"
/// applies whether the profile was freshly minted or already existed.
pub(super) fn supports_profile_manage_mutation(
    state: &AppState,
    connection_identity: Option<&AuthIdentity>,
) -> bool {
    if crate::runtime::host_scope::profile().is_some() {
        return false;
    }
    if matches!(
        connection_identity,
        Some(AuthIdentity::Admin)
            | Some(AuthIdentity::User {
                role: crate::user_store::UserRole::Admin,
                ..
            })
    ) {
        return true;
    }
    if matches!(connection_identity, Some(AuthIdentity::User { .. })) {
        return false;
    }
    supports_local_solo_profile_create(state)
        || (state.deployment_mode == crate::config::DeploymentMode::Local
            && state.profile_store.is_some()
            && state.auth_manager.is_none()
            && state.auth_token.is_none()
            && !state.admin_token_store.exists())
}

pub(super) fn raw_profile_list(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_identity: Option<&AuthIdentity>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: ProfileListParams = if request.params.is_null() {
        ProfileListParams::default()
    } else {
        parse_raw_params(request)?
    };
    let store = profile_store(state)?;
    let all = store
        .list()
        .map_err(|error| runtime_unavailable_error(format!("failed to list profiles: {error}")))?;
    let default_profile_id = store.default_profile();
    let host_scoped = crate::runtime::host_scope::profile();
    let restricted_profile = match connection_identity {
        Some(AuthIdentity::Admin)
        | Some(AuthIdentity::User {
            role: crate::user_store::UserRole::Admin,
            ..
        }) => host_scoped.as_deref(),
        _ => host_scoped.as_deref().or(connection_profile_id),
    };

    let mut entries = Vec::new();
    for profile in all {
        if !params.include_sub_accounts && profile.parent_id.is_some() {
            continue;
        }
        if let Some(allowed) = restricted_profile
            && profile.id != allowed
            && profile.parent_id.as_deref() != Some(allowed)
        {
            continue;
        }
        let primary = profile.config.primary_llm();
        entries.push(ProfileListEntry {
            is_default: default_profile_id.as_deref() == Some(profile.id.as_str()),
            has_llm: profile.config.has_llm_selection(),
            provider: primary.and_then(|sel| sel.family_id.clone()),
            model: primary.and_then(|sel| sel.model_id.clone()),
            parent_id: profile.parent_id,
            profile_id: profile.id,
            name: profile.name,
            enabled: profile.enabled,
        });
    }
    entries.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));

    let visible_default = default_profile_id.filter(|id| {
        restricted_profile.is_none_or(|allowed| id == allowed)
            && entries.iter().any(|entry| entry.profile_id == *id)
    });
    serde_json::to_value(ProfileListResult {
        profiles: entries,
        default_profile_id: visible_default,
    })
    .map_err(|error| RpcError::internal_error(format!("failed to serialize profile/list: {error}")))
}

pub(super) fn raw_profile_set_default(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_identity: Option<&AuthIdentity>,
    _connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    if !supports_profile_manage_mutation(state, connection_identity) {
        return Err(RpcError::permission_denied(
            "profile/set_default requires local solo mode or admin authorization",
        ));
    }
    let params: ProfileSetDefaultParams = parse_raw_params(request)?;
    let profile_id = params.profile_id.trim();
    if profile_id.is_empty() {
        return Err(RpcError::invalid_params("profile_id is required"));
    }
    let store = profile_store(state)?;
    let existing = store
        .get(profile_id)
        .map_err(|error| runtime_unavailable_error(format!("failed to read profile: {error}")))?;
    let Some(existing) = existing else {
        return Err(RpcError::invalid_params(format!(
            "profile '{profile_id}' not found"
        )));
    };
    if existing.parent_id.is_some() {
        return Err(RpcError::invalid_params(
            "sub-account profiles cannot be set as the global default",
        ));
    }
    store.set_default_profile(profile_id).map_err(|error| {
        runtime_unavailable_error(format!("failed to set default profile: {error}"))
    })?;
    serde_json::to_value(ProfileSetDefaultResult {
        profile_id: profile_id.to_owned(),
        default_profile_id: profile_id.to_owned(),
    })
    .map_err(|error| {
        RpcError::internal_error(format!("failed to serialize profile/set_default: {error}"))
    })
}

pub(super) async fn raw_profile_delete(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_identity: Option<&AuthIdentity>,
    _connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    if !supports_profile_manage_mutation(state, connection_identity) {
        return Err(RpcError::permission_denied(
            "profile/delete requires local solo mode or admin authorization",
        ));
    }
    let params: ProfileDeleteParams = parse_raw_params(request)?;
    let profile_id = params.profile_id.trim();
    if profile_id.is_empty() {
        return Err(RpcError::invalid_params("profile_id is required"));
    }
    if profile_id == MAIN_PROFILE_ID {
        return Err(RpcError::invalid_params(
            "cannot delete the canonical _main profile",
        ));
    }
    let store = profile_store(state)?;
    let existing = store
        .get(profile_id)
        .map_err(|error| runtime_unavailable_error(format!("failed to read profile: {error}")))?;
    let Some(profile) = existing else {
        return Err(RpcError::invalid_params(format!(
            "profile '{profile_id}' not found"
        )));
    };

    let subs = store.list_sub_accounts(profile_id).unwrap_or_default();
    crate::api::admin::stop_profile_and_sub_gateways(state, profile_id, &subs).await;
    for sub in &subs {
        let sub_data_dir = store.resolve_data_dir(sub);
        crate::runtime::chat_workspace::unregister_profile(&sub_data_dir);
        let _ = store.delete(&sub.id);
        state.invalidate_profile_runtime(&sub.id, true).await;
    }

    let deleted = store
        .delete(profile_id)
        .map_err(|error| runtime_unavailable_error(format!("failed to delete profile: {error}")))?;
    if !deleted {
        return Err(RpcError::invalid_params(format!(
            "profile '{profile_id}' not found"
        )));
    }
    let data_dir = store.resolve_data_dir(&profile);
    crate::runtime::chat_workspace::unregister_profile(&data_dir);
    state.invalidate_profile_runtime(profile_id, true).await;

    let mut default_profile_id = store.default_profile();
    if default_profile_id.as_deref() == Some(profile_id) {
        store.clear_default_profile().map_err(|error| {
            runtime_unavailable_error(format!("failed to clear default profile: {error}"))
        })?;
        default_profile_id = None;
    }

    serde_json::to_value(ProfileDeleteResult {
        profile_id: profile_id.to_owned(),
        deleted: true,
        default_profile_id,
    })
    .map_err(|error| {
        RpcError::internal_error(format!("failed to serialize profile/delete: {error}"))
    })
}

pub(super) fn persist_default_if_requested(
    profile_store: &crate::profiles::ProfileStore,
    params: &octos_ui_protocol::ui_protocol::ProfileLocalCreateParams,
    profile_id: &str,
) -> Result<(), RpcError> {
    if params.make_default.unwrap_or(false) {
        profile_store
            .set_default_profile(profile_id)
            .map_err(|error| {
                runtime_unavailable_error(format!("failed to set default profile: {error}"))
            })?;
    }
    Ok(())
}

pub(crate) fn create_or_get_local_solo_profile(
    state: &AppState,
    params: octos_ui_protocol::ui_protocol::ProfileLocalCreateParams,
) -> Result<octos_ui_protocol::ui_protocol::ProfileLocalCreateResult, RpcError> {
    if !supports_local_solo_profile_create(state) {
        return Err(local_profile_permission_error(
            "profile_local_unsupported",
            "profile/local/create is available only in local solo mode",
            state,
        ));
    }

    let profile_store = profile_store(state)?;
    let user_store = user_store(state)?;

    // Reserve the id + email and persist under one process-wide lock so a
    // concurrent REST/WS double-submit cannot both pass the free-id / free-email
    // checks before either save runs. Covers BOTH the fresh (requested_id /
    // generated) path and the legacy username path (whose `.json.tmp`
    // write-then-rename would otherwise race a same-username peer). Held only
    // across synchronous store I/O below — the function returns (dropping the
    // guard) before any caller `.await`s.
    let _create_guard = state
        .server_runtime()
        .local_profile_create_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    // User-nameable onboarding: an explicit `requested_id` assigns a fresh,
    // collision-suffixed id; a request that omits the legacy `username` derives
    // the id from the display name (or generates one). Both create a NEW
    // profile — the assigned id is guaranteed free — instead of reconciling
    // against an existing username the way the legacy path below does. A
    // requested_id that normalizes to nothing usable (empty / reserved) is
    // treated as absent, deferring to the username path when one was sent.
    let requested_slug = params
        .requested_id
        .as_deref()
        .and_then(normalize_requested_profile_id);
    let has_legacy_username = !params.username.trim().is_empty();
    if requested_slug.is_some() || !has_legacy_username {
        return create_fresh_local_solo_profile(
            &profile_store,
            &user_store,
            &params,
            requested_slug,
        );
    }

    // ---- Legacy path: id derived from the provided username (idempotent
    // create-or-get; behavior unchanged). ----
    let name = validate_local_name(&params.name)?;
    let profile_id = normalize_local_username(&params.username)?;
    let email = validate_local_email(&params.email)?;
    let username = profile_id.clone();

    if let Some(existing_email_user) = user_store
        .get_by_email(&email)
        .map_err(|error| runtime_unavailable_error(format!("failed to read users: {error}")))?
    {
        if existing_email_user.id != profile_id {
            return Err(profile_collision_error(&profile_id, "email"));
        }
    }

    let existing_user = user_store
        .get(&profile_id)
        .map_err(|error| runtime_unavailable_error(format!("failed to read user: {error}")))?;
    let existing_profile = profile_store
        .get(&profile_id)
        .map_err(|error| runtime_unavailable_error(format!("failed to read profile: {error}")))?;

    ensure_existing_local_profile_matches(
        &profile_id,
        existing_user.as_ref(),
        existing_profile.as_ref(),
        &name,
        &email,
    )?;

    if let Some(profile) = existing_profile.as_ref() {
        let (stored_username, stored_email) =
            profile_metadata_from_file(&profile_store, &profile_id)?;
        if stored_username
            .as_deref()
            .is_some_and(|stored| stored != username)
        {
            return Err(profile_collision_error(&profile_id, "username"));
        }
        if stored_email
            .as_deref()
            .is_some_and(|stored| !stored.eq_ignore_ascii_case(&email))
        {
            return Err(profile_collision_error(&profile_id, "email"));
        }
        if existing_user.is_some() {
            write_local_profile_metadata(&profile_store, profile, &username, &email)?;
            persist_default_if_requested(&profile_store, &params, &profile_id)?;
            return Ok(octos_ui_protocol::ui_protocol::ProfileLocalCreateResult {
                profile_id: profile_id.clone(),
                user_id: profile_id,
                name,
                username,
                email,
                created: false,
                runtime_mode: "solo".to_owned(),
            });
        }
        if stored_username.as_deref() != Some(username.as_str())
            || stored_email
                .as_deref()
                .is_none_or(|stored| !stored.eq_ignore_ascii_case(&email))
        {
            return Err(profile_collision_error(&profile_id, "owner metadata"));
        }
    }

    let now = Utc::now();
    let user = crate::user_store::User {
        id: profile_id.clone(),
        email: email.clone(),
        name: name.clone(),
        role: crate::user_store::UserRole::Admin,
        created_at: now,
        last_login_at: None,
    };
    user_store
        .save(&user)
        .map_err(|error| runtime_unavailable_error(format!("failed to save user: {error}")))?;

    let mut profile = existing_profile.unwrap_or_else(|| crate::profiles::UserProfile {
        id: profile_id.clone(),
        name: name.clone(),
        public_subdomain: None,
        enabled: true,
        data_dir: None,
        parent_id: None,
        config: crate::profiles::ProfileConfig::default(),
        created_at: now,
        updated_at: now,
    });
    profile.name = name.clone();
    profile.updated_at = now;
    profile_store
        .save(&profile)
        .map_err(|error| runtime_unavailable_error(format!("failed to save profile: {error}")))?;
    write_local_profile_metadata(&profile_store, &profile, &username, &email)?;
    persist_default_if_requested(&profile_store, &params, &profile_id)?;

    Ok(octos_ui_protocol::ui_protocol::ProfileLocalCreateResult {
        profile_id: profile_id.clone(),
        user_id: profile_id,
        name,
        username,
        email,
        created: true,
        runtime_mode: "solo".to_owned(),
    })
}

pub(super) fn default_profile(profile_id: &str) -> crate::profiles::UserProfile {
    let now = Utc::now();
    crate::profiles::UserProfile {
        id: profile_id.to_owned(),
        name: profile_id.to_owned(),
        public_subdomain: None,
        enabled: true,
        data_dir: None,
        parent_id: None,
        config: crate::profiles::ProfileConfig::default(),
        created_at: now,
        updated_at: now,
    }
}

pub(super) fn profile_store(
    state: &AppState,
) -> Result<Arc<crate::profiles::ProfileStore>, RpcError> {
    state
        .profile_store
        .clone()
        .ok_or_else(|| runtime_unavailable_error("profile store not available"))
}

pub(super) fn configured_provider_json(
    selection: &crate::profiles::LlmModelSelectionConfig,
    env_vars: &HashMap<String, String>,
    selected: bool,
) -> Value {
    let route = selection.route.clone().unwrap_or_default();
    let family_id = selection.family_id.clone();
    let model_id = selection.model_id.clone();
    let route_id = route.route_id.clone();
    let api_key_env = route.api_key_env.clone();
    let mut provider = json!({
        "provider": family_id.clone().unwrap_or_default(),
        "model": model_id.clone().unwrap_or_default(),
        "family_id": family_id,
        "model_id": model_id,
        "route": route,
        "route_id": route_id,
        "base_url": route.base_url,
        "api_key_env": api_key_env,
        "has_api_key": api_key_env
            .as_deref()
            .is_some_and(|key| env_vars.get(key).is_some_and(|value| !value.is_empty())),
        "selected": selected,
        "available": true,
    });
    // #2166 typed inference schema round-trip: echo back every configured
    // inference/routing field so a client can distinguish "saved" from
    // "inherited". Keys are added ONLY when configured — a selection with no
    // overrides serializes exactly as before #2166 (unconfigured default
    // behavior unchanged), and `null` on the wire always means the same as
    // an absent key: inherit.
    let object = provider
        .as_object_mut()
        .expect("configured_provider_json builds an object");
    if let Some(context_window) = selection.context_window {
        object.insert("context_window".into(), json!(context_window));
    }
    if let Some(temperature) = selection.temperature {
        object.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = selection.top_p {
        object.insert("top_p".into(), json!(top_p));
    }
    if let Some(reasoning_effort) = selection.reasoning_effort {
        object.insert("reasoning_effort".into(), json!(reasoning_effort));
    }
    if let Some(model_hints) = selection.model_hints.clone() {
        object.insert("model_hints".into(), json!(model_hints));
    }
    if let Some(cost_per_m) = selection.cost_per_m {
        object.insert("cost_per_m".into(), json!(cost_per_m));
    }
    if let Some(strong) = selection.strong {
        object.insert("strong".into(), json!(strong));
    }
    provider
}

pub(super) fn permission_profile_supported_selections(
    state: &AppState,
    session_id: &SessionKey,
) -> Vec<octos_ui_protocol::ui_protocol::PermissionProfileSelection> {
    use octos_ui_protocol::ui_protocol::{
        PermissionNetworkPolicy as Network, PermissionProfileMode as Mode,
        PermissionProfileSelection as Selection,
    };

    let mut profiles = vec![
        Selection {
            mode: Mode::ReadOnly,
            network: Network::Deny,
        },
        Selection {
            mode: Mode::WorkspaceWrite,
            network: Network::Deny,
        },
    ];
    // #1162 codex P2 — keep list output consistent with the
    // session-scope gate added to `permission_profile_set`. On a Local
    // server we only advertise `danger_full_access` for sessions whose
    // structural profile_id is NOT tenant/cloud-scoped; tenant-scoped
    // sessions get `permission_profile_disallowed` from `set`, so the
    // list must omit the dead option rather than render it as a
    // selectable profile.
    //
    // SECURITY KEYSTONE (yolo GAP #1): additionally require the `--solo`
    // opt-in — a Caddy-fronted fleet daemon runs Local mode but must NOT
    // advertise `danger_full_access` as selectable, mirroring the same gate
    // in `permission_selection_allowed` / `effective_permissions_for_session`.
    let server_is_local = local_solo_danger_allowed(state);
    let session_is_non_solo_scoped = session_id_encodes_non_solo_scope(session_id);
    if server_is_local && !session_is_non_solo_scoped {
        profiles.push(Selection {
            mode: Mode::DangerFullAccess,
            network: Network::Allow,
        });
    }
    profiles
}

pub(super) fn permission_selection_policy_fields(
    selection: octos_ui_protocol::ui_protocol::PermissionProfileSelection,
    approval_policy: Option<octos_agent::ApprovalPolicy>,
) -> (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
) {
    use octos_ui_protocol::ui_protocol::{
        PermissionNetworkPolicy as Network, PermissionProfileMode as Mode,
    };

    let approval_policy = if selection.mode == Mode::DangerFullAccess
        || approval_policy == Some(octos_agent::ApprovalPolicy::Never)
    {
        "never"
    } else {
        "on-request"
    };
    let network = if selection.network == Network::Allow {
        "allowed"
    } else {
        "blocked"
    };

    match selection.mode {
        Mode::DangerFullAccess => (
            approval_policy,
            "danger-full-access",
            "danger_full_access",
            "host",
            network,
        ),
        Mode::ReadOnly => (
            approval_policy,
            "read-only",
            "read_only",
            "workspace",
            network,
        ),
        Mode::WorkspaceWrite => (
            approval_policy,
            "workspace-write",
            "workspace_write",
            "workspace",
            network,
        ),
    }
}

pub(super) fn parse_permission_approval_policy(
    value: Option<&str>,
) -> Result<Option<octos_agent::ApprovalPolicy>, RpcError> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match value {
        "never" => Ok(Some(octos_agent::ApprovalPolicy::Never)),
        "ask" | "on-request" | "on_request" => Ok(Some(octos_agent::ApprovalPolicy::Ask)),
        other => Err(
            RpcError::invalid_params(format!("unsupported approval_policy '{other}'")).with_data(
                json!({
                    "kind": "permission_profile_invalid_approval_policy",
                    "approval_policy": other,
                }),
            ),
        ),
    }
}

pub(super) fn permission_profile_disallowed_error(
    state: &AppState,
    selection: octos_ui_protocol::ui_protocol::PermissionProfileSelection,
    approval_policy: Option<octos_agent::ApprovalPolicy>,
) -> RpcError {
    let (approval_policy, _, permission_profile, _, network) =
        permission_selection_policy_fields(selection, approval_policy);
    RpcError::permission_denied(
        "requested permission profile is not allowed outside local solo mode",
    )
    .with_data(json!({
        "kind": "permission_profile_disallowed",
        "runtime_mode": runtime_mode_for_state(state),
        "permission_profile": permission_profile,
        "approval_policy": approval_policy,
        "network": network,
    }))
}

/// #1162 — Returns `true` when the supplied session key carries a
/// non-solo tenant/cloud scope marker in a STRUCTURAL position of the
/// base key. The M12-G soak negative probe creates sessions like
/// `tenant-a:api:m12-negative#…` and `coding:tenant:m12-negative#…`
/// and asserts that the gate rejects `danger_full_access` even when
/// the client omits the `runtime_mode` override (UPCR-2026-018 /
/// #1086). This helper layers the session-shape signal on top of the
/// override gate so a non-conforming or older client cannot slip
/// dangerous mode past the policy boundary.
///
/// Two structural positions of the base key are checked. Parsing
/// does NOT rely on `SessionKey::profile_id()` because that helper's
/// recognition list is narrower than the gateway's set of supported
/// channels (codex P1 round 3 #1167 caught the gap for `line`,
/// `wechat`, etc.) — we always interpret the FIRST segment as the
/// candidate `profile_id` and disambiguate against the registered
/// channel list locally.
///
/// 1. First segment when it is NOT a registered channel — treat as a
///    candidate `profile_id` and match `tenant` / `cloud` exactly
///    (case-insensitive, trimmed) or anything starting with
///    `tenant-` / `cloud-`. This catches the `with_profile` /
///    `with_profile_topic` shape (`tenant-a:api:…`,
///    `tenant--child:api:…`, `cloud--root:api:…`, `tenant-a:line:…`).
/// 2. Second-of-three segment when it equals exactly `tenant` or
///    `cloud` AND the 1st segment is NOT a registered channel —
///    catches the M12-G soak shape `{profile}:tenant:{chat}` /
///    `{profile}:cloud:{chat}` (`coding:tenant:m12-negative`,
///    `m12solo:cloud:m12-negative`). The match is EXACT (no
///    `starts_with`) so chat-id text like `_main:api:tenant-demo` is
///    not affected (2nd slot there is `api`, a registered channel,
///    so the structural form there is `profile=_main`, `channel=api`,
///    `chat=tenant-demo`). The 1st-segment guard also prevents the
///    false positive on legacy `{channel}:{chat_id_with_colons}`
///    sessions like `local:tenant:123` where the chat-id text itself
///    contains `tenant:`.
///
/// Codex review history on #1167:
/// - P2 round 1: restrict the scan to STRUCTURAL slots (chat-id text
///   is arbitrary; `local:cloud-migration` is legitimate).
/// - P1 round 2: also catch the soak's `{profile}:tenant:{chat}` shape
///   where `tenant`/`cloud` sits in the channel slot.
/// - P2 round 2: the channel-slot check must NOT fire when the 1st
///   segment is a registered channel — that's a legacy
///   `{channel}:{chat_id_with_colons}` session, not a tenant scope.
/// - P1 round 3: don't rely on `SessionKey::profile_id()` — it returns
///   `None` for profiled sessions on channels that aren't in the core
///   recognition list (`line`, `wechat`, …), so the gate must parse
///   the first segment with the full registered-channel set locally.
pub(super) fn session_id_encodes_non_solo_scope(session_id: &SessionKey) -> bool {
    fn token_marks_non_solo(raw: &str) -> bool {
        let token = raw.trim().to_ascii_lowercase();
        token == "tenant"
            || token == "cloud"
            || token.starts_with("tenant-")
            || token.starts_with("cloud-")
    }

    let mut parts = session_id.base_key().splitn(3, ':');
    let first = parts.next();
    let second = parts.next();
    let third = parts.next();

    // (1) Candidate profile_id slot: 1st segment when it is NOT a
    // registered channel name. This is structural — chat-id text
    // cannot occupy this slot because a 2-segment base key with a
    // registered-channel 1st segment is a legacy
    // `{channel}:{chat_id}` shape (and we don't read the 1st segment
    // as profile_id in that case).
    if let Some(first) = first {
        if !is_registered_channel_name(first) && token_marks_non_solo(first) {
            return true;
        }

        // (2) Channel-slot scope marker: 2nd segment when it equals
        // exactly `tenant`/`cloud` AND the 1st segment is NOT a
        // registered channel. The 1st-segment guard prevents the
        // false positive on `local:tenant:123` where `tenant:123` is
        // chat-id text.
        if !is_registered_channel_name(first) {
            if let (Some(second), Some(_third)) = (second, third) {
                let channel_slot = second.trim().to_ascii_lowercase();
                if channel_slot == "tenant" || channel_slot == "cloud" {
                    return true;
                }
            }
        }
    }

    false
}

/// Registered gateway-channel name set used by
/// `session_id_encodes_non_solo_scope` to distinguish a legacy
/// `{channel}:{chat_id_with_colons}` session from a tenant-scoped
/// `{profile}:tenant:{chat}` session. This is a SUPERSET of
/// `octos_core::types::is_channel_name` — core's list omits
/// feature-gated channels (`line`, `wechat`, `mock`) that the
/// gateway / bus crates emit in `BusMessage.channel`. Codex round 4
/// review (#1167) caught the gap: a legacy
/// `SessionKey::new("line", "tenant:123")` whose chat-id text starts
/// with `tenant:` would be misclassified as tenant-scoped without
/// recognising `line` here. Keep in sync when new gateway channels
/// are added.
pub(super) fn is_registered_channel_name(value: &str) -> bool {
    matches!(
        value,
        "api"
            | "cli"
            | "dingtalk"
            | "discord"
            | "email"
            | "feishu"
            | "line"
            | "local"
            | "matrix"
            | "mock"
            | "qq-bot"
            | "slack"
            | "system"
            | "telegram"
            | "test"
            | "twilio"
            | "wechat"
            | "wecom"
            | "wecom-bot"
            | "whatsapp"
    )
}

pub(super) fn permission_selection_allowed(
    state: &AppState,
    session_id: &SessionKey,
    selection: octos_ui_protocol::ui_protocol::PermissionProfileSelection,
    approval_policy: Option<octos_agent::ApprovalPolicy>,
    requested_runtime_mode: Option<&str>,
) -> bool {
    use octos_ui_protocol::ui_protocol::{
        PermissionNetworkPolicy as Network, PermissionProfileMode as Mode,
    };

    // Only treat the request as solo-relaxed when it explicitly says so
    // (or omits the override). The UPCR-2026-018 runtime_mode override
    // contract is "an explicit value may only tighten, never relax", so
    // the relax path triggers only on `None`, empty, or exactly `solo`.
    // Codex P1 #1086 first extended this to reject `local`/`tenant`/`cloud`
    // explicit non-solo values. Codex P2 re-review on #1121 then flagged
    // that any UNRECOGNIZED override (e.g. `multi_tenant`, whitespace-
    // wrapped, future spec values) was falling through to the relaxed
    // branch — we now fail closed by inverting the predicate: the gate
    // relaxes ONLY for explicit solo / omitted, and tightens for
    // everything else.
    // Codex P2 re-review #3 on #1121: a blank-string or whitespace-only
    // override is an explicit malformed value, not "omitted". Treat it
    // as non-solo so the gate tightens. Only `None` (truly absent) and
    // a normalized `solo` keep the relaxed path on a Local server.
    let normalized_override = requested_runtime_mode.map(|raw| raw.trim().to_ascii_lowercase());
    let request_relaxes_to_solo = matches!(normalized_override.as_deref(), None | Some("solo"));
    // SECURITY KEYSTONE (yolo GAP #1): the relax path requires the explicit
    // `--solo` opt-in, NOT bare Local mode. A Caddy-fronted fleet daemon runs
    // Local mode, so `deployment_mode == Local` alone is not a safe proxy for
    // "single-user box" — see `local_solo_danger_allowed`.
    let server_is_local = local_solo_danger_allowed(state);
    // #1162: defense-in-depth. A session whose key encodes a non-solo
    // tenant scope (e.g. `coding:tenant:m12-negative`) MUST tighten the
    // gate even when the client omitted the `runtime_mode` override.
    // The M12-G soak negative probe relies on this signal so a
    // non-conforming client cannot slip dangerous mode past the policy
    // boundary by simply leaving the override out.
    let session_is_non_solo_scoped = session_id_encodes_non_solo_scope(session_id);
    let effective_local = server_is_local && request_relaxes_to_solo && !session_is_non_solo_scoped;

    effective_local
        || (selection.mode != Mode::DangerFullAccess
            && selection.network != Network::Allow
            && approval_policy != Some(octos_agent::ApprovalPolicy::Never))
}

pub(super) async fn ensure_session_permission_loaded_with_fallback(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    authorized_profile_id: Option<&str>,
    fallback_data_dir: Option<PathBuf>,
) -> Result<(), RpcError> {
    // A topic can acquire a new peer binding while Core is running. Re-read
    // its effective selection, including the binding, before reusing a runtime.
    if !crate::runtime::session_permissions::is_peer_permission_topic(session_id)
        && session_permission_profiles()
            .get_state_explicit(session_id, authorized_profile_id)
            .is_some()
    {
        return Ok(());
    }
    let data_dir =
        if let Some(runtime) = resolve_session_profile_runtime(state, authorized_profile_id) {
            runtime.data_dir.clone()
        } else if let Some(data_dir) = fallback_data_dir {
            data_dir
        } else {
            let sessions = state
                .sessions
                .clone()
                .ok_or_else(|| runtime_unavailable_error("Sessions not available"))?;
            match crate::api::session_mutation_proxy::lock_sessions(sessions).await {
                Ok(guard) => guard.data_dir(),
                Err(_) => {
                    return Err(runtime_unavailable_error(
                        "Session storage is busy; please retry",
                    ));
                }
            }
        };
    let session_id = session_id.clone();
    let profile_id = authorized_profile_id.map(ToOwned::to_owned);
    tokio::task::spawn_blocking(move || {
        crate::runtime::session_permissions::load_session_permission(
            &data_dir,
            profile_id.as_deref(),
            &session_id,
        )
    })
    .await
    .map_err(|_| runtime_unavailable_error("Session permission read task failed"))?
    .map_err(session_permission_error_to_rpc)?;
    Ok(())
}

pub(super) async fn ensure_session_permission_loaded(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    authorized_profile_id: Option<&str>,
) -> Result<(), RpcError> {
    ensure_session_permission_loaded_with_fallback(state, session_id, authorized_profile_id, None)
        .await
}

pub(super) async fn effective_permissions_for_session(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    authorized_profile_id: Option<&str>,
) -> Result<octos_agent::EffectivePermissions, RpcError> {
    ensure_session_permission_loaded(state, session_id, authorized_profile_id).await?;
    use octos_ui_protocol::ui_protocol::{
        PermissionNetworkPolicy as Network, PermissionProfileMode as Mode,
    };

    let permission_state =
        effective_session_permission_state(state, session_id, authorized_profile_id)?;
    let requested = match permission_state.selection.mode {
        Mode::ReadOnly => octos_agent::PermissionProfile::ReadOnly,
        Mode::WorkspaceWrite => octos_agent::PermissionProfile::WorkspaceWrite,
        Mode::DangerFullAccess => octos_agent::PermissionProfile::DangerFullAccess,
    };
    let explicit = session_permission_profiles()
        .get_state_explicit(session_id, authorized_profile_id)
        .is_some();
    if explicit
        && !permission_selection_allowed(
            state,
            session_id,
            permission_state.selection,
            permission_state.approval_policy,
            None,
        )
    {
        return Err(permission_profile_disallowed_error(
            state,
            permission_state.selection,
            permission_state.approval_policy,
        ));
    }
    // SECURITY KEYSTONE (yolo GAP #1): map Local onto the dangerous-capable
    // `RuntimeMode::Solo` ONLY when the operator opted in via `--solo`.
    // Without the opt-in, a Local server resolves as `RuntimeMode::Local`, so
    // `EffectivePermissions::for_runtime` rejects `danger_full_access` (a
    // Caddy-fronted fleet daemon can never bootstrap a dangerous session
    // runtime). See `local_solo_danger_allowed`.
    let runtime_mode = match state.deployment_mode {
        crate::config::DeploymentMode::Local if local_solo_danger_allowed(state) => {
            octos_agent::RuntimeMode::Solo
        }
        crate::config::DeploymentMode::Local => octos_agent::RuntimeMode::Local,
        crate::config::DeploymentMode::Tenant => octos_agent::RuntimeMode::Tenant,
        crate::config::DeploymentMode::Cloud => octos_agent::RuntimeMode::Cloud,
    };
    let mut permissions = octos_agent::EffectivePermissions::for_runtime(requested, runtime_mode)
        .map_err(|err| {
        RpcError::permission_denied(err.to_string()).with_data(json!({
            "kind": "permission_profile_disallowed",
            "runtime_mode": runtime_mode_for_state(state),
            "permission_profile": format!("{:?}", requested),
        }))
    })?;
    if let Some(approval_policy) = permission_state.approval_policy {
        permissions = permissions.with_approval_policy(approval_policy);
    }
    if permission_state.selection.network == Network::Allow {
        permissions.network = octos_agent::NetworkPolicy::Allowed;
    }
    Ok(permissions)
}

/// Follow-up authorization does not inherit the bounded open-binding cache:
/// raw ids belong to the current authenticated profile, while structural
/// profile-qualified keys retain the exact open scope rule.
pub(super) fn validate_follow_up_session_scope(
    runtime: &ServerRuntime,
    session_id: &SessionKey,
    requested_profile_id: Option<&str>,
    authenticated_profile_id: Option<&str>,
) -> Result<Option<String>, RpcError> {
    let Some(connection_profile_id) = authenticated_profile_id else {
        return validate_session_scope(runtime, session_id, requested_profile_id, None);
    };
    if requested_profile_id.is_some_and(|profile_id| profile_id != connection_profile_id) {
        return Err(authenticated_scope_mismatch_error(
            "profile_id is outside the authenticated profile",
            connection_profile_id,
            requested_profile_id,
        ));
    }
    match session_id.profile_id() {
        Some(session_profile_id) if session_profile_id != connection_profile_id => {
            Err(authenticated_scope_mismatch_error(
                "session_id is outside the authenticated profile",
                connection_profile_id,
                Some(session_profile_id),
            ))
        }
        _ => Ok(Some(connection_profile_id.to_owned())),
    }
}

pub(super) async fn legacy_raw_session_ownership(
    sessions: Arc<tokio::sync::Mutex<octos_bus::SessionManager>>,
    profile_id: &str,
    session_id: &SessionKey,
    claim: bool,
) -> Result<(), RpcError> {
    let data_dir = match crate::api::session_mutation_proxy::lock_sessions(sessions).await {
        Ok(guard) => guard.data_dir(),
        Err(_) => {
            return Err(runtime_unavailable_error(
                "Session storage is busy; please retry",
            ));
        }
    };
    let profile_id = profile_id.to_owned();
    let session_id = session_id.clone();
    tokio::task::spawn_blocking(move || {
        let storage_id = crate::runtime::session_ownership::raw_storage_identity(&session_id);
        let explicit_default = session_id
            .topic()
            .is_none()
            .then(|| SessionKey(format!("{}#default", session_id.0)));
        let storage_exists = claim
            && (octos_bus::SessionManager::session_known_in_data_dir(&data_dir, &session_id)
                || (storage_id != session_id
                    && octos_bus::SessionManager::session_known_in_data_dir(
                        &data_dir,
                        &storage_id,
                    ))
                || explicit_default.as_ref().is_some_and(|session_id| {
                    octos_bus::SessionManager::session_known_in_data_dir(&data_dir, session_id)
                }));
        if claim {
            crate::runtime::session_ownership::claim_raw_session(
                &data_dir,
                &profile_id,
                &session_id,
                storage_exists,
            )
        } else {
            crate::runtime::session_ownership::authorize_raw_session(
                &data_dir,
                &profile_id,
                &session_id,
            )
        }
        .map_err(|error| match error {
            crate::runtime::session_ownership::RawSessionOwnershipError::Missing => {
                RpcError::unknown_session(session_id.0.clone())
            }
            crate::runtime::session_ownership::RawSessionOwnershipError::WrongOwner(owner) => {
                authenticated_scope_mismatch_error(
                    "session_id is outside the authenticated profile",
                    &profile_id,
                    Some(&owner),
                )
            }
            crate::runtime::session_ownership::RawSessionOwnershipError::Invalid(detail) => {
                runtime_unavailable_error(format!("raw session ownership is unavailable: {detail}"))
            }
        })
    })
    .await
    .map_err(|_| runtime_unavailable_error("Session ownership task failed"))?
}

pub(super) use session_authorization::authorize_existing_session_scope;

pub(super) async fn permission_profile_list_result(
    state: &Arc<AppState>,
    params: octos_ui_protocol::ui_protocol::PermissionProfileListParams,
    authenticated_profile_id: Option<&str>,
    routing_profile_id: Option<&str>,
) -> Result<octos_ui_protocol::ui_protocol::PermissionProfileListResult, RpcError> {
    let _authorization = Box::pin(authorize_existing_session_scope(
        state,
        &params.session_id,
        None,
        authenticated_profile_id,
        routing_profile_id,
        true,
    ))
    .await?;
    let profile_id = _authorization.profile_id.as_deref();
    let data_dir = resolve_session_profile_runtime(state, profile_id)
        .map(|runtime| runtime.data_dir.clone())
        .unwrap_or_else(|| _authorization._sessions_guard.data_dir());
    session_permission_profiles()
        .reread_failed_write(&data_dir, profile_id, &params.session_id)
        .await
        .map_err(session_permission_error_to_rpc)?;
    ensure_session_permission_loaded_with_fallback(
        state,
        &params.session_id,
        _authorization.profile_id.as_deref(),
        Some(data_dir),
    )
    .await?;
    let current = effective_session_permission_state(
        state,
        &params.session_id,
        _authorization.profile_id.as_deref(),
    )?
    .selection;
    let profiles = permission_profile_supported_selections(state, &params.session_id);
    Ok(
        octos_ui_protocol::ui_protocol::PermissionProfileListResult {
            session_id: params.session_id,
            current,
            profiles,
        },
    )
}

pub(super) async fn permission_profile_set_result(
    state: &Arc<AppState>,
    params: octos_ui_protocol::ui_protocol::PermissionProfileSetParams,
    authenticated_profile_id: Option<&str>,
    routing_profile_id: Option<&str>,
) -> Result<octos_ui_protocol::ui_protocol::PermissionProfileSetResult, RpcError> {
    let mut _authorization = Box::pin(authorize_existing_session_scope(
        state,
        &params.session_id,
        None,
        authenticated_profile_id,
        routing_profile_id,
        false,
    ))
    .await?;
    let storage_session_id =
        crate::runtime::session_ownership::raw_storage_identity(&params.session_id);
    ensure_session_permission_loaded_with_fallback(
        state,
        &params.session_id,
        _authorization.profile_id.as_deref(),
        Some(_authorization._sessions_guard.data_dir()),
    )
    .await?;
    let previous_state = effective_session_permission_state(
        state,
        &params.session_id,
        _authorization.profile_id.as_deref(),
    )?;
    let previous = previous_state.selection;
    let approval_policy =
        parse_permission_approval_policy(params.update.approval_policy.as_deref())?
            .or(previous_state.approval_policy);
    let requested = params.update.apply_to(previous);
    // A chat may write its own folder at most; it never gets the network.
    if is_chat_session(state, &params.session_id)
        && (requested.mode
            == octos_ui_protocol::ui_protocol::PermissionProfileMode::DangerFullAccess
            || requested.network == octos_ui_protocol::ui_protocol::PermissionNetworkPolicy::Allow)
    {
        return Err(RpcError::permission_denied(
            "a chat can be read-only or write its own workspace, without network",
        )
        .with_data(json!({ "kind": "chat_permission_bound", "requested": requested })));
    }
    if !permission_selection_allowed(
        state,
        &params.session_id,
        requested,
        approval_policy,
        params.runtime_mode.as_deref(),
    ) {
        return Err(permission_profile_disallowed_error(
            state,
            requested,
            approval_policy,
        ));
    }
    let data_dir = resolve_session_profile_runtime(state, _authorization.profile_id.as_deref())
        .map(|runtime| runtime.data_dir.clone())
        .unwrap_or_else(|| _authorization._sessions_guard.data_dir());
    let session_id = params.session_id.clone();
    let profile_id = _authorization.profile_id.clone();
    let persisted = StoredSessionPermissionProfile {
        selection: requested,
        approval_policy,
    };
    let session_cache = state.session_cache.clone();
    let commit_storage_session_id = storage_session_id.clone();
    // Admission happens before the first write. The application-owned worker
    // retains the authorization/mutation guard through persistence, anchoring,
    // and both-alias invalidation even if the RPC future is cancelled.
    let operation = async move {
        let persisted_result = tokio::task::spawn_blocking(move || {
            crate::runtime::session_permissions::persist_session_permission(
                &data_dir,
                profile_id.as_deref(),
                &session_id,
                persisted,
            )
        })
        .await
        .map_err(|_| SessionPermissionError {
            kind: "session_permission_io",
            detail: "permission write task failed".into(),
        })
        .and_then(|result| result);
        if let Err(error) = persisted_result {
            session_cache
                .invalidate_session(&commit_storage_session_id)
                .await;
            return Err(session_permission_error_to_rpc(error));
        }
        if _authorization
            ._sessions_guard
            .ensure_session_record(&commit_storage_session_id)
            .await
            .is_err()
        {
            let error = SessionPermissionError {
                kind: "session_permission_io",
                detail: "failed to anchor the permissioned session record".into(),
            };
            session_permission_profiles().poison(
                &params.session_id,
                _authorization.profile_id.as_deref(),
                error.clone(),
            );
            session_cache
                .invalidate_session(&commit_storage_session_id)
                .await;
            return Err(session_permission_error_to_rpc(error));
        }
        session_cache
            .invalidate_session(&commit_storage_session_id)
            .await;
        Ok(octos_ui_protocol::ui_protocol::PermissionProfileSetResult {
            session_id: params.session_id,
            current: requested,
            applied: requested != previous || approval_policy != previous_state.approval_policy,
        })
    };
    let Some(commit) = state
        .ui_protocol
        .permission_profile_set_tasks
        .try_spawn(operation)
    else {
        return Err(runtime_unavailable_error(
            "permission commit capacity is full; please retry",
        ));
    };
    match commit.await {
        Ok(result) => result,
        Err(_) => {
            state
                .session_cache
                .invalidate_session(&storage_session_id)
                .await;
            Err(session_permission_error_to_rpc(SessionPermissionError {
                kind: "session_permission_io",
                detail: "permission commit task failed".into(),
            }))
        }
    }
}

pub(super) fn coding_tool_policy_view(
    selection: octos_ui_protocol::ui_protocol::PermissionProfileSelection,
    approval_policy: Option<octos_agent::ApprovalPolicy>,
) -> crate::api::coding_tool_contract::ToolPolicyView<'static> {
    let (approval_policy, sandbox_mode, _, _, _) =
        permission_selection_policy_fields(selection, approval_policy);
    crate::api::coding_tool_contract::ToolPolicyView {
        tool_policy_id: "profile",
        sandbox_mode,
        approval_policy,
    }
}

pub(super) fn model_callable_tool_names(
    registry: Option<&octos_agent::ToolRegistry>,
) -> Vec<String> {
    let mut names: Vec<String> = registry
        .map(|registry| {
            registry
                .tool_names()
                .into_iter()
                .filter(|name| registry.is_tool_model_reachable(name))
                .collect()
        })
        .unwrap_or_else(|| {
            crate::api::coding_tool_contract::OCTOS_KNOWN_MODEL_VISIBLE_TOOLS
                .iter()
                .map(|name| (*name).to_owned())
                .collect()
        });
    names.sort();
    names.dedup();
    names
}

pub(super) fn registered_tool_names(registry: Option<&octos_agent::ToolRegistry>) -> Vec<String> {
    let mut names = registry
        .map(|registry| registry.tool_names())
        .unwrap_or_else(|| model_callable_tool_names(None));
    names.sort();
    names.dedup();
    names
}

pub(super) async fn tool_status_list_result(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    active_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let profile_runtime = ensure_session_profile_runtime(state, active_profile_id).await?;
    let session_runtime = if let Some(profile_runtime) = profile_runtime.as_ref() {
        // Epoch BEFORE permission resolution so a concurrent downgrade
        // can't pair a post-bump epoch with pre-bump permissions on a
        // preempted caller (codex P1 round 4 on #1639).
        let permissions_epoch = state.session_cache.session_generation(session_id);
        let permissions =
            effective_permissions_for_session(state, session_id, active_profile_id).await?;
        let workspace_profile_id = workspace_profile_scope(active_profile_id, session_id);
        let workspace_hint = state
            .server_runtime()
            .session_workspaces
            .runtime_hint(&workspace_profile_id, session_id);
        Some(
            state
                .session_cache
                .get_or_init_with_permissions(
                    profile_runtime,
                    session_id.clone(),
                    workspace_hint,
                    permissions,
                    permissions_epoch,
                )
                .await
                .map_err(|error| {
                    runtime_unavailable_error(format!(
                        "failed to bootstrap session runtime: {error}"
                    ))
                })?,
        )
    } else {
        None
    };
    let registry = session_runtime
        .as_ref()
        .map(|runtime| runtime.tools.as_ref())
        .or_else(|| {
            profile_runtime
                .as_ref()
                .map(|runtime| runtime.tool_specs.as_ref())
        });
    let tool_names = model_callable_tool_names(registry);
    let registered_names = registered_tool_names(registry);
    // Available includes native capabilities reached through run_tool. There
    // is no activation step and no growing tool-schema list.
    let callable_names: HashSet<&str> = tool_names.iter().map(String::as_str).collect();
    // Registered but unreachable implementations remain disabled by policy
    // or backend availability. Dispatch-only tools remain available.
    let disabled_tool_names = registered_names
        .iter()
        .filter(|name| !callable_names.contains(name.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    let tool_name_refs: Vec<&str> = tool_names.iter().map(String::as_str).collect();
    let disabled_tool_refs: Vec<&str> = disabled_tool_names.iter().map(String::as_str).collect();
    ensure_session_permission_loaded(state, session_id, active_profile_id).await?;
    let permission_state =
        effective_session_permission_state(state, session_id, active_profile_id)?;
    let session_id_wire = session_id.to_string();
    let profile_id = active_profile_id.unwrap_or(MAIN_PROFILE_ID).to_owned();

    Ok(crate::api::coding_tool_contract::tool_status_list_payload(
        crate::api::coding_tool_contract::ToolStatusListContext {
            profile_id: Some(profile_id.as_str()),
            session_id: session_id_wire.as_str(),
            policy: coding_tool_policy_view(
                permission_state.selection,
                permission_state.approval_policy,
            ),
            available_model_tools: &tool_name_refs,
            disabled_model_tools: &disabled_tool_refs,
            deferred_model_tools: &[],
            include_coding_tool_contract: true,
        },
    ))
}

pub(crate) fn mcp_status_list_result(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    active_profile_id: Option<&str>,
) -> Value {
    let session_id_wire = session_id.to_string();
    let profile_id = active_profile_id.unwrap_or(MAIN_PROFILE_ID).to_owned();
    let statuses = if let Some(runtime) = resolve_session_profile_runtime(state, Some(&profile_id))
    {
        runtime
            .mcp_client
            .as_ref()
            .map(|client| client.statuses())
            .unwrap_or_default()
    } else if let Some(store) = state.profile_store.as_ref() {
        store
            .get(&profile_id)
            .ok()
            .flatten()
            .map(|profile| {
                profile
                    .config
                    .mcp_servers
                    .iter()
                    .map(|config| octos_agent::McpServerStatus {
                        id: config.connector_id(),
                        display_name: config.display_name().to_string(),
                        transport: config.transport_name().to_string(),
                        enabled: config.enabled,
                        status: if config.enabled {
                            "unavailable"
                        } else {
                            "disabled"
                        }
                        .into(),
                        tool_count: 0,
                        tools: Vec::new(),
                        error: None,
                        oauth: config.oauth,
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let tool_names: Vec<Vec<&str>> = statuses
        .iter()
        .map(|server| server.tools.iter().map(String::as_str).collect())
        .collect();
    let views: Vec<_> = statuses
        .iter()
        .zip(tool_names.iter())
        .map(
            |(server, tools)| crate::api::coding_tool_contract::McpServerStatusView {
                id: &server.id,
                display_name: Some(&server.display_name),
                transport: Some(&server.transport),
                enabled: server.enabled,
                status: &server.status,
                tool_count: server.tool_count,
                tools,
                error: server.error.as_deref(),
                oauth: server.oauth,
            },
        )
        .collect();
    crate::api::coding_tool_contract::mcp_status_list_payload(
        crate::api::coding_tool_contract::McpStatusListContext {
            profile_id: Some(profile_id.as_str()),
            session_id: session_id_wire.as_str(),
            servers: &views,
        },
    )
}

pub(super) fn runtime_policy_stamp_for_profile(
    state: &AppState,
    profile_id: &str,
    session_id: Option<&SessionKey>,
    profile: Option<&crate::profiles::UserProfile>,
) -> Result<Value, RpcError> {
    let runtime = resolve_session_profile_runtime(state, Some(profile_id));
    let invalidated = state.profile_store.is_some() && state.profiles.generation(profile_id) > 0;
    // A failed/deferred replacement must not advertise either the retired
    // startup model or a saved model that has not become live yet.
    let primary = (!invalidated)
        .then(|| profile.and_then(|profile| profile.config.primary_llm()))
        .flatten();
    let (model, provider) = if let Some(runtime) = runtime {
        (
            Some(runtime.primary_model_id.clone()),
            Some(runtime.provider_name.clone()),
        )
    } else {
        (
            primary.and_then(|selection| selection.model_id.clone()),
            primary.and_then(|selection| selection.family_id.clone()),
        )
    };
    let permission_state = session_id
        .map(|session_id| effective_session_permission_state(state, session_id, Some(profile_id)))
        .transpose()?
        .unwrap_or_default();
    let (approval_policy, sandbox_mode, permission_profile, filesystem_scope, network) =
        permission_selection_policy_fields(
            permission_state.selection,
            permission_state.approval_policy,
        );
    let workspace_root = session_id
        .and_then(|session_id| {
            state
                .server_runtime()
                .session_workspaces
                .get(profile_id, session_id)
        })
        .map(|path| path.to_string_lossy().to_string());
    let mut stamp = json!({
        "runtime_mode": runtime_mode_for_state(state),
        "profile_id": profile_id,
        "workspace_root": workspace_root,
        "approval_policy": approval_policy,
        "sandbox_mode": sandbox_mode,
        "permission_profile": permission_profile,
        "filesystem_scope": filesystem_scope,
        "network": network,
        "model": model,
        "provider": provider,
        "tool_policy_id": "profile",
        "mcp_servers": [],
        "memory_scope": "profile-session",
        "qoe_policy": "profile",
        "queue_mode": "adaptive",
    });
    crate::api::coding_tool_contract::apply_coding_runtime_policy_stamp_extensions(
        &mut stamp,
        crate::api::coding_tool_contract::RuntimePolicyStampContext {
            policy: crate::api::coding_tool_contract::ToolPolicyView {
                tool_policy_id: "profile",
                sandbox_mode,
                approval_policy,
            },
            mcp_servers: &[],
        },
    );
    Ok(stamp)
}

pub(super) fn profile_llm_list_result(
    state: &AppState,
    profile_id: &str,
    profile: Option<&crate::profiles::UserProfile>,
) -> Value {
    let primary = profile.and_then(|profile| {
        profile
            .config
            .primary_llm()
            .map(|selection| configured_provider_json(selection, &profile.config.env_vars, true))
    });
    let fallbacks = profile
        .and_then(|profile| profile.config.llm.as_ref().map(|llm| (profile, llm)))
        .map(|(profile, llm)| {
            llm.fallbacks
                .iter()
                .map(|selection| {
                    configured_provider_json(selection, &profile.config.env_vars, false)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({
        "profile_id": profile_id,
        "primary": primary.clone(),
        "fallbacks": fallbacks.clone(),
        "llm": {
            "primary": primary,
            "fallbacks": fallbacks,
        },
        "runtime_policy_stamp": runtime_policy_stamp_for_profile(state, profile_id, None, profile).unwrap_or_default(),
    })
}

pub(super) fn configured_model_status_json(provider: &Value, selected: bool) -> Value {
    json!({
        "model": provider.get("model_id").and_then(Value::as_str).unwrap_or("unknown"),
        "provider": provider.get("family_id").and_then(Value::as_str).unwrap_or("unknown"),
        "title": format!(
            "{} / {}",
            provider.get("family_id").and_then(Value::as_str).unwrap_or("unknown"),
            provider.get("model_id").and_then(Value::as_str).unwrap_or("unknown")
        ),
        "family": provider.get("family_id").cloned(),
        "route": provider.get("route_id").cloned(),
        "selected": selected,
        "available": true,
        "queue_mode": "adaptive",
        "qoe_policy": "profile",
    })
}

pub(super) fn model_list_result(
    state: &AppState,
    session_id: SessionKey,
    profile_id: &str,
    profile: Option<&crate::profiles::UserProfile>,
) -> Value {
    // EVERY configured model rides the list — the primary as `selected`,
    // fallbacks as switchable alternatives (`profile/llm/select` promotes
    // one to primary). A single-primary profile keeps its one-entry shape.
    let listed = profile_llm_list_result(state, profile_id, profile);
    let primary = listed
        .get("primary")
        .cloned()
        .filter(|value| !value.is_null());
    let fallbacks = listed
        .get("fallbacks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut models = primary
        .into_iter()
        .map(|provider| configured_model_status_json(&provider, true))
        .collect::<Vec<_>>();
    models.extend(
        fallbacks
            .iter()
            .map(|provider| configured_model_status_json(provider, false)),
    );
    json!({ "session_id": session_id, "models": models })
}

pub(super) fn raw_catalog_result(
    _state: &AppState,
    _profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    // The onboarding catalog is the compiled-in canonical model_catalog.json
    // (the model-provisioning SSOT) projected through the provider REGISTRY for
    // family key-env metadata. providers.json is retired (now a derived,
    // web-only artifact).
    //
    // The runtime QoS catalogs (per-profile data-dir + `~/.octos` seed) are
    // deliberately NOT unioned here. Configured providers are a *subset* of the
    // catalog, so a live QoS catalog can only ever (a) re-introduce a model that
    // was deliberately curated out — it still lists whatever was once
    // configured — or (b) zero out a researched context window with a QoS entry
    // that never carried one. Neither is desirable: the canonical catalog is the
    // single source of truth for what is provisionable, and new models are added
    // by editing it (and shipping the updated file), which is the whole point of
    // an SSOT. Live QoS still drives *routing* via the adaptive chain; that path
    // is untouched.
    //
    // Families with no registry entry have no key-env/route metadata and can't
    // be onboarded, so they're skipped.
    #[derive(Deserialize)]
    struct Catalog {
        models: Vec<CatalogModel>,
    }
    #[derive(Deserialize)]
    struct CatalogModel {
        #[serde(flatten)]
        entry: octos_llm::ModelCatalogEntry,
        endpoints: Option<Value>,
        supports_vision: Option<bool>,
        supports_tools: Option<bool>,
    }
    let canonical: Catalog = serde_json::from_str(CANONICAL_MODEL_CATALOG)
        .map_err(|error| RpcError::internal_error(format!("canonical model catalog: {error}")))?;

    let mut families = serde_json::Map::new();
    for model in canonical.models {
        let entry = model.entry;
        let Some((family_id, model_id)) = entry.provider.split_once('/') else {
            continue;
        };
        // Canonicalize the family via the registry (handles aliases:
        // google->gemini, qwen->dashscope, glm->zhipu). A family with no
        // registry entry has no key-env/route and can't be onboarded.
        let Some(reg) = octos_llm::registry::lookup(family_id) else {
            continue;
        };
        let family = families.entry(reg.name.to_owned()).or_insert_with(|| {
            let mut family = json!({
                "env": reg.api_key_env.unwrap_or(""),
                "models": []
            });
            if let Some(url) = reg.default_base_url {
                family["default_base_url"] = json!(url);
            }
            family
        });
        let Some(models) = family.get_mut("models").and_then(Value::as_array_mut) else {
            continue;
        };
        let known = models
            .iter()
            .any(|model| model.get("id").and_then(Value::as_str) == Some(model_id));
        if !known {
            let mut model_json = json!({
                "id": model_id,
                "input": entry.cost_in,
                "output": entry.cost_out,
                "max_output": entry.max_output,
                "context_window": entry.context_window,
            });
            if let Some(endpoints) = model.endpoints {
                model_json["endpoints"] = endpoints;
            }
            if let Some(vision) = model.supports_vision {
                model_json["supports_vision"] = json!(vision);
            }
            if let Some(tools) = model.supports_tools {
                model_json["supports_tools"] = json!(tools);
            }
            models.push(model_json);
        }
    }
    Ok(json!({ "families": Value::Object(families) }))
}

/// Cumulative token usage for one session, for the `usage` field of
/// `session/status/read`.
///
/// This used to be a hardcoded `{}`, so every field of octoscode's
/// `SessionUsageStatus` decoded to `None` on every read — the whole usage
/// readout was dead, and `cached_input_tokens` in particular meant operators
/// had no way to tell whether prompt caching (the largest cost lever, on by
/// default) was working at all.
///
/// Sourced from the persistent usage ledger so the figures survive runtime
/// rebuilds and restarts, matching the REST endpoints in `api::usage`. Reads
/// are best-effort: a missing or unreadable ledger yields `{}` exactly as
/// before rather than failing the whole status read, which also keeps
/// deployments with no ledger configured working unchanged.
///
/// `session/status/read` is event-driven and deduped client-side
/// (`enqueue_session_status_probe`), not interval-polled, so opening the
/// ledger here costs roughly what the existing `/api/usage` handlers already
/// pay per request.
pub(super) async fn session_usage_status(
    state: &Arc<AppState>,
    profile_id: &str,
    session_id: &str,
) -> Value {
    let Some(store) = state.profile_store.as_ref() else {
        return json!({});
    };
    let Ok(Some(profile)) = store.get(profile_id) else {
        return json!({});
    };
    let data_dir = store.resolve_data_dir(&profile);
    let ledger = match PersistentUsageLedger::open(&data_dir).await {
        Ok(ledger) => ledger,
        Err(error) => {
            debug!(
                data_dir = %data_dir.display(),
                error = %error,
                "usage ledger unavailable for session status; reporting empty usage"
            );
            return json!({});
        }
    };
    let totals = match ledger.session_totals(session_id).await {
        Ok(totals) => totals,
        Err(error) => {
            debug!(
                session = %session_id,
                error = %error,
                "failed to read session usage totals; reporting empty usage"
            );
            return json!({});
        }
    };
    usage_status_json(&totals)
}

/// Shape [`UsageTotals`] into the `usage` object octoscode's
/// `SessionUsageStatus` decodes. Split out from [`session_usage_status`] so
/// the field mapping is testable without standing up an `AppState`.
pub(super) fn usage_status_json(totals: &UsageTotals) -> Value {
    // A session with no recorded runs reports `{}` rather than a row of
    // zeroes: octoscode renders each field only when present, and zeroes
    // would claim "0 tokens used" for a session whose usage simply has not
    // been written yet.
    if totals.run_count == 0 {
        return json!({});
    }
    let mut usage = json!({
        "input_tokens": totals.input_tokens,
        "output_tokens": totals.output_tokens,
        "cached_input_tokens": totals.cache_read_tokens,
        // The cache-WRITE (1.25x-premium) side of the same ledger dimension,
        // emitted explicitly like the read side so a cold session's `0` is
        // distinguishable from an unimplemented field.
        "cache_write_input_tokens": totals.cache_write_tokens,
    });
    // Only emit a cost when the ledger actually priced something. A session
    // whose model has no catalog pricing accumulates tokens but no spend, and
    // reporting a confident `$0.0000` there is worse than reporting nothing.
    if totals.estimated_cost_usd > 0.0 {
        usage["estimated_cost_micros_usd"] =
            json!((totals.estimated_cost_usd * 1_000_000.0).round() as u64);
    }
    usage
}

pub(super) async fn raw_session_status_result(
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    features: ConnectionUiFeatures,
    authenticated_profile_id: Option<&str>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileParams = parse_raw_params(request)?;
    let Some(session_id) = params.session_id.clone() else {
        return Err(RpcError::invalid_params("session_id is required"));
    };
    let authorization = Box::pin(authorize_existing_session_scope(
        state,
        &session_id,
        params.profile_id.as_deref(),
        authenticated_profile_id,
        connection_profile_id,
        false,
    ))
    .await?;
    let profile_id = authorization
        .profile_id
        .clone()
        .unwrap_or_else(|| MAIN_PROFILE_ID.to_string());
    ensure_session_permission_loaded_with_fallback(
        state,
        &session_id,
        authorization.profile_id.as_deref(),
        Some(authorization._sessions_guard.data_dir()),
    )
    .await?;
    // Status performs further reads through the same manager; do not hold the
    // non-reentrant guard across those calls. SET/LIST retain it to linearize
    // the existence check with their permission-state operation.
    drop(authorization);
    let profile = state
        .profile_store
        .as_ref()
        .and_then(|store| store.get(&profile_id).ok().flatten());
    if profile.is_none() && !profile_is_known(state, &profile_id) {
        return Err(profile_unresolved_error(&profile_id));
    }
    // Existence and tombstone were already checked by the authorization guard.
    let mut policy =
        runtime_policy_stamp_for_profile(state, &profile_id, Some(&session_id), profile.as_ref())?;
    add_autonomy_policy_stamp(&mut policy, features);
    let (context, context_state) = if features.context_lifecycle_available() {
        appui_context_status_snapshot_for_state(
            state,
            connection_profile_id,
            Some(&profile_id),
            &session_id,
        )
        .await
    } else {
        (None, None)
    };
    let (context, context_state) = context_snapshot_for_features(context, context_state, features);
    // Emit the `model` object only when the policy actually resolved a
    // model AND provider. Clients (octoscode) decode it into a struct whose
    // `model`/`provider` are non-optional strings, so
    // `{"model": null, "provider": null, "selected": true}` fails the whole
    // session/status/read decode and the composer footer degrades to a
    // placeholder. A missing key is handled fine by their
    // `Option<ModelStatus>` + `#[serde(default)]` — including in shipped
    // octoscode 0.1.5 binaries.
    let resolved_model = policy.get("model").filter(|value| !value.is_null());
    let resolved_provider = policy.get("provider").filter(|value| !value.is_null());
    let model = match (resolved_model, resolved_provider) {
        (Some(model), Some(provider)) => Some(json!({
            "model": model,
            "provider": provider,
            "selected": true
        })),
        _ => None,
    };
    let mut result = json!({
        "session_id": session_id,
        "profile_id": profile_id,
        "runtime_policy_stamp": policy,
        "context": context,
        "context_state": context_state,
        "permission_profile": policy.get("permission_profile").cloned().unwrap_or(Value::Null),
        "sandbox": policy.get("sandbox_mode").cloned().unwrap_or(Value::Null),
        "health": { "status": "ok" },
        "mcp_summary": { "connected": 0, "connecting": 0, "failed": 0, "disabled": 0 },
        "tool_summary": { "visible": 0, "enabled": 0, "denied": 0, "policy_id": "profile" },
        // The ledger keys sessions by the `SessionKey`'s string form (see
        // `SessionActor::record_usage_event`); match it exactly or every
        // lookup silently returns zero totals.
        "usage": session_usage_status(state, &profile_id, &session_id.to_string()).await,
        "cursor": { "healthy": true, "replay_supported": true },
        "capabilities": features.advertised_capabilities(state),
    });
    if let Some(model) = model {
        result["model"] = model;
    }
    Ok(result)
}

pub(super) fn add_autonomy_policy_stamp(policy: &mut Value, features: ConnectionUiFeatures) {
    if !features.coding_autonomy_available() {
        return;
    }
    let Value::Object(object) = policy else {
        return;
    };
    object.insert(
        "autonomy_contract_id".into(),
        Value::String("coding-autonomy-v1".into()),
    );
    object.insert(
        "agent_control".into(),
        Value::String(
            if features.agent_control_available() {
                "available"
            } else {
                "unavailable"
            }
            .into(),
        ),
    );
    object.insert(
        "goal_runtime".into(),
        Value::String(
            if features.goal_runtime_available() {
                "available"
            } else {
                "unavailable"
            }
            .into(),
        ),
    );
    object.insert(
        "loop_runtime".into(),
        Value::String(
            if features.loop_runtime_available() {
                "available"
            } else {
                "unavailable"
            }
            .into(),
        ),
    );
    // Report the REAL budget policy from the single source of truth in
    // `agent_orchestrator` — hardcoded literals here drifted from the
    // constants the backend actually enforces.
    object.insert(
        "goal_default_token_budget".into(),
        json!(crate::autonomy::agent_orchestrator::GOAL_DEFAULT_TOKEN_BUDGET),
    );
    object.insert(
        "goal_max_token_budget".into(),
        json!(crate::autonomy::agent_orchestrator::GOAL_MAX_TOKEN_BUDGET),
    );
    object.insert("continuation_min_delay_seconds".into(), json!(30));
    object.insert("continuation_max_per_hour".into(), json!(20));
    object.insert("loop_min_interval_seconds".into(), json!(60));
    object.insert("loop_max_interval_seconds".into(), json!(86_400));
    object.insert("loop_max_age_days".into(), json!(7));
    object.insert("loop_allow_slash_commands".into(), json!(true));
    object.insert("idle_only_scheduling".into(), json!(true));
    object.insert("max_objective_bytes".into(), json!(8_192));
    object.insert("max_loop_prompt_bytes".into(), json!(8_192));
    object.insert("max_loops_per_session".into(), json!(16));
    object.insert("max_agent_tree_depth".into(), json!(4));
    object.insert("max_agents_per_session".into(), json!(32));
}

pub(super) fn raw_profile_skill_profile_id(
    profile_id: Option<String>,
    connection_profile_id: Option<&str>,
) -> Result<String, RpcError> {
    let requested = nonempty(profile_id);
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
    Ok(requested.unwrap_or_else(|| MAIN_PROFILE_ID.to_owned()))
}

pub(super) fn raw_profile_skills_dir(
    state: &AppState,
    profile_id: &str,
) -> Result<std::path::PathBuf, RpcError> {
    let store = profile_store(state)?;
    crate::skills_scope::resolve_account_skills_dir(store.as_ref(), profile_id).map_err(|err| {
        RpcError::invalid_params(format!("profile skills unavailable: {err}")).with_data(json!({
            "kind": "profile_skills_unavailable",
            "profile_id": profile_id,
        }))
    })
}

pub(super) async fn raw_profile_skills_list(
    state: &AppState,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: RawProfileSkillsListParams = parse_raw_params(request)?;
    let profile_id = raw_profile_skill_profile_id(params.profile_id, connection_profile_id)?;
    // Publish, runtime rebuild and rollback share this per-account guard.
    let _guard = state.profile_skill_mutation_locks.lock(&profile_id).await;
    let skills_dir = raw_profile_skills_dir(state, &profile_id)?;
    let skills = octos_services::skills_manager::list_skills(&skills_dir)
        .map_err(|err| RpcError::internal_error(format!("failed to list skills: {err}")))?;
    installed_skills::list_result(&request.id, &profile_id, skills)
}

#[derive(Debug, Clone)]
pub(super) struct SkillActionRecord {
    pub(super) skill_id: String,
    pub(super) action: octos_agent::plugins::SkillActionDef,
    pub(super) available: bool,
    pub(super) unavailable_reason: Option<String>,
}

pub(super) fn action_matches_filters(
    action: &octos_agent::plugins::SkillActionDef,
    surface: Option<&str>,
    required_tags: &[String],
) -> bool {
    if let Some(surface) = surface.map(str::trim).filter(|surface| !surface.is_empty()) {
        if !action.surfaces.is_empty()
            && !action.surfaces.iter().any(|candidate| candidate == surface)
        {
            return false;
        }
    }
    required_tags
        .iter()
        .all(|tag| action.tags.iter().any(|candidate| candidate == tag))
}

pub(super) fn trusted_skill_action_records(
    loaded_actions: &[octos_agent::plugins::LoadedSkillAction],
    registry: &octos_agent::ToolRegistry,
    surface: Option<&str>,
    required_tags: &[String],
) -> Vec<SkillActionRecord> {
    loaded_actions
        .iter()
        .filter(|loaded| action_matches_filters(&loaded.definition, surface, required_tags))
        .filter(|loaded| loaded.is_bound_to_registry(registry))
        .map(|loaded| SkillActionRecord {
            skill_id: loaded.plugin_name.clone(),
            action: loaded.definition.clone(),
            available: true,
            unavailable_reason: None,
        })
        .collect()
}

pub(super) fn skill_action_record_is_trusted(
    record: &SkillActionRecord,
    registry: &octos_agent::ToolRegistry,
) -> bool {
    let Some(tool_name) = record.action.binding.tool_name() else {
        return false;
    };
    registry
        .get(tool_name)
        .and_then(|tool| {
            tool.as_any()
                .downcast_ref::<octos_agent::plugins::PluginTool>()
        })
        .is_some_and(|tool| tool.plugin_name() == record.skill_id)
}

pub(super) fn resolve_skill_action_record<'a>(
    records: &'a [SkillActionRecord],
    requested_id: &str,
) -> Option<&'a SkillActionRecord> {
    if requested_id.contains('/') {
        return records
            .iter()
            .find(|record| format!("{}/{}", record.skill_id, record.action.id) == requested_id);
    }

    let mut matches = records
        .iter()
        .filter(|record| record.action.id == requested_id);
    let matched = matches.next()?;
    matches.next().is_none().then_some(matched)
}

pub(super) fn skill_action_record_to_value(record: SkillActionRecord) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("id".into(), Value::String(record.action.id));
    object.insert("skill_id".into(), Value::String(record.skill_id));
    object.insert("label".into(), Value::String(record.action.label));
    if let Some(description) = record.action.description {
        object.insert("description".into(), Value::String(description));
    }
    object.insert("tags".into(), json!(record.action.tags));
    object.insert("surfaces".into(), json!(record.action.surfaces));
    object.insert("input_schema".into(), record.action.input_schema);
    object.insert("execution".into(), json!(record.action.execution));
    if !record.action.ui_schema.is_null() {
        object.insert("ui_schema".into(), record.action.ui_schema);
    }
    object.insert("available".into(), Value::Bool(record.available));
    if let Some(reason) = record.unavailable_reason {
        object.insert("unavailable_reason".into(), Value::String(reason));
    }
    Value::Object(object)
}

pub(super) fn action_arguments_object(
    arguments: Value,
) -> Result<serde_json::Map<String, Value>, RpcError> {
    match arguments {
        Value::Null => Ok(serde_json::Map::new()),
        Value::Object(map) => Ok(map),
        _ => Err(RpcError::invalid_params(
            "skill action arguments must be a JSON object",
        )),
    }
}

pub(super) fn action_schema_error(path: &str, message: impl Into<String>) -> RpcError {
    RpcError::invalid_params(format!(
        "skill action arguments do not match input_schema at {path}: {}",
        message.into()
    ))
}

pub(super) fn action_value_matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "integer" => value
            .as_number()
            .is_some_and(|number| number.is_i64() || number.is_u64()),
        _ => false,
    }
}

pub(super) fn validate_action_value(
    schema: &Value,
    value: &Value,
    path: &str,
) -> Result<(), RpcError> {
    let object = schema
        .as_object()
        .ok_or_else(|| action_schema_error(path, "schema must be an object"))?;

    if let Some(expected) = object.get("const") {
        if value != expected {
            return Err(action_schema_error(path, "value does not match const"));
        }
    }
    if let Some(allowed) = object.get("enum").and_then(Value::as_array) {
        if !allowed.iter().any(|candidate| candidate == value) {
            return Err(action_schema_error(path, "value is not in enum"));
        }
    }

    if let Some(types) = object.get("type") {
        let matches = match types {
            Value::String(expected) => action_value_matches_type(value, expected),
            Value::Array(expected) => expected
                .iter()
                .filter_map(Value::as_str)
                .any(|expected| action_value_matches_type(value, expected)),
            _ => false,
        };
        if !matches {
            return Err(action_schema_error(path, "value has the wrong JSON type"));
        }
    }

    if let Some(all_of) = object.get("allOf").and_then(Value::as_array) {
        for child in all_of {
            validate_action_value(child, value, path)?;
        }
    }
    if let Some(any_of) = object.get("anyOf").and_then(Value::as_array) {
        if !any_of
            .iter()
            .any(|child| validate_action_value(child, value, path).is_ok())
        {
            return Err(action_schema_error(path, "value does not match anyOf"));
        }
    }
    if let Some(one_of) = object.get("oneOf").and_then(Value::as_array) {
        let matches = one_of
            .iter()
            .filter(|child| validate_action_value(child, value, path).is_ok())
            .count();
        if matches != 1 {
            return Err(action_schema_error(
                path,
                "value must match exactly one oneOf schema",
            ));
        }
    }
    if let Some(not) = object.get("not") {
        if validate_action_value(not, value, path).is_ok() {
            return Err(action_schema_error(path, "value matches forbidden schema"));
        }
    }

    if let Some(map) = value.as_object() {
        if let Some(min) = object.get("minProperties").and_then(Value::as_u64) {
            if map.len() < min as usize {
                return Err(action_schema_error(path, "object has too few properties"));
            }
        }
        if let Some(max) = object.get("maxProperties").and_then(Value::as_u64) {
            if map.len() > max as usize {
                return Err(action_schema_error(path, "object has too many properties"));
            }
        }
        if let Some(required) = object.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(key) {
                    return Err(action_schema_error(
                        path,
                        format!("required property `{key}` is missing"),
                    ));
                }
            }
        }

        let properties = object.get("properties").and_then(Value::as_object);
        if let Some(properties) = properties {
            for (key, child_value) in map {
                let child_path = format!("{path}.{key}");
                if let Some(child_schema) = properties.get(key) {
                    validate_action_value(child_schema, child_value, &child_path)?;
                    continue;
                }
                match object.get("additionalProperties") {
                    Some(Value::Bool(true)) => {}
                    Some(Value::Object(child_schema)) => {
                        validate_action_value(
                            &Value::Object(child_schema.clone()),
                            child_value,
                            &child_path,
                        )?;
                    }
                    _ => {
                        return Err(action_schema_error(
                            path,
                            format!("property `{key}` is not declared"),
                        ));
                    }
                }
            }
        }
    }

    if let Some(array) = value.as_array() {
        if let Some(min) = object.get("minItems").and_then(Value::as_u64) {
            if array.len() < min as usize {
                return Err(action_schema_error(path, "array has too few items"));
            }
        }
        if let Some(max) = object.get("maxItems").and_then(Value::as_u64) {
            if array.len() > max as usize {
                return Err(action_schema_error(path, "array has too many items"));
            }
        }
        if object
            .get("uniqueItems")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            for (index, item) in array.iter().enumerate() {
                if array[..index].contains(item) {
                    return Err(action_schema_error(path, "array items must be unique"));
                }
            }
        }
        if let Some(item_schema) = object.get("items").filter(|items| items.is_object()) {
            for (index, item) in array.iter().enumerate() {
                validate_action_value(item_schema, item, &format!("{path}[{index}]"))?;
            }
        }
    }

    if let Some(string) = value.as_str() {
        let length = string.chars().count();
        if let Some(min) = object.get("minLength").and_then(Value::as_u64) {
            if length < min as usize {
                return Err(action_schema_error(path, "string is too short"));
            }
        }
        if let Some(max) = object.get("maxLength").and_then(Value::as_u64) {
            if length > max as usize {
                return Err(action_schema_error(path, "string is too long"));
            }
        }
        if let Some(pattern) = object.get("pattern").and_then(Value::as_str) {
            let pattern = regex::Regex::new(pattern)
                .map_err(|_| action_schema_error(path, "schema contains an invalid pattern"))?;
            if !pattern.is_match(string) {
                return Err(action_schema_error(path, "string does not match pattern"));
            }
        }
    }

    if let Some(number) = value.as_f64() {
        if let Some(minimum) = object.get("minimum").and_then(Value::as_f64) {
            if number < minimum {
                return Err(action_schema_error(path, "number is below minimum"));
            }
        }
        if let Some(maximum) = object.get("maximum").and_then(Value::as_f64) {
            if number > maximum {
                return Err(action_schema_error(path, "number is above maximum"));
            }
        }
        if let Some(minimum) = object.get("exclusiveMinimum").and_then(Value::as_f64) {
            if number <= minimum {
                return Err(action_schema_error(
                    path,
                    "number is below exclusiveMinimum",
                ));
            }
        }
        if let Some(maximum) = object.get("exclusiveMaximum").and_then(Value::as_f64) {
            if number >= maximum {
                return Err(action_schema_error(
                    path,
                    "number is above exclusiveMaximum",
                ));
            }
        }
    }

    Ok(())
}

pub(super) fn validate_action_arguments(schema: &Value, arguments: &Value) -> Result<(), RpcError> {
    validate_action_value(schema, arguments, "arguments")
}

pub(super) fn string_array_argument(value: Value, field: &str) -> Result<Vec<String>, RpcError> {
    let array = value.as_array().ok_or_else(|| {
        RpcError::invalid_params(format!("skill action field `{field}` must be an array"))
    })?;
    let mut strings = Vec::with_capacity(array.len());
    for item in array {
        let Some(path) = item.as_str().map(str::trim).filter(|path| !path.is_empty()) else {
            return Err(RpcError::invalid_params(format!(
                "skill action field `{field}` must contain only non-empty strings"
            )));
        };
        strings.push(path.to_owned());
    }
    if strings.is_empty() {
        return Err(RpcError::invalid_params(format!(
            "skill action field `{field}` must not be empty"
        )));
    }
    Ok(strings)
}

#[derive(Debug, Clone)]
pub(super) struct PreparedSkillActionCall {
    pub(super) input_path: Option<String>,
    pub(super) filename: Option<String>,
    pub(super) materialized_path: Option<String>,
    pub(super) args: Value,
}

#[derive(Debug, Clone)]
pub(super) struct PreparedSkillActionInvocation {
    pub(super) tool: String,
    pub(super) materialized_paths: Vec<String>,
    pub(super) calls: Vec<PreparedSkillActionCall>,
}

pub(super) struct QueuedSkillActionJob {
    pub(super) tool: String,
    pub(super) args: Value,
    pub(super) workspace_root: PathBuf,
    pub(super) execution_context: SkillActionExecutionContext,
    pub(super) task_id: String,
    pub(super) _terminal_guard: octos_agent::TaskTerminalGuard,
}

#[derive(Clone)]
pub(super) struct SkillActionExecutionContext {
    pub(super) tool_context: octos_agent::tools::ToolContext,
    pub(super) approval_requester: Option<Arc<dyn octos_agent::ToolApprovalRequester>>,
}

impl SkillActionExecutionContext {}

#[derive(Clone)]
pub(super) struct SkillActionInvokeUiContext {
    pub(super) ws: WsConnection,
    pub(super) contracts: Arc<UiProtocolContractStores>,
    pub(super) features: ConnectionUiFeatures,
}

pub(super) fn filename_from_action_path(path: &str) -> Option<String> {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

pub(super) fn materialize_action_file_path(
    workspace_root: &Path,
    tenant_id: Option<&str>,
    raw_path: &str,
    materialization: octos_agent::plugins::SkillActionFileMaterialization,
) -> Result<Vec<String>, RpcError> {
    match materialization {
        octos_agent::plugins::SkillActionFileMaterialization::Raw => Ok(vec![raw_path.to_string()]),
        octos_agent::plugins::SkillActionFileMaterialization::WorkspaceRelative => {
            use octos_bus::file_handle::ToolPathScope;

            let resolved =
                octos_bus::file_handle::resolve_tool_path(workspace_root, None, raw_path).map_err(
                    |error| {
                        RpcError::invalid_params(format!(
                            "skill action input path `{raw_path}` is invalid: {error}"
                        ))
                    },
                )?;
            match resolved.scope {
                ToolPathScope::UploadTmpdir => {
                    let paths = octos_bus::file_handle::materialize_uploads_as_workspace_relative(
                        workspace_root,
                        tenant_id,
                        &[raw_path.to_string()],
                    );
                    if paths.len() != 1 || paths[0] == raw_path {
                        return Err(RpcError::invalid_params(format!(
                            "skill action input path `{raw_path}` could not be materialized for this session"
                        )));
                    }
                    Ok(paths)
                }
                ToolPathScope::Workspace => {
                    let canonical_root =
                        std::fs::canonicalize(workspace_root).map_err(|error| {
                            RpcError::internal_error(format!(
                                "failed to resolve action workspace {}: {error}",
                                workspace_root.display()
                            ))
                        })?;
                    let canonical_path = std::fs::canonicalize(&resolved.absolute).map_err(|_| {
                        RpcError::invalid_params(format!(
                            "skill action input path `{raw_path}` does not identify an existing workspace file"
                        ))
                    })?;
                    let relative = canonical_path.strip_prefix(&canonical_root).map_err(|_| {
                        RpcError::invalid_params(format!(
                            "skill action input path `{raw_path}` escapes the session workspace"
                        ))
                    })?;
                    if !canonical_path.is_file() {
                        return Err(RpcError::invalid_params(format!(
                            "skill action input path `{raw_path}` is not a file"
                        )));
                    }
                    Ok(vec![relative.to_string_lossy().into_owned()])
                }
                ToolPathScope::Profile => Err(RpcError::invalid_params(
                    "profile-scoped files cannot be used as workspace-relative action inputs",
                )),
            }
        }
        octos_agent::plugins::SkillActionFileMaterialization::TurnMedia => {
            Ok(octos_bus::file_handle::materialize_turn_uploads(
                workspace_root,
                tenant_id,
                &[raw_path.to_string()],
            ))
        }
    }
}

pub(super) fn prepare_skill_action_tool_invocation(
    action: &octos_agent::plugins::SkillActionDef,
    registry: &octos_agent::ToolRegistry,
    workspace_root: &Path,
    tenant_id: Option<&str>,
    arguments: Value,
) -> Result<PreparedSkillActionInvocation, RpcError> {
    let (tool, input_mode, file_argument, file_materialization) = match &action.binding {
        octos_agent::plugins::SkillActionBinding::Tool {
            tool,
            input_mode,
            file_argument,
            file_materialization,
        } => (
            tool.as_str(),
            *input_mode,
            file_argument.as_deref(),
            *file_materialization,
        ),
    };
    if registry.get(tool).is_none() {
        return Err(RpcError::invalid_params(format!(
            "skill action '{}' is bound to unavailable tool '{}'",
            action.id, tool
        )));
    }

    std::fs::create_dir_all(workspace_root).map_err(|error| {
        RpcError::internal_error(format!(
            "failed to create action workspace {}: {error}",
            workspace_root.display()
        ))
    })?;

    let mut args = action_arguments_object(arguments)?;
    validate_action_arguments(&action.input_schema, &Value::Object(args.clone()))?;
    match input_mode {
        octos_agent::plugins::SkillActionInputMode::Single => Ok(PreparedSkillActionInvocation {
            tool: tool.to_string(),
            materialized_paths: Vec::new(),
            calls: vec![PreparedSkillActionCall {
                input_path: None,
                filename: None,
                materialized_path: None,
                args: Value::Object(args),
            }],
        }),
        octos_agent::plugins::SkillActionInputMode::FileEach => {
            let paths = args.remove("paths").ok_or_else(|| {
                RpcError::invalid_params("file_each skill action requires arguments.paths")
            })?;
            let raw_paths = string_array_argument(paths, "paths")?;
            if raw_paths.len() > MAX_SKILL_ACTION_BATCH_FILES {
                return Err(RpcError::invalid_params(format!(
                    "file_each skill action accepts at most {MAX_SKILL_ACTION_BATCH_FILES} files per batch"
                )));
            }
            let file_argument = file_argument.unwrap_or("path");
            if args.contains_key(file_argument) {
                return Err(RpcError::invalid_params(format!(
                    "skill action field `{file_argument}` is host-owned and cannot be supplied by the caller"
                )));
            }
            let mut materialized_paths = Vec::new();
            let mut calls = Vec::new();
            for raw_path in raw_paths {
                let prepared_paths = materialize_action_file_path(
                    workspace_root,
                    tenant_id,
                    &raw_path,
                    file_materialization,
                )?;
                for materialized_path in prepared_paths {
                    let mut call_args = args.clone();
                    call_args.insert(
                        file_argument.to_string(),
                        Value::String(materialized_path.clone()),
                    );
                    let filename = filename_from_action_path(&materialized_path)
                        .or_else(|| filename_from_action_path(&raw_path));
                    materialized_paths.push(materialized_path.clone());
                    calls.push(PreparedSkillActionCall {
                        input_path: Some(raw_path.clone()),
                        filename,
                        materialized_path: Some(materialized_path),
                        args: Value::Object(call_args),
                    });
                }
            }
            if calls.is_empty() {
                return Err(RpcError::invalid_params(
                    "no action input files could be materialized for this session",
                ));
            }
            Ok(PreparedSkillActionInvocation {
                tool: tool.to_string(),
                materialized_paths,
                calls,
            })
        }
    }
}

pub(super) fn artifact_media_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("md" | "markdown") => "text/markdown",
        Some("txt") => "text/plain",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("m4a") => "audio/mp4",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

pub(super) fn action_artifact_value(workspace_root: &Path, path: &Path) -> Option<Value> {
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    };
    let canonical_root = std::fs::canonicalize(workspace_root).ok()?;
    let canonical_path = std::fs::canonicalize(candidate).ok()?;
    if !canonical_path.is_file() || !canonical_path.starts_with(&canonical_root) {
        return None;
    }
    let handle =
        octos_bus::file_handle::encode_workspace_file_handle(&canonical_root, &canonical_path)?;
    let display_name = canonical_path.file_name()?.to_str()?;
    let size = std::fs::metadata(&canonical_path).ok()?.len();
    Some(json!({
        "handle": handle,
        "display_name": display_name,
        "media_type": artifact_media_type(&canonical_path),
        "size": size,
    }))
}

pub(super) fn tool_result_to_action_value(
    mut result: octos_agent::ToolResult,
    workspace_root: &Path,
) -> Value {
    // Skill actions bypass the agent executor's metadata projection. Apply the
    // same exclusion before the result reaches the client or background job store.
    if let Some(Value::Object(metadata)) = &mut result.structured_metadata {
        metadata.remove("file_created");
        metadata.remove("previous_content");
        if metadata.is_empty() {
            result.structured_metadata = None;
        }
    }
    let file_modified = result
        .file_modified
        .as_deref()
        .and_then(|path| action_artifact_value(workspace_root, path))
        .and_then(|artifact| artifact.get("handle").cloned());
    let mut seen = HashSet::new();
    let artifacts = result
        .files_to_send
        .iter()
        .filter_map(|path| action_artifact_value(workspace_root, path))
        .filter(|artifact| {
            artifact
                .get("handle")
                .and_then(Value::as_str)
                .is_some_and(|handle| seen.insert(handle.to_owned()))
        })
        .collect::<Vec<_>>();
    json!({
        "success": result.success,
        "output": result.output,
        "file_modified": file_modified,
        "artifacts": artifacts,
        "structured_metadata": result.structured_metadata,
    })
}

pub(super) async fn execute_skill_action_tool_call(
    action_id: &str,
    tool: &str,
    registry: &octos_agent::ToolRegistry,
    args: &Value,
    execution_context: &SkillActionExecutionContext,
) -> Result<octos_agent::ToolResult, RpcError> {
    let tool_context = execution_context.tool_context.clone();
    let execute = octos_agent::tools::TOOL_CTX.scope(tool_context.clone(), async {
        registry
            .execute_with_context(&tool_context, tool, args)
            .await
    });
    let result = match &execution_context.approval_requester {
        Some(requester) => {
            octos_agent::tools::TOOL_APPROVAL_CTX
                .scope(requester.clone(), execute)
                .await
        }
        None => execute.await,
    };
    result.map_err(|error| {
        RpcError::internal_error(format!(
            "skill action '{action_id}' failed to invoke tool '{tool}': {error}"
        ))
    })
}

pub(super) async fn invoke_skill_action_tool_binding(
    action: &octos_agent::plugins::SkillActionDef,
    registry: &octos_agent::ToolRegistry,
    workspace_root: &Path,
    tenant_id: Option<&str>,
    arguments: Value,
    execution_context: &SkillActionExecutionContext,
) -> Result<Value, RpcError> {
    let prepared = prepare_skill_action_tool_invocation(
        action,
        registry,
        workspace_root,
        tenant_id,
        arguments,
    )?;
    let mut ok = true;
    let mut results = Vec::with_capacity(prepared.calls.len());
    for call in &prepared.calls {
        let result = execute_skill_action_tool_call(
            &action.id,
            &prepared.tool,
            registry,
            &call.args,
            execution_context,
        )
        .await?;
        ok &= result.success;
        results.push(tool_result_to_action_value(result, workspace_root));
        if !ok {
            break;
        }
    }
    let mut response = serde_json::Map::new();
    response.insert("action_id".into(), Value::String(action.id.clone()));
    response.insert("ok".into(), Value::Bool(ok));
    if !prepared.materialized_paths.is_empty() {
        response.insert(
            "materialized_paths".into(),
            json!(prepared.materialized_paths),
        );
    }
    response.insert("results".into(), Value::Array(results));
    Ok(Value::Object(response))
}

/// #2055 review round 2 (coverage holes c + d) — wire the goal-task-row
/// observer pair onto a CACHED session supervisor (`session_runtime.tools`),
/// which outlives goals coming and going, so the goal binding resolves at
/// CALLBACK time via `active_goal_id` — the gateway idiom, not the per-turn
/// dispatch snapshot. Installed idempotently at each point of use, the same
/// pattern as [`install_skill_action_job_projection_listener`] below (the
/// SessionRuntime constructor is deliberately left out of the loop: the
/// session-cache layer has no autonomy coupling today, and point-of-use
/// wiring keeps it that way). Snapshots taken from this registry
/// (`snapshot_excluding` — e.g. the native-review specialist swarm) inherit
/// the pair onto their fresh supervisors.
pub(super) fn wire_goal_task_row_observers_for_cached_supervisor(
    supervisor: &Arc<octos_agent::TaskSupervisor>,
    session_id: &SessionKey,
    profile_id: &str,
    profile_data_dir: &std::path::Path,
) {
    // Round 3 — thin adapter over the SHARED installer so this site cannot
    // drift from the per-turn / gateway wiring or from the effect tests.
    // #8 — the COMPOSED variant: a cached WS supervisor can restore
    // `peer_handoff` rows, so its restore must also adopt parked orphans whose
    // `result.md` already sits on the blackboard (one shared `on_restore`
    // callback; goal resolvers unchanged).
    crate::autonomy::agent_orchestrator::install_peer_restore_observers_resolving_at_callback(
        supervisor,
        session_id,
        profile_id,
        profile_data_dir,
    );
}

pub(super) fn install_skill_action_job_projection_listener(
    supervisor: &octos_agent::TaskSupervisor,
    profile_id: &str,
    session_id: &SessionKey,
    ledger: &Arc<UiProtocolLedger>,
) {
    let listener_key = format!("skill-action-job:{profile_id}:{session_id}");
    let ledger = Arc::clone(ledger);
    let expected_profile = profile_id.to_owned();
    let expected_session = session_id.clone();
    supervisor.set_on_change_listener(listener_key, move |task| {
        let Some(job) = project_skill_action_job(task) else {
            return;
        };
        if job.profile_id != expected_profile || job.session_id != expected_session {
            return;
        }
        let Ok(job_value) = serde_json::to_value(&job) else {
            return;
        };
        if let Err(error) = ledger.try_append_notification(UiNotification::SkillActionJobUpdated(
            SkillActionJobUpdatedEvent {
                profile_id: job.profile_id,
                session_id: job.session_id,
                job: job_value,
            },
        )) {
            warn_ledger_failure("skill-action job update", &error);
        }
    });
}

// This adapter boundary keeps every trust and lifecycle scope explicit: the
// manifest action, resolved tool registry, workspace/tenant scope, profile and
// session identity, caller arguments, and execution context must not be
// inferred from ambient state.
#[allow(clippy::too_many_arguments)]
pub(super) fn enqueue_background_skill_action_jobs(
    action: &octos_agent::plugins::SkillActionDef,
    skill_id: &str,
    registry: &octos_agent::ToolRegistry,
    workspace_root: &Path,
    tenant_id: Option<&str>,
    profile_id: &str,
    session_id: &SessionKey,
    arguments: Value,
    execution_context: &SkillActionExecutionContext,
) -> Result<(Value, Vec<QueuedSkillActionJob>), RpcError> {
    let prepared = prepare_skill_action_tool_invocation(
        action,
        registry,
        workspace_root,
        tenant_id,
        arguments,
    )?;
    let batch_id = format!("skillbatch_{}", uuid::Uuid::now_v7().simple());
    let mut queued_jobs: Vec<QueuedSkillActionJob> = Vec::with_capacity(prepared.calls.len());
    let mut job_values = Vec::with_capacity(prepared.calls.len());
    for call in prepared.calls {
        let supervisor = registry.supervisor();
        let tool_call_id = format!("skill-action:{batch_id}:{}", queued_jobs.len());
        let task_id = match supervisor.try_register_with_input(
            &prepared.tool,
            &tool_call_id,
            Some(&session_id.0),
            Some(call.args.clone()),
        ) {
            Ok(task_id) => task_id,
            Err(error) => {
                for queued in &queued_jobs {
                    supervisor.mark_failed(
                        &queued.task_id,
                        format!("skill action batch enqueue aborted: {error}"),
                    );
                }
                return Err(RpcError::internal_error(format!(
                    "failed to register skill action task: {error}"
                )));
            }
        };
        supervisor.set_projection_metadata(
            &task_id,
            SkillActionProjectionMetadata::new(
                batch_id.clone(),
                profile_id.to_owned(),
                session_id.clone(),
                action.id.clone(),
                skill_id.to_owned(),
                call.input_path,
                call.filename,
                call.materialized_path,
            )
            .into_value(),
        );
        let task = supervisor
            .get_task(&task_id)
            .expect("registered skill action task remains tracked");
        let job = project_skill_action_job(&task)
            .expect("registered skill action task has projection metadata");
        job_values.push(skill_action_job_record_to_value(job)?);
        let terminal_guard =
            octos_agent::TaskTerminalGuard::new(Arc::clone(&supervisor), task_id.clone());
        queued_jobs.push(QueuedSkillActionJob {
            tool: prepared.tool.clone(),
            args: call.args,
            workspace_root: workspace_root.to_path_buf(),
            execution_context: execution_context.clone(),
            task_id,
            _terminal_guard: terminal_guard,
        });
    }

    Ok((
        json!({
            "action_id": action.id.clone(),
            "ok": true,
            "execution": "background",
            "batch_id": batch_id,
            "queued": queued_jobs.len(),
            "materialized_paths": prepared.materialized_paths,
            "jobs": job_values,
        }),
        queued_jobs,
    ))
}

pub(super) async fn run_background_skill_action_job(
    registry: Arc<octos_agent::ToolRegistry>,
    queued: QueuedSkillActionJob,
    permissions: &tokio::sync::watch::Receiver<u64>,
) {
    let supervisor = registry.supervisor();
    let task = match supervisor.get_task(&queued.task_id) {
        Some(task) => task,
        None => return,
    };
    let Some(metadata) = SkillActionProjectionMetadata::from_task(&task) else {
        supervisor.mark_failed(
            &queued.task_id,
            "skill action task is missing projection metadata".to_owned(),
        );
        return;
    };
    let cancel_token = supervisor.cancel_token(&queued.task_id);
    if cancel_token.is_cancelled() {
        return;
    }
    // Admission is per job, after the exclusive slot and any preceding job.
    if permissions.has_changed().unwrap_or(true) {
        // A concurrent user cancellation or task removal is already terminal.
        if let Err(error) = supervisor.cancel(&queued.task_id) {
            debug!(task_id = %queued.task_id, %error, "queued skill action already retired");
        }
        return;
    }
    supervisor.mark_running(&queued.task_id);
    let execute = execute_skill_action_tool_call(
        &metadata.action_id,
        &queued.tool,
        &registry,
        &queued.args,
        &queued.execution_context,
    );
    let result = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => None,
        result = execute => Some(result),
    };
    let Some(result) = result else {
        // `TaskSupervisor::cancel` owns and has already persisted the distinct
        // cancelled terminal state. The worker must not rewrite it as failed.
        return;
    };
    match result {
        Ok(tool_result) => {
            let success = tool_result.success;
            let output = tool_result.output.clone();
            let output_files = tool_result
                .files_to_send
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let result_value = tool_result_to_action_value(tool_result, &queued.workspace_root);
            if let Some(task) = supervisor.get_task(&queued.task_id)
                && let Some(metadata) = with_skill_action_result(&task, result_value)
            {
                supervisor.set_projection_metadata(&queued.task_id, metadata);
            }
            if !output.is_empty() {
                supervisor.record_final_output(&queued.task_id, &output);
            }
            if success {
                supervisor.mark_completed(&queued.task_id, output_files);
            } else {
                supervisor.mark_failed(
                    &queued.task_id,
                    if output.is_empty() {
                        "skill action tool returned unsuccessful result".to_string()
                    } else {
                        output
                    },
                );
            }
        }
        Err(error) => {
            supervisor.mark_failed(&queued.task_id, error.message);
        }
    }
}

pub(super) fn reserve_skill_action_batch(
    runtime: &ServerRuntime,
) -> Result<tokio::sync::OwnedSemaphorePermit, RpcError> {
    runtime
        .skill_action_batch_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            RpcError::invalid_request(
                "skill action executor is busy; retry after an active batch completes",
            )
        })
}

pub(super) async fn run_background_skill_action_batch(
    server_runtime: Arc<ServerRuntime>,
    registry: Arc<octos_agent::ToolRegistry>,
    queued_jobs: Vec<QueuedSkillActionJob>,
    permissions: tokio::sync::watch::Receiver<u64>,
    concurrency_class: octos_agent::ConcurrencyClass,
    _batch_permit: tokio::sync::OwnedSemaphorePermit,
) {
    let _exclusive_permit = if concurrency_class == octos_agent::ConcurrencyClass::Exclusive {
        Some(
            server_runtime
                .exclusive_skill_action_semaphore
                .clone()
                .acquire_owned()
                .await
                .expect("skill action exclusive semaphore is never closed"),
        )
    } else {
        None
    };

    for queued_job in queued_jobs {
        run_background_skill_action_job(Arc::clone(&registry), queued_job, &permissions).await;
    }
}

pub(super) async fn session_runtime_with_effective_permissions(
    state: &Arc<AppState>,
    session_id: &SessionKey,
    active_profile_id: Option<&str>,
) -> Result<Arc<crate::runtime::SessionRuntime>, RpcError> {
    let profile_runtime = ensure_session_profile_runtime(state, active_profile_id).await?;
    let Some(profile_runtime) = profile_runtime else {
        return Err(runtime_unavailable_error(
            "profile runtime is required for this session",
        ));
    };
    let permissions_epoch = state.session_cache.session_generation(session_id);
    let permissions =
        effective_permissions_for_session(state, session_id, active_profile_id).await?;
    let workspace_profile_id = workspace_profile_scope(active_profile_id, session_id);
    let workspace_hint = state
        .server_runtime()
        .session_workspaces
        .get(&workspace_profile_id, session_id);
    state
        .session_cache
        .get_or_init_with_permissions(
            &profile_runtime,
            session_id.clone(),
            workspace_hint,
            permissions,
            permissions_epoch,
        )
        .await
        .map_err(|error| {
            runtime_unavailable_error(format!("failed to bootstrap session runtime: {error}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #3494: pasted key → scoped marker only; masked echo keeps the
    /// configured secret; a failed profile save restores the prior secret.
    #[test]
    fn pasted_key_persists_as_marker_masked_echo_keeps_and_restore_works() {
        let store = tempfile::tempdir().unwrap();
        octos_services::auth::keychain::test_override_secrets_root(Some(
            store.path().to_path_buf(),
        ));
        let mut env_vars = std::collections::HashMap::new();
        let (stored, _) =
            persist_pasted_key_as_marker(&mut env_vars, "PROVIDER_KEY", "sk-first", "coding")
                .unwrap();
        assert!(stored);
        let marker = env_vars["PROVIDER_KEY"].clone();
        assert!(crate::auth::keychain::is_marker(&marker), "{marker}");
        assert!(!env_vars.values().any(|v| v.contains("sk-first")));
        let (stored, prior) =
            persist_pasted_key_as_marker(&mut env_vars, "PROVIDER_KEY", "***", "coding").unwrap();
        assert!(!stored && prior.is_none() && env_vars["PROVIDER_KEY"] == marker);
        let (stored, prior) =
            persist_pasted_key_as_marker(&mut env_vars, "PROVIDER_KEY", "sk-second", "coding")
                .unwrap();
        assert!(stored && prior.as_deref() == Some("sk-first"));
        restore_scoped_secret(
            &crate::auth::keychain::scoped_account("PROVIDER_KEY", "coding"),
            prior.as_deref(),
        );
        assert_eq!(
            crate::auth::keychain::get_secret(&crate::auth::keychain::scoped_account(
                "PROVIDER_KEY",
                "coding"
            ))
            .unwrap()
            .as_deref(),
            Some("sk-first")
        );
        octos_services::auth::keychain::test_override_secrets_root(None);
    }
}
