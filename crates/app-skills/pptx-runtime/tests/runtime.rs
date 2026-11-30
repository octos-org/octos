use octos_pptx::{Context, fs::sha_file};
mod common;
use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Stdio},
};

/// Font-selection evidence for a cycle's non-requested (fallback) text ranges, so an OCR
/// failure shows which face actually drew each grapheme run. Used by the macOS OCR test.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn cn_font_usage(ctx: &Context, inspection: &str) -> String {
    let rows = ctx.json(inspection).unwrap_or_default()["fonts"].clone();
    let rows: Vec<Value> = rows
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|r| r["reason"].as_str() != Some("requested"))
                .map(|r| {
                    json!({"start":r["start"],"end":r["end"],"actual":r["actual"],
                        "reason":r["reason"],"missingGlyph":r["missingGlyph"]})
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::to_string(&rows).unwrap_or_default()
}

fn fixture(root: &std::path::Path) -> Context {
    let ctx = Context::new(root).unwrap();
    let mut image = image::RgbImage::from_fn(1280, 720, |x, y| {
        if (50..1230).contains(&x) && (150..650).contains(&y) {
            image::Rgb([220, 235, 240])
        } else {
            image::Rgb([250, 246, 238])
        }
    });
    for x in 60..=620 {
        for dy in 0..3 {
            image.put_pixel(x, 180 + dy, image::Rgb([20, 20, 20]));
            image.put_pixel(x, 300 - dy, image::Rgb([20, 20, 20]));
        }
    }
    for y in 180..=300 {
        for dx in 0..3 {
            image.put_pixel(60 + dx, y, image::Rgb([20, 20, 20]));
            image.put_pixel(620 - dx, y, image::Rgb([20, 20, 20]));
        }
    }
    image.save(root.join("art.png")).unwrap();
    let spec = json!({"schema_version":1,"canvas":{"width_px":1280,"height_px":720,"width_in":12.8,"height_in":7.2},
        "styles":{"heading":{"font":"Inter","size_pt":28,"bold":true,"locked":true},"body":{"font":"Inter","size_pt":18}},
        "pages":[{"id":"overview","background":"art.png","design":"art.png","copy":{"heading":"Native editable deck","a":"Repeated label","b":"Repeated label","tilted":"Rotated label"},
        "regions":{"label":{"quad":[[60,180],[620,180],[620,300],[60,300]],"scope":"label","basis":"Synthetic card"}},
        "texts":[{"id":"heading","text":"Native editable deck","style":"heading","box":[60,30,1100,90]},
        {"id":"a","text":"Repeated label","style":"body","box":[75,200,500,70],"region":"label"},
        {"id":"b","text":"Repeated label","style":"body","box":[700,200,500,70]},
        {"id":"tilted","text":"Rotated label","style":"body","box":[400,420,450,80],"rotation":-12}]}]});
    ctx.write_json("deck.json", &spec).unwrap();
    ctx
}

#[test]
fn cycle_checks_maker_removals_before_rendering_or_releasing_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = fixture(dir.path());
    let run = |intent: Value, output: &str| {
        ctx.execute(json!({
            "action":"cycle","spec":"deck.json","output":output,"width":64,"repair_intent":intent
        }))
    };
    ctx.write_json("edits.json", &json!({"remove_ids":["tilted","heading"]}))
        .unwrap();
    let first = ctx.binding("edits.json").unwrap();
    let err = run(first.clone(), "retained").unwrap_err().to_string();
    assert!(
        err.contains("repair_execution_conflict")
            && err.contains("tilted")
            && err.contains("heading")
    );
    assert!(!dir.path().join("retained").exists());
    ctx.replace_json("edits.json", &json!({"remove_ids":["discarded-copy"]}))
        .unwrap();
    assert!(
        run(first, "stale")
            .unwrap_err()
            .to_string()
            .contains("intent changed")
    );
    let replacement = ctx.binding("edits.json").unwrap();
    let receipt = run(replacement.clone(), "fixed").unwrap();
    assert_eq!(
        ctx.json("fixed/cycle.json").unwrap()["repair_intent"],
        replacement
    );
    assert_eq!(receipt["quality_approved"], false);
    assert_eq!(
        receipt["peer_review_handoff"]["ready_for_independent_review"],
        true
    );
    ctx.write_json("postbuild-edits.json", &json!({"remove_ids":["tilted"]}))
        .unwrap();
    let render = ctx.execute(json!({"action":"render","input":"fixed/editable.pptx",
        "output":"postbuild-preview","repair_intent":ctx.binding("postbuild-edits.json").unwrap()}));
    assert!(
        render
            .unwrap_err()
            .to_string()
            .contains("repair_execution_conflict")
    );
    assert!(!dir.path().join("postbuild-preview/render.json").exists());
    ctx.write_json(
        "replace.json",
        &json!({"remove_ids":["tilted"],"upsert_texts":[
        {"id":"tilted","text":"Rotated label"},{"id":"tilted","rotation":348.0}]}),
    )
    .unwrap();
    run(ctx.binding("replace.json").unwrap(), "replace-then-update").unwrap();
    ctx.replace_json(
        "replace.json",
        &json!({"remove_ids":[],"upsert_texts":[
        {"id":"tilted","text":"Other","rotation":0},{"id":"ghost"}]}),
    )
    .unwrap();
    let err = run(ctx.binding("replace.json").unwrap(), "failed-updates")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("text differs") && err.contains("expected rotation") && err.contains("ghost")
    );
}

