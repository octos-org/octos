//! A frozen, independent visual verification route for explicitly unsupported
//! measurements. Native failures remain authoritative and are never overwritten.
use crate::{Context, string};
use anyhow::Context as _;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeSet;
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
    Ok(
        json!({"mode":"per_page","repair_gate":crate::repair_gate::VERSION,"fidelity_contract":crate::fidelity::CONTRACT}),
    )
}

pub fn plan(request: &Value, owner: &str) -> Result<Value> {
    let mode = match request.get("verification_mode") {
        Some(mode) => mode
            .as_str()
            .context("verification_mode must be a string")?,
        None => "strict",
    };
    match mode {
        "strict" => Ok(json!({"mode":"strict","fidelity_contract":crate::fidelity::CONTRACT})),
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
                json!({"mode":"independent_visual","reviewer_agent":reviewer,"arbiter_agent":request["arbiter_agent"],"fidelity_contract":crate::fidelity::CONTRACT,
                "native_failures_overridable":false,"eligible_unknown_codes":["OWNER_UNVERIFIED","OWNER_BOUNDARY_UNVERIFIED","COMPOSITE_INK_UNVERIFIED","ARTWORK_CONTACT_UNVERIFIED"]}),
            )
        }
        "per_page" => per_page_plan(request),
        _ => anyhow::bail!("verification_mode must be strict, independent_visual or per_page"),
    }
}
pub fn permitted(ctx: &Context) -> Result<bool> {
    if !ctx.path(".octos/continuation.json")?.exists() {
        return Ok(false);
    }
    let policy = ctx.json(".octos/continuation.json")?;
    let plan = load_plan(ctx)?;
    Ok(plan["mode"] == "independent_visual"
        && ctx.continuation_owner.as_deref().is_some_and(|id| {
            ["reviewer_agent", "arbiter_agent"]
                .iter()
                .any(|k| plan[k].as_str().is_some_and(|r| same_identity(r, id)))
                && !policy["owner_agent"]
                    .as_str()
                    .is_some_and(|o| same_identity(o, id))
        }))
}

/// The host identity is captured here, not accepted from authored observations.
/// This is a workflow provenance check, not security against arbitrary file writes.
pub fn attest(ctx: &Context, cycle: &Value, review: &mut Value) -> Result<()> {
    review
        .as_object_mut()
        .context("review_routes::attest: missing required value")?
        .remove("attestation");
    let Some(identity) = &ctx.continuation_owner else {
        return Ok(());
    };
    let receipt = json!({"schema":"pptx-review-attestation-v1","reviewer":identity,
        "cycle":cycle,"review_sha256":crate::fs::digest(&serde_json::to_vec(review)?)});
    let key = crate::fs::digest(&serde_json::to_vec(&receipt)?);
    let path = format!(".octos/pptx-review-attestations/{key}.json");
    if ctx.path(&path)?.exists() {
        ensure!(
            ctx.json(&path)? == receipt,
            "review attestation was modified"
        );
    } else {
        ctx.write_json(&path, &receipt)?;
    }
    review["attestation"] = ctx.binding(path)?;
    Ok(())
}
pub fn authorized(ctx: &Context, policy: &Value, review: &Value, cycle: &Value) -> Result<bool> {
    let plan = load_plan(ctx)?;
    if plan["mode"] != "independent_visual" || !review["attestation"].is_object() {
        return Ok(false);
    }
    let Some((receipt, body)) = line_attestation(ctx, review, cycle)? else {
        return Ok(false);
    };
    if receipt["schema"] == crate::review_merge::SCHEMA {
        crate::review_merge::validate(ctx, policy, &body, &receipt, cycle)?;
        return Ok(true);
    }
    ensure!(
        receipt["schema"] == "pptx-review-attestation-v1",
        "unknown review receipt schema"
    );
    let reviewer = string(&receipt, "reviewer")?;
    Ok(["reviewer_agent", "arbiter_agent"]
        .iter()
        .any(|k| plan[k].as_str().is_some_and(|r| same_identity(r, reviewer)))
        && !policy["owner_agent"]
            .as_str()
            .is_some_and(|o| same_identity(o, reviewer)))
}

