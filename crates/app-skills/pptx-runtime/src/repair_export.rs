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
