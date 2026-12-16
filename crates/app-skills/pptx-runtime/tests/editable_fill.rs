use octos_pptx::Context;
use serde_json::json;

#[test]
fn editable_fill_survives_the_text_hidden_copy() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Context::new(dir.path()).unwrap();
    image::RgbImage::from_pixel(160, 90, image::Rgb([240, 240, 240]))
        .save(dir.path().join("art.png"))
        .unwrap();
    let spec = json!({
        "schema_version":1,"canvas":{"width_px":160,"height_px":90,"width_in":8,"height_in":4.5},
        "styles":{"label":{"font":"Inter","size_pt":14}},
        "pages":[{"id":"one","background":"art.png","copy":{"label":"Test label"},
          "native_shapes":[{"id":"underlay","preset":"roundRect","box":[5,10,80,30],"color":"4378A2"}],
          "texts":[{"id":"label","text":"Test label","style":"label","box":[8,11,75,27]}]}]
    });
    ctx.write_json("spec.json", &spec).unwrap();
    ctx.execute(json!({"action":"build","spec":"spec.json","output":"out"}))
        .unwrap();
    for (filename, text_visible) in [("editable.pptx", true), ("blank.pptx", false)] {
        let bytes = std::fs::read(dir.path().join("out").join(filename)).unwrap();
        let (deck, damage) = deckcraft_engine::cmd::file::open_checked(filename, &bytes).unwrap();
        assert!(damage.is_empty());
        let shapes = &deck.slides[0].shapes;
        let shape = shapes
            .iter()
            .find(|s| s.name == "octos:shape:underlay")
            .unwrap();
        assert_eq!(shape.geom.preset_name(), Some("roundRect"));
        assert!(matches!(
            shape.fill,
            Some(deckcraft_engine::model::Fill::Solid { .. })
        ));
        assert_eq!(
            shapes.iter().any(|s| s.name == "octos:text:label"),
            text_visible
        );
    }
}
