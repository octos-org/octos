//! A bounded native tool surface. Model judgment stays with the calling agent.
use anyhow::Context as _;
pub mod artwork_contact;
pub mod authoring;
mod bullet_list;
pub mod check;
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
mod region_comparison;
pub mod region_layout;
pub mod relations;
mod renderer_probe;
mod repair_commands;
mod repair_export;
pub mod review;
pub mod source_artwork;
mod source_lines;
pub mod spec;
pub mod typography;
pub mod visual_diff;
pub mod visual_proof;

use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const ENGINE_REV: &str = "a812160f5bb3575d6a9db4ce7db5264b080f5ce9";
pub struct Context {
    pub root: PathBuf,
}
impl Context {
    pub fn new(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        anyhow::ensure!(root.is_dir(), "workspace must be a directory");
        Ok(Self { root })
    }
    /// Execute a top-level request (CLI/plugin boundary). Enforces batched visual
    /// review by rejecting standalone top-level `crop` calls in favor of
    /// `review_sheet` (compact multi-region / side-by-side JPEG returned directly
    /// in model_media) or `operations` (bundled patch+cycle+crop).
    pub fn execute_top_level(&self, request: Value) -> Result<Value> {
        if request.get("action").and_then(Value::as_str) == Some("crop") {
            bail!(
                r#"Standalone top-level `crop` is disabled to prevent single-crop turn loops and multi-MB PNG bloat. Use `action: "review_sheet"` to pack all suspect regions or side-by-side (left/right) comparisons into one compact JPEG returned directly in model_media: {{"action":"review_sheet","output":"work/check.jpg","items":[{{"label":"region1","left":"input/original.png","right":"work/c1/rendered/slide-001.png","box":[0.05,0.20,0.45,0.60]}}]}}. Or bundle `crop` inside `action: "operations"` alongside `patch`/`cycle`."#
            );
        }
        self.execute(request)
    }

