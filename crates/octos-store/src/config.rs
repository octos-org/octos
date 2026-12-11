//! Profile, LLM route configuration, and external MCP connector persistence.

use eyre::{Result, eyre};
use octos_ui_protocol::{LlmRouteConfig, McpConnectorConfig, McpTransport, ProfileSummary};
use rusqlite::{OptionalExtension, params};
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

fn row_to_route(row: &rusqlite::Row<'_>) -> rusqlite::Result<LlmRouteSecret> {
    let api_key: Option<String> = row.get(5)?;
    let models_json: String = row.get(6)?;
    let is_default: i32 = row.get(7)?;
    let has_api_key = api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
    let api_key_masked = api_key
        .as_deref()
        .filter(|k| !k.trim().is_empty())
        .map(mask_secret);
    Ok(LlmRouteSecret {
        config: LlmRouteConfig {
            id: row.get(0)?,
            profile_id: row.get(1)?,
            provider: row.get(2)?,
            label: row.get(3)?,
            base_url: row.get(4)?,
            api_key_masked,
            has_api_key,
            models: serde_json::from_str(&models_json).unwrap_or_default(),
            is_default: is_default != 0,
        },
        api_key,
    })
}

fn row_to_mcp(row: &rusqlite::Row<'_>) -> rusqlite::Result<McpConnectorConfig> {
    let transport_json: String = row.get(3)?;
    let enabled: i32 = row.get(4)?;
    let transport = serde_json::from_str(&transport_json).unwrap_or_else(|_| McpTransport::Http {
        url: String::new(),
        headers: Default::default(),
    });
    Ok(McpConnectorConfig {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        name: row.get(2)?,
        transport,
        enabled: enabled != 0,
        created_at: ms_to_utc(row.get(5)?),
        updated_at: ms_to_utc(row.get(6)?),
    })
}

impl Store {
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
        let conn = self.lock_conn();
        let p = conn
            .query_row(
                "SELECT id, name, default_model, default_effort, workspace_root, created_at_ms, updated_at_ms
                 FROM profiles WHERE id = ?1",
                params![id],
                row_to_profile,
            )
            .optional()?;
        Ok(p)
    }

    pub fn list_profiles(&self) -> Result<Vec<ProfileSummary>> {
        let conn = self.lock_conn();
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
        if self.get_profile(profile_id)?.is_none() {
            self.upsert_profile(profile_id, profile_id, None)?;
        }
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE profiles SET default_model = ?2, default_effort = COALESCE(?3, default_effort), updated_at_ms = ?4
             WHERE id = ?1",
            params![profile_id, model.trim(), effort, now_ms()],
        )?;
        drop(conn);
        self.get_profile(profile_id)?
            .ok_or_else(|| eyre!("profile not found"))
    }

    // -----------------------------------------------------------------------
    // LLM routes
    // -----------------------------------------------------------------------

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
        let models_json = serde_json::to_string(models)?;
        let now = now_ms();

        let conn = self.lock_conn();
        if is_default {
            conn.execute(
                "UPDATE llm_routes SET is_default = 0 WHERE profile_id = ?1",
                params![profile_id],
            )?;
        }
        conn.execute(
            "INSERT INTO llm_routes (id, profile_id, provider, label, base_url, api_key, models_json, is_default, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
               provider = excluded.provider,
               label = excluded.label,
               base_url = excluded.base_url,
               api_key = COALESCE(excluded.api_key, llm_routes.api_key),
               models_json = excluded.models_json,
               is_default = excluded.is_default,
               updated_at_ms = excluded.updated_at_ms",
            params![
                route_id,
                profile_id,
                provider.trim(),
                label.trim(),
                base_url.trim(),
                api_key,
                models_json,
                i32::from(is_default),
                now
            ],
        )?;
        drop(conn);
        self.get_llm_route(&route_id)?
            .map(|s| s.config)
            .ok_or_else(|| eyre!("llm route missing after upsert"))
    }

    pub fn get_llm_route(&self, id: &str) -> Result<Option<LlmRouteSecret>> {
        let conn = self.lock_conn();
        let route = conn
            .query_row(
                "SELECT id, profile_id, provider, label, base_url, api_key, models_json, is_default
                 FROM llm_routes WHERE id = ?1",
                params![id],
                row_to_route,
            )
            .optional()?;
        Ok(route)
    }

    pub fn list_llm_routes(&self, profile_id: &str) -> Result<Vec<LlmRouteSecret>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT id, profile_id, provider, label, base_url, api_key, models_json, is_default
             FROM llm_routes WHERE profile_id = ?1 ORDER BY is_default DESC, updated_at_ms DESC",
        )?;
        let rows = stmt
            .query_map(params![profile_id], row_to_route)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_llm_route(&self, id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute("DELETE FROM llm_routes WHERE id = ?1", params![id])?;
        Ok(changed > 0)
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
        let id = format!("mcp_{}", Uuid::now_v7().simple());
        let transport_json = serde_json::to_string(transport)?;
        let now = now_ms();
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO mcp_connectors (id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![id, profile_id, name.trim(), transport_json, i32::from(enabled), now],
        )?;
        drop(conn);
        self.get_mcp_connector(&id)?
            .ok_or_else(|| eyre!("mcp connector missing after insert"))
    }

    pub fn get_mcp_connector(&self, id: &str) -> Result<Option<McpConnectorConfig>> {
        let conn = self.lock_conn();
        let c = conn
            .query_row(
                "SELECT id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms
                 FROM mcp_connectors WHERE id = ?1",
                params![id],
                row_to_mcp,
            )
            .optional()?;
        Ok(c)
    }

    pub fn find_mcp_connector_by_id_or_name(
        &self,
        profile_id: &str,
        id_or_name: &str,
    ) -> Result<Option<McpConnectorConfig>> {
        let conn = self.lock_conn();
        let c = conn
            .query_row(
                "SELECT id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms
                 FROM mcp_connectors WHERE profile_id = ?1 AND (id = ?2 OR name = ?2) LIMIT 1",
                params![profile_id, id_or_name],
                row_to_mcp,
            )
            .optional()?;
        Ok(c)
    }

    pub fn list_mcp_connectors(&self, profile_id: &str) -> Result<Vec<McpConnectorConfig>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT id, profile_id, name, transport_json, enabled, created_at_ms, updated_at_ms
             FROM mcp_connectors WHERE profile_id = ?1 ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![profile_id], row_to_mcp)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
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
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE mcp_connectors SET name = ?2, transport_json = ?3, enabled = ?4, updated_at_ms = ?5
             WHERE id = ?1",
            params![id, new_name, transport_json, i32::from(new_enabled), now_ms()],
        )?;
        drop(conn);
        self.get_mcp_connector(id)
    }

    pub fn set_mcp_connector_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE mcp_connectors SET enabled = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![id, i32::from(enabled), now_ms()],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_mcp_connector(&self, id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute("DELETE FROM mcp_connectors WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }
}
