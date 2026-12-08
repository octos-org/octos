---
name: pptx-runtime
description: Native PPTX build, edit, render and evidence tools. Use with the bundled pptx production skill.
---

Call `pptx_tool` with an `action`. Read the `pptx` skill and its `references/rust-runtime.md`
before making a deck. This binary provides mechanics, not content, visual decisions,
an image generator or another task scheduler. Use the existing image-generation tool
and peer sessions selected for the task. Read the returned PNG files with the host's
image-capable `read_file` tool; paths alone are not visual review.

For the full-deck one-maker-per-page workflow, read [page-first admission](references/page-first.md).
For new separable decks, give each page its own maker and independent reviewer. Use each executing session’s exact identity. When staging returns only a slug or queue key, put a lightweight doctor call (`check_renderer:false`) in the initial peer briefs and collect `continuation.host_identity` replies in parallel. Freeze their version 2 plan with `evidence_init` using `verification_mode:"per_page"`. Every page owns its art, render, repair and final visual verdict before compilation.
The coordinator dispatches unresolved scoring and capability questions to Octos
peers through [page dispatch](references/page-dispatch.md). The original
reviewer retains the verdict and the quality gate remains in force.
The coordinator declares the complete task-local plan before production. `page_gate`
reports bound per-page review readiness; `build`/`cycle` and `batch` then refuse
multi-page output until the active plan passes. This checks evidence and ownership
declarations, not whether real peers ran or whether a model's visual score is correct.

`page_publish` derives the assigned candidate manifest from a current one-page
cycle and native render receipts. A one-page `cycle` accepts
`publish_candidate:true` to do this in the same call. Existing post-build edits
require the actual `artifact`, `render_receipt` and ordered native `receipts`;
do not silently publish the pre-repair PPTX. Publication emits review handoff
data. Use `freeze_inputs:true` to keep the published page's root and
source immutable. Reviewers submit their own judgment and actual evidence with
`page_review_submit` using the exact candidate ID. See
[page verdict](references/page-verdict.md). The host uses its existing
peer queue to route the fresh candidate to its independent reviewer.

Use page `bullet_lists` for OCR-backed lists. One marker starts one native
paragraph; its unmarked continuation rows share that paragraph and wrap at the
list's right edge. For reconstruction the artwork owns each visible marker by default.
The text box carries editable body copy. Check the blank and full renders
for exactly one marker at each reference position. The build receipt binds every contributing source row to the
reopened item. See the production skill's `references/native-builder.md`.
**Enforced low-turn workflow & schema rules (reconstruction, review & repair):**
1. **Check capabilities & schemas first:** Call `doctor` once (`ocr.available == false` on Linux → never call `action: "ocr"`; use supplied OCR JSON files instead). Use `{"action":"help","topic":"<action>"}` for exact schemas (`review_sheet`, `source_lines`, `operations`, `cycle`, `patch`, `raster_overlap`, `fit`, `layout_region`).
2. **One-shot spec build + auto-preview `cycle`:** Compute coordinates up front (programmatically with `jq`/TSV or a single `write_file`), author the complete page spec in one pass, and run ONE `cycle` (`width: 1376` is fast and crisp). `cycle` automatically writes and attaches compact `review-overview.jpg` (`[design | render]` side-by-side JPEG, ~150–300 KB) directly in `model_media` — do NOT separately `read_file` 3–4 MB full-res PNGs when `review-overview.jpg` already shows the slide. Hand off early via `peer_publish` without self-tweaking loops.
3. **Batch visual review with `review_sheet` (standalone `crop` is blocked):** Top-level `action: "crop"` is rejected. Use `action: "review_sheet"` with `.jpg` output to inspect:
   - **Multi-slide overview in 1 call:** `{"action":"review_sheet","output":"work/overview.jpg","columns":2,"items":["delivery/P01-preview.png",...]}`
   - **Multi-region detail zoom in 1 call:** `{"action":"review_sheet","output":"work/p17-zoom.jpg","items":[{"label":"phone","left":"input/p17/original.png","right":"delivery/P17-preview.png","box":[0.05,0.22,0.48,0.65]}, ...]}` — normalized `0..1` `[x,y,w,h]` boxes auto-align mismatched resolutions (`2752x1536` vs `1600x900`) and return ONE compact JPEG directly in `model_media`. Cap review at **1–2 `review_sheet` calls per slide**.
