//! A bounded native tool surface. Model judgment stays with the calling agent.
use anyhow::Context as _;
pub mod artwork_contact;
pub mod authoring;
pub mod comparison_review;
pub mod composite_ink;
pub mod deck;
pub mod feedback;
pub mod fit;
pub mod fs;
pub mod geometry;
pub mod intent_evidence;
pub mod label_diff;
pub mod object_review;
pub mod ocr;
mod ocr_placement;
pub mod operations;
pub mod placement;
pub mod qa;
pub mod raster_overlap;
pub mod region_layout;
pub mod relations;
pub mod review;
mod source_lines;
pub mod spec;
pub mod typography;
pub mod visual_diff;
pub mod visual_proof;

use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const ENGINE_REV: &str = "581ffb43217be6aa9850b23eea38473ded6043fd";
pub struct Context {
    pub root: PathBuf,
}
impl Context {
    pub fn new(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        anyhow::ensure!(root.is_dir(), "workspace must be a directory");
        Ok(Self { root })
    }
    /// Execute a top-level request (CLI/plugin boundary), attaching non-blocking
    /// batching hints for standalone calls that are better combined via `operations`.
    pub fn execute_top_level(&self, request: Value) -> Result<Value> {
        let is_standalone_crop = request.get("action").and_then(Value::as_str) == Some("crop");
        let mut value = self.execute(request)?;
        if is_standalone_crop
            && let Some(obj) = value.as_object_mut()
            && !obj.contains_key("hint")
        {
            obj.insert(
                "hint".to_owned(),
                json!(
                    "For multi-region inspection or patch+cycle+crop loops, combine steps with images:[...] in one `operations` call to return measurements and pixels together."
                ),
            );
        }
        Ok(value)
    }