/// A strict job may use a distinct runtime peer without a preassigned visual arbiter.
/// Named independent-visual routes remain restricted to their designated reviewer.
pub(crate) fn independent_line_reviewer(
    ctx: &Context,
    policy: &Value,
    review: &Value,
    cycle: &Value,
    authorized: bool,
) -> Result<bool> {
    if authorized || load_plan(ctx)?["mode"] != "strict" {
        return Ok(authorized);
    }
    let Some((receipt, _)) = line_attestation(ctx, review, cycle)? else {
        return Ok(false);
    };
    Ok(receipt["schema"] == "pptx-review-attestation-v1"
        && receipt["reviewer"]
            .as_str()
            .zip(policy["owner_agent"].as_str())
            .is_some_and(|(peer, owner)| !same_identity(peer, owner)))
}

fn line_attestation(
    ctx: &Context,
    review: &Value,
    cycle: &Value,
) -> Result<Option<(Value, Value)>> {
    if !review["attestation"].is_object() {
        return Ok(None);
    }
    let receipt = ctx.json(ctx.verify(&review["attestation"])?)?;
    let mut body = review.clone();
    body.as_object_mut()
        .context("invalid review")?
        .remove("attestation");
    ensure!(
        receipt["cycle"] == *cycle
            && receipt["review_sha256"] == crate::fs::digest(&serde_json::to_vec(&body)?),
        "review attestation is stale or belongs to different evidence"
    );
    Ok(Some((receipt, body)))
}

pub fn arbiter_authorized(
    ctx: &Context,
    policy: &Value,
    review: &Value,
    cycle: &Value,
) -> Result<bool> {
    if !authorized(ctx, policy, review, cycle)? {
        return Ok(false);
    }
    let receipt = ctx.json(ctx.verify(&review["attestation"])?)?;
    let plan = load_plan(ctx)?;
    Ok(plan["arbiter_agent"].as_str().is_some_and(|id| {
        receipt["reviewer"]
            .as_str()
            .is_some_and(|r| same_identity(id, r))
    }))
}