4. **Batch repairs & tight QA budget:** Apply all fixes for a slide in ONE `patch` + `cycle` (bundled via `action: "operations"`). For multi-slide independent QA audits, start with ONE 4-slide `review_sheet` + `inspect` across all decks, then build at most ONE zoomed `review_sheet` per slide with actual visual suspects (target ≤ 20 turns total; never create dozens of individual crop PNGs).
5. **Key coordinate & file rules:** `box` is ALWAYS `[x, y, width, height]` (NOT `[x1, y1, x2, y2]`); `patch` and `cycle` require a **fresh** `output` path; `canvas.width_px / height_px` must match physical `width_in / height_in`. For `source_lines`, `ocr` requires `{source_sha256, canvas:[w,h], lines:[{text,box:[x,y,w,h]}]}` (or omit `ocr` and pass `additional_lines`).

Choose local text targets and same-role sizes from the artwork before fitting.
`patch` merges partial `set.format` values by default and reports effective
before/after formatting; use explicit `format_mode:"replace"` to reset overrides.
`split_text` partitions one native text into independently placed fragments,
retains the canonical copy, and validates complete non-overlapping `copy_range`
coverage. It cannot replace a written symbol with a claimed raster equivalent.
See the production skill's `references/rust-runtime.md` for these schemas.

Stage approved text on the page row as `editable_copy`, mapping each occurrence ID to its text. On publication the independent reviewer compares the reconstruction with its original and records any material discrepancies against that candidate. A draft cycle lists all missing native occurrences in `missing_editable_copy`. Restore them before sending the page for review.

When preparation identifies local illustrations to retain, bind its reference,
preparation and text measurements once on the coordinator's page assignment.
The runtime picks up bound `preparation` and `measurements` job inputs alongside
the reference, or an explicit `source_artwork` handoff. Build and cycle inherit those regions even when the maker omits
them. Consecutive `text.fitSingleLine` operations report conflicting font floors
together with the affected shape names and native point sizes.

For a single-page PPTX, `batch` accepts `shape.matchStroke`, `text.fitSingleLine`
and `shape.replaceWithLayout`. Use these when the reference stroke, legal text box
or replacement layout is known. The runtime chooses the physical edits and
returns their results. See `help` with `topic:"batch"` for the parameter names.

`cycle` also emits native QA for every text object. After each `cycle`, run
`{"action":"check","cycle":"<attempt>/cycle.json"}` once: it remeasures the
actual PPTX and returns every native problem in one bounded list (`findings`,
`by_code`, `diagnosis`); model pass/dismissal claims cannot clear it. Add
`"record":true` once content and layout are settled so later attempts are held
to those constraints. `evidence_record`, `evidence_retarget` and `review_merge`
are retired and return `status:"retired"` without evaluating. Use `qa_check` for a standalone check (CLI exit 2 means
fail/unknown). Call `action: qa_help` for the embedded constraint schemas,
repair feedback, coverage limits and the distinction between mechanical and visual
acceptance. No extra model-written harness or checking script is needed.

Read `native_qa.diagnosis` before deciding to repair again. It separates measured
constraint violations, visual questions and measurement gaps. An unsupported
owner boundary is not automatically a misplaced label; a raster-contact question
is not automatically an intentional overlay. Diagnosis changes neither acceptance
nor the existing exit policy. See `references/qa-gates.md`.

For readable whole-page coverage, call `review_pack` with `cycle` and a fresh
`output` directory. Supply `previous_cycle` after a revision. It writes separate,
unresized current/blank/design quadrant images independent of detector findings,
matched before/current contextual crops for changed objects, and the persistent,
new and no-longer-detected mechanical findings. The report never labels a blank
as a design reference. Read the images using the host's image-capable tool and
give the pack to the existing independent peer; generating it is not inspection.
`pages` / `page_numbers` selects a page batch. Unscoped multi-page requests return a lightweight plan without crops. Submit the page reviews, then run `check` on the same cycle; final review must cover all pages. See [review lifecycle](references/review-lifecycle.md).
Changed acceptance targets or measurement criteria cannot count as repaired defects.

`review_pack` also produces a detector-independent inventory of **every** text
object, matched native-pixel crops, small `view_batches`, and an unreviewed
`object-review-template.json`. Follow [object visual review](references/object-visual-review.md).
Review requires current object-level observations for ownership,
containment, alignment, direction and typography; missing/stale observations stay
unknown. Whole-page claims cannot substitute for this evidence. Use the selected
model's own vision; no additional vision service is introduced.

See [review lifecycle](references/review-lifecycle.md) for the review pack/submit
flow and peer collaboration.

