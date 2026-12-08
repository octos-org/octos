//! A frozen, independent visual verification route for explicitly unsupported
//! measurements. Native failures remain authoritative and are never overwritten.
use crate::{Context, string};
use anyhow::Context as _;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
pub const PLAN_PATH: &str = ".octos/pptx-verification-plan.json";
pub fn load_plan(ctx: &Context) -> Result<Value> {
    if ctx.path(PLAN_PATH)?.exists() {
        ctx.json(PLAN_PATH)
    } else {
        Ok(json!({"mode":"strict"}))
    }
}

fn same_identity(a: &str, b: &str) -> bool {
    a.strip_prefix("session:").unwrap_or(a) == b.strip_prefix("session:").unwrap_or(b)
}

pub fn per_page(ctx: &Context) -> Result<bool> {
    Ok(load_plan(ctx)?["mode"] == "per_page")
}

pub(crate) fn workspace_plan(ctx: &Context, request: &Value, owner: &str) -> Result<Value> {
    if request.get("verification_mode").is_none()
        && ctx.path(crate::page_gate::PLAN)?.try_exists()?
    {
        let roster = ctx.json(crate::page_gate::PLAN)?;
        if roster["schema_version"] == 2
            && roster["pages"]
                .as_array()
                .is_some_and(|pages| pages.len() > 1)
        {
            return per_page_plan(request);
        }
    }
    plan(request, owner)
}

/// Older page plans used independent page signoff as their delivery gate.
pub(crate) fn requires_final_review(ctx: &Context) -> Result<bool> {
    let route = load_plan(ctx)?;
    if route["mode"] != "per_page" {
        return Ok(true);
    }
    let roster = ctx.json(ctx.verify(&route["page_plan"])?)?;
    Ok(roster["require_final_review"] == true)
}

fn per_page_plan(request: &Value) -> Result<Value> {
    ensure!(
        request.get("reviewer_agent").is_none(),
        "assign a separate reviewer_session to each plan page"
    );
    Ok(json!({"mode":"per_page","repair_gate":crate::repair_gate::VERSION}))
}

pub fn plan(request: &Value, owner: &str) -> Result<Value> {
    let mode = match request.get("verification_mode") {
        Some(mode) => mode
            .as_str()
            .context("verification_mode must be a string")?,
        None => "strict",
    };
    match mode {
        "strict" => Ok(json!({"mode":"strict"})),
        "independent_visual" => {
            let reviewer = string(request, "reviewer_agent")?;
            ensure!(
                !same_identity(reviewer, owner) && !reviewer.trim().is_empty(),
                "visual reviewer must be a different session from the Maker"
            );
            if let Some(arbiter) = request.get("arbiter_agent") {
                let arbiter = arbiter
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("arbiter_agent must be a session identity"))?;
                ensure!(
                    !arbiter.trim().is_empty()
                        && !same_identity(arbiter, owner)
                        && !same_identity(arbiter, reviewer),
                    "arbiter must be a different session from Maker and Reviewer"
                );
            }
            Ok(
                json!({"mode":"independent_visual","reviewer_agent":reviewer,"arbiter_agent":request["arbiter_agent"],
                "native_failures_overridable":false,"eligible_unknown_codes":["OWNER_UNVERIFIED","OWNER_BOUNDARY_UNVERIFIED","COMPOSITE_INK_UNVERIFIED","ARTWORK_CONTACT_UNVERIFIED"]}),
            )
        }
        "per_page" => per_page_plan(request),
        _ => anyhow::bail!("verification_mode must be strict, independent_visual or per_page"),
    }
}
