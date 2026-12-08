//! System monitoring tools: health, metrics, logs, watchdog, provider metrics.

use async_trait::async_trait;
use eyre::Result;
use serde::Deserialize;

use super::{
    ProfileIdInput, Tool, ToolResult, admin_tool_struct, empty_schema, format_duration, json_bool,
    json_str, json_u64, parse_input, pretty_json_result, profile_id_schema,
};

admin_tool_struct!(
    pub(crate) ViewLogsTool,
    pub(crate) SystemHealthTool,
    pub(crate) ProviderMetricsTool,
    pub(crate) ManageWatchdogTool,
    pub(crate) SystemMetricsTool,
    pub(crate) ViewSessionsTool,
    pub(crate) CronStatusTool,
    pub(crate) CheckConfigTool,
);

fn gb(bytes: u64) -> f64 {
    bytes as f64 / 1_073_741_824.0
}

fn pct_used(used: u64, total: u64) -> f64 {
    if total > 0 {
        (used as f64 / total as f64) * 100.0
    } else {
        0.0
    }
}

fn default_thirty() -> usize {
    30
}

// ── admin_view_logs ────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ViewLogsInput {
    profile_id: String,
    #[serde(default = "default_thirty")]
    lines: usize,
}

#[async_trait]
impl Tool for ViewLogsTool {
    fn name(&self) -> &str {
        "admin_view_logs"
    }
    fn description(&self) -> &str {
        "View recent log output from a running gateway. Streams SSE log events for up to 3 seconds and returns up to N lines (default 30, max 100)."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "profile_id": { "type": "string", "description": "Profile ID" },
                "lines": { "type": "integer", "description": "Number of log lines to collect (default 30, max 100)" }
            },
            "required": ["profile_id"]
        })
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: ViewLogsInput = parse_input(args)?;
        let max_lines = input.lines.min(100);

        // Connect to SSE log stream
        let url = format!(
            "{}/api/admin/profiles/{}/logs?token={}",
            self.ctx.serve_url, input.profile_id, self.ctx.admin_token
        );

        let resp = match self.ctx.http.get(&url).send().await {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolResult::fail(format!(
                    "Failed to connect to log stream: {e}"
                )));
            }
        };

        if !resp.status().is_success() {
            return Ok(ToolResult::fail(format!(
                "Gateway '{}' is not running or logs unavailable.",
                input.profile_id
            )));
        }

        // Read SSE events for up to 3 seconds
        let mut lines_collected = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);

        let mut stream = resp.bytes_stream();
        use futures::StreamExt;
        let mut buffer = String::new();

        loop {
            if lines_collected.len() >= max_lines {
                break;
            }
            tokio::select! {
                chunk = stream.next() => {
                    match chunk {
                        Some(Ok(bytes)) => {
                            buffer.push_str(&String::from_utf8_lossy(&bytes));
                            while let Some(pos) = buffer.find('\n') {
                                let line = buffer[..pos].trim().to_string();
                                buffer = buffer[pos + 1..].to_string();
                                if let Some(data) = line.strip_prefix("data:") {
                                    let data = data.trim();
                                    if !data.is_empty() {
                                        lines_collected.push(data.to_string());
                                        if lines_collected.len() >= max_lines {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        Some(Err(_)) | None => break,
                    }
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }

        if lines_collected.is_empty() {
            Ok(ToolResult::ok(format!(
                "No log output from '{}' in the last 3 seconds.",
                input.profile_id
            )))
        } else {
            Ok(ToolResult::ok(format!(
                "{} log lines from '{}':\n{}",
                lines_collected.len(),
                input.profile_id,
                lines_collected.join("\n")
            )))
        }
    }
}

// ── admin_system_health ────────────────────────────────────────────────

#[async_trait]
impl Tool for SystemHealthTool {
    fn name(&self) -> &str {
        "admin_system_health"
    }
    fn description(&self) -> &str {
        "Get system-wide health: total profiles, running/stopped counts, server uptime."
    }
    fn input_schema(&self) -> serde_json::Value {
        empty_schema()
    }
    async fn execute(&self, _args: &serde_json::Value) -> Result<ToolResult> {
        match self.ctx.get("/api/admin/overview").await {
            Ok(overview) => {
                let total = json_u64(&overview, "total_profiles");
                let running = json_u64(&overview, "running");
                let stopped = json_u64(&overview, "stopped");

                let mut out = format!(
                    "System Health:\n  Profiles: {total} total\n  Running: {running}, Stopped: {stopped}\n"
                );

                if let Some(profiles) = overview.get("profiles").and_then(|p| p.as_array()) {
                    let down: Vec<_> = profiles
                        .iter()
                        .filter(|p| {
                            json_bool(p, "enabled")
                                && !p.get("status").is_some_and(|s| json_bool(s, "running"))
                        })
                        .collect();
                    if !down.is_empty() {
                        out.push_str("\n  WARNING: Some enabled profiles are not running!\n");
                        for p in &down {
                            out.push_str(&format!(
                                "    - {} ({})\n",
                                json_str(p, "name", "?"),
                                json_str(p, "id", "?")
                            ));
                        }
                    }
                }

                Ok(ToolResult::ok(out))
            }
            Err(e) => Ok(ToolResult::fail(format!(
                "Failed to get system health: {e}"
            ))),
        }
    }
}

// ── admin_provider_metrics ─────────────────────────────────────────────

#[async_trait]
impl Tool for ProviderMetricsTool {
    fn name(&self) -> &str {
        "admin_provider_metrics"
    }
    fn description(&self) -> &str {
        "Read provider QoS metrics (latency, error rate, token usage) for a profile."
    }
    fn input_schema(&self) -> serde_json::Value {
        profile_id_schema("Profile ID")
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: ProfileIdInput = parse_input(args)?;

        let endpoint = format!("/api/admin/profiles/{}/metrics", input.profile_id);
        let metrics = match self.ctx.get(&endpoint).await {
            Ok(metrics) => metrics,
            Err(error) => {
                let detail = format!(
                    "admin_provider_metrics GET {endpoint} for profile '{}': {error:#}",
                    input.profile_id
                );
                let detail = if self.ctx.admin_token.is_empty() {
                    detail
                } else {
                    detail.replace(&self.ctx.admin_token, "[REDACTED]")
                };
                return Err(eyre::eyre!(detail));
            }
        };
        Ok(ToolResult::ok(
            serde_json::to_string_pretty(&metrics).unwrap_or_else(|_| "{}".into()),
        ))
    }
}

// ── admin_manage_watchdog ──────────────────────────────────────────────

#[derive(Deserialize)]
struct WatchdogInput {
    action: String,
}

#[async_trait]
impl Tool for ManageWatchdogTool {
    fn name(&self) -> &str {
        "admin_manage_watchdog"
    }
    fn description(&self) -> &str {
        "Check or toggle watchdog auto-restart and proactive alerts. Actions: status, enable, disable."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["status", "enable", "disable"],
                    "description": "Action to perform"
                }
            },
            "required": ["action"]
        })
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: WatchdogInput = parse_input(args)?;

        match input.action.as_str() {
            "status" => Ok(pretty_json_result(
                self.ctx.get("/api/admin/monitor/status").await,
                "Failed",
                "{}",
            )),
            "enable" | "disable" => {
                let body = serde_json::json!({ "enabled": input.action == "enable" });
                Ok(
                    match self
                        .ctx
                        .post("/api/admin/monitor/watchdog", Some(&body))
                        .await
                    {
                        Ok(resp) => ToolResult::ok(json_str(&resp, "message", "Done").to_string()),
                        Err(e) => ToolResult::fail(format!("Failed: {e}")),
                    },
                )
            }
            other => Ok(ToolResult::fail(format!(
                "Unknown action '{other}'. Use: status, enable, disable."
            ))),
        }
    }
}

// ── admin_system_metrics ──────────────────────────────────────────────

#[async_trait]
impl Tool for SystemMetricsTool {
    fn name(&self) -> &str {
        "admin_system_metrics"
    }
    fn description(&self) -> &str {
        "Get system resource metrics: CPU usage, memory, swap, disk storage, and platform info."
    }
    fn input_schema(&self) -> serde_json::Value {
        empty_schema()
    }
    async fn execute(&self, _args: &serde_json::Value) -> Result<ToolResult> {
        let data = match self.ctx.get("/api/admin/system/metrics").await {
            Ok(d) => d,
            Err(e) => {
                return Ok(ToolResult::fail(format!(
                    "Failed to get system metrics: {e}"
                )));
            }
        };
        let mut out = String::new();

        if let Some(cpu) = data.get("cpu") {
            let usage = cpu
                .get("usage_percent")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let cores = json_u64(cpu, "core_count");
            let brand = json_str(cpu, "brand", "unknown");
            out.push_str(&format!(
                "CPU: {brand}\n  Usage: {usage:.1}% ({cores} cores)\n"
            ));
        }

        if let Some(mem) = data.get("memory") {
            let (total, used, avail) = (
                json_u64(mem, "total_bytes"),
                json_u64(mem, "used_bytes"),
                json_u64(mem, "available_bytes"),
            );
            out.push_str(&format!(
                "\nMemory: {:.1} GB used / {:.1} GB total ({:.0}%)\n  Available: {:.1} GB\n",
                gb(used),
                gb(total),
                pct_used(used, total),
                gb(avail),
            ));
        }

        if let Some(swap) = data.get("swap") {
            let total = json_u64(swap, "total_bytes");
            if total > 0 {
                out.push_str(&format!(
                    "\nSwap: {:.1} GB used / {:.1} GB total\n",
                    gb(json_u64(swap, "used_bytes")),
                    gb(total),
                ));
            }
        }

        if let Some(disks) = data.get("disks").and_then(|v| v.as_array()) {
            out.push_str("\nStorage:\n");
            for d in disks {
                let mount = json_str(d, "mount_point", "?");
                let (total, used, avail) = (
                    json_u64(d, "total_bytes"),
                    json_u64(d, "used_bytes"),
                    json_u64(d, "available_bytes"),
                );
                out.push_str(&format!(
                    "  {mount}: {:.1} GB used / {:.1} GB total ({:.0}%), {:.1} GB free\n",
                    gb(used),
                    gb(total),
                    pct_used(used, total),
                    gb(avail),
                ));
            }
        }

        if let Some(plat) = data.get("platform") {
            let host = json_str(plat, "hostname", "?");
            let os = json_str(plat, "os", "?");
            let ver = json_str(plat, "os_version", "?");
            let uptime = plat
                .get("uptime_secs")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            out.push_str(&format!(
                "\nPlatform: {os} {ver} ({host})\n  Uptime: {}\n",
                format_duration(uptime)
            ));
        }

        Ok(ToolResult::ok(out))
    }
}

// ── admin_view_sessions ──────────────────────────────────────────────

#[derive(Deserialize)]
struct ViewSessionsInput {
    profile_id: String,
    /// If provided, read this specific session's messages. Otherwise list all sessions.
    #[serde(default)]
    session_key: Option<String>,
    /// Max messages to return when reading a session (default 30, max 100).
    #[serde(default = "default_thirty")]
    lines: usize,
}

#[async_trait]
impl Tool for ViewSessionsTool {
    fn name(&self) -> &str {
        "admin_view_sessions"
    }
    fn description(&self) -> &str {
        "List or read session history for a profile. Without session_key, lists all sessions. With session_key, returns recent messages from that session. Use this to diagnose conversation issues, check cron job results (system:cron_* sessions), or review tool call outcomes."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "profile_id": { "type": "string", "description": "Profile ID" },
                "session_key": { "type": "string", "description": "Session key to read (e.g. 'system:cron_abc123' or 'telegram:12345'). Omit to list all sessions." },
                "lines": { "type": "integer", "description": "Max messages to return when reading a session (default 30, max 100)" }
            },
            "required": ["profile_id"]
        })
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: ViewSessionsInput = parse_input(args)?;

        if let Some(ref key) = input.session_key {
            // Read specific session
            let max_lines = input.lines.min(100);
            // Simple percent-encode for query parameter
            let encoded_key: String = key
                .bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                        format!("{}", b as char)
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect();
            let url = format!(
                "/api/admin/profiles/{}/sessions/read?key={}&lines={}",
                input.profile_id, encoded_key, max_lines
            );
            let data = match self.ctx.get(&url).await {
                Ok(d) => d,
                Err(e) => return Ok(ToolResult::fail(format!("Failed to read session: {e}"))),
            };
            let mut out = format!(
                "Session '{key}' ({} total messages, showing last {}, updated: {}):\n\n",
                json_u64(&data, "total_messages"),
                json_u64(&data, "returned"),
                json_str(&data, "updated_at", "?")
            );
            if let Some(messages) = data.get("messages").and_then(|v| v.as_array()) {
                for msg in messages {
                    out.push_str(&format!(
                        "[{}] {}\n",
                        json_str(msg, "role", "?"),
                        json_str(msg, "content", "")
                    ));
                    if let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                        for tc in tcs {
                            out.push_str(&format!(
                                "  -> tool_call: {}({})\n",
                                json_str(tc, "name", "?"),
                                json_str(tc, "arguments", "")
                            ));
                        }
                    }
                }
            }
            Ok(ToolResult::ok(out))
        } else {
            // List all sessions
            let data = match self
                .ctx
                .get(&format!(
                    "/api/admin/profiles/{}/sessions",
                    input.profile_id
                ))
                .await
            {
                Ok(d) => d,
                Err(e) => return Ok(ToolResult::fail(format!("Failed to list sessions: {e}"))),
            };
            let mut out = format!(
                "{} sessions for '{}':\n\n",
                json_u64(&data, "count"),
                input.profile_id
            );
            if let Some(sessions) = data.get("sessions").and_then(|v| v.as_array()) {
                for s in sessions {
                    out.push_str(&format!(
                        "  {} — {} msgs, {}KB, modified: {}\n",
                        json_str(s, "key", "?"),
                        json_u64(s, "messages"),
                        json_u64(s, "size_bytes") / 1024,
                        json_str(s, "modified", "?")
                    ));
                }
            }
            Ok(ToolResult::ok(out))
        }
    }
}