#[test]
fn delivery_retarget_and_source_preview_bindings_preserve_existing_history() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut ctx = fixture(root);
    ctx.continuation_owner = Some("session:fixture:maker".into());
    let mut spec = ctx.json("deck.json").unwrap();
    ctx.write_json("page.json", &spec["pages"][0]).unwrap();
    spec["pages"] = json!([{"path":"page.json"}]);
    ctx.replace_json("deck.json", &spec).unwrap();
    common::cycle(&ctx, "a");
    ctx.execute(json!({"action":"evidence_init","task_id":"same-task","stagnant_attempts":3,"deliverables":["a/editable.pptx"]})).unwrap();
    ctx.execute(json!({"action":"evidence_record","cycle":"a/cycle.json"}))
        .unwrap();
    let before = std::fs::read(root.join(".octos/pptx-evidence-history.json")).unwrap();
    common::copy(&ctx, "a/rendered/slide-001.png", "preview.png");
    ctx.execute(json!({"action":"evidence_retarget","deliverables":["final.pptx","preview.png","deck.json","page.json"],"reason":"Use stable final names"})).unwrap();
    assert_eq!(
        std::fs::read(root.join(".octos/pptx-evidence-history.json")).unwrap(),
        before
    );
    let rec = ctx
        .execute(json!({"action":"evidence_record","cycle":"a/cycle.json"}))
        .unwrap();
    assert_eq!(rec["attempt"], 2);
    let e = ctx.json(".octos/iteration-evidence.json").unwrap();
    for name in ["final.pptx", "preview.png", "deck.json", "page.json"] {
        assert!(
            e["artifacts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["path"] == name),
            "missing binding: {name}"
        );
    }
    assert_eq!(
        e["checks"][1]["status"], "unknown",
        "retarget is not a visual review"
    );
    std::fs::copy(root.join("a/blank.pptx"), root.join("final.pptx")).unwrap();
    assert!(
        ctx.execute(json!({"action":"evidence_record","cycle":"a/cycle.json"}))
            .is_err(),
        "blank artwork must not masquerade as the editable delivery"
    );
    std::fs::copy(root.join("a/editable.pptx"), root.join("final.pptx")).unwrap();
    std::fs::write(root.join("preview.png"), b"wrong preview").unwrap();
    assert!(
        ctx.execute(json!({"action":"evidence_record","cycle":"a/cycle.json"}))
            .is_err(),
        "wrong preview must fail immediately"
    );
    common::copy(&ctx, "a/rendered/slide-001.png", "preview.png");
    ctx.replace_json("page.json", &json!({"changed":true}))
        .unwrap();
    assert!(
        ctx.execute(json!({"action":"evidence_record","cycle":"a/cycle.json"}))
            .is_err(),
        "changed source cannot reuse old rendered evidence"
    );
    ctx.continuation_owner = Some("session:fixture:other".into());
    assert!(ctx.execute(json!({"action":"evidence_retarget","deliverables":["other.pptx"],"reason":"wrong writer"})).is_err());
}

