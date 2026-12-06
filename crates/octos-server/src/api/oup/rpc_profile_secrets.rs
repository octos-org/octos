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
pub(crate) fn restore_scoped_secret(account: &str, prior: Option<&str>) {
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
            persist_pasted_key_as_marker(&mut env_vars, "PROVIDER_KEY", "key-alpha", "coding")
                .unwrap();
        assert!(stored);
        let marker = env_vars["PROVIDER_KEY"].clone();
        assert!(crate::auth::keychain::is_marker(&marker), "{marker}");
        assert!(!env_vars.values().any(|v| v.contains("key-alpha")));
        let (stored, prior) =
            persist_pasted_key_as_marker(&mut env_vars, "PROVIDER_KEY", "***", "coding").unwrap();
        assert!(!stored && prior.is_none() && env_vars["PROVIDER_KEY"] == marker);
        let (stored, prior) =
            persist_pasted_key_as_marker(&mut env_vars, "PROVIDER_KEY", "key-beta", "coding")
                .unwrap();
        assert!(stored && prior.as_deref() == Some("key-alpha"));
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
            Some("key-alpha")
        );
        octos_services::auth::keychain::test_override_secrets_root(None);
    }
}