// ── admin_cron_status ───────────────────────────────────────────────

#[async_trait]
impl Tool for CronStatusTool {
    fn name(&self) -> &str {
        "admin_cron_status"
    }
    fn description(&self) -> &str {
        "List cron jobs for a profile with schedule, last run time, last status, and next fire time. Use to diagnose missed or failed cron jobs."
    }
    fn input_schema(&self) -> serde_json::Value {
        profile_id_schema("Profile ID")
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: ProfileIdInput = parse_input(args)?;

        let data = match self
            .ctx
            .get(&format!("/api/admin/profiles/{}/cron", input.profile_id))
            .await
        {
            Ok(d) => d,
            Err(e) => return Ok(ToolResult::fail(format!("Failed to get cron status: {e}"))),
        };
        let count = json_u64(&data, "count");
        if count == 0 {
            return Ok(ToolResult::ok(format!(
                "No cron jobs configured for '{}'.",
                input.profile_id
            )));
        }
        let mut out = format!("{count} cron jobs for '{}':\n\n", input.profile_id);
        if let Some(jobs) = data.get("jobs").and_then(|v| v.as_array()) {
            for j in jobs {
                let status_icon = if json_bool(j, "enabled") { "ON" } else { "OFF" };
                out.push_str(&format!(
                    "  [{status_icon}] {} (id: {})\n    Message: {}\n    Last run: {} — Status: {}\n    Next fire in: {}\n\n",
                    json_str(j, "name", "?"),
                    json_str(j, "id", "?"),
                    json_str(j, "message", "?"),
                    json_str(j, "last_run", "never"),
                    json_str(j, "last_status", "n/a"),
                    json_str(j, "next_in", "n/a")
                ));
            }
        }
        Ok(ToolResult::ok(out))
    }
}

