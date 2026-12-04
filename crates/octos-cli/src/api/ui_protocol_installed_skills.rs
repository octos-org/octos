use octos_ui_protocol::ui_protocol::{MAX_TEXT_FRAME_BYTES, RpcError, RpcResponse};
use serde_json::{Value, json};

use octos_services::skills_manager::SkillEntry;

/// Keep the original list deliverable even if many packages provide a summary.
pub(super) fn list_result(
    id: &str,
    profile: &str,
    skills: Vec<SkillEntry>,
) -> Result<Value, RpcError> {
    let mut summaries = Vec::new();
    let mut rows = Vec::with_capacity(skills.len());
    for mut skill in skills {
        if let Some(text) = skill.description.take() {
            summaries.push((rows.len(), text));
        }
        let mut row =
            serde_json::to_value(skill).map_err(|e| RpcError::internal_error(e.to_string()))?;
        row["installed"] = true.into();
        row["status"] = "installed".into();
        rows.push(row);
    }
    let mut result = json!({"profile_id": profile, "count": rows.len(), "skills": rows});
    if !summaries.is_empty() {
        let envelope = RpcResponse::success(id, &result);
        let size = serde_json::to_vec(&envelope)
            .map_err(|e| RpcError::internal_error(e.to_string()))?
            .len();
        let mut remaining = MAX_TEXT_FRAME_BYTES.saturating_sub(size);
        for (index, text) in summaries {
            let cost = br#","description":"#.len()
                + serde_json::to_string(&text)
                    .map_err(|e| RpcError::internal_error(e.to_string()))?
                    .len();
            if cost <= remaining {
                remaining -= cost;
                result["skills"][index]["description"] = text.into();
            }
        }
    }
    Ok(result)
}
