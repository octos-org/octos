//! Profile management tools: list, status, start, stop, restart, enable, update.

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use serde::Deserialize;

use super::{
    AdminApiContext, ProfileIdInput, Tool, ToolResult, admin_tool_struct, gateway_status,
    json_bool, json_str, parse_input, pretty_json_result, profile_id_schema,
};

admin_tool_struct!(
    pub(crate) ListProfilesTool,
    pub(crate) ProfileStatusTool,
    pub(crate) EnableProfileTool,
    pub(crate) UpdateProfileTool,
);

// ── admin_list_profiles ────────────────────────────────────────────────

#[derive(Deserialize, Default)]
struct ListProfilesInput {
    filter: Option<String>,
}

#[async_trait]
impl Tool for ListProfilesTool {
    fn name(&self) -> &str {
        "admin_list_profiles"
    }
    fn description(&self) -> &str {
        "List all profiles with their status (running/stopped, PID, uptime). Optional filter: running, stopped, enabled, disabled."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "filter": {
                    "type": "string",
                    "enum": ["running", "stopped", "enabled", "disabled"],
                    "description": "Filter profiles by status"
                }
            }
        })
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: ListProfilesInput = serde_json::from_value(args.clone()).unwrap_or_default();

        match self.ctx.get("/api/admin/overview").await {
            Ok(overview) => {
                let profiles = overview
                    .get("profiles")
                    .and_then(|p| p.as_array())
                    .cloned()
                    .unwrap_or_default();

                let mut lines = Vec::new();
                for p in &profiles {
                    let name = json_str(p, "name", "?");
                    let id = json_str(p, "id", "?");
                    let enabled = json_bool(p, "enabled");
                    let (running, pid, uptime) = gateway_status(p);

                    // Apply filter
                    match input.filter.as_deref() {
                        Some("running") if !running => continue,
                        Some("stopped") if running => continue,
                        Some("enabled") if !enabled => continue,
                        Some("disabled") if enabled => continue,
                        _ => {}
                    }

                    let state = if running { "RUNNING" } else { "STOPPED" };
                    let en = if enabled { "enabled" } else { "disabled" };
                    let cfg = p.get("config").unwrap_or(&serde_json::Value::Null);
                    let provider = json_str(cfg, "provider", "-");
                    let model = json_str(cfg, "model", "-");

                    lines.push(format!(
                        "- **{name}** ({id}) [{state}] {pid} {uptime} ({en}) provider={provider} model={model}"
                    ));
                }

                if lines.is_empty() {
                    Ok(ToolResult::ok("No profiles match the filter."))
                } else {
                    Ok(ToolResult::ok(format!(
                        "{} profiles:\n{}",
                        lines.len(),
                        lines.join("\n")
                    )))
                }
            }
            Err(e) => Ok(ToolResult::fail(format!("Failed to list profiles: {e}"))),
        }
    }
}

// ── admin_profile_status ───────────────────────────────────────────────

#[async_trait]
impl Tool for ProfileStatusTool {
    fn name(&self) -> &str {
        "admin_profile_status"
    }
    fn description(&self) -> &str {
        "Get detailed status for a single profile: PID, uptime, channels, provider, model, enabled."
    }
    fn input_schema(&self) -> serde_json::Value {
        profile_id_schema("Profile ID")
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: ProfileIdInput = parse_input(args)?;
        let res = self
            .ctx
            .get(&format!("/api/admin/profiles/{}", input.profile_id))
            .await;
        Ok(pretty_json_result(
            res,
            "Failed to get profile status",
            "{}",
        ))
    }
}

// ── admin_start_profile / admin_stop_profile / admin_restart_profile ──

/// One gateway lifecycle action (`start`, `stop` or `restart`) on a profile.
pub(crate) struct ProfileActionTool {
    ctx: Arc<AdminApiContext>,
    name: &'static str,
    description: &'static str,
    /// Path segment after `/api/admin/profiles/{id}/`; also the verb in errors.
    action: &'static str,
    /// Message shown when the API response carries none.
    done: &'static str,
}

impl ProfileActionTool {
    pub fn start(ctx: Arc<AdminApiContext>) -> Self {
        Self {
            ctx,
            name: "admin_start_profile",
            description: "Start a gateway for the given profile.",
            action: "start",
            done: "Started",
        }
    }

