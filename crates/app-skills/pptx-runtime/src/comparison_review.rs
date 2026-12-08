//! Deterministic coverage and provenance, never a visual quality verdict.
use crate::{Context, fs::digest, spec::Spec, string, visual_diff};
use anyhow::Context as _;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path};

fn inputs(ctx: &Context, cycle: &Value, spec: &Spec, i: usize) -> Result<Value> {
    let render = ctx.verify(&cycle["renders"]["editable"]["pages"][i])?;
    let (w, h) = image::image_dimensions(&render)?;
    let mut labels = crate::label_diff::labels_for_page(spec, &spec.pages[i], w, h)?;
    if !cycle["inspection"]["report"].is_null() {
        let report = ctx.json(ctx.verify(&cycle["inspection"]["report"])?)?;
        ensure!(
            report["input"]["sha256"] == cycle["editable"]["sha256"]
                && report["source_spec"]["sha256"] == cycle["spec"]["sha256"]
                && report["coordinate_space"] == "canvas_pixels",
            "native ink inspection is stale or uses different coordinates"
        );
        for label in &mut labels {
            if let Some(row) = report["objects"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|o| {
                    o["page"] == json!(i + 1)
                        && o["object_id"] == label.id
                        && o["text"] == label.text
                        && o["ink"]["status"] == "measured"
                        && o["ink"]["clipped_by_measurement_window"] == false
                })
            {
                let b = crate::geometry::rect(&row["ink"]["bounds"])?;
                let (sx, sy) = (
                    f64::from(w) / spec.canvas.width_px,
                    f64::from(h) / spec.canvas.height_px,
                );
                label.native_ink_box = Some([b[0] * sx, b[1] * sy, b[2] * sx, b[3] * sy]);
            }
        }
    }
    Ok(json!({
        "design":ctx.binding(ctx.verify(spec.pages[i].design.as_ref().context("comparison_review::inputs: missing required value")?)?)?,
        "background":ctx.binding(ctx.verify(&cycle["renders"]["blank"]["pages"][i])?)?,
        "render":ctx.binding(render)?,
        "labels":labels
    }))
}

fn key(inputs: &Value) -> String {
    digest(
        &serde_json::to_vec(&json!({"algorithm":visual_diff::ALGORITHM,"label_algorithm":crate::label_diff::ALGORITHM,
        "threshold":24,"tolerance":2,
        "design":inputs["design"]["sha256"],
        "background":inputs["background"]["sha256"],
        "render":inputs["render"]["sha256"],"labels":inputs["labels"]}))
        .expect("JSON serialization"),
    )
}