#[test]
fn completed_batch_can_expand_without_replaying_mutated_old_sources() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = fixture(dir.path());
    ctx.continuation_owner = Some("session:fixture:maker".into());
    // This test needs a genuinely complete initial batch. Other tests retain
    // the fixture's intentionally unverified captions to test unknown coverage.
    let mut initial = ctx.json("deck.json").unwrap();
    initial["pages"][0]["texts"]
        .as_array_mut()
        .unwrap()
        .retain(|t| t["id"] == "a");
    initial["pages"][0]["copy"] = json!({"a":"Repeated label"});
    ctx.replace_json("deck.json", &initial).unwrap();
    common::cycle(&ctx, "first");
    ctx.execute(json!({"action":"evidence_init","task_id":"same-task","stagnant_attempts":3,"deliverables":["final.pptx"]})).unwrap();
    let comparisons = common::accept(&ctx, "first/comparisons/manifest.json");
    // This covers retained history, not a repair: the label is intentionally dismissed.
    let findings = json!([{"id":"label","check":"readability","state":"dismissed",
        "note":"Checked original page","evidence":"first/rendered/slide-001.png"}]);
    common::record(&ctx, "first", comparisons, None, findings, false).unwrap();
    let before = ctx.json(".octos/iteration-evidence.json").unwrap();
    let mut spec = ctx.json("deck.json").unwrap();
    let mut added = spec["pages"][0].clone();
    added["id"] = json!("details");
    spec["pages"].as_array_mut().unwrap().push(added);
    ctx.replace_json("deck.json", &spec).unwrap();
    common::cycle(&ctx, "second");
    let request = json!({"action":"evidence_record","cycle":"second/cycle.json","extend_scope_reason":"Continue the authorized remaining pages"});
    assert!(
        ctx.execute(json!({"action":"evidence_record","cycle":"second/cycle.json"}))
            .is_err(),
        "expansion must be explicit"
    );
    let result = ctx.execute(request.clone()).unwrap();
    assert_eq!(result["attempt"], 2);
    assert_eq!(
        result["checks"][1]["status"], "unknown",
        "new pages need actual inspection"
    );
    let book = ctx.json(".octos/pptx-evidence-history.json").unwrap();
    assert_eq!(book["pages"], json!(["overview", "details"]));
    assert_eq!(book["findings"]["label"]["state"], "dismissed");
    let archive = result["previous_record"]["path"].as_str().unwrap();
    assert_eq!(ctx.json(archive).unwrap()["snapshot"], before);
    assert_eq!(
        ctx.execute(request).unwrap()["attempt"],
        2,
        "identical evidence is idempotent"
    );
    let shrink = json!({"action":"evidence_record","cycle":"first/cycle.json","extend_scope_reason":"Cannot remove pages"});
    assert!(ctx.execute(shrink).is_err());
}

#[test]
fn evidence_uses_host_identity_and_reports_misbound_policies() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = Context::new(dir.path()).unwrap();
    ctx.continuation_owner = Some("session:profile:local:tui#peer-maker".into());
    let base = json!({"action":"evidence_init","task_id":"sample","stagnant_attempts":3,"deliverables":["out.pptx"]});
    let mut wrong = base.clone();
    wrong["owner_agent"] = json!("maker");
    assert!(ctx.execute(wrong).is_err());
    assert!(!dir.path().join(".octos/continuation.json").exists());
    ctx.execute(base).unwrap();
    let pending = ctx.json(".octos/iteration-evidence.json").unwrap();
    assert_eq!(pending["phase"], "pending");
    assert_eq!(pending["attempt"], 0);
    let policy = ctx.json(".octos/continuation.json").unwrap();
    assert_eq!(
        policy["owner_agent"],
        "session:profile:local:tui#peer-maker"
    );
    let status = ctx.execute(json!({"action":"evidence_status"})).unwrap();
    assert_eq!(status["owner_matches"], true);
    assert_eq!(status["runtime_consumed_current_evidence"], false);
    ctx.continuation_owner = Some("session:profile:local:tui#reviewer".into());
    let status = ctx.execute(json!({"action":"evidence_status"})).unwrap();
    assert_eq!(status["owner_matches"], false);
    assert_eq!(status["runtime_consumed_current_evidence"], false);
}