    pub fn stop(ctx: Arc<AdminApiContext>) -> Self {
        Self {
            ctx,
            name: "admin_stop_profile",
            description: "Stop a running gateway for the given profile.",
            action: "stop",
            done: "Stopped",
        }
    }

    pub fn restart(ctx: Arc<AdminApiContext>) -> Self {
        Self {
            ctx,
            name: "admin_restart_profile",
            description: "Restart a gateway (stop then start).",
            action: "restart",
            done: "Restarted",
        }
    }
}

#[async_trait]
impl Tool for ProfileActionTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        self.description
    }
    fn input_schema(&self) -> serde_json::Value {
        profile_id_schema(&format!("Profile ID to {}", self.action))
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: ProfileIdInput = parse_input(args)?;
        let path = format!("/api/admin/profiles/{}/{}", input.profile_id, self.action);
        match self.ctx.post(&path, None).await {
            Ok(resp) => {
                let msg = json_str(&resp, "message", self.done);
                Ok(ToolResult::ok(format!(
                    "Gateway '{}': {msg}",
                    input.profile_id
                )))
            }
            Err(e) => Ok(ToolResult::fail(format!(
                "Failed to {} '{}': {e}",
                self.action, input.profile_id
            ))),
        }
    }
}

// ── admin_enable_profile ───────────────────────────────────────────────

#[derive(Deserialize)]
struct EnableInput {
    profile_id: String,
    enabled: bool,
}

#[async_trait]
impl Tool for EnableProfileTool {
    fn name(&self) -> &str {
        "admin_enable_profile"
    }
    fn description(&self) -> &str {
        "Enable or disable auto-start for a profile."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "profile_id": { "type": "string", "description": "Profile ID" },
                "enabled": { "type": "boolean", "description": "true to enable auto-start, false to disable" }
            },
            "required": ["profile_id", "enabled"]
        })
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: EnableInput = parse_input(args)?;

        let body = serde_json::json!({ "enabled": input.enabled });
        match self
            .ctx
            .put(&format!("/api/admin/profiles/{}", input.profile_id), &body)
            .await
        {
            Ok(_) => {
                let state = if input.enabled { "enabled" } else { "disabled" };
                Ok(ToolResult::ok(format!(
                    "Profile '{}' auto-start {}.",
                    input.profile_id, state
                )))
            }
            Err(e) => Ok(ToolResult::fail(format!(
                "Failed to update '{}': {e}",
                input.profile_id
            ))),
        }
    }
}

// ── admin_update_profile ──────────────────────────────────────────────

#[derive(Deserialize)]
struct UpdateProfileInput {
    profile_id: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    max_iterations: Option<u32>,
    #[serde(default)]
    max_history: Option<usize>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    email: Option<serde_json::Value>,
    #[serde(default)]
    env_vars: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default = "default_true")]
    restart: bool,
}

fn default_true() -> bool {
    true
}

