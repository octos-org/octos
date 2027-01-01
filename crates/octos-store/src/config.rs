//! Profile, LLM route configuration, and external MCP connector persistence.

use eyre::{Result, eyre};
use octos_ui_protocol::{LlmRouteConfig, McpConnectorConfig, McpTransport, ProfileSummary};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::{Store, mask_secret, ms_to_utc, now_ms};

/// Internal LLM route including the unmasked API key for outbound requests.
#[derive(Debug, Clone)]
pub struct LlmRouteSecret {
    pub config: LlmRouteConfig,
    pub api_key: Option<String>,
}

fn row_to_profile(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProfileSummary> {
    Ok(ProfileSummary {
        id: row.get(0)?,
        name: row.get(1)?,
        default_model: row.get(2)?,
        default_effort: row.get(3)?,
        workspace_root: row.get(4)?,
        created_at: ms_to_utc(row.get(5)?),
        updated_at: ms_to_utc(row.get(6)?),
    })
}

struct RawLlmRouteRow {
    id: String,
    profile_id: String,
    provider: String,
    label: String,
    base_url: String,
    api_key: Option<String>,
    models_json: String,
    is_default: i32,
}

fn row_to_raw_route(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawLlmRouteRow> {
    Ok(RawLlmRouteRow {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        provider: row.get(2)?,
        label: row.get(3)?,
        base_url: row.get(4)?,
        api_key: row.get(5)?,
        models_json: row.get(6)?,
        is_default: row.get(7)?,
    })
}

struct RawMcpRow {
    id: String,
    profile_id: String,
    name: String,
    transport_json: String,
    enabled: i32,
    created_at_ms: i64,
    updated_at_ms: i64,
}

fn row_to_raw_mcp(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawMcpRow> {
    Ok(RawMcpRow {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        name: row.get(2)?,
        transport_json: row.get(3)?,
        enabled: row.get(4)?,
        created_at_ms: row.get(5)?,
        updated_at_ms: row.get(6)?,
    })
}

fn read_profile(conn: &Connection, id: &str) -> Result<Option<ProfileSummary>> {
    Ok(conn
        .query_row(
            "SELECT id, name, default_model, default_effort, workspace_root, created_at_ms, updated_at_ms
             FROM profiles WHERE id = ?1",
            params![id],
            row_to_profile,
        )
        .optional()?)
}

fn select_route(conn: &Connection, id: &str, profile_id: &str) -> Result<bool> {
    let owner: Option<String> = conn
        .query_row(
            "SELECT profile_id FROM llm_routes WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(owner_profile_id) = owner else {
        return Ok(false);
    };
    if owner_profile_id != profile_id {
        eyre::bail!("llm route `{id}` belongs to a different profile");
    }
    conn.execute(
        "UPDATE llm_routes SET is_default = 0 WHERE profile_id = ?1",
        params![profile_id],
    )?;
    let changed = conn.execute(
        "UPDATE llm_routes SET is_default = 1, updated_at_ms = ?3 WHERE id = ?1 AND profile_id = ?2",
        params![id, profile_id, now_ms()],
    )?;
    Ok(changed > 0)
}

/// The runtime takes the first route in this order. If the primary was removed,
/// promote its successor and drop the old model unless the successor offers it.
fn promote_remaining_route(conn: &Connection, profile_id: &str) -> Result<()> {
    let next: Option<(String, String, bool)> = conn
        .query_row(
            "SELECT id, models_json, is_default FROM llm_routes
             WHERE profile_id = ?1 ORDER BY is_default DESC, updated_at_ms DESC LIMIT 1",
            params![profile_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let models = match next {
        Some((_, _, true)) => return Ok(()),
        Some((id, models, false)) => {
            conn.execute(
                "UPDATE llm_routes SET is_default = 1 WHERE id = ?1",
                params![id],
            )?;
            Some(models)
        }
        None => None,
    };
    conn.execute(
        "UPDATE profiles SET default_model = json_extract(?2, '$[0]'), updated_at_ms = ?3
         WHERE id = ?1 AND (default_model IS NULL OR default_model NOT IN (SELECT value FROM json_each(?2)))",
        params![profile_id, models, now_ms()],
    )?;
    Ok(())
}

impl Store {
    /// The same personal workspace for imported and newly opened sessions.
    pub fn personal_workspace_dir(&self, user_id: &str) -> Result<std::path::PathBuf> {
        if let Some(profile) = self.get_profile(user_id)?
            && let Some(root) = profile
                .workspace_root
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            return Ok(root.into());
        }
        Ok(self.data_dir().join("workspaces").join(user_id))
    }

    // -----------------------------------------------------------------------
    // Profiles
    // -----------------------------------------------------------------------

    pub fn upsert_profile(
        &self,
        id: &str,
        name: &str,
        workspace_root: Option<&str>,
    ) -> Result<(ProfileSummary, bool)> {
        let existed = self.get_profile(id)?.is_some();
        let now = now_ms();
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO profiles (id, name, default_model, default_effort, workspace_root, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, NULL, NULL, ?3, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               workspace_root = COALESCE(excluded.workspace_root, profiles.workspace_root),
               updated_at_ms = excluded.updated_at_ms",
            params![id, name.trim(), workspace_root, now],
        )?;
        drop(conn);
        let profile = self
            .get_profile(id)?
            .ok_or_else(|| eyre!("profile missing after upsert"))?;
        Ok((profile, !existed))
    }

    pub fn get_profile(&self, id: &str) -> Result<Option<ProfileSummary>> {
        read_profile(&self.read_conn(), id)
    }

    pub fn list_profiles(&self) -> Result<Vec<ProfileSummary>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, default_model, default_effort, workspace_root, created_at_ms, updated_at_ms
             FROM profiles ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_profile)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn set_profile_default_model(
        &self,
        profile_id: &str,
        model: &str,
        effort: Option<&str>,
    ) -> Result<ProfileSummary> {
        self.select_profile_model(profile_id, model, effort, None)
    }

    pub fn select_profile_model(
        &self,
        profile_id: &str,
        model: &str,
        effort: Option<&str>,
        route_id: Option<&str>,
    ) -> Result<ProfileSummary> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(id) = route_id
            && !select_route(&tx, id, profile_id)?
        {
            eyre::bail!("llm route not found: {id}");
        }
        let profile = tx.query_row(
            "INSERT INTO profiles (id, name, default_model, default_effort, created_at_ms, updated_at_ms)
             VALUES (?1, ?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET default_model = excluded.default_model,
               default_effort = COALESCE(excluded.default_effort, profiles.default_effort),
               updated_at_ms = excluded.updated_at_ms
             RETURNING id, name, default_model, default_effort, workspace_root, created_at_ms, updated_at_ms",
            params![profile_id, model.trim(), effort, now_ms()],
            row_to_profile,
        )?;
        tx.commit()?;
        Ok(profile)
    }

    // -----------------------------------------------------------------------
    // LLM routes
    // -----------------------------------------------------------------------

    fn decode_route(&self, raw: RawLlmRouteRow) -> Result<LlmRouteSecret> {
        let api_key = raw
            .api_key
            .as_deref()
            .map(|stored| self.master_key.decrypt_if_encrypted(stored))
            .transpose()?;
        let has_api_key = api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
        let api_key_masked = api_key
            .as_deref()
            .filter(|k| !k.trim().is_empty())
            .map(mask_secret);
        Ok(LlmRouteSecret {
            config: LlmRouteConfig {
                id: raw.id,
                profile_id: raw.profile_id,
                provider: raw.provider,
                label: raw.label,
                base_url: raw.base_url,
                api_key_masked,
                has_api_key,
                models: serde_json::from_str(&raw.models_json).unwrap_or_default(),
                is_default: raw.is_default != 0,
            },
            api_key,
        })
    }

    fn decode_mcp(&self, raw: RawMcpRow) -> Result<McpConnectorConfig> {
        let transport_json = self.master_key.decrypt_if_encrypted(&raw.transport_json)?;
        let transport =
            serde_json::from_str(&transport_json).unwrap_or_else(|_| McpTransport::Http {
                url: String::new(),
                headers: Default::default(),
            });
        Ok(McpConnectorConfig {
            id: raw.id,
            profile_id: raw.profile_id,
            name: raw.name,
            transport,
            enabled: raw.enabled != 0,
            created_at: ms_to_utc(raw.created_at_ms),
            updated_at: ms_to_utc(raw.updated_at_ms),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_llm_route(
        &self,
        id: Option<&str>,
        profile_id: &str,
        provider: &str,
        label: &str,
        base_url: &str,
        api_key: Option<&str>,
        models: &[String],
        is_default: bool,
    ) -> Result<LlmRouteConfig> {
        let route_id = id
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("llm_{}", Uuid::now_v7().simple()));
        let base_url = base_url.trim();
        let models_json = serde_json::to_string(models)?;
        let encrypted_api_key = api_key
            .map(|key| self.master_key.encrypt(key))
            .transpose()?;
        let now = now_ms();

        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT profile_id, base_url, CASE WHEN is_default THEN models_json END
                 FROM llm_routes WHERE id = ?1",
                params![route_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (base_url_changed, previous_models) = match existing {
            Some((owner_profile_id, existing_base_url, previous_models)) => {
                if owner_profile_id != profile_id {
                    eyre::bail!("llm route `{route_id}` belongs to a different profile");
                }
                (
                    existing_base_url.trim().trim_end_matches('/')
                        != base_url.trim_end_matches('/'),
                    previous_models,
                )
            }
            None => (false, None),
        };
        if is_default {
            // Preserve a custom model explicitly selected outside this route's list.
            // Removing a listed model switches to the first model still on the route.
            tx.execute(
                "UPDATE profiles SET default_model = ?2, updated_at_ms = ?3
                 WHERE id = ?1 AND (default_model IS NULL OR
                    ((?4 IS NULL OR default_model IN (SELECT value FROM json_each(?4)))
                     AND default_model NOT IN (SELECT value FROM json_each(?5))))",
                params![
                    profile_id,
                    models.first(),
                    now,
                    previous_models,
                    models_json
                ],
            )?;
            tx.execute(
                "UPDATE llm_routes SET is_default = 0 WHERE profile_id = ?1",
                params![profile_id],
            )?;
        }
        let preserve_existing_key = i32::from(!base_url_changed);
        tx.execute(
            "INSERT INTO llm_routes (id, profile_id, provider, label, base_url, api_key, models_json, is_default, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
               provider = excluded.provider,
               label = excluded.label,
               base_url = excluded.base_url,
               api_key = CASE
                   WHEN excluded.api_key IS NOT NULL THEN excluded.api_key
                   WHEN ?10 = 1 THEN llm_routes.api_key
                   ELSE NULL
               END,
               models_json = excluded.models_json,
               is_default = excluded.is_default,
               updated_at_ms = excluded.updated_at_ms
             WHERE llm_routes.profile_id = excluded.profile_id",
            params![
                route_id,
                profile_id,
                provider.trim(),
                label.trim(),
                base_url,
                encrypted_api_key.as_deref(),
                models_json,
                i32::from(is_default),
                now,
                preserve_existing_key
            ],
        )?;
        if !is_default && previous_models.is_some() {
            promote_remaining_route(&tx, profile_id)?;
        }
        tx.commit()?;
        drop(conn);
        self.get_llm_route_for_profile(&route_id, profile_id)?
            .map(|s| s.config)
            .ok_or_else(|| eyre!("llm route missing after upsert"))
    }

    pub fn get_llm_route(&self, id: &str) -> Result<Option<LlmRouteSecret>> {
        let raw = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT id, profile_id, provider, label, base_url, api_key, models_json, is_default
                 FROM llm_routes WHERE id = ?1",
                params![id],
                row_to_raw_route,
            )
            .optional()?
        };
        raw.map(|r| self.decode_route(r)).transpose()
    }

    pub fn get_llm_route_for_profile(
        &self,
        id: &str,
        profile_id: &str,
    ) -> Result<Option<LlmRouteSecret>> {
        let raw = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT id, profile_id, provider, label, base_url, api_key, models_json, is_default
                 FROM llm_routes WHERE id = ?1 AND profile_id = ?2",
                params![id, profile_id],
                row_to_raw_route,
            )
            .optional()?
        };
        raw.map(|r| self.decode_route(r)).transpose()
    }

    pub fn select_llm_route(&self, id: &str, profile_id: &str) -> Result<bool> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = select_route(&tx, id, profile_id)?;
        tx.commit()?;
        Ok(changed)
    }

    pub fn list_llm_routes(&self, profile_id: &str) -> Result<Vec<LlmRouteSecret>> {
        self.read_llm_routes(&self.read_conn(), profile_id)
    }

    /// Use one database snapshot so a concurrent selection cannot pair the
    /// previous model with the new provider's endpoint and credentials.
    pub fn profile_llm_settings(
        &self,
        profile_id: &str,
    ) -> Result<(Option<ProfileSummary>, Vec<LlmRouteSecret>)> {
        let mut conn = self.read_conn();
        let tx = conn.transaction()?;
        let profile = read_profile(&tx, profile_id)?;
        let routes = self.read_llm_routes(&tx, profile_id)?;
        tx.commit()?;
        Ok((profile, routes))
    }

    fn read_llm_routes(&self, conn: &Connection, profile_id: &str) -> Result<Vec<LlmRouteSecret>> {
        let raw_rows = {
            let mut stmt = conn.prepare(
                "SELECT id, profile_id, provider, label, base_url, api_key, models_json, is_default
                 FROM llm_routes WHERE profile_id = ?1 ORDER BY is_default DESC, updated_at_ms DESC",
            )?;
            stmt.query_map(params![profile_id], row_to_raw_route)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        raw_rows.into_iter().map(|r| self.decode_route(r)).collect()
    }

    pub fn delete_llm_route(&self, id: &str) -> Result<bool> {
        self.remove_llm_route(id, None)
    }

    pub fn delete_llm_route_for_profile(&self, id: &str, profile_id: &str) -> Result<bool> {
        self.remove_llm_route(id, Some(profile_id))
    }

    fn remove_llm_route(&self, id: &str, profile_id: Option<&str>) -> Result<bool> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner: Option<String> = tx
            .query_row(
                "SELECT profile_id FROM llm_routes WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(owner) = owner else {
            return Ok(false);
        };
        if profile_id.is_some_and(|profile| profile != owner) {
            eyre::bail!("llm route `{id}` belongs to a different profile");
        }
        tx.execute(
            "DELETE FROM llm_routes WHERE id = ?1 AND profile_id = ?2",
            params![id, owner],
        )?;
        promote_remaining_route(&tx, &owner)?;
        tx.commit()?;
        Ok(true)
    }

    // -----------------------------------------------------------------------
    // MCP connectors
    // -----------------------------------------------------------------------

    pub fn create_mcp_connector(
        &self,
        profile_id: &str,
        name: &str,
        transport: &McpTransport,
        enabled: bool,
    ) -> Result<McpConnectorConfig> {
        self.create_mcp_connector_with_limit(profile_id, name, transport, enabled, usize::MAX)?
            .ok_or_else(|| eyre!("mcp connector limit exceeded"))
    }

    /// Atomically enforce `max_per_profile` under the write lock before inserting a connector.
    /// Returns `Ok(None)` when the profile is already at or above `max_per_profile`.
    pub fn create_mcp_connector_with_limit(
        &self,
        profile_id: &str,
        name: &str,
        transport: &McpTransport,
        enabled: bool,
        max_per_profile: usize,
    ) -> Result<Option<McpConnectorConfig>> {
        let id = format!("mcp_{}", Uuid::now_v7().simple());
        let transport_json = serde_json::to_string(transport)?;
        let stored_transport = self.master_key.encrypt(&transport_json)?;
        let now = now_ms();
        let conn = self.lock_conn();
        if max_per_profile < usize::MAX {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM mcp_connectors WHERE profile_id = ?1",
                params![profile_id],
                |r| r.get(0),
            )?;
            if count >= max_per_profile as i64 {
                return Ok(None);
            }
        }
        conn.execute(
            "INSERT INTO mcp_connectors (id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![id, profile_id, name.trim(), stored_transport, i32::from(enabled), now],
        )?;
        drop(conn);
        let created = self
            .get_mcp_connector(&id)?
            .ok_or_else(|| eyre!("mcp connector missing after insert"))?;
        Ok(Some(created))
    }

    pub fn get_mcp_connector(&self, id: &str) -> Result<Option<McpConnectorConfig>> {
        let raw = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms
                 FROM mcp_connectors WHERE id = ?1",
                params![id],
                row_to_raw_mcp,
            )
            .optional()?
        };
        raw.map(|r| self.decode_mcp(r)).transpose()
    }

    pub fn get_mcp_connector_for_profile(
        &self,
        id: &str,
        profile_id: &str,
    ) -> Result<Option<McpConnectorConfig>> {
        let raw = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms
                 FROM mcp_connectors WHERE id = ?1 AND profile_id = ?2",
                params![id, profile_id],
                row_to_raw_mcp,
            )
            .optional()?
        };
        raw.map(|r| self.decode_mcp(r)).transpose()
    }

    pub fn find_mcp_connector_by_id_or_name(
        &self,
        profile_id: &str,
        id_or_name: &str,
    ) -> Result<Option<McpConnectorConfig>> {
        let raw = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms
                 FROM mcp_connectors WHERE profile_id = ?1 AND (id = ?2 OR name = ?2) LIMIT 1",
                params![profile_id, id_or_name],
                row_to_raw_mcp,
            )
            .optional()?
        };
        raw.map(|r| self.decode_mcp(r)).transpose()
    }

    pub fn list_mcp_connectors(&self, profile_id: &str) -> Result<Vec<McpConnectorConfig>> {
        let raw_rows = {
            let conn = self.read_conn();
            let mut stmt = conn.prepare(
                "SELECT id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms
                 FROM mcp_connectors WHERE profile_id = ?1 ORDER BY created_at_ms ASC",
            )?;
            stmt.query_map(params![profile_id], row_to_raw_mcp)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        raw_rows.into_iter().map(|r| self.decode_mcp(r)).collect()
    }

    pub fn list_all_mcp_connectors(&self) -> Result<Vec<McpConnectorConfig>> {
        let raw_rows = {
            let conn = self.read_conn();
            let mut stmt = conn.prepare(
                "SELECT id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms
                 FROM mcp_connectors ORDER BY created_at_ms ASC",
            )?;
            stmt.query_map([], row_to_raw_mcp)?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        raw_rows.into_iter().map(|r| self.decode_mcp(r)).collect()
    }

    pub fn update_mcp_connector(
        &self,
        id: &str,
        name: Option<&str>,
        transport: Option<&McpTransport>,
        enabled: Option<bool>,
    ) -> Result<Option<McpConnectorConfig>> {
        let Some(existing) = self.get_mcp_connector(id)? else {
            return Ok(None);
        };
        let new_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&existing.name);
        let new_transport = transport.unwrap_or(&existing.transport);
        let new_enabled = enabled.unwrap_or(existing.enabled);
        let transport_json = serde_json::to_string(new_transport)?;
        let stored_transport = self.master_key.encrypt(&transport_json)?;
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE mcp_connectors SET name = ?2, transport_json = ?3, enabled = ?4, updated_at_ms = ?5
             WHERE id = ?1",
            params![id, new_name, stored_transport, i32::from(new_enabled), now_ms()],
        )?;
        drop(conn);
        self.get_mcp_connector(id)
    }

    pub fn update_mcp_connector_for_profile(
        &self,
        id: &str,
        profile_id: &str,
        name: Option<&str>,
        transport: Option<&McpTransport>,
        enabled: Option<bool>,
    ) -> Result<Option<McpConnectorConfig>> {
        let Some(existing) = self.get_mcp_connector(id)? else {
            return Ok(None);
        };
        if existing.profile_id != profile_id {
            eyre::bail!("mcp connector `{id}` belongs to a different profile");
        }
        let new_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&existing.name);
        let new_transport = transport.unwrap_or(&existing.transport);
        let new_enabled = enabled.unwrap_or(existing.enabled);
        let transport_json = serde_json::to_string(new_transport)?;
        let stored_transport = self.master_key.encrypt(&transport_json)?;
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE mcp_connectors SET name = ?2, transport_json = ?3, enabled = ?4, updated_at_ms = ?5
             WHERE id = ?1 AND profile_id = ?6",
            params![
                id,
                new_name,
                stored_transport,
                i32::from(new_enabled),
                now_ms(),
                profile_id
            ],
        )?;
        drop(conn);
        self.get_mcp_connector_for_profile(id, profile_id)
    }

    pub fn set_mcp_connector_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE mcp_connectors SET enabled = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![id, i32::from(enabled), now_ms()],
        )?;
        Ok(changed > 0)
    }

    pub fn set_mcp_connector_enabled_for_profile(
        &self,
        id: &str,
        profile_id: &str,
        enabled: bool,
    ) -> Result<bool> {
        let conn = self.lock_conn();
        let owner: Option<String> = conn
            .query_row(
                "SELECT profile_id FROM mcp_connectors WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(owner_profile_id) = owner
            && owner_profile_id != profile_id
        {
            eyre::bail!("mcp connector `{id}` belongs to a different profile");
        }
        let changed = conn.execute(
            "UPDATE mcp_connectors SET enabled = ?2, updated_at_ms = ?3 WHERE id = ?1 AND profile_id = ?4",
            params![id, i32::from(enabled), now_ms(), profile_id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_mcp_connector(&self, id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute("DELETE FROM mcp_connectors WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    pub fn delete_mcp_connector_for_profile(&self, id: &str, profile_id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let owner: Option<String> = conn
            .query_row(
                "SELECT profile_id FROM mcp_connectors WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(owner_profile_id) = owner
            && owner_profile_id != profile_id
        {
            eyre::bail!("mcp connector `{id}` belongs to a different profile");
        }
        let changed = conn.execute(
            "DELETE FROM mcp_connectors WHERE id = ?1 AND profile_id = ?2",
            params![id, profile_id],
        )?;
        Ok(changed > 0)
    }
}
