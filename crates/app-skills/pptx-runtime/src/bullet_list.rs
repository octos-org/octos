use crate::spec::{Page, Text};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};

/// One reference column at one list level, with the usable right edge of its text area.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BulletList {
    style: String,
    right_px: f64,
    bottom_px: f64,
    #[serde(default)]
    region: Option<String>,
    hanging_px: f64,
    #[serde(default)]
    marker_owner: MarkerOwner,
    rows: Vec<Row>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: String,
    text: String,
    #[serde(rename = "box")]
    bounds: [f64; 4],
    /// Set when the source shows a bullet that OCR omitted or read separately.
    #[serde(default)]
    marker: Option<char>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerOwner {
    #[default]
    Artwork,
    Paragraph,
}

fn legacy_marker_owner() -> MarkerOwner {
    MarkerOwner::Paragraph
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BulletFormat {
    pub marker: char,
    #[serde(default = "legacy_marker_owner")]
    pub marker_owner: MarkerOwner,
    pub hanging_px: f64,
    /// Author-declared list rows when the page has no registered source OCR.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub list_row_ids: Vec<String>,
}

impl BulletFormat {
    pub fn rows<'a>(&'a self, text: &'a Text) -> &'a [String] {
        if self.list_row_ids.is_empty() {
            &text.source_line_ids
        } else {
            &self.list_row_ids
        }
    }
}

fn marker(text: &str) -> Option<char> {
    text.chars().next().filter(|ch| "•●○◦▪▫‣⁃".contains(*ch))
}

/// The copy determines the exact separator at a physical row boundary in every script.
fn append_line(item: &mut Text, page: &Page, row: &str) -> Result<()> {
    let copy = page
        .copy
        .get(&item.id)
        .with_context(|| format!("missing copy for bullet {}", item.id))?;
    let canonical = crate::spec::normalized(copy);
    let remaining = &canonical[item.text.len()..];
    let suffix = remaining
        .trim_start()
        .strip_prefix(&crate::spec::normalized(row))
        .with_context(|| format!("source row disagrees with copy for bullet {}", item.id))?;
    item.text
        .push_str(&remaining[..remaining.len() - suffix.len()]);
    Ok(())
}

/// OCR boxes describe visible ink, not the font's full line height. Keep each
/// top-anchored item inside the space ending at the next item or list bottom.
fn finish(page: &mut Page, mut item: Text, bottom: f64) -> Result<()> {
    ensure!(
        bottom.is_finite() && bottom >= item.bounds[1] + item.bounds[3] - 0.01,
        "list boundary crosses source text in {}",
        item.id
    );
    item.bounds[3] = bottom - item.bounds[1];
    page.texts.push(item);
    Ok(())
}

pub fn expand(page: &mut Page, list: BulletList) -> Result<()> {
    ensure!(
        !list.rows.is_empty() && list.hanging_px.is_finite() && list.hanging_px > 0.,
        "bullet list needs rows and a positive hanging indent"
    );
    let mut rows = list.rows;
    rows.sort_by(|a, b| a.bounds[1].total_cmp(&b.bounds[1]));
    let mut current: Option<Text> = None;
    let mut previous_top = 0.;
    let mut previous_height = 0.;
    for row in rows {
        let [x, y, w, h] = row.bounds;
        ensure!(
            [x, y, w, h, list.right_px].iter().all(|v| v.is_finite())
                && x >= 0.
                && y >= 0.
                && w > 0.
                && h > 0.
                && x < list.right_px,
            "invalid list row geometry for {}",
            row.id
        );
        let raw = row.text.trim();
        let prefix = marker(raw).or_else(|| row.marker.filter(|ch| raw.starts_with(*ch)));
        ensure!(
            row.marker.is_none() || prefix.is_none() || row.marker == prefix,
            "conflicting bullet markers for {}",
            row.id
        );
        if let Some(ch) = row.marker.or(prefix) {
            if let Some(done) = current.take() {
                finish(page, done, y)?;
            }
            let text = prefix.map_or(raw, |p| raw[p.len_utf8()..].trim_start());
            ensure!(!text.is_empty(), "bullet {} needs its body text", row.id);
            let mut item = Text {
                id: row.id.clone(),
                text: String::new(),
                style: list.style.clone(),
                bounds: [x, y, list.right_px - x, h],
                source_line_ids: vec![row.id],
                bullet: Some(BulletFormat {
                    marker: ch,
                    marker_owner: list.marker_owner,
                    hanging_px: list.hanging_px,
                    list_row_ids: Vec::new(),
                }),
                rotation: 0.,
                region: list.region.clone(),
                copy_id: None,
                copy_range: None,
                format: None,
            };
            append_line(&mut item, page, text)?;
            current = Some(item);
        } else {
            let item = current
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("list starts without a bullet at {}", row.id))?;
            let line = h.max(previous_height);
            let dy = y - previous_top;
            ensure!(
                !raw.is_empty()
                    && dy >= line * 0.45
                    && dy <= line * 2.
                    && (x - item.bounds[0] - list.hanging_px).abs() <= line * 0.65,
                "ambiguous continuation {}: verify the marker, column, indentation and vertical gap",
                row.id
            );
            append_line(item, page, raw)?;
            item.bounds[3] = y + h - item.bounds[1];
            item.source_line_ids.push(row.id);
        }
        previous_top = y;
        previous_height = h;
    }
    if let Some(done) = current {
        finish(page, done, list.bottom_px)?;
    }
    Ok(())
}

