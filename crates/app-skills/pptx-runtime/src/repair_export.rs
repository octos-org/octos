//! Check the maker's native text edits against the reopened Office package.
use crate::{Context, fs, geometry, spec::Spec};
use anyhow::{Result, ensure};
use deckcraft_engine::model::{Presentation, Shape, ShapeKind};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Deserialize)]
struct Update {
    id: String,
    text: Option<String>,
    rotation: Option<f64>,
}

#[derive(Deserialize)]
struct Delta {
    remove_ids: Option<BTreeSet<String>>,
    upsert_texts: Option<Vec<Update>>,
}

fn index<'a>(shapes: &'a [Shape], objects: &mut BTreeMap<&'a str, Vec<&'a Shape>>) {
    for shape in shapes {
        if let Some(id) = shape.name.strip_prefix("octos:text:") {
            objects.entry(id).or_default().push(shape);
        }
        if let ShapeKind::Group { children, .. } = &shape.kind {
            index(children, objects);
        }
    }
}

pub(crate) type PageRotations = BTreeMap<String, BTreeMap<String, f64>>;

pub(crate) fn check_artwork_owned(
    ids: &BTreeSet<String>,
    doc: &Presentation,
    page: &crate::spec::Page,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    ensure!(
        doc.slides.len() == 1,
        "artwork ownership needs the page's own export"
    );
    let mut objects = BTreeMap::new();
    index(&doc.slides[0].shapes, &mut objects);
    let mut names = ids.clone();
    names.extend(
        page.texts
            .iter()
            .filter(|t| t.copy_id.as_ref().is_some_and(|id| ids.contains(id)))
            .map(|t| t.id.clone()),
    );
    let retained: Vec<_> = names
        .iter()
        .filter(|id| objects.contains_key(id.as_str()))
        .collect();
    ensure!(
        retained.is_empty(),
        "source review assigned these occurrences to artwork; the PPTX still contains native overlays: {retained:?}"
    );
    Ok(())
}

pub(crate) fn authored_rotations(spec: &Spec) -> PageRotations {
    spec.pages
        .iter()
        .map(|page| {
            let angles = page
                .texts
                .iter()
                .map(|t| (t.id.clone(), t.rotation))
                .collect();
            (page.id.clone(), angles)
        })
        .collect()
}

/// Use the pre-OCR spec as the independent baseline. Only an audited adjustment
/// within its original reading direction can change a native text angle.
pub(crate) fn verify_rotations(
    mut expected: PageRotations,
    pages: &Spec,
    doc: &Presentation,
    adjustments: &[Value],
) -> Result<usize> {
    const OOXML_UNIT: f64 = 1. / 60_000.;
    let mut failures = Vec::new();
    for edit in adjustments {
        let page = crate::string(edit, "page")?;
        let id = crate::string(edit, "text_id")?;
        let angle = expected
            .get_mut(page)
            .and_then(|p| p.get_mut(id))
            .ok_or_else(|| anyhow::anyhow!("unknown OCR adjustment {page}/{id}"))?;
        let resolved = edit["resolved_rotation"]
            .as_f64()
            .ok_or_else(|| anyhow::anyhow!("missing OCR angle for {page}/{id}"))?;
        if geometry::angle(resolved, *angle).abs() >= 90. {
            failures.push(format!(
                "{page}/{id}: OCR changed reading direction ({angle} to {resolved} degrees)"
            ));
        }
        *angle = resolved;
    }
    ensure!(
        doc.slides.len() == pages.pages.len(),
        "text direction check: slide count changed"
    );
    let mut checked = 0;
    for (page, slide) in pages.pages.iter().zip(&doc.slides) {
        let mut actual = BTreeMap::new();
        index(&slide.shapes, &mut actual);
        for (id, angle) in &expected[&page.id] {
            let exported = match actual.get(id.as_str()).map(Vec::as_slice) {
                Some([shape]) if shape.text.is_some() => shape.xfrm.as_ref().map(|x| x.rot),
                _ => None,
            };
            if exported.is_none_or(|a| geometry::angle(a, *angle).abs() > OOXML_UNIT) {
                failures.push(format!(
                    "{}/{id}: expected {angle} degrees, exported {exported:?}",
                    page.id
                ));
            }
            checked += 1;
        }
    }
    ensure!(
        failures.is_empty(),
        "native text direction check failed: {}",
        failures.join("; ")
    );
    Ok(checked)
}