// ── admin_check_config ──────────────────────────────────────────────

#[async_trait]
impl Tool for CheckConfigTool {
    fn name(&self) -> &str {
        "admin_check_config"
    }
    fn description(&self) -> &str {
        "Check a profile's runtime configuration: LLM provider, channels, email setup, env vars (names only), installed skills, and gateway status. Use to diagnose configuration issues."
    }
    fn input_schema(&self) -> serde_json::Value {
        profile_id_schema("Profile ID")
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: ProfileIdInput = parse_input(args)?;

        let data = match self
            .ctx
            .get(&format!(
                "/api/admin/profiles/{}/config-check",
                input.profile_id
            ))
            .await
        {
            Ok(d) => d,
            Err(e) => return Ok(ToolResult::fail(format!("Failed to check config: {e}"))),
        };
        let mut out = format!(
            "Config check for '{}' ({}):\n\n  Enabled: {}\n  Provider: {}, Model: {}\n",
            input.profile_id,
            json_str(&data, "name", "?"),
            json_bool(&data, "enabled"),
            json_str(&data, "provider", "?"),
            json_str(&data, "model", "?")
        );

        // Gateway status
        if let Some(gw) = data.get("gateway_status") {
            if json_bool(gw, "running") {
                let uptime_str = gw
                    .get("uptime_secs")
                    .and_then(|v| v.as_i64())
                    .map(format_duration)
                    .unwrap_or_else(|| "?".into());
                out.push_str(&format!("  Gateway: RUNNING (uptime: {uptime_str})\n"));
            } else {
                out.push_str("  Gateway: STOPPED\n");
            }
        }

        let str_list = |key: &str| {
            data.get(key)
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
        };
        let format_list = |items: &[&str]| {
            if items.is_empty() {
                "none".into()
            } else {
                items.join(", ")
            }
        };

        // Channels
        if let Some(ch_list) = str_list("channels") {
            out.push_str(&format!("  Channels: {}\n", format_list(&ch_list)));
        }

        // Email
        if let Some(email) = data.get("email") {
            if json_bool(email, "configured") {
                out.push_str("  Email (SMTP): CONFIGURED\n");
            } else {
                let missing: Vec<&str> = [
                    ("smtp_host", "host"),
                    ("username", "username"),
                    ("password", "password"),
                ]
                .into_iter()
                .filter_map(|(k, label)| (!json_bool(email, k)).then_some(label))
                .collect();
                out.push_str(&format!(
                    "  Email (SMTP): NOT CONFIGURED (missing: {})\n",
                    missing.join(", ")
                ));
            }
        }

        // Env vars
        if let Some(var_names) = str_list("env_vars") {
            out.push_str(&format!(
                "  Env vars: {} set ({})\n",
                var_names.len(),
                format_list(&var_names)
            ));
        }

        // Skills
        if let Some(skill_names) = str_list("installed_skills") {
            out.push_str(&format!("  Skills: {}\n", format_list(&skill_names)));
        }

        // Sessions & cron
        out.push_str(&format!(
            "  Sessions: {} files\n  Cron jobs: {}\n",
            json_u64(&data, "sessions_count"),
            if json_bool(&data, "has_cron_jobs") {
                "yes"
            } else {
                "none"
            }
        ));

        Ok(ToolResult::ok(out))
    }
}