pub fn eligible(f: &Value) -> bool {
    f["status"] == "unknown"
        && matches!(
            f["code"].as_str(),
            Some(
                "OWNER_UNVERIFIED"
                    | "OWNER_BOUNDARY_UNVERIFIED"
                    | "COMPOSITE_INK_UNVERIFIED"
                    | "ARTWORK_CONTACT_UNVERIFIED"
            )
        )
}
pub fn allowed_by_plan(f: &Value, plan: &Value) -> bool {
    eligible(f)
        && plan["mode"] == "independent_visual"
        && plan["eligible_unknown_codes"]
            .as_array()
            .is_some_and(|codes| codes.contains(&f["code"]))
}
pub fn candidates(qa: &Value, plan: &Value) -> Value {
    json!(qa["findings"].as_array().into_iter().flatten().filter(|f|allowed_by_plan(f, plan)).map(|f|
        json!({"id":f["id"],"page":f["page"],"object_id":f["object_id"],"code":f["code"],"observed":f["observed"],
            "decision":"unknown","basis":"","rule":"Independent reviewer must inspect original, blank and actual pixels. Native status stays unknown; this is a separate visual verification route."})).collect::<Vec<_>>())
}
pub fn adjudicated(
    qa: &Value,
    review: &Value,
    authorized: bool,
    spec: &crate::spec::Spec,
    plan: &Value,
) -> Result<BTreeSet<String>> {
    let rows = review["measurement_reviews"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        authorized || rows.is_empty(),
        "measurement_reviews require the frozen independent reviewer's attestation"
    );
    let mut accepted = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        let id = string(&row, "id")?;
        ensure!(seen.insert(id.to_owned()), "duplicate measurement review");
        let f = qa["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|f| f["id"] == id)
            .ok_or_else(|| anyhow::anyhow!("measurement review names an unknown finding"))?;
        ensure!(
            allowed_by_plan(f, plan),
            "native failures or categories outside the frozen verification plan cannot be overridden by visual review"
        );
        ensure!(
            matches!(
                row["decision"].as_str(),
                Some("accepted_visual" | "defect" | "unknown")
            ),
            "invalid measurement decision"
        );
        ensure!(
            !string(&row, "basis")?.trim().is_empty(),
            "measurement review needs a concrete visual basis"
        );
        if row["decision"] == "accepted_visual" {
            let page = f["page"]
                .as_u64()
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| spec.pages.get(n as usize))
                .map(|p| json!(p.id))
                .unwrap_or_else(|| f["page"].clone());
            let object = review["object_reviews"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|o| o["page"] == page && o["object_id"] == f["object_id"])
                .ok_or_else(|| {
                    anyhow::anyhow!("measurement acceptance needs its object's observations")
                })?;
            ensure!(
                crate::object_review::CHECKS
                    .iter()
                    .all(|k| object["checks"][k]["status"] == "pass"),
                "unknown/defective object cannot receive visual measurement acceptance"
            );
            let has_reference = spec
                .pages
                .iter()
                .any(|p| json!(p.id) == page && p.design.is_some());
            if crate::fidelity::enabled(plan)
                && has_reference
                && crate::fidelity::verdict(&object["fidelity"]).0 != "pass"
            {
                // Preserve the author's claim but do not count it as acceptance.
                // Recording unknown/defect evidence must remain possible.
                continue;
            }
            accepted.insert(id.to_owned());
        }
    }
    Ok(accepted)
}

/// Explain what is missing without allowing a native failure or a frozen-plan
/// mismatch to be relabelled as visual success.
pub fn feedback(qa: &Value, review: &Value, accepted: &BTreeSet<String>, plan: &Value) -> Value {
    let remaining = qa["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| !accepted.contains(f["id"].as_str().unwrap_or("")))
        .map(|f| {
            let decision = review["measurement_reviews"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["id"] == f["id"])
                .map(|r| r["decision"].clone());
            let next = if f["status"] == "fail" {
                "resolve_native_failure"
            } else if allowed_by_plan(f, plan)
                && decision.as_ref().is_some_and(|d| *d == "accepted_visual")
            {
                "resolve_reference_fidelity_before_visual_acceptance"
            } else if allowed_by_plan(f, plan) {
                "independent_review_required"
            } else {
                "measurement_or_contract_blocker"
            };
            json!({"id":f["id"],"page":f["page"],"object_id":f["object_id"],"code":f["code"],
                "native_status":f["status"],"decision":decision,"next_action":next})
        })
        .collect::<Vec<_>>();
    let instruction = if plan["mode"] == "independent_visual" {
        "Reviewer uses measurement_reviews with each exact ID, decision and concrete visual basis. Object checks alone do not adjudicate native unknowns. Remaining fail/unknown checks are incomplete acceptance; Supervisor may report a blocker, never declare the deck accepted. Do not edit a correct slide or change the frozen plan to clear measurement gaps."
    } else {
        "Strict verification has no measurement_reviews or native_review_candidates route. Native fail/unknown checks remain incomplete acceptance; Supervisor must report the concrete measurement/contract blocker, never declare the deck accepted. Object and reference-fidelity observations are still required where present, but they do not adjudicate native QA unknowns. Do not edit a correct slide or change the frozen plan to clear measurement gaps."
    };
    json!({"remaining":remaining,"accepted_count":accepted.len(),
        "instruction":instruction,
        "native_status_unchanged":true,"quality_approved":false})
}