    pub fn execute(&self, request: Value) -> Result<Value> {
        anyhow::ensure!(request.is_object(), "request must be a JSON object");
        match request
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("help")
        {
            "help" if request["topic"].as_str().is_some() => {
                let topic = request["topic"]
                    .as_str()
                    .context("lib::execute: missing required value")?;
                match topic {
                    "review" | "review_pack" | "review_submit" => Ok(json!({
                        "topic": topic,
                        "documentation": include_str!("../references/review-lifecycle.md"),
                        "quality_approved": false
                    })),
                    "source_lines" => Ok(json!({
                        "topic": topic,
                        "required": ["page", "design"],
                        "optional": ["ocr", "additional_lines"],
                        "example_ocr": {"action":"source_lines","page":"p1","design":"input/original.png","ocr":"work/source-ocr.json"},
                        "ocr_file_schema": {"source_sha256":"<sha256 of design>","canvas":[1376,768],"lines":[{"text":"...","box":[0,0,100,40]}]},
                        "example_additional_lines": {"action":"source_lines","page":"p1","design":"input/original.png","additional_lines":[{"text":"...","box":[0,0,100,40]}]},
                        "note": "box uses [x, y, width, height]. External OCR JSONs without source_sha256+canvas:[w,h] cannot be passed as ocr directly; normalize or pass additional_lines.",
                        "quality_approved": false
                    })),
                    "operations" => Ok(json!({
                        "topic": topic,
                        "required": ["steps"],
                        "optional": ["images"],
                        "example": {"action":"operations","steps":[{"action":"patch","spec":"work/d1.json","output":"work/d2.json","edits":[]},{"action":"cycle","spec":"work/d2.json","output":"work/c2","width":1376},{"action":"crop","input":"work/c2/rendered/slide-001.png","box":[100,200,400,180],"output":"work/c2/crop1.png"}],"images":["work/c2/crop1.png"]},
                        "note": "Runs steps in order (stops on first failure, no rollback) and attaches workspace images directly so no separate read_file call is needed.",
                        "quality_approved": false
                    })),
                    "crop" => Ok(json!({
                        "topic": topic,
                        "required": ["input", "output", "box"],
                        "example": {"action":"crop","input":"render.png","output":"work/crop.png","box":[100,200,400,180]},
                        "note": "box is [x, y, width, height] in source image pixels (NOT [x1, y1, x2, y2]). Prefer bundling multiple crops + images:[...] inside action=operations.",
                        "quality_approved": false
                    })),
                    "cycle" | "build" => Ok(json!({
                        "topic": topic,
                        "required": ["spec", "output"],
                        "optional": ["width", "design", "previous_cycle"],
                        "example": {"action":"cycle","spec":"work/deck.json","output":"work/cyc1","width":1376},
                        "note": "output must be a fresh directory. Spec canvas.width_px/height_px must match physical width_in/height_in aspect ratio.",
                        "quality_approved": false
                    })),
                    "patch" => Ok(json!({
                        "topic": topic,
                        "required": ["spec", "output", "edits"],
                        "example": {"action":"patch","spec":"work/d1.json","output":"work/d2.json","edits":[{"page":"p1","id":"t01","set":{"box":[100,80,400,60],"format":{"size_pt":24}}}]},
                        "note": "output must be a fresh file path (never overwrites existing file). Partial set.format merges by default.",
                        "quality_approved": false
                    })),
                    "raster_overlap" => Ok(json!({
                        "topic": topic,
                        "required": ["cycle", "output"],
                        "optional": ["objects"],
                        "example": {"action":"raster_overlap","cycle":"work/cyc1/cycle.json","output":"work/cyc1/overlap.json","objects":["p1/t01"]},
                        "quality_approved": false
                    })),
                    "fit" => Ok(json!({"topic":topic,"usage":fit::usage(),"quality_approved":false})),
                    "layout_search" => Ok(json!({"topic":topic,"usage":placement::usage(),"quality_approved":false})),
                    "layout_region" => Ok(json!({"topic":topic,"usage":region_layout::usage(),"quality_approved":false})),
                    "doctor" => Ok(json!({"topic":topic,"example":{"action":"doctor"},"note":"Check ocr.available before calling action=ocr (false on Linux).","quality_approved":false})),
                    "inspect" => Ok(json!({"topic":topic,"required":["input"],"optional":["output"],"example":{"action":"inspect","input":"delivery/P01-editable.pptx","output":"work/inspect.json"},"quality_approved":false})),
                    "render" => Ok(json!({"topic":topic,"required":["input","output"],"optional":["width","page_numbers"],"example":{"action":"render","input":"delivery/P01-editable.pptx","output":"work/render","width":1376},"quality_approved":false})),
                    "batch" => Ok(json!({"topic":topic,"required":["input","output","commands"],"example":{"action":"batch","input":"work/c1/editable.pptx","output":"delivery/P01-editable.pptx","commands":[]},"quality_approved":false})),
                    _ => bail!("Unknown help topic '{topic}'. Supported topics: review, source_lines, operations, crop, cycle, build, patch, raster_overlap, fit, layout_search, layout_region, doctor, inspect, render, batch. Omit topic for the full action list."),
                }
            }
            "help" => Ok(
                json!({"version":env!("CARGO_PKG_VERSION"),"engine_revision":ENGINE_REV,
                "actions":["source_lines","operations","review_view","doctor","build","cycle","render","inspect","review_pack","review_submit","qa_check","qa_help","fit","layout_search","layout_region","patch","split_text","represent_symbol","batch","commands","image_info","ocr","raster_overlap","compare","compare_cycle","crop","geometry"],
                "units":"spec geometry: canvas pixels; font: points; DeckCraft commands: points",
                "quality_approved":false,"fit":fit::usage(),"layout_search":placement::usage(),"layout_region":region_layout::usage(),"workflow":"Reconstruction: (1) source_lines before first spec -> (2) author complete spec & run one cycle before first handoff -> (3) bundle patch/cycle/crop + images:[...] in one `operations` call.","instructions":"Read the bundled pptx skill and rust-runtime reference for schemas."}),
            ),
            "doctor" => Ok(
                json!({"version":env!("CARGO_PKG_VERSION"),"engine_revision":ENGINE_REV,"runtime":"rust","ocr":ocr::capabilities(),"bundled_fonts":env!("OCTOS_PPTX_BUNDLED_FONTS")=="true","python_required":false,"libreoffice_required":false,"node_required":false,"quality_approved":false}),
            ),
            "source_lines" => source_lines::intake(self,&request),
            "build" | "cycle" => deck::build(self, &request),
            "render" => deck::render(self, &request),
            "inspect" => review::inspect(self, &request),
            "review_pack" => feedback::create(self, &request),
            "review_view" => operations::review_view(self, &request),
            "operations" => operations::run(self, &request),
            "review_submit" => object_review::submit(self, &request),
            "qa_check" => qa::check(self, &request),
            "qa_help" => Ok(json!({"algorithm":qa::ALGORITHM,
                "documentation":include_str!("../references/qa-gates.md"),"quality_approved":false})),
            "patch" => spec::patch(self, &request),
            "split_text" => authoring::split_text(self, &request),
            "represent_symbol" => authoring::represent_symbol(self, &request),
            "layout_region" => region_layout::propose(self, &request)
                .map_err(|e| anyhow::anyhow!("{e:#}\nUsage: {}", region_layout::usage())),
            "fit" => fit::propose(self, &request)
                .map_err(|e| anyhow::anyhow!("{e:#}\nUsage: {}", fit::usage())),
            "layout_search" => placement::search(self, &request)
                .map_err(|e| anyhow::anyhow!("{e:#}\nUsage: {}", placement::usage())),
            "batch" => deck::batch(self, &request),
            "commands" => deck::commands(&request),
            "compare" => review::compare(self, &request),
            "compare_cycle" => comparison_review::compare_cycle(self, &request),
            "crop" => review::crop(self, &request),
            "image_info" => review::image_info(self, &request),
            "ocr" => ocr::recognize(self, &request),
            "raster_overlap" => raster_overlap::run(self, &request),
            "geometry" => (|| {
                anyhow::ensure!(
                    request.get("spec").is_none() || request["spec"].is_string(),
                    "geometry spec must be the deck JSON file path, not a region object or array"
                );
                let mut result = geometry::proposal(&request)?;
                anyhow::ensure!(
                    request.get("spec").is_none() || request["image"].is_string(),
                    "geometry with spec requires the full-page image whose pixels were measured"
                );
                if let Some(path) = request["image"].as_str() {
                    let binding = self.binding(path)?;
                    let blank = review::load_image(self, &self.verify(&binding)?)?.to_rgb8();
                    let quad =
                        geometry::quad(request.get("region").or(request.get("quad")).context("lib::execute: missing required value")?)?;
                    if let Some(source) = request["spec"].as_str() {
                        let spec = spec::load(self, &self.path(source)?, None)?;
                        result = geometry::image_to_canvas_proposal(
                            &request,
                            [blank.width(), blank.height()],
                            [spec.canvas.width_px, spec.canvas.height_px],
                        )?;
                        result["spec"] = self.binding(self.path(source)?)?;
                        result["geometry_units"] = json!("canvas_pixels");
                    } else {
                        result["geometry_units"] = json!("source_image_pixels");
                        result["coordinate_warning"] = json!(
                            "These coordinates are image pixels, not necessarily spec canvas pixels. Supply spec with a full-page image for explicit conversion before using the proposal in page data."
                        );
                    }
                    result["owner_boundary"] = visual_proof::owner_boundary(&blank, quad);
                    result["owner_boundary_units"] = json!("source_image_pixels");
                    result["image"] = binding;
                }
                result["proposal_scope"] = json!("geometry of supplied coordinates; actual border and semantic ownership require verification");
                Ok(result)
            })().map_err(|e: anyhow::Error| anyhow::anyhow!("{e:#}\nUsage: {}", geometry::usage())),
            other => bail!("unknown action {other}"),
        }
    }
}

