//! Credentials for host-authorized extensions of a personal profile.
//! Extension and purpose are public identifiers. Only the value is encrypted.

use eyre::{Result, ensure};
use rusqlite::{OptionalExtension, params};

use crate::{Store, crypto::CIPHERTEXT_PREFIX};

impl Store {
    /// Save or rotate a credential for a personal profile with a matching user.
    /// The trusted host must derive the profile from the authenticated user and
    /// authorize the extension and purpose. Never take the scope from model output.
    pub fn set_extension_credential(
        &self,
        profile_id: &str,
        extension: &str,
        purpose: &str,
        value: &str,
    ) -> Result<()> {
        ensure!(
            !extension.trim().is_empty() && !purpose.trim().is_empty(),
            "extension and purpose are required"
        );
        ensure!(!value.trim().is_empty(), "credential value is required");
        let encrypted = self.master_key.encrypt(value)?;
        self.lock_conn().execute(
            "INSERT INTO extension_credentials (profile_id, extension, purpose, ciphertext)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(profile_id, extension, purpose) DO UPDATE SET ciphertext = excluded.ciphertext",
            params![profile_id, extension, purpose, encrypted],
        )?;
        Ok(())
    }

    /// Check whether a value has been configured without reading or decrypting it.
    pub fn has_extension_credential(
        &self,
        profile_id: &str,
        extension: &str,
        purpose: &str,
    ) -> Result<bool> {
        Ok(self.read_conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM extension_credentials
             WHERE profile_id = ?1 AND extension = ?2 AND purpose = ?3)",
            params![profile_id, extension, purpose],
            |row| row.get(0),
        )?)
    }

    /// Resolve one authorized credential at the point of use. The callback
    /// runs without a database lock. Keep its input out of client responses,
    /// logs and model context. Revocation affects subsequent lookups.
    pub fn with_extension_credential<T>(
        &self,
        profile_id: &str,
        extension: &str,
        purpose: &str,
        use_value: impl FnOnce(&str) -> T,
    ) -> Result<Option<T>> {
        let stored: Option<String> = self
            .read_conn()
            .query_row(
                "SELECT ciphertext FROM extension_credentials
             WHERE profile_id = ?1 AND extension = ?2 AND purpose = ?3",
                params![profile_id, extension, purpose],
                |row| row.get(0),
            )
            .optional()?;
        let Some(stored) = stored else {
            return Ok(None);
        };
        // This table has no legacy plaintext rows.
        ensure!(
            stored.starts_with(CIPHERTEXT_PREFIX),
            "expected encrypted extension credential"
        );
        let value = self.master_key.decrypt_if_encrypted(&stored)?;
        Ok(Some(use_value(&value)))
    }

    /// Revoke exactly one credential. Returns false if it was absent.
    pub fn delete_extension_credential(
        &self,
        profile_id: &str,
        extension: &str,
        purpose: &str,
    ) -> Result<bool> {
        Ok(self.lock_conn().execute(
            "DELETE FROM extension_credentials
             WHERE profile_id = ?1 AND extension = ?2 AND purpose = ?3",
            params![profile_id, extension, purpose],
        )? > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octos_ui_protocol::UserRole;

    #[test]
    fn extension_credentials_are_scoped_and_revocable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        for id in ["alpha", "beta"] {
            store.ensure_user_with_id(id, &format!("{id}@example.invalid"), id, UserRole::User)?;
            store.upsert_profile(id, id, None)?;
        }
        store.set_extension_credential("alpha", "voice", "synthesis", "first value")?;
        let stored: String = store.read_conn().query_row(
            "SELECT ciphertext FROM extension_credentials",
            [],
            |r| r.get(0),
        )?;
        assert!(stored.starts_with(CIPHERTEXT_PREFIX));
        assert!(!stored.contains("first value"));
        drop(store);

        let store = Store::open(dir.path())?;
        for (user, extension, purpose) in [
            ("beta", "voice", "synthesis"),
            ("alpha", "other", "synthesis"),
            ("alpha", "voice", "recognition"),
        ] {
            assert!(!store.has_extension_credential(user, extension, purpose)?);
            assert_eq!(
                store.with_extension_credential(user, extension, purpose, |_| ())?,
                None
            );
            assert!(!store.delete_extension_credential(user, extension, purpose)?);
        }
        let matches = |expected: &str| {
            store
                .with_extension_credential("alpha", "voice", "synthesis", |value| value == expected)
        };
        assert_eq!(matches("first value")?, Some(true));
        store.set_extension_credential("beta", "voice", "synthesis", "another value")?;
        store.set_extension_credential("alpha", "voice", "synthesis", "rotated")?;
        assert_eq!(matches("rotated")?, Some(true));
        assert!(store.delete_extension_credential("alpha", "voice", "synthesis")?);
        assert_eq!(matches("rotated")?, None);
        assert!(store.has_extension_credential("beta", "voice", "synthesis")?);
        store.delete_user("beta")?;
        assert!(!store.has_extension_credential("beta", "voice", "synthesis")?);
        Ok(())
    }

    #[test]
    fn extension_credentials_require_an_owner_and_encrypted_value() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        store.upsert_profile("alpha", "Alpha", None)?;
        let set = |v| store.set_extension_credential("alpha", "voice", "key", v);
        assert!(set("test value").is_err());
        store.ensure_user_with_id("alpha", "a@example.invalid", "Alpha", UserRole::User)?;
        assert!(set(" ").is_err());
        set("test value")?;
        store
            .lock_conn()
            .execute("UPDATE extension_credentials SET ciphertext = 'plain'", [])?;
        assert!(
            store
                .with_extension_credential("alpha", "voice", "key", |_| ())
                .is_err()
        );
        Ok(())
    }
}