pub(crate) fn check(ctx: &Context, doc: &Presentation, binding: &Value) -> Result<()> {
    let bytes = ctx.read(crate::string(binding, "path")?)?;
    ensure!(
        binding["sha256"] == fs::digest(&bytes),
        "maker repair intent changed"
    );
    let delta: Delta = serde_json::from_slice(&bytes)?;
    ensure!(
        doc.slides.len() == 1,
        "repair intent belongs to a single page"
    );
    ensure!(
        delta.remove_ids.is_some() || delta.upsert_texts.is_some(),
        "repair intent must declare remove_ids or upsert_texts"
    );
    let mut removed = delta.remove_ids.unwrap_or_default();
    let mut updates = BTreeMap::<String, Update>::new();
    // The page delta applies removals first, then upserts in input order.
    for edit in delta.upsert_texts.unwrap_or_default() {
        removed.remove(&edit.id);
        let row = updates.entry(edit.id).or_default();
        if edit.text.is_some() {
            row.text = edit.text;
        }
        if edit.rotation.is_some() {
            row.rotation = edit.rotation;
        }
    }
    ensure!(
        removed
            .iter()
            .chain(updates.keys())
            .all(|id| !id.trim().is_empty()),
        "empty repair object ID"
    );
    let mut objects = BTreeMap::new();
    index(&doc.slides[0].shapes, &mut objects);
    let mut remaining = Vec::new();
    for id in removed {
        if objects.contains_key(id.as_str()) {
            remaining.push(format!("{id}: requested removal, still present"));
        }
    }
    for (id, expected) in updates {
        let Some([shape]) = objects.get(id.as_str()).map(Vec::as_slice) else {
            remaining.push(format!("{id}: expected one editable text occurrence"));
            continue;
        };
        let Some(body) = &shape.text else {
            remaining.push(format!("{id}: missing native text body"));
            continue;
        };
        if expected.text.is_some_and(|t| t != body.text()) {
            remaining.push(format!("{id}: exported native text differs from the patch"));
        }
        if let Some(rotation) = expected.rotation {
            let actual = shape.xfrm.as_ref().map(|x| x.rot);
            // OOXML serializes the shape-local angle in units of 1/60000 degree.
            if actual.is_none_or(|a| geometry::angle(a, rotation).abs() > 1.0 / 60000.0) {
                remaining.push(format!(
                    "{id}: expected rotation {rotation} degrees, exported {actual:?}"
                ));
            }
        }
    }
    ensure!(
        remaining.is_empty(),
        "repair_execution_conflict: {}. Compare source-copy reconstruction with the maker's patch. Preserve required editable lettering when choosing an alternative correction. Resolve the conflict before another visual review.",
        remaining.join("; ")
    );
    Ok(())
}

/// A resumed maker may publish a native cycle from before the direction check.
/// For its original artifact the audit already records the exact bad rotation.
pub(crate) fn check_prior_cycle(ctx: &Context, build: &Value, artifact: &Value) -> Result<()> {
    if build["verified_text_rotations"].is_u64() {
        return Ok(());
    }
    let mut flipped: BTreeMap<_, _> = build["ocr_placement"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|edit| {
            let before = edit["original_rotation"].as_f64()?;
            let after = edit["resolved_rotation"].as_f64()?;
            (geometry::angle(after, before).abs() >= 90.)
                .then_some((edit["text_id"].as_str()?, before))
        })
        .collect();
    if !flipped.is_empty() && artifact["sha256"] != build["editable"]["sha256"] {
        let doc = crate::deck::open(ctx, &ctx.verify(artifact)?)?;
        ensure!(doc.slides.len() == 1, "expected a single post-build page");
        let mut objects = BTreeMap::new();
        index(&doc.slides[0].shapes, &mut objects);
        flipped.retain(|id, before| {
            objects.get(id).is_some_and(|shapes| {
                shapes.iter().any(|sh| {
                    sh.xfrm
                        .as_ref()
                        .is_none_or(|x| geometry::angle(x.rot, *before).abs() >= 90.)
                })
            })
        });
    }
    ensure!(
        flipped.is_empty(),
        "older cycle changed native reading direction for {flipped:?}; rebuild from the authored spec before review"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn blocks_unrequested_export_rotations_and_ocr_reversals_across_the_page() {
        let root = tempfile::tempdir().unwrap();
        let ctx = Context::new(root.path()).unwrap();
        image::RgbImage::new(120, 80)
            .save(root.path().join("art.png"))
            .unwrap();
        ctx.write_json(
            "spec.json",
            &json!({"schema_version":1,
            "canvas":{"width_px":120,"height_px":80,"width_in":3,"height_in":2},
            "styles":{"s":{"font":"Inter","size_pt":10}},
            "pages":[{"id":"p","background":"art.png","copy":{"a":"A","b":"B"},
                "texts":[{"id":"a","text":"A","style":"s","box":[10,10,25,20]},
                    {"id":"b","text":"B","style":"s","box":[60,40,25,20],"rotation":180}]}]}),
        )
        .unwrap();
        ctx.execute(json!({"action":"build","spec":"spec.json","output":"out"}))
            .unwrap();
        let spec: Spec =
            serde_json::from_value(ctx.json("out/resolved-spec.json").unwrap()).unwrap();
        let mut legacy = ctx.json("out/cycle.json").unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("verified_text_rotations");
        legacy["ocr_placement"] =
            json!([{"text_id":"a","original_rotation":0.,"resolved_rotation":180.}]);
        assert!(check_prior_cycle(&ctx, &legacy, &legacy["editable"]).is_err());
        let current = legacy["editable"].clone();
        legacy["editable"]["sha256"] = json!("legacy-artifact");
        check_prior_cycle(&ctx, &legacy, &current).unwrap();
        legacy["ocr_placement"][0]["text_id"] = json!("b");
        assert!(check_prior_cycle(&ctx, &legacy, &current).is_err());
        let mut doc = crate::deck::open(&ctx, &ctx.path("out/editable.pptx").unwrap()).unwrap();
        assert_eq!(
            verify_rotations(authored_rotations(&spec), &spec, &doc, &[]).unwrap(),
            2
        );
        for sh in &mut Arc::make_mut(&mut doc.slides[0]).shapes {
            if sh.name == "octos:text:a" {
                sh.xfrm.as_mut().unwrap().rot = 180.;
            }
            if sh.name == "octos:text:b" {
                sh.xfrm.as_mut().unwrap().rot = 0.;
            }
        }
        let adjustments = [json!({"page":"p","text_id":"a","resolved_rotation":180.})];
        let err = verify_rotations(authored_rotations(&spec), &spec, &doc, &adjustments)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("p/a: OCR changed reading direction") && err.contains("p/b: expected 180"),
            "{err}"
        );
    }
}
