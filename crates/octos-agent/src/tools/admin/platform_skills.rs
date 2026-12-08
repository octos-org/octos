//! Platform skills: server-level OminiX ASR/TTS engine management via ominix-api.
//!
//! Actions: status, health, start, stop, restart, logs, models, download_model,
//!          install, remove.

use async_trait::async_trait;
use eyre::Result;
use serde::Deserialize;

use super::{Tool, ToolResult, admin_tool_struct, json_str, parse_input, pretty_json_result};

admin_tool_struct!(pub(crate) PlatformSkillsTool);

#[derive(Deserialize)]
struct PlatformSkillsInput {
    action: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    lines: Option<usize>,
}

#[async_trait]
impl Tool for PlatformSkillsTool {
    fn name(&self) -> &str {
        "admin_platform_skills"
    }
    fn description(&self) -> &str {
        "Manage OminiX platform services — on-device ASR (speech-to-text) and TTS (text-to-speech) engines. Shared across all profiles.\n\
         Actions:\n\
         - status: List OminiX skills with installation, model, and backend health info\n\
         - health: Detailed backend health check for a service (name required)\n\
         - start: Start the OminiX engine service via launchd\n\
         - stop: Stop the OminiX engine service\n\
         - restart: Restart the OminiX engine service\n\
         - logs: View recent OminiX engine log output (optional: lines, default 50)\n\
         - models: List platform-enabled models with download status\n\
         - available_models: List ALL ominix-api models (to see what can be enabled)\n\
         - enable_model: Add a model to octos platform allowlist (model_id + role required)\n\
         - disable_model: Remove a model from octos platform allowlist (model_id required)\n\
         - download_model: Download a model by model_id (e.g. 'qwen3-asr-1.7b', 'qwen3-tts')\n\
         - remove_model: Remove a downloaded model by model_id\n\
         - install: Bootstrap an OminiX skill binary\n\
         - remove: Uninstall an OminiX skill"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["status", "health", "start", "stop", "restart", "logs",
                             "models", "available_models", "enable_model", "disable_model",
                             "download_model", "remove_model",
                             "install", "remove"],
                    "description": "Action to perform on OminiX platform skills (ASR/TTS engine)"
                },
                "name": {
                    "type": "string",
                    "description": "Service name (e.g. 'ominix-api', 'asr'). Required for health/install/remove."
                },
                "model_id": {
                    "type": "string",
                    "description": "Model identifier for download_model/remove_model/enable_model/disable_model (e.g. 'qwen3-asr-1.7b', 'qwen3-tts')"
                },
                "role": {
                    "type": "string",
                    "description": "Model role for enable_model (e.g. 'asr', 'tts')"
                },
                "lines": {
                    "type": "integer",
                    "description": "Number of log lines to return (for 'logs' action, default 50, max 200)"
                }
            },
            "required": ["action"]
        })
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: PlatformSkillsInput = parse_input(args)?;
        let req_name = |act: &str| {
            input
                .name
                .as_deref()
                .ok_or_else(|| eyre::eyre!("'name' is required for {act}"))
        };
        let req_model = |act: &str| {
            input
                .model_id
                .as_deref()
                .ok_or_else(|| eyre::eyre!("'model_id' is required for {act}"))
        };

        let (res, err_ctx) = match input.action.as_str() {
            "status" => (
                self.ctx.get("/api/admin/platform-skills").await,
                "Failed to get platform skills status",
            ),
            "health" => {
                let path = format!("/api/admin/platform-skills/{}/health", req_name("health")?);
                (self.ctx.get(&path).await, "Health check failed")
            }
            "start" | "stop" | "restart" => {
                let path = format!("/api/admin/platform-skills/ominix-api/{}", input.action);
                return Ok(match self.ctx.post(&path, None).await {
                    Ok(resp) => ToolResult::ok(json_str(&resp, "message", "Done").to_string()),
                    Err(e) => {
                        ToolResult::fail(format!("Failed to {} ominix-api: {e}", input.action))
                    }
                });
            }
            "logs" => {
                let lines = input.lines.unwrap_or(50).min(200);
                let path = format!("/api/admin/platform-skills/ominix-api/logs?lines={lines}");
                (self.ctx.get(&path).await, "Failed to get logs")
            }
            "install" => {
                let path = format!(
                    "/api/admin/platform-skills/{}/install",
                    req_name("install")?
                );
                (self.ctx.post(&path, None).await, "Install failed")
            }
            "remove" => {
                let path = format!("/api/admin/platform-skills/{}", req_name("remove")?);
                (self.ctx.delete(&path).await, "Remove failed")
            }
            "models" => (
                self.ctx
                    .get("/api/admin/platform-skills/ominix-api/models")
                    .await,
                "Failed to get model catalog",
            ),
            "available_models" => (
                self.ctx
                    .get("/api/admin/platform-skills/ominix-api/models/available")
                    .await,
                "Failed to get available models",
            ),
            act @ ("download_model" | "remove_model" | "disable_model") => {
                let (suffix, err) = match act {
                    "download_model" => ("download", "Download failed"),
                    "remove_model" => ("remove", "Remove model failed"),
                    _ => ("disable", "Disable model failed"),
                };
                let body = serde_json::json!({ "model_id": req_model(act)? });
                let path = format!("/api/admin/platform-skills/ominix-api/models/{suffix}");
                (self.ctx.post(&path, Some(&body)).await, err)
            }
            "enable_model" => {
                let model_id = req_model("enable_model")?;
                let role = input.role.as_deref().ok_or_else(|| {
                    eyre::eyre!("'role' is required for enable_model (e.g. 'asr', 'tts')")
                })?;
                let body = serde_json::json!({ "model_id": model_id, "role": role });
                (
                    self.ctx
                        .post(
                            "/api/admin/platform-skills/ominix-api/models/enable",
                            Some(&body),
                        )
                        .await,
                    "Enable model failed",
                )
            }
            other => {
                return Ok(ToolResult::fail(format!(
                    "Unknown action: {other}. Use: status, health, start, stop, restart, logs, models, available_models, enable_model, disable_model, download_model, remove_model, install, remove."
                )));
            }
        };
        Ok(pretty_json_result(res, err_ctx, ""))
    }
}
