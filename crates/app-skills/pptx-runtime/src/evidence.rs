use crate::{Context, string};
use anyhow::Context as _;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
const POLICY: &str = ".octos/continuation.json";
const BOOK: &str = ".octos/pptx-evidence-history.json";

pub(crate) const LOCK: &str = ".octos/pptx-evidence.lock";

fn lock(ctx: &Context) -> Result<crate::fs::WorkspaceLock> {
    ctx.lock_file(LOCK)
}

pub fn init(ctx: &Context, r: &Value) -> Result<Value> {
    init_workflow_policy(ctx, r, false)
}

pub(crate) fn init_workflow_policy(ctx: &Context, r: &Value, resume: bool) -> Result<Value> {
    let _lock = ctx.wait_for_lock(LOCK)?;
    ensure!(
        [
            POLICY,
            BOOK,
            ".octos/continuation-state.json",
            ".octos/iteration-evidence.json",
            crate::review_routes::PLAN_PATH
        ]
        .iter()
        .all(|p| (resume
            && matches!(
                *p,
                ".octos/iteration-evidence.json" | crate::review_routes::PLAN_PATH
            ))
            || ctx.path(p).is_ok_and(|p| !p.exists())),
        "preserve existing task policy/history; use evidence_retarget for delivery path changes, never reinitialize to reset history"
    );
    let task = string(r, "task_id")?;
    let owner = match ctx.continuation_owner.as_deref() {
        Some(owner) => {
            ensure!(
                r.get("owner_agent")
                    .is_none_or(|v| v.as_str() == Some(owner)),
                "owner_agent differs from this runtime's identity: {owner}; omit owner_agent to bind automatically"
            );
            owner
        }
        None => r["owner_agent"].as_str().filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("No host continuation identity was supplied. Under Octos this is a host/plugin wiring error: do not invent a peer nickname or use inherited CODEX_SESSION_ID. Check doctor.continuation and repair the host before freezing policy. Only an independently launched standalone CLI supplies owner_agent explicitly."))?,
    };
    let window = r["stagnant_attempts"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("explicit stagnant_attempts required"))?;
    ensure!(
        window > 0 && window <= u32::MAX as u64 && task.len() <= 256,
        "invalid policy"
    );
    let delivery = r["deliverables"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| anyhow::anyhow!("deliverables required"))?;
    for d in delivery {
        let p = d
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("invalid deliverable"))?;
        ensure!(
            !std::path::Path::new(p).is_absolute(),
            "deliverable paths must be relative"
        );
        let resolved = ctx.path(p)?;
        ensure!(
            !p.ends_with('/') && !p.ends_with('\\') && (!resolved.exists() || resolved.is_file()),
            "deliverables must name individual files, not directories: {p}"
        );
    }
    let mut plan = crate::review_routes::workspace_plan(ctx, r, owner)?;
    if plan["mode"] == "per_page" {
        let binding = ctx.binding(crate::page_gate::PLAN)?;
        let pages = crate::page_gate::plan(ctx)?;
        crate::page_gate::validate_per_page_plan(&pages, owner)?;
        crate::repair_gate::validate_rules(&pages)?;
        crate::source_copy_review::check_before_freeze(ctx, &pages)?;
        crate::source_detail_review::freeze(ctx, &pages, &mut plan)?;
        if let Some(canvas) = crate::page_canvas::freeze(ctx, &pages)? {
            plan["canvas"] = serde_json::to_value(canvas)?;
        }
        if r.get("arbiter_agent").is_some() {
            let arbiter = string(r, "arbiter_agent")?;
            crate::page_gate::independent(&pages, &Value::Null, arbiter)?;
            ensure!(
                !crate::page_gate::identity(arbiter).trim().is_empty()
                    && pages["pages"]
                        .as_array()
                        .expect("page_gate::independent checked the page roster")
                        .iter()
                        .all(|p| p["reviewer_session"]
                            .as_str()
                            .map(crate::page_gate::identity)
                            != Some(crate::page_gate::identity(arbiter))),
                "per_page arbiter must be distinct from all page reviewers"
            );
            plan["arbiter_agent"] = json!(arbiter);
        }
        ctx.verify(&binding)?;
        plan["page_plan"] = binding;
    }
    let policy = json!({"schema_version":1,"task_id":task,"owner_agent":owner,"evidence_file":".octos/iteration-evidence.json","stagnant_attempts":window,"deliverables":delivery,"required_checks":[{"id":"package","epsilon":0},{"id":"copy","epsilon":0},{"id":"artwork","epsilon":0},{"id":"readability","epsilon":0}]});
    // Publish a pending snapshot BEFORE enabling the observer. Otherwise the
    // first tool batch sees a missing evidence file and can yield before the
    // producer has had a chance to build/check its first candidate.
    let pending = json!({
        "schema_version":1,"task_id":task,"attempt":0,"phase":"pending",
        "artifacts":[],"checks":[]
    });
    for (path, contents) in [
        (".octos/iteration-evidence.json", &pending),
        (crate::review_routes::PLAN_PATH, &plan),
        (POLICY, &policy),
    ] {
        if resume && ctx.path(path)?.try_exists()? {
            ensure!(
                ctx.json(path)? == *contents,
                "interrupted workflow has a different record at {path}"
            );
        } else {
            ctx.write_json(path, contents)?;
        }
    }
    Ok(
        json!({"policy":ctx.binding(POLICY)?,"owner_agent":owner,"identity_source":if ctx.continuation_owner.is_some(){"runtime"}else{"explicit_cli"},"runtime_consumed_current_evidence":false,"quality_approved":false}),
    )
}
/// Match the owner's one-level manifest contract. No file digest is reused
/// between status calls; verdict/restart identity alone cannot establish liveness.
fn current_bindings(ctx: &Context, snapshot: &Value) -> Result<()> {
    let mut seen = BTreeMap::new();
    let mut verify = |row: &Value| -> Result<()> {
        let path = ctx.path(string(row, "path")?)?;
        let hash = string(row, "sha256")?;
        if let Some(prior) = seen.get(&path) {
            ensure!(prior == hash, "conflicting dependency binding");
        } else {
            ctx.verify(row)?;
            seen.insert(path, hash.to_owned());
        }
        Ok(())
    };
    let artifacts = snapshot["artifacts"]
        .as_array()
        .context("missing artifact bindings")?;
    ensure!(!artifacts.is_empty(), "empty artifact bindings");
    for row in artifacts {
        verify(row)?;
    }
    let mut total = 0u64;
    if let Some(shards) = snapshot.get("dependency_manifests") {
        for shard in shards.as_array().context("invalid dependency manifests")? {
            let path = ctx.path(string(shard, "path")?)?;
            let size = path.metadata()?.len();
            total = total.checked_add(size).context("manifest byte overflow")?;
            ensure!(
                size <= 256 * 1024 && total <= 16 * 1024 * 1024,
                "oversized dependency manifest"
            );
            let bytes = ctx.read(&path)?;
            ensure!(
                crate::fs::digest(&bytes) == string(shard, "sha256")?,
                "stale dependency manifest"
            );
            let rows: Vec<Value> = serde_json::from_slice(&bytes)?;
            ensure!(!rows.is_empty(), "empty dependency manifest");
            for row in &rows {
                verify(row)?;
            }
        }
    }
    Ok(())
}