The index also includes `relation_signals`: local surface directions/offsets and
canonical-text OCR reference candidates. Treat them as measured questions, not
automatic defects. `intentional` requires a measured `support_id` from that
signal's `intentional_options`; a prose explanation alone cannot close it.
No supported explanation means unknown or defect, never an invented pass.
Raster OCR/ink overlap is collected automatically. Native glyph contact with
blank-image contrast edges is measured without OCR and also checked afresh by
the final native QA gate. Read the returned contact points and local crops;
contact is a candidate interference, not proof that the artwork is an arrow or
that an overlap is unintended. Keep unresolved overlays unknown, not silently
passed or automatically erased.
Submit authored object and relation observations through
`review_submit` with `pack`, `observations` and a fresh `output`; Rust binds hashes
and checks disposition consistency. OCR-assisted anchors currently require macOS
Vision; surface measurements work without OCR. Missing evidence is not approval.

When text fits but its visible glyphs are misplaced, use `fit` with
`ink_align: "top" | "middle" | "bottom"` and optional
`targets: [{"page":"page-id","id":"text-id","box":[x,y,w,h]}]` in canvas pixels.
Horizontal placement uses the existing style alignment. The tool measures actual
isolated glyph ink with DeckCraft and returns placement in `set.box` plus
before/after measurements. Source, font size and owner geometry are preserved;
font changes require explicit `min_size_pt` / `max_size_pt`. Inspect the composite after
applying the proposal. For local slanted labels, establish the frame with
`geometry` first, then include the same rigid angle as `targets[].rotation`.
Alignment follows the label axes; the entire rotated frame must remain inside
the owner and canvas. Infeasible targets, angle mismatches, perspective and
justified text get explicit feedback instead of guessed edits.

If unused frame height alone prevents a valid placement, the tool reduces that
height while retaining the largest feasible line-box space. It preserves font,
wrap width, complete line layout, and the original owner/canvas constraints.
The result records `frame_height_adjustment`; apply the whole proposed box,
including its height. A genuine glyph/owner conflict remains infeasible.

Read the returned `mode` and `placement_proposal_count`: `size_measurement`
without `ink_align` computes no placement. Do not report size-only output as
an aligned label. Only a `proposed` ink-alignment row with `set.box` supplies
an applicable placement; preserve and inspect any infeasible reason.

Keep coordinate spaces explicit. When measuring a full-page image, call
`geometry` with both `image` and `spec`: input region/padding are image pixels,
and the returned box/region are converted to spec canvas pixels. The result
records both dimensions and scale. Without `spec`, output stays in image pixels
and must not be copied blindly into page data. Do not pass a crop as a full page;
crop coordinates require their original offset first. Aspect mismatches are
rejected, but matching aspect alone does not prove an image is a full page.
`spec` is the deck JSON path string; `quad` remains a separate top-level field.
Read `owner_boundary` rather than filtering it away: the proposal is geometry
of the supplied corners, not proof that those corners match the artwork.

When changing a text column's width, add `reflow:true` to `fit`; otherwise a
target only requests translation, not new wrapping. For repeated artwork/line
collisions, use `layout_search` rather than repeatedly guessing coordinates.
Choose an independent local `area`, include solid illustration interiors in
`forbidden`, and inspect the returned obstacle overlay and candidate PNGs.
`register:true` freezes those constraints for automatic checks of the actual
PPTX in later `cycle` and `qa_check`; a prose pass cannot
clear a remaining collision. See [placement](references/placement.md) for syntax
and conservative detector limits. Apply a chosen proposal through the existing
page source, rebuild, and check the composite with its neighbors. An empty
candidate list means this bounded search found none, not that the page is impossible.

`fit` supports explicit size intervals and `max_lines`, including labels that
already fit their large frames but must occupy one line in a smaller local slot.
Omitted bounds retain the current size; equal min/max requests one exact size.
The search keeps explicit newlines and rejects emergency breaks inside words.
It reports exact font-face provenance and returns `font_unresolved` with no edits
when fitting would use fallback or missing glyphs. Select an installed face that
covers the text; do not silently accept another font's measurements.
Use `reflow:true` with a measured local target when its width changes. Unsupported
options now fail rather than being ignored. `state:no_fit_within_bounds` or
`placement_infeasible` has no applicable edits; never apply a partial shrink as
if it met the target. To keep a declared same-role list uniform, use
`group:{page,id,size_pt}` with explicit targets for every member, `reflow:true`
and `ink_align`. The chosen size is exact; do not combine it with min/max.
If one member fails, all group edits are withheld and `group.blocking_objects`
identifies the conflict. Membership/targets remain model decisions. Independent
maximum-size fitting can yield different sizes and is not a uniform-list solver.