pub fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing or empty string {key}"))
}

#[cfg(test)]
mod top_level_hint_tests {
    use super::*;

    #[test]
    fn standalone_crop_adds_operations_hint_while_nested_operations_crop_stays_clean() {
        let dir = tempfile::tempdir().expect("tempdir");
        let img = image::RgbImage::from_pixel(64, 64, image::Rgb([240, 240, 240]));
        let src = dir.path().join("src.png");
        img.save(&src).expect("save src");

        let ctx = Context::new(dir.path()).expect("context");
        let help = ctx
            .execute_top_level(json!({"action": "help"}))
            .expect("help");
        assert!(
            help["workflow"]
                .as_str()
                .is_some_and(|w| w.contains("source_lines") && w.contains("operations")),
            "help should include concise reconstruction workflow summary"
        );

        let standalone = ctx
            .execute_top_level(json!({
                "action": "crop",
                "input": "src.png",
                "output": "out1.png",
                "box": [0, 0, 32, 32]
            }))
            .expect("standalone crop");
        assert!(
            standalone["hint"]
                .as_str()
                .is_some_and(|h| h.contains("operations")),
            "standalone crop should include operations batching hint"
        );

        let batched = ctx
            .execute_top_level(json!({
                "action": "operations",
                "steps": [{
                    "action": "crop",
                    "input": "src.png",
                    "output": "out2.png",
                    "box": [0, 0, 32, 32]
                }],
                "images": ["out2.png"]
            }))
            .expect("operations crop");
        assert!(
            batched["results"][0]["result"].get("hint").is_none(),
            "nested crop inside operations must not emit redundant hint"
        );

        let sl_help = ctx
            .execute_top_level(json!({"action": "help", "topic": "source_lines"}))
            .expect("source_lines help");
        assert_eq!(sl_help["topic"], "source_lines");
        assert!(sl_help["ocr_file_schema"].is_object());

        let oob = ctx
            .execute_top_level(json!({
                "action": "crop",
                "input": "src.png",
                "output": "bad.png",
                "box": [40, 40, 50, 50]
            }))
            .expect_err("out-of-bounds crop must fail");
        let oob_msg = format!("{oob:#}");
        assert!(
            oob_msg.contains("64x64") && oob_msg.contains("[x, y, width, height]"),
            "crop error must name image dimensions and box convention, got: {oob_msg}"
        );

        let bad_ocr = dir.path().join("bad-ocr.json");
        std::fs::write(&bad_ocr, r#"{"lines":[{"text":"hi","box":[0,0,10,10]}]}"#).unwrap();
        let sl_err = ctx
            .execute_top_level(json!({
                "action": "source_lines",
                "page": "p1",
                "design": "src.png",
                "ocr": "bad-ocr.json"
            }))
            .expect_err("missing canvas must fail clearly");
        let sl_msg = format!("{sl_err:#}");
        assert!(
            sl_msg.contains("source_sha256") && sl_msg.contains("additional_lines"),
            "source_lines error must explain required schema, got: {sl_msg}"
        );
    }
}