    pub fn execute(&self, request: Value) -> Result<Value> {
        anyhow::ensure!(request.is_object(), "request must be a JSON object");
        match request
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("help")
        {
            "help" if request["topic"].as_str().is_some() => match request["topic"].as_str().context("lib::execute: missing required value")? {
                "review_preview" => Ok(json!({"action":"review_preview","required":["input","output"],
                    "example":{"action":"review_preview","input":"final/rendered/slide-001.png","output":"review/views/slide-001.png"},
                    "description":"Source-bound whole-page PNG at up to 1024 px on the long edge, within the host image reader's 5 MiB limit. Open the returned view and use native crop on the original for finer detail.","quality_approved":false})),
                "review" | "review_pack" | "review_submit" => Ok(json!({"topic":request["topic"],"documentation":include_str!("../references/review-lifecycle.md"),"quality_approved":false})),
                "patch" => Ok(json!({"topic":"patch","supports_output_page":true,
                    "output_page":"Optional page ID; all edits must target that page, and output contains one page object instead of a full spec.",
                    "page_scoped_assets":"Page output verifies only that page's assets; all page source JSON is bound and structurally validated. Image bindings are in the emitted page, not sources. Compare their hashes to the frozen image inventory; the final full build verifies every page's assets.",
                    "response_fields":["output_kind","page_id","page","sources","changes"],"quality_approved":false})),
                "batch" => Ok(json!({"topic":"batch","supports_guarded_text_edits":true,
                    "page_repair_commands":repair_commands::COMMANDS,
                    "guarded_text_edits":"Optional boolean; rejects text.set and requires a specific text.find match for text.replace.",
                    "quality_approved":false})),
                "source_lines" => Ok(json!({
                    "topic": request["topic"],
                    "required": ["page", "design"],
                    "optional": ["ocr", "additional_lines"],
                    "example_ocr": {"action":"source_lines","page":"p1","design":"input/original.png","ocr":"work/source-ocr.json"},
                    "ocr_file_schema": {"source_sha256":"<sha256 of design>","canvas":[1376,768],"lines":[{"text":"...","box":[0,0,100,40]}]},
                    "example_additional_lines": {"action":"source_lines","page":"p1","design":"input/original.png","additional_lines":[{"text":"...","box":[0,0,100,40]}]},
                    "note": "box uses [x, y, width, height]. External OCR JSONs without source_sha256+canvas:[w,h] cannot be passed as ocr directly; normalize or pass additional_lines.",
                    "quality_approved": false
                })),
                "review_sheet" => Ok(json!({
                    "topic": request["topic"],
                    "required": ["output", "items"],
                    "optional": ["columns", "tile_width", "attach"],
                    "example_grid": {"action":"review_sheet","output":"work/all-slides.jpg","columns":2,"items":[{"label":"P01","image":"delivery/P01-preview.png"},{"label":"P03","image":"delivery/P03-preview.png"}]},
                    "example_compare": {"action":"review_sheet","output":"work/p17-check.jpg","items":[{"label":"full","left":"input/p17/original.png","right":"delivery/P17-preview.png"},{"label":"phone","left":"input/p17/original.png","right":"delivery/P17-preview.png","box":[0.05,0.22,0.48,0.65]}]},
                    "note": "Packs 1..16 tiles or side-by-side (left/[middle]/right) comparisons into one compact JPEG (~150-350 KB) and attaches it directly in model_media (attach defaults to true). `box` accepts [x,y,w,h] in 0..1 normalized fractions (auto-aligning mismatched original/render resolutions!) or left-image pixels. Top stripe: blue=left, amber=middle, green=right.",
                    "quality_approved": false
                })),
                "operations" => Ok(json!({
                    "topic": request["topic"],
                    "required": ["steps"],
                    "optional": ["images"],
                    "example": {"action":"operations","steps":[{"action":"patch","spec":"work/d1.json","output":"work/d2.json","edits":[]},{"action":"cycle","spec":"work/d2.json","output":"work/c2","width":1376},{"action":"review_sheet","output":"work/c2/check.jpg","items":[{"label":"hdr","left":"input/original.png","right":"work/c2/rendered/slide-001.png","box":[0.0,0.0,1.0,0.2]}]}]},
                    "note": "Runs steps in order (stops on first failure, no rollback) and merges model_media from cycle/review_sheet plus images:[...].",
                    "quality_approved": false
                })),
                "crop" => Ok(json!({
                    "topic": request["topic"],
                    "required": ["input", "output", "box"],
                    "example": {"action":"operations","steps":[{"action":"crop","input":"render.png","output":"work/crop.jpg","box":[100,200,400,180]}],"images":["work/crop.jpg"]},
                    "note": r#"Standalone top-level `crop` is disabled. Use `action: "review_sheet"` for multi-region or side-by-side JPEG comparisons, or bundle `crop` inside `action: "operations"`. box is ALWAYS [x, y, width, height]."#,
                    "quality_approved": false
                })),
                "cycle" | "build" => Ok(json!({
                    "topic": request["topic"],
                    "required": ["spec", "output"],
                    "optional": ["page", "width", "reuse_comparisons", "attach_preview"],
                    "example": {"action":"cycle","spec":"work/deck.json","output":"work/cyc1","width":1376},
                    "note": "output must be a fresh directory. `cycle` automatically emits and attaches compact `review-overview.jpg` ([design | render] side-by-side when design is set) in model_media (set attach_preview:false to skip). Spec canvas.width_px/height_px must match physical width_in/height_in aspect ratio.",
                    "quality_approved": false
                })),
                "raster_overlap" => Ok(json!({
                    "topic": request["topic"],
                    "required": ["cycle", "output"],
                    "optional": ["objects"],
                    "example": {"action":"raster_overlap","cycle":"work/cyc1/cycle.json","output":"work/cyc1/overlap.json","objects":["p1/t01"]},
                    "quality_approved": false
                })),
                "fit" => Ok(json!({"topic":request["topic"],"usage":fit::usage(),"quality_approved":false})),
                "layout_search" => Ok(json!({"topic":request["topic"],"usage":placement::usage(),"quality_approved":false})),
                "layout_region" => Ok(json!({"topic":request["topic"],"usage":region_layout::usage(),"quality_approved":false})),
                "doctor" => Ok(json!({"topic":request["topic"],"example":{"action":"doctor"},"note":"Check ocr.available before calling action=ocr (false on Linux).","quality_approved":false})),
                "inspect" => Ok(json!({"topic":request["topic"],"required":["input"],"optional":["output"],"example":{"action":"inspect","input":"delivery/P01-editable.pptx","output":"work/inspect.json"},"quality_approved":false})),
                "render" => Ok(json!({"topic":request["topic"],"required":["input","output"],"optional":["width","page_numbers"],"example":{"action":"render","input":"delivery/P01-editable.pptx","output":"work/render","width":1376},"quality_approved":false})),
                _=>bail!("Unknown help topic. Use check, review (review_pack/review_submit), review_sheet, source_lines, operations, crop, cycle, build, patch, raster_overlap, fit, layout_search, layout_region, doctor, inspect, render or batch. Omit topic for the full operation list."),
            },
            "help" => Ok(
                json!({"version":env!("CARGO_PKG_VERSION"),"engine_revision":ENGINE_REV,
                "actions":["check","review_sheet","source_lines","operations","review_view","review_preview","doctor","build","cycle","render","inspect","review_pack","review_submit","qa_check","qa_help","fit","layout_search","layout_region","patch","split_text","represent_symbol","batch","commands","image_info","ocr","raster_overlap","compare","compare_cycle","crop","geometry"],"aliases_of_check":check::ALIASES,
                "units":"spec geometry: canvas pixels; font: points; DeckCraft commands: points",
                "quality_approved":false,"fit":fit::usage(),"layout_search":placement::usage(),"layout_region":region_layout::usage(),"workflow":"Fast enforced loop: (1) build complete spec in one shot -> (2) run `cycle` (auto-attaches compact [design|render] review-overview.jpg) -> (3) inspect all suspect regions in ONE `review_sheet` call (.jpg, normalized 0..1 boxes; standalone top-level `crop` is disabled) -> (4) batch all edits in one `patch`+`cycle` (or `operations`).","instructions":"Read the bundled pptx skill and rust-runtime reference for schemas."}),
            ),
            "doctor" => Ok(
                json!({"version":env!("CARGO_PKG_VERSION"),"engine_revision":ENGINE_REV,"runtime":"rust","ocr":ocr::capabilities(),"bundled_fonts":env!("OCTOS_PPTX_BUNDLED_FONTS")=="true","python_required":false,"libreoffice_required":false,"node_required":false,
                "renderer_probe": if request["check_renderer"] == true {renderer_probe::check(self, &request)?} else {json!({"requested":false,"request":{"action":"doctor","check_renderer":true}})},
                "quality_approved":false}),
            ),
            "source_lines" => source_lines::intake(self,&request),
            "build" | "cycle" => deck::build(self, &request),
            "render" => deck::render(self, &request),
            "inspect" => review::inspect(self, &request),
            "review_pack" => feedback::create(self, &request),
            "review_view" => operations::review_view(self, &request),
            "review_preview" => review::review_preview(self, &request),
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
            "review_sheet" => review::review_sheet(self, &request),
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
            "check" => check::check(self, &request),
            other if check::ALIASES.contains(&other) => check::check(self, &request),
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
