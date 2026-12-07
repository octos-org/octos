use super::*;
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
pub(crate) fn persist_pasted_key_as_marker(
    env_vars: &mut std::collections::HashMap<String, String>,
    env: &str,
    pasted: &str,
    profile_id: &str,
) -> Result<(bool, Option<ScopedSecretGuard>), RpcError> {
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
    // Capture the current secret BEFORE the first store write (a read Err
    // stops here — the old state must stay provably intact) so every later
    // failure exit (set / relocate / save) can restore it.
    let prior = match env_vars.get(env) {
        Some(value) if crate::auth::keychain::is_marker(value) => {
            match crate::auth::keychain::get_secret(&account) {
                Ok(secret) => secret,
                Err(error) => {
                    return Err(RpcError::internal_error(format!(
                        "{env}: failed to read the existing credential store entry: {error}"
                    ))
                    .with_data(serde_json::json!({ "kind": "credential_store_failed" })));
                }
            }
        }
        Some(value) => Some(value.clone()),
        None => None,
    };
    if let Err(error) = crate::auth::keychain::set_secret(&account, pasted) {
        // macOS keychain replace is delete-before-add: a failed add may
        // already have removed the old entry. Restore it immediately and
        // report the combined outcome — never leave the store empty here.
        let restore = restore_scoped_secret(&account, prior.as_deref());
        let mut message = format!("failed to store {env} in the credential store: {error}");
        if let Err(restore_error) = restore {
            message = format!("{message}; failed to restore the previous secret: {restore_error}");
        }
        return Err(RpcError::internal_error(message)
            .with_data(serde_json::json!({ "kind": "credential_store_failed" })));
    }
    env_vars.insert(env.to_string(), crate::auth::keychain::marker_for(&account));
    Ok((true, Some(ScopedSecretGuard::armed(account, prior))))
}
/// Restore a scoped credential after a failed profile save (issue #3494):
/// re-store the pre-change secret (or delete the account when there was
/// none) so the marker in the unchanged profile resolves to the old secret.
/// The error is returned so the caller folds it into the typed RPC error —
/// a failed restore must never go unreported.
pub(crate) fn restore_scoped_secret(account: &str, prior: Option<&str>) -> Result<(), String> {
    let result = match prior {
        Some(secret) => crate::auth::keychain::set_secret(account, secret).map(|_| ()),
        None => crate::auth::keychain::delete_secret(account).map(|_| ()),
    };
    result.map_err(|error| format!("{error}"))
}

/// RAII guard for a just-written scoped secret (issue #3494): every failure
/// exit between the store write and the profile save — set, relocate, save —
/// restores the pre-change secret. `disarm` on success; `restore_now` folds
/// a failed restore into the caller's typed error; an armed Drop restores
/// silently (warn-only, e.g. an early `?` return path).
pub(crate) struct ScopedSecretGuard {
    account: String,
    prior: Option<String>,
    armed: bool,
}

impl ScopedSecretGuard {
    fn armed(account: String, prior: Option<String>) -> Self {
        Self {
            account,
            prior,
            armed: true,
        }
    }

    /// Success: the profile now references the new secret — keep it.
    pub(crate) fn disarm(mut self) {
        self.armed = false;
    }

    /// Failure path: restore now; a failed restore surfaces to the caller
    /// so it can be combined into the typed RPC error.
    pub(crate) fn restore_now(mut self) -> Result<(), String> {
        self.armed = false;
        restore_scoped_secret(&self.account, self.prior.as_deref())
    }
}

impl Drop for ScopedSecretGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Err(error) = restore_scoped_secret(&self.account, self.prior.as_deref()) {
                tracing::warn!(
                    error = %error,
                    "failed to restore the credential store entry on an early return",
                );
            }
        }
    }
}