#[test]
fn build_reopen_render_patch_and_preserve_editable_text_without_external_programs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ctx = fixture(&root);
    let bin = env!("CARGO_BIN_EXE_octos-pptx");
    let mut child = Command::new(bin)
        .arg("pptx_tool")
        .current_dir(&root)
        .env("OCTOS_SESSION_WORKSPACE", &root)
        .env("PATH", root.join("no-executables"))
        .env_remove("PYTHONPATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"action":"cycle","spec":"deck.json","output":"attempt1","width":1280}"#)
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["success"], true);
    let full = octos_pptx::deck::open(&ctx, &root.join("attempt1/editable.pptx")).unwrap();
    let blank = octos_pptx::deck::open(&ctx, &root.join("attempt1/blank.pptx")).unwrap();
    assert_eq!(
        full.slides[0]
            .shapes
            .iter()
            .filter(|s| s.text.is_some())
            .count(),
        4
    );
    assert_eq!(blank.slides[0].shapes.len(), 1);
    assert_eq!(full.media[0].data, blank.media[0].data);
    assert_eq!(
        image::image_dimensions(root.join("attempt1/rendered/slide-001.png")).unwrap(),
        (1280, 720)
    );
    let a = std::fs::read(root.join("attempt1/rendered/slide-001.png")).unwrap();
    let b = std::fs::read(root.join("attempt1/blank-rendered/slide-001.png")).unwrap();
    assert_ne!(a, b);
    assert_eq!(
        octos_pptx::review::preflight(&ctx, &root.join("attempt1/editable.pptx")).unwrap()["issue_count"],
        0
    );
    let old = sha_file(&root.join("attempt1/editable.pptx")).unwrap();
    ctx.execute(json!({"action":"patch","spec":"deck.json","output":"revised.json","edits":[{"page":"overview","id":"a","set":{"box":[75,215,500,70]}}]})).unwrap();
    ctx.execute(json!({"action":"cycle","spec":"revised.json","output":"attempt2","width":1280}))
        .unwrap();
    assert_eq!(sha_file(&root.join("attempt1/editable.pptx")).unwrap(), old);
    assert_ne!(
        sha_file(&root.join("attempt2/rendered/slide-001.png")).unwrap(),
        sha_file(&root.join("attempt1/rendered/slide-001.png")).unwrap()
    );
    assert_eq!(
        std::fs::read(root.join("attempt2/blank-rendered/slide-001.png")).unwrap(),
        b
    );
    assert!(
        ctx.execute(json!({"action":"build","spec":"deck.json","output":"attempt1"}))
            .is_err()
    );
}

#[test]
fn evidence_never_silently_passes_missing_reviews_or_drops_unresolved_findings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ctx = fixture(&root);
    ctx.execute(json!({"action":"cycle","spec":"deck.json","output":"a","width":640}))
        .unwrap();
    ctx.execute(json!({"action":"evidence_init","task_id":"synthetic","owner_agent":"peer-1","stagnant_attempts":3,"deliverables":["a/editable.pptx"]})).unwrap();
    let rec = json!({"action":"evidence_record","cycle":"a/cycle.json"});
    let e = ctx.execute(rec.clone()).unwrap();
    assert_eq!(e["checks"][1]["status"], "unknown");
    assert_eq!(ctx.execute(rec.clone()).unwrap()["attempt"], e["attempt"]);
    let findings = json!([{"id":"defect","page":"overview","box":[0,0,640,360],
        "check":"readability","state":"open","note":"Synthetic unresolved defect",
        "evidence":"a/rendered/slide-001.png"}]);
    let failed = common::record(&ctx, "a", json!([]), None, findings, false).unwrap();
    assert_eq!(failed["checks"][3]["status"], "fail");
    let dropped = common::record(&ctx, "a", json!([]), None, json!([]), false).unwrap();
    assert_eq!(dropped["checks"][3]["status"], "fail");
    assert_eq!(
        ctx.execute(json!({"action":"evidence_status","owner_agent":"peer-1"}))
            .unwrap()["runtime_consumed_current_evidence"],
        false
    );
    std::fs::write(root.join("a/rendered/slide-001.png"), b"changed").unwrap();
    assert!(
        ctx.execute(json!({"action":"evidence_record","cycle":"a/cycle.json"}))
            .is_err()
    );
}