/// Check the serialized native paragraph and all its source rows together on reopen.
pub fn verify_export(
    spec: &crate::spec::Spec,
    doc: &deckcraft_engine::model::Presentation,
) -> Result<Vec<serde_json::Value>> {
    use deckcraft_engine::model::text::Bullet;
    use std::collections::BTreeMap;
    let scale = spec.canvas.width_in * 72. / spec.canvas.width_px;
    let mut checked = Vec::new();
    for (page, slide) in spec.pages.iter().zip(&doc.slides) {
        if !page.texts.iter().any(|text| text.bullet.is_some()) {
            continue;
        }
        let shapes: BTreeMap<_, _> = slide
            .shapes
            .iter()
            .filter_map(|sh| sh.name.strip_prefix("octos:text:").map(|id| (id, sh)))
            .collect();
        for t in &page.texts {
            let Some(bullet) = &t.bullet else { continue };
            let body = shapes
                .get(t.id.as_str())
                .and_then(|shape| shape.text.as_ref())
                .with_context(|| format!("missing native bullet {}", t.id))?;
            let [para] = body.paragraphs.as_slice() else {
                anyhow::bail!("bullet {} must be one paragraph", t.id)
            };
            let indent = bullet.hanging_px * scale;
            let near = |value: Option<f64>, expected: f64| {
                value.is_some_and(|n| (n - expected).abs() <= 1. / 12700.)
            };
            let (marker_ok, first_indent) = match bullet.marker_owner {
                MarkerOwner::Artwork => (matches!(&para.props.bullet, Some(Bullet::None)), 0.),
                MarkerOwner::Paragraph => (
                    matches!(&para.props.bullet, Some(Bullet::Char { char }) if char == &bullet.marker.to_string()),
                    -indent,
                ),
            };
            ensure!(
                body.body.wrap == Some(true)
                    && para.text() == t.text
                    && marker_ok
                    && near(para.props.margin_left, indent)
                    && near(para.props.indent, first_indent),
                "exported bullet {} lost its text, marker, wrap or hanging indent",
                t.id
            );
            checked.push(
                serde_json::json!({"page":page.id,"id":t.id,"source_line_ids":bullet.rows(t),"marker_owner":bullet.marker_owner}),
            );
        }
    }
    Ok(checked)
}