`inspect` reports actual `font_runs` (family/point-size/bold/italic), rendered sizes
and source-format mismatches per object. For repeated labels, declare each
same-role set in its page's `typography_groups`, e.g.
`[{"id":"steps","members":["step-a","step-b"],"fields":["font","size_pt"],"basis":"same-level step descriptions; heading excluded"}]`.
The producer decides membership from the design, not page numbers. `cycle`
and `qa_check` check the reopened PPTX formatting and produce
`TYPOGRAPHY_GROUP_MISMATCH` for differences. Do not include deliberate hierarchy
differences. Existing group constraints are retained during repair; deleting
members does not count as fixing typography. Groups are an explicit contract,
not automatic semantic recognition. See [parity audit](references/codex-parity.md)
for remaining differences from the local Codex scripts.

`cycle` generates whole-page comparisons for every declared design reference.
Read the comparison manifest and actual images; classify all regions in the
existing review's `comparisons` entries. Missing/stale coverage stays incomplete,
and reviews are reused only for unchanged image hashes. For an
older cycle use `compare_cycle`, without rebuilding its PPTX. Differences are
review prompts, not automatic defects or a quality score. Comparison reports also
include `label_evidence`: contextual design/render/difference panels and placement,
line-clearance or uncertainty findings per native text object. Follow the bundled
`pptx/references/label-comparison.md`; record findings individually in
`review.comparisons[].label_findings`, with their current evidence hashes. Whole-page
font-difference explanations cannot close line-clearance or alignment findings.

The same executable accepts JSON on stdin: `octos-pptx pptx_tool < request.json`.

Cycle inspection now includes `composite_ink`: actual full-minus-derived-blank
components attributed to reopened character cells. Read missing/ambiguous-cell
feedback rather than equating isolated glyph presence with final visibility.
These unknowns can mean occlusion, low contrast or mapping limits; examine their
context crops. Attribution itself does not prove correct arrow/card relationships.

For residual bitmap text, use
`{"action":"raster_overlap","cycle":"attempt/cycle.json","output":"review/raster"}`
(optional `page` is a source ID). It OCRs the actual derived blank, joins text
detections to overlapping native objects, and returns a report with matched
design/blank/render crops. Open those images and ask the existing reviewer peer
to judge duplication versus legitimate nearby symbols. No new model caller or
task loop is introduced. OCR is currently macOS-only; no candidates is not a pass.
`octos-pptx mcp` exposes DeckCraft's existing headless MCP for compatible clients.
Both modes confine document access to `OCTOS_SESSION_WORKSPACE` (default: current directory).
Use fresh output paths: the tool refuses to overwrite deck sources or previous attempts.

Text localization: `action: ocr` (macOS Vision) returns hash-bound text candidates,
confidence and pixel quadrilaterals. `doctor` reports availability. It is not an
exact transcript or visual acceptance check.

Before a repair cycle, read [review lifecycle](references/review-lifecycle.md).

Use `operations` with ordered `steps` (ordinary action requests) and optional workspace
`images` to return crops/OCR/patch/cycle results and actual pixels in one tool
response. It stops at the first failure and reports completed steps; no rollback.
Use `review_view` with `cycle`, `index` (view-index.json) and zero-based `groups`
to return bound reference/current images with measurement candidates. These
operations never approve visual quality.

For repeated numeric font/position trials, use `fit` or `layout_region` on the
whole same-role group. `layout_region` returns the reference context and each
feasible candidate context directly as images; compare them without rereading
the same files. Pick a complete candidate before the next full cycle.

Local raster repairs can be declared in page `artwork_layers` or replaced via
`patch.artwork_layers` page/layers rows. The builder paints these layers between
the original background and native text, preserves them in the derived blank,
and binds their image bytes into the checked cycle. Use this path for supported
local repairs instead of post-build insertion/reordering. It does not approve
texture seams, erase glyphs automatically, or make raster text editable. Schemas
are in the production skill's native-builder and rust-runtime references.

For a deck assembled from accepted page artifacts, use the [assembled delivery review](references/assembled-delivery.md). With per-page delivery the coordinator supplies the assembly receipt and QA path to `evidence_assembled`. An explicitly requested independent whole-deck review uses the separate rendered-deck procedure.

For reconstruction from an original image, use `source_lines` before making the first spec. Keep the returned source IDs on editable objects, repair by the same IDs, and complete the independent per-line review on the actual candidate. See `references/placement.md` and `references/review-lifecycle.md`.