#[test]
fn validates_copy_occurrences_locked_styles_paths_and_geometry() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ctx = fixture(&root);
    assert!(ctx.path("../escaped.pptx").is_err());
    let p = json!({"action":"patch","spec":"deck.json","output":"bad.json","edits":[{"page":"overview","id":"heading","set":{"format":{"size_pt":8}}}]});
    assert!(ctx.execute(p).is_err());
    let p = json!({"action":"patch","spec":"deck.json","output":"bad.json","edits":[{"page":"overview","id":"a","set":{"text":"Changed without source approval"}}]});
    assert!(ctx.execute(p).is_err());
    let q = octos_pptx::geometry::frame([10., 20., 400., 90.], -15.);
    let result = ctx
        .execute(json!({"action":"geometry","quad":q,"padding":5}))
        .unwrap();
    assert!((result["rotation"].as_f64().unwrap() + 15.).abs() < 1e-8);
    assert_eq!(result["perspective_or_shear"], false);
    let b: [f64; 4] = serde_json::from_value(result["box"].clone()).unwrap();
    for p in octos_pptx::geometry::frame(b, -15.) {
        assert!(octos_pptx::geometry::contains(q, p, -4.99));
    }
}

#[cfg(unix)]
#[test]
fn refuses_symlink_escape_and_dangling_targets() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let ctx = Context::new(a.path()).unwrap();
    std::os::unix::fs::symlink(b.path(), a.path().join("escape")).unwrap();
    assert!(ctx.write_new("escape/a", b"private").is_err());
    std::os::unix::fs::symlink(b.path().join("absent"), a.path().join("dangling")).unwrap();
    assert!(ctx.write_new("dangling", b"private").is_err());
}

#[test]
fn mcp_shutdown_has_no_extra_plugin_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_octos-pptx"))
        .arg("mcp")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"fixture\",\"version\":\"1\"}}}\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("mcp_closed"));
    for row in text.lines() {
        let v: Value = serde_json::from_str(row).unwrap();
        assert_eq!(v["jsonrpc"], "2.0");
    }
    assert!(text.contains("serverInfo"), "{text}");
}

#[cfg(target_os = "macos")]
#[test]
fn ocr_localizes_actual_text_in_image_coordinates() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = fixture(dir.path());
    let mut spec = ctx.json("deck.json").unwrap();
    // T-0558: draw the Chinese in one bundled Simplified Chinese face at a comfortable size.
    // The shared 18 pt "Inter" body style leaves Han glyphs to per-grapheme fallback, which
    // mixes Shippori Mincho (文字定位) and LXGW WenKai Lite (验证); Vision then drops the
    // leading 文 at this position. "LXGW WenKai Lite" is bundled from the pinned craft-fonts
    // input on every CI host, so the render (and this test) stay deterministic.
    spec["styles"]["cjk"] = json!({"font":"LXGW WenKai Lite","size_pt":32});
    spec["pages"][0]["copy"]["cn"] = json!("文字定位验证");
    spec["pages"][0]["texts"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"cn","text":"文字定位验证","style":"cjk","box":[75,540,600,110]}));
    ctx.replace_json("deck.json", &spec).unwrap();
    ctx.execute(json!({"action":"cycle","spec":"deck.json","output":"ocr-source","width":1280}))
        .unwrap();
    let result = ctx.execute(json!({"action":"ocr","input":"ocr-source/rendered/slide-001.png","output":"ocr.json","languages":["zh-Hans","en-US"]})).unwrap();
    assert_eq!(result["image"]["width_px"], 1280);
    assert_eq!(result["image"]["height_px"], 720);
    assert_eq!(result["quality_approved"], false);
    let detections = result["detections"].as_array().unwrap();
    assert!(
        detections
            .iter()
            .any(|d| d["text"].as_str().unwrap().contains("文字定位验证")),
        "Chinese text must be recognized: {detections:?}; cn font usage: {}",
        cn_font_usage(&ctx, "ocr-source/inspection.json")
    );
    let title = detections
        .iter()
        .find(|d| d["text"].as_str().unwrap().contains("Native editable"))
        .expect("OCR must read actual glyphs");
    assert_eq!(title["quad"].as_array().unwrap().len(), 4);
    let b = title["box"].as_array().unwrap();
    assert!(b[0].as_f64().unwrap() >= 50.0 && b[0].as_f64().unwrap() < 160.0);
    assert!(b[1].as_f64().unwrap() >= 20.0 && b[1].as_f64().unwrap() < 120.0);
    assert!(
        ctx.execute(json!({"action":"ocr","input":"../outside.png"}))
            .is_err()
    );
    assert_eq!(ctx.json("ocr.json").unwrap(), result);
}