pub fn status(ctx: &Context, r: &Value) -> Result<Value> {
    let p = ctx.json(POLICY)?;
    let owner = ctx
        .continuation_owner
        .as_deref()
        .or_else(|| r["owner_agent"].as_str());
    let owner_matches = owner.is_some_and(|o| p["owner_agent"] == o);
    let ep = ctx.path(string(&p, "evidence_file")?)?;
    let sp = ctx.path(".octos/continuation-state.json")?;
    let mut v = json!({"configured":true,"runtime_owner":owner,"configured_owner":p["owner_agent"],"owner_matches":owner_matches,"runtime_consumed_current_evidence":false,"process_liveness_verified":false,"quality_approved":false});
    if ep.is_file() {
        let e = ctx.json(&ep)?;
        let bindings = e["artifacts"].as_array().cloned().unwrap_or_default();
        for binding in &bindings {
            if binding["path"].as_str().is_some_and(|p| {
                std::path::Path::new(p).starts_with(".octos/pptx-native-qa-records")
            }) {
                let qa = ctx.json(ctx.verify(binding)?)?;
                v["native_qa"] = json!({"report":binding,"status":qa["status"],"failed":qa["failed"],
                    "unknown":qa["unknown"],"diagnosis":qa["diagnosis"],"inventory":qa["inventory"],"constraint_changes":qa["constraint_changes"]});
            }
            if binding["path"].as_str().is_some_and(|p| {
                std::path::Path::new(p).starts_with(".octos/pptx-comparison-records")
            }) {
                let record = ctx.json(ctx.verify(binding)?)?;
                v["comparison_coverage"] = record["coverage"].clone();
                v["object_coverage"] = record["object_coverage"].clone();
                if let Some(lines) = record.get("source_line_coverage") {
                    v["source_line_coverage"] = lines.clone();
                }
                v["verification_route"] = record["verification_route"].clone();
            }
        }
        let missing: Vec<_> = p["deliverables"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| {
                let Some(path) = d.as_str().and_then(|p| ctx.path(p).ok()) else {
                    return true;
                };
                !bindings.iter().any(|b| {
                    b["path"].as_str().is_some_and(|candidate| {
                        ctx.path(candidate).is_ok_and(|candidate| candidate == path)
                    }) && ctx.verify(b).is_ok()
                })
            })
            .cloned()
            .collect();
        v["delivery_bindings_current"] = json!(missing.is_empty());
        v["unbound_deliverables"] = json!(missing);
        v["checks"] = e["checks"].clone();
    }
    if owner_matches && ep.is_file() && sp.is_file() {
        let e = ctx.json(&ep)?;
        let state = ctx.json(&sp)?;
        let consumed = e["task_id"] == p["task_id"]
            && matches!(e["phase"].as_str(), Some("checked" | "blocked"))
            && e["attempt"].as_u64().is_some_and(|n| n > 0)
            && state["attempt"] == e["attempt"]
            && state["policy_digest"] == crate::fs::sha_file(&ctx.path(POLICY)?)?
            && state["snapshot_digest"] == crate::fs::sha_file(&ep)?;
        if consumed {
            match current_bindings(ctx, &e) {
                Ok(()) => v["runtime_consumed_current_evidence"] = json!(true),
                Err(error) => v["stale_evidence"] = json!(format!("{error:#}")),
            }
        }
        v["attempt"] = e["attempt"].clone();
        v["flat_attempts"] = state["flat_attempts"].clone();
        v["warned"] = state["warned"].clone();
        if v["runtime_consumed_current_evidence"] == true {
            v["completion_gap_attempts"] =
                json!(state["completion_gap_attempts"].as_u64().unwrap_or(0));
            v["completion_blocked"] = json!(state["completion_blocked"] == true);
            if state["completion_blocked"] == true {
                v["handoff"] = json!({"code":"evidence_stalled","automatic_retry_allowed":false,
                    "next":"Preserve artifacts and history. Report the concrete blocker; resume only with a different repair plan or new external evidence. Equivalent completion claims do not clear this handoff."});
            }
        }
    }
    Ok(v)
}
/// Publish the page admission failure as an incomplete owner attempt. This
/// does not produce a deck, a visual score, or a passing whole-deck check.
pub fn record_blocked(ctx: &Context) -> Result<Value> {
    let _lock = lock(ctx)?;
    let policy = ctx.json(POLICY)?;
    let owner = ctx
        .continuation_owner
        .as_deref()
        .context("host coordinator identity required")?;
    ensure!(
        policy["owner_agent"] == owner,
        "only the continuation owner may record a blocker"
    );
    let gate = crate::page_gate::check(ctx)?;
    ensure!(
        crate::page_gate::identity(owner)
            == crate::page_gate::identity(string(&gate, "coordinator_session")?),
        "page plan belongs to another coordinator"
    );
    let pages = gate["pages"]
        .as_array()
        .context("active page plan required")?;
    ensure!(
        pages.iter().any(|p| p["work_stage"] == "blocked")
            && pages
                .iter()
                .all(|p| p["work_stage"] == "blocked" || p["work_stage"] == "complete"),
        "every unfinished page needs a bound independent blocker"
    );
    let mut artifacts = vec![gate["plan"].clone()];
    for page in pages {
        for key in ["candidate", "review_binding"] {
            artifacts.push(page[key].clone());
        }
        let verdict = ctx.json(ctx.verify(&page["review_binding"])?)?;
        if let Some(bindings) = verdict["evidence"].as_array() {
            // Independent reviews may attach descriptive fields to a binding;
            // the continuation observer accepts only the path and content hash.
            artifacts.extend(
                bindings
                    .iter()
                    .map(|b| json!({"path":b["path"],"sha256":b["sha256"]})),
            );
        }
    }
    artifacts.sort_by_key(Value::to_string);
    artifacts.dedup();
    for binding in &artifacts {
        ctx.verify(binding)?;
    }
    let ep = string(&policy, "evidence_file")?;
    let previous = ctx.json(ep)?;
    ensure!(
        previous["task_id"] == policy["task_id"],
        "evidence belongs to another task"
    );
    let old = previous["attempt"].as_u64().context("invalid attempt")?;
    let mut payload = json!({"schema_version":1,"task_id":policy["task_id"],"attempt":old,"phase":"blocked",
        "scope":previous.get("scope").cloned().unwrap_or_else(||json!([])),
        "artifacts":artifacts,"checks":[{"id":"package","status":"fail"},
        {"id":"copy","status":"unknown"},{"id":"artwork","status":"unknown"},{"id":"readability","status":"unknown"}]});
    if previous != payload {
        payload["attempt"] = json!(old.checked_add(1).context("attempt overflow")?);
        ensure!(
            serde_json::to_vec_pretty(&payload)?.len() <= 256 * 1024,
            "blocked evidence exceeds the continuation observer record limit"
        );
        if old > 0 {
            let archive = format!(
                ".octos/pptx-blocker-history/{old}-{}.json",
                ctx.binding(ep)?["sha256"]
                    .as_str()
                    .context("missing digest")?
            );
            if !ctx.path(&archive)?.exists() {
                ctx.write_json(&archive, &previous)?;
            }
        }
        ctx.replace_json(ep, &payload)?;
    }
    Ok(
        json!({"evidence":ctx.binding(ep)?,"attempt":payload["attempt"],"outcome":"blocked","quality_approved":false,"reason":"Native page admission prevents final packaging; final deck checks remain outstanding."}),
    )
}
