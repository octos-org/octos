//! Built-in `update_plan` tool for structured multi-step progress tracking and
//! compaction-resistant `<current-plan>` continuity.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use eyre::{Result, bail, eyre};
use octos_kernel::{Output, PlanItem, Tools, TurnEvent};
use octos_llm::{ToolCall, ToolSpec};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::Hook;

const MAX_PLAN_ITEMS: usize = 64;

pub(crate) fn update_plan_spec() -> ToolSpec {
    ToolSpec {
        name: "update_plan".into(),
        description: "Update the structured multi-step execution plan for the current task. \
            Provide an optional brief `explanation` and the full ordered `plan` list of steps \
            with status `pending`, `in_progress` (at most one), or `completed`. \
            The active plan is surfaced to the user and preserved across context compactions."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "explanation": {
                    "type": "string",
                    "description": "Optional brief explanation of why the plan changed."
                },
                "plan": {
                    "type": "array",
                    "description": "Full ordered list of plan steps.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "step": {
                                "type": "string",
                                "description": "Concise description of the step."
                            },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "completed"]
                            }
                        },
                        "required": ["step", "status"]
                    }
                }
            },
            "required": ["plan"]
        }),
    }
}

pub(crate) fn parse_plan_args(args: &Value) -> Result<(Option<String>, Vec<PlanItem>)> {
    let obj = args
        .as_object()
        .ok_or_else(|| eyre!("update_plan arguments must be a JSON object"))?;
    let explanation = obj
        .get("explanation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let raw_plan = obj
        .get("plan")
        .and_then(Value::as_array)
        .ok_or_else(|| eyre!("update_plan requires a `plan` array"))?;
    if raw_plan.is_empty() || raw_plan.len() > MAX_PLAN_ITEMS {
        bail!("`plan` must contain 1..={MAX_PLAN_ITEMS} items");
    }
    let mut items = Vec::with_capacity(raw_plan.len());
    let mut in_progress_count = 0usize;
    for (idx, entry) in raw_plan.iter().enumerate() {
        let item_obj = entry
            .as_object()
            .ok_or_else(|| eyre!("plan[{idx}] must be an object"))?;
        let step = item_obj
            .get("step")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| eyre!("plan[{idx}] requires a non-empty `step` string"))?
            .to_string();
        let status = item_obj
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .ok_or_else(|| eyre!("plan[{idx}] requires a `status` string"))?;
        match status {
            "pending" | "completed" => {}
            "in_progress" => in_progress_count += 1,
            other => {
                bail!(
                    "plan[{idx}] has invalid status `{other}`; expected pending, in_progress, or completed"
                )
            }
        }
        items.push(PlanItem {
            step,
            status: status.to_string(),
        });
    }
    if in_progress_count > 1 {
        bail!("at most one plan item may be `in_progress` at a time (got {in_progress_count})");
    }
    Ok((explanation, items))
}

/// Render the session's active checklist into a deterministic compaction tag
/// so anti-amnesia summaries preserve remaining steps across long turns.
pub(crate) fn render_plan_tag(plan: &[PlanItem]) -> String {
    if plan.is_empty() {
        return String::new();
    }
    let mut out = String::from("<current-plan>\n");
    for item in plan {
        let mark = match item.status.as_str() {
            "completed" => "[x]",
            "in_progress" => "[>]",
            _ => "[ ]",
        };
        out.push_str(mark);
        out.push(' ');
        out.push_str(&item.step);
        out.push('\n');
    }
    out.push_str("</current-plan>");
    out
}

/// Session-scoped `update_plan` tool. Kept non-`read_only` so sequential plan
/// updates stay strictly ordered, while exempted from approval prompts.
pub(crate) struct PlanTool<'a> {
    pub(crate) spec: ToolSpec,
    pub(crate) plan: Arc<Mutex<Vec<PlanItem>>>,
    pub(crate) host: &'a dyn Hook,
}

#[async_trait]
impl Tools for PlanTool<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![self.spec.clone()]
    }

    async fn run(&self, call: &ToolCall, _cancel: &CancellationToken) -> Output {
        let (explanation, items) = match parse_plan_args(&call.arguments) {
            Ok(parsed) => parsed,
            Err(err) => return Output::error(err.to_string()),
        };
        let total = items.len();
        let completed = items.iter().filter(|i| i.status == "completed").count();
        let in_progress = items.iter().filter(|i| i.status == "in_progress").count();
        *self.plan.lock().unwrap_or_else(|e| e.into_inner()) = items.clone();
        self.host.event(TurnEvent::PlanUpdated {
            explanation,
            plan: items,
        });
        super::Output::text(format!(
            "Plan updated ({completed}/{total} completed, {in_progress} in_progress)."
        ))
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_plan_validates_statuses_and_single_in_progress() {
        let ok = parse_plan_args(&json!({
            "explanation": "Initial plan",
            "plan": [
                { "step": "Read modules", "status": "completed" },
                { "step": "Implement fix", "status": "in_progress" },
                { "step": "Run tests", "status": "pending" }
            ]
        }))
        .unwrap();
        assert_eq!(ok.0.as_deref(), Some("Initial plan"));
        assert_eq!(ok.1.len(), 3);
        let tag = render_plan_tag(&ok.1);
        assert!(tag.contains("[x] Read modules"));
        assert!(tag.contains("[>] Implement fix"));
        assert!(tag.contains("[ ] Run tests"));

        // Reject multiple in_progress items.
        let err = parse_plan_args(&json!({
            "plan": [
                { "step": "A", "status": "in_progress" },
                { "step": "B", "status": "in_progress" }
            ]
        }))
        .unwrap_err();
        assert!(err.to_string().contains("at most one"));

        // Reject invalid status.
        let err = parse_plan_args(&json!({
            "plan": [{ "step": "A", "status": "blocked" }]
        }))
        .unwrap_err();
        assert!(err.to_string().contains("invalid status"));
    }
}
