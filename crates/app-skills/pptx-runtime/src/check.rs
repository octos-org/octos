//! One native check over a cycle: every measured problem in a single bounded list.
use crate::Context;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Findings returned inline; the full report is written to `output` when given.
const LISTED: usize = 40;

/// Whole-deck single-session review actions replaced by `check`. They stay
/// callable so existing skill text never hits "unknown action", but they do
/// not evaluate anything and never report a pass.
pub const RETIRED: &[&str] = &[
    "review_pack",
    "review_view",
    "review_submit",
    "review_merge",
    "evidence_record",
    "evidence_retarget",
];

pub fn retired(r: &Value) -> Value {
    let action = r["action"].as_str().unwrap_or_default();
    json!({"action":action,"status":"retired","evaluated":false,"quality_approved":false,
        "next":format!("{action} was retired and did not evaluate anything. Run {{\"action\":\"check\",\"cycle\":\"<attempt>/cycle.json\"}} for every native problem of the cycle; add \"record\":true once content and layout are settled.")})
}

pub fn check(ctx: &Context, r: &Value) -> Result<Value> {
    let cycle = crate::string(r, "cycle")?;
    let report = crate::qa::evaluate(ctx, cycle, &crate::qa::recorded_contract(ctx)?)?;
    // Record the retained constraints so the next attempt is held to them.
    if r["record"] == true {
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
    let mut result = json!({"action":"check","cycle":ctx.binding(ctx.path(cycle)?)?,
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
