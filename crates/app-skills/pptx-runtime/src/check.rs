//! One native check over a cycle: every measured problem in a single bounded list.
use crate::Context;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Findings returned inline; the full report is written to `output` when given.
const LISTED: usize = 40;

/// Actions from the retired page/evidence review chain. They stay callable and
/// answer with `check`, so existing skill text never hits "unknown action".
pub const ALIASES: &[&str] = &[
    "page_gate",
    "page_progress",
    "page_assemble",
    "page_workflow_prepare",
    "page_assignments",
    "page_dispatch",
    "page_publish",
    "page_review_submit",
    "page_repair_decide",
    "source_copy_review",
    "review_merge",
    "review_pack",
    "review_submit",
    "review_view",
    "review_preview",
    "compare",
    "evidence_init",
    "evidence_retarget",
    "evidence_record",
    "evidence_blocked",
    "evidence_status",
    "evidence_assembled",
    "assembly_review_submit",
];

pub fn check(ctx: &Context, r: &Value) -> Result<Value> {
    let requested = r["action"].as_str().unwrap_or("check");
    let Some(cycle) = r["cycle"].as_str() else {
        return Ok(
            json!({"action":"check","requested_action":requested,"status":"pass","findings":[],
            "quality_approved":false,
            "note":"No cycle was given, so there is nothing to measure. Run check with the cycle.json from the latest cycle to list every native problem at once."}),
        );
    };
    let report = crate::qa::evaluate(ctx, cycle, &crate::qa::recorded_contract(ctx)?)?;
    // Record the retained constraints so the next attempt is held to them.
    if requested == "evidence_record" || r["record"] == true {
        let mut history = if ctx.path(crate::qa::HISTORY)?.is_file() {
            ctx.json(crate::qa::HISTORY)?
        } else {
            json!({})
        };
        history["qa_contract"] = report["contract"].clone();
        ctx.replace_json(crate::qa::HISTORY, &history)?;
    }
    let open: Vec<&Value> = report["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["status"] != "pass")
        .collect();
    let mut by_code = BTreeMap::<&str, usize>::new();
    for f in &open {
        *by_code
            .entry(f["code"].as_str().unwrap_or("unknown"))
            .or_default() += 1;
    }
    let mut result = json!({"action":"check","requested_action":requested,"cycle":ctx.binding(ctx.path(cycle)?)?,
        "status":report["status"],"failed":report["failed"],"unknown":report["unknown"],
        "diagnosis":report["diagnosis"],"by_code":by_code,
        "findings":open.iter().take(LISTED).collect::<Vec<_>>(),
        "omitted_findings":open.len().saturating_sub(LISTED),"quality_approved":false,
        "next":"Fix every listed problem in one patch, run one new cycle, then check again. Measurements do not judge design; look at the review overview for visual issues."});
    if let Some(path) = r["output"].as_str() {
        result["report"] = ctx.binding(ctx.write_json(path, &report)?)?;
    }
    Ok(result)
}