#[async_trait]
impl Tool for UpdateProfileTool {
    fn name(&self) -> &str {
        "admin_update_profile"
    }
    fn description(&self) -> &str {
        "Update a profile's configuration: model, provider, system prompt, etc. By default restarts the gateway to apply changes."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "profile_id": { "type": "string", "description": "Profile ID to update" },
                "provider": { "type": "string", "description": "LLM provider name (e.g. moonshot, deepseek, openai, anthropic, gemini)" },
                "model": { "type": "string", "description": "Model name (e.g. kimi-2.5, deepseek-chat, gpt-4o)" },
                "base_url": { "type": "string", "description": "Custom API base URL" },
                "api_key_env": { "type": "string", "description": "Environment variable name for API key" },
                "system_prompt": { "type": "string", "description": "Custom system prompt for the gateway" },
                "max_iterations": { "type": "integer", "description": "Max LLM-loop iterations per message; 0 means unlimited" },
                "max_history": { "type": "integer", "description": "Max conversation history messages" },
                "name": { "type": "string", "description": "Display name for the profile" },
                "enabled": { "type": "boolean", "description": "Enable/disable auto-start" },
                "email": {
                    "type": "object",
                    "description": "Email sending config. For SMTP: {provider:'smtp', smtp_host, smtp_port, username, password, from_address}. For Feishu: {provider:'feishu', feishu_app_id, feishu_app_secret, feishu_from_address}.",
                    "properties": {
                        "provider": { "type": "string", "enum": ["smtp", "feishu"], "description": "Email provider type" },
                        "smtp_host": { "type": "string", "description": "SMTP server hostname (e.g. smtp.gmail.com)" },
                        "smtp_port": { "type": "integer", "description": "SMTP port (465 for TLS, 587 for STARTTLS)" },
                        "username": { "type": "string", "description": "SMTP login username" },
                        "password": { "type": "string", "description": "SMTP password (app password for Gmail)" },
                        "password_env": { "type": "string", "description": "Env var name holding SMTP password (legacy, prefer 'password')" },
                        "from_address": { "type": "string", "description": "Sender email address" },
                        "feishu_app_id": { "type": "string", "description": "Feishu app ID" },
                        "feishu_app_secret": { "type": "string", "description": "Feishu app secret" },
                        "feishu_from_address": { "type": "string", "description": "Feishu sender email address" }
                    }
                },
                "env_vars": {
                    "type": "object",
                    "description": "Environment variables to set (e.g. SMTP_PASSWORD, API keys). Keys are var names, values are secrets.",
                    "additionalProperties": { "type": "string" }
                },
                "restart": { "type": "boolean", "description": "Auto-restart gateway after update (default true)", "default": true }
            },
            "required": ["profile_id"]
        })
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: UpdateProfileInput = parse_input(args)?;

        // Auto-detect provider from model name when provider is not explicitly set
        let provider = input.provider.clone().or_else(|| {
            input
                .model
                .as_deref()
                .and_then(octos_llm::registry::detect_provider)
                .map(String::from)
        });

        // Build the update body and change summary in a single pass
        let mut body = serde_json::Map::new();
        let mut config = serde_json::Map::new();
        let mut gateway = serde_json::Map::new();
        let mut changes = Vec::new();

        macro_rules! set_field {
            ($map:expr, $key:literal, $opt:expr, show) => {
                if let Some(ref v) = $opt {
                    $map.insert($key.into(), serde_json::json!(v));
                    changes.push(format!("{}={v}", $key));
                }
            };
            ($map:expr, $key:literal, $opt:expr, mask $tag:literal) => {
                if let Some(ref v) = $opt {
                    $map.insert($key.into(), serde_json::json!(v));
                    changes.push(format!("{}={}", $key, $tag));
                }
            };
        }

        set_field!(config, "provider", provider, show);
        set_field!(config, "model", input.model, show);
        set_field!(body, "name", input.name, show);
        set_field!(body, "enabled", input.enabled, show);
        set_field!(gateway, "system_prompt", input.system_prompt, mask "<updated>");
        set_field!(gateway, "max_iterations", input.max_iterations, show);
        set_field!(gateway, "max_history", input.max_history, show);
        set_field!(config, "base_url", input.base_url, mask "<updated>");
        set_field!(config, "api_key_env", input.api_key_env, mask "<updated>");
        if let Some(ref email) = input.email {
            config.insert("email".into(), email.clone());
            changes.push("email=<configured>".into());
        }
        if let Some(ref env_vars) = input.env_vars {
            config.insert(
                "env_vars".into(),
                serde_json::Value::Object(env_vars.clone()),
            );
            changes.push("env_vars=<updated>".into());
        }
        if !gateway.is_empty() {
            config.insert("gateway".into(), serde_json::Value::Object(gateway));
        }
        if !config.is_empty() {
            body.insert("config".into(), serde_json::Value::Object(config));
        }

        if body.is_empty() {
            return Ok(ToolResult::fail(
                "No fields to update. Specify at least one field (provider, model, name, etc.).",
            ));
        }

        let body_value = serde_json::Value::Object(body);
        match self
            .ctx
            .put(
                &format!("/api/admin/profiles/{}", input.profile_id),
                &body_value,
            )
            .await
        {
            Ok(_) => {
                let mut msg = format!(
                    "Profile '{}' updated: {}",
                    input.profile_id,
                    changes.join(", ")
                );

                // Auto-restart if requested
                if input.restart {
                    match self
                        .ctx
                        .post(
                            &format!("/api/admin/profiles/{}/restart", input.profile_id),
                            None,
                        )
                        .await
                    {
                        Ok(_) => msg.push_str(". Gateway restarted."),
                        Err(e) => msg.push_str(&format!(". Restart failed: {e}")),
                    }
                }

                Ok(ToolResult::ok(msg))
            }
            Err(e) => Ok(ToolResult::fail(format!(
                "Failed to update '{}': {e}",
                input.profile_id
            ))),
        }
    }
}