fn validate_report(ctx: &Context, binding: &Value, expected: &Value) -> Result<Value> {
    let report = ctx.json(ctx.verify(binding)?)?;
    ensure!(
        report["algorithm"] == visual_diff::ALGORITHM
            && report["mode"] == "background_subtracted"
            && report["threshold"] == 24
            && report["tolerance_px"] == 2,
        "comparison algorithm/settings differ; regenerate whole-page comparisons"
    );
    for kind in ["design", "background", "render"] {
        ensure!(
            report["inputs"][kind]["sha256"] == expected[kind]["sha256"],
            "comparison {kind} differs from current page"
        );
    }
    let (w, h) = image::image_dimensions(ctx.verify(&expected["render"])?)?;
    let pair: Vec<_> = ["design", "background"]
        .iter()
        .map(|kind| {
            let pixels = crate::review::load_image(ctx, &ctx.verify(&expected[*kind])?)?.to_rgb8();
            crate::visual_diff::normalize(pixels, (w, h))
        })
        .collect::<Result<_>>()?;
    ensure!(
        report["reference_alignment"]
            == crate::visual_proof::reference_alignment(&pair[0], &pair[1]),
        "reference alignment evidence differs from actual input pixels; regenerate comparisons"
    );
    ensure!(
        report["label_input"] == expected["labels"]
            && report["label_evidence"]["algorithm"] == crate::label_diff::ALGORITHM,
        "comparison label geometry differs; regenerate comparisons"
    );
    for label in report["label_evidence"]["labels"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing label context evidence"))?
    {
        if !label["panel"].is_null() {
            ctx.verify(&label["panel"])?;
        }
    }
    for finding in report["label_evidence"]["findings"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing label findings"))?
    {
        ctx.verify(&finding["evidence"])?;
    }
    ensure!(
        report["box"] == json!([0, 0, w, h]) && report["normalized_to"] == json!([w, h]),
        "comparison must cover the whole current page, not a selected crop"
    );
    ctx.verify(&report["panel"])?;
    for name in [
        "design",
        "background",
        "render",
        "reference-signal",
        "candidate-signal",
        "difference",
    ] {
        ctx.verify(&report["views"][name])?;
    }
    let mut seen = BTreeSet::new();
    let mut totals = [0u64; 2];
    for region in report["regions"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing comparison regions"))?
    {
        ensure!(
            seen.insert(string(region, "id")?),
            "duplicate comparison region"
        );
        let b = crate::geometry::rect(&region["box"])?;
        ensure!(
            b[0] >= 0. && b[1] >= 0. && b[0] + b[2] <= f64::from(w) && b[1] + b[3] <= f64::from(h),
            "comparison region outside page"
        );
        for (i, field) in ["reference_only_pixels", "candidate_only_pixels"]
            .iter()
            .enumerate()
        {
            totals[i] = totals[i]
                .checked_add(
                    region[*field]
                        .as_u64()
                        .ok_or_else(|| anyhow::anyhow!("invalid marked-pixel count"))?,
                )
                .ok_or_else(|| anyhow::anyhow!("marked-pixel count overflow"))?;
        }
    }
    ensure!(
        json!(totals[0]) == report["reference_only_pixels"]
            && json!(totals[1]) == report["candidate_only_pixels"],
        "comparison regions do not cover all marked pixels"
    );
    Ok(report)
}

/// All reference pages get a whole-page comparison. A failed comparison remains
/// explicit, allowing the built deck to be inspected without silently passing QA.
pub fn generate(
    ctx: &Context,
    cycle: &Value,
    spec: &Spec,
    output: &Path,
    reuse: Option<&str>,
) -> Result<Value> {
    let output = ctx.path(output)?;
    ensure!(!output.exists(), "use a fresh comparisons directory");
    std::fs::create_dir_all(&output)?;
    let old = reuse.map(|p| ctx.json(p)).transpose()?.unwrap_or(json!({}));
    let mut pages = Vec::new();
    for (i, page) in spec.pages.iter().enumerate() {
        if page.design.is_none() {
            pages.push(json!({"page":page.id,"status":"no_reference"}));
            continue;
        }
        let current = inputs(ctx, cycle, spec, i)?;
        let fingerprint = key(&current);
        let cached = old["pages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| {
                p["page"] == page.id && p["comparison_key"] == fingerprint && p["status"] == "ready"
            })
            .filter(|p| validate_report(ctx, &p["report"], &current).is_ok());
        let mut entry = json!({"page":page.id,"comparison_key":fingerprint,"inputs":current});
        if let Some(cached) = cached {
            entry["status"] = json!("ready");
            entry["report"] = cached["report"].clone();
            entry["reused"] = json!(true);
        } else {
            // Index-derived file names cannot interpret a page ID as a path.
            let panel = output.join(format!("page-{:03}.png", i + 1));
            let generated = visual_diff::compare(
                ctx,
                &json!({"before":current["design"]["path"],
                "background":current["background"]["path"],"after":current["render"]["path"],
                "output":panel,"labels":current["labels"]}),
            );
            match generated {
                Ok(_) => {
                    entry["status"] = json!("ready");
                    entry["report"] = ctx.binding(panel.with_extension("json"))?;
                    entry["reused"] = json!(false);
                }
                Err(e) => {
                    entry["status"] = json!("unavailable");
                    entry["error"] = json!(e.to_string());
                }
            }
        }
        pages.push(entry);
    }
    let manifest = json!({"schema_version":1,"algorithm":visual_diff::ALGORITHM,"pages":pages,"inspection":cycle["inspection"],
        "quality_approved":false,"next":"Read actual pages and label context panels before producer verdicts. Classify regions and each label_evidence finding individually in review.comparisons; whole-page font-difference claims do not resolve label findings."});
    let path = ctx.write_json(output.join("manifest.json"), &manifest)?;
    ctx.binding(path)
}

/// Retrofit older cycles without rebuilding or overwriting their PPTX files.
pub fn compare_cycle(ctx: &Context, r: &Value) -> Result<Value> {
    let (mut cycle, spec) = crate::review::bound_cycle(ctx, &ctx.path(string(r, "cycle")?)?)?;
    if let Some(path) = r["inspection"].as_str() {
        cycle["inspection"] = json!({"report":ctx.binding(path)?});
    }
    let manifest = generate(
        ctx,
        &cycle,
        &spec,
        &ctx.path(string(r, "output")?)?,
        r["reuse_comparisons"].as_str(),
    )?;
    let value = ctx.json(ctx.verify(&manifest)?)?;
    Ok(json!({"comparisons":manifest,"pages":value["pages"],"quality_approved":false}))
}
