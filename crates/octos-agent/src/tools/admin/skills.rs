//! Per-profile skill management (install/remove GitHub skills for a profile).

use async_trait::async_trait;
use eyre::Result;
use serde::Deserialize;

use super::{Tool, ToolResult, admin_tool_struct, parse_input, pretty_json_result};

admin_tool_struct!(pub ManageSkillsTool);

#[derive(Deserialize)]
struct ManageSkillsInput {
    action: String,
    profile_id: String,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    branch: Option<String>,
}

#[async_trait]
impl Tool for ManageSkillsTool {
    fn name(&self) -> &str {
        "admin_manage_skills"
    }
    fn description(&self) -> &str {
        "Manage customer-installed skills for exactly one profile or sub-account: list installed skills, install from GitHub (user/repo), or remove by name."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "install", "remove"],
                    "description": "Action to perform"
                },
                "profile_id": {
                    "type": "string",
                    "description": "Profile ID to manage skills for"
                },
                "repo": {
                    "type": "string",
                    "description": "GitHub path user/repo (required for install)"
                },
                "name": {
                    "type": "string",
                    "description": "Skill name (required for remove)"
                },
                "force": {
                    "type": "boolean",
                    "description": "Overwrite existing skills (for install)"
                },
                "branch": {
                    "type": "string",
                    "description": "Git branch (default: main)"
                }
            },
            "required": ["action", "profile_id"]
        })
    }
    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: ManageSkillsInput = parse_input(args)?;
        let base = format!("/api/admin/profiles/{}/skills", input.profile_id);
        let (res, err_ctx) = match input.action.as_str() {
            "list" => (self.ctx.get(&base).await, "Failed to list skills"),
            "install" => {
                let repo = input
                    .repo
                    .as_deref()
                    .ok_or_else(|| eyre::eyre!("repo is required for install"))?;
                let body = serde_json::json!({
                    "repo": repo,
                    "force": input.force,
                    "branch": input.branch.as_deref().unwrap_or("main"),
                });
                (self.ctx.post(&base, Some(&body)).await, "Install failed")
            }
            "remove" => {
                let name = input
                    .name
                    .as_deref()
                    .ok_or_else(|| eyre::eyre!("name is required for remove"))?;
                (
                    self.ctx.delete(&format!("{base}/{name}")).await,
                    "Remove failed",
                )
            }
            other => {
                return Ok(ToolResult::fail(format!(
                    "Unknown action: {other}. Use list, install, or remove."
                )));
            }
        };
        Ok(pretty_json_result(res, err_ctx, ""))
    }
}
