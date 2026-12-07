//! Admin API tools for admin-mode gateways.
//!
//! Each sub-module implements one or more related admin tools.
//! All tools call the `octos serve` REST API via [`AdminApiContext`].

mod platform_skills;
mod profiles;
mod skills;
mod sub_accounts;
mod system;
mod update;

use std::sync::Arc;

use eyre::Result;
use serde::Deserialize;

use super::{Tool, ToolRegistry, ToolResult};

/// Shared context for all admin API tools.
pub struct AdminApiContext {
    pub http: reqwest::Client,
    pub serve_url: String,
    pub admin_token: String,
}

impl AdminApiContext {
    /// Send an authenticated request and decode the JSON reply; a non-2xx
    /// status becomes `API error {status}: {body}`.
    async fn send(&self, req: reqwest::RequestBuilder) -> Result<serde_json::Value> {
        let resp = req.bearer_auth(&self.admin_token).send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            eyre::bail!("API error {}: {}", status, body);
        }
        Ok(resp.json().await?)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.serve_url, path)
    }

    /// Make an authenticated GET request.
    pub(crate) async fn get(&self, path: &str) -> Result<serde_json::Value> {
        self.send(self.http.get(self.url(path))).await
    }

    /// Make an authenticated POST request.
    pub(crate) async fn post(
        &self,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let req = self.http.post(self.url(path));
        let req = match body {
            Some(b) => req.json(b),
            None => req.header("content-type", "application/json"),
        };
        self.send(req).await
    }

    /// Make an authenticated DELETE request.
    pub(crate) async fn delete(&self, path: &str) -> Result<serde_json::Value> {
        self.send(self.http.delete(self.url(path))).await
    }

    /// Make an authenticated PUT request.
    pub(crate) async fn put(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.send(self.http.put(self.url(path)).json(body)).await
    }
}

// ── Shared helpers ──────────────────────────────────────────────────

/// `(running, "PID <n>", "<uptime>")` from an admin API item's `status`
/// object; missing fields read as stopped / empty.
pub(crate) fn gateway_status(item: &serde_json::Value) -> (bool, String, String) {
    let status = item.get("status").unwrap_or(&serde_json::Value::Null);
    let running = status
        .get("running")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let pid = status
        .get("pid")
        .and_then(|v| v.as_u64())
        .map(|p| format!("PID {p}"))
        .unwrap_or_default();
    let uptime = status
        .get("uptime_secs")
        .and_then(|v| v.as_i64())
        .map(format_duration)
        .unwrap_or_default();
    (running, pid, uptime)
}

pub(crate) fn format_duration(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else if secs < 86400 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d {}h", secs / 86400, (secs % 86400) / 3600)
    }
}

// ── Shared input types ──────────────────────────────────────────────

#[derive(Deserialize)]
pub(crate) struct ProfileIdInput {
    pub profile_id: String,
}

// ── Registration ────────────────────────────────────────────────────

/// Register all admin API tools into a ToolRegistry.
pub fn register_admin_api_tools(registry: &mut ToolRegistry, ctx: Arc<AdminApiContext>) {
    // Profile management
    registry.register(profiles::ListProfilesTool::new(ctx.clone()));
    registry.register(profiles::ProfileStatusTool::new(ctx.clone()));
    registry.register(profiles::ProfileActionTool::start(ctx.clone()));
    registry.register(profiles::ProfileActionTool::stop(ctx.clone()));
    registry.register(profiles::ProfileActionTool::restart(ctx.clone()));
    registry.register(profiles::EnableProfileTool::new(ctx.clone()));
    registry.register(profiles::UpdateProfileTool::new(ctx.clone()));

    // System monitoring
    registry.register(system::ViewLogsTool::new(ctx.clone()));
    registry.register(system::SystemHealthTool::new(ctx.clone()));
    registry.register(system::SystemMetricsTool::new(ctx.clone()));
    registry.register(system::ProviderMetricsTool::new(ctx.clone()));
    registry.register(system::ManageWatchdogTool::new(ctx.clone()));

    // Diagnostics
    registry.register(system::ViewSessionsTool::new(ctx.clone()));
    registry.register(system::CronStatusTool::new(ctx.clone()));
    registry.register(system::CheckConfigTool::new(ctx.clone()));

    // Sub-accounts
    registry.register(sub_accounts::ListSubAccountsTool::new(ctx.clone()));
    registry.register(sub_accounts::CreateSubAccountTool::new(ctx.clone()));

    // Skills
    registry.register(skills::ManageSkillsTool::new(ctx.clone()));

    // Platform skills (ASR/TTS engine management)
    registry.register(platform_skills::PlatformSkillsTool::new(ctx.clone()));

    // System update
    registry.register(update::UpdateOctosTool::new(ctx));
}
