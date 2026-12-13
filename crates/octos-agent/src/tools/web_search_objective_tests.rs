use super::*;

#[test]
fn keenable_body_objective_only_when_set() {
    let base = serde_json::json!({"query": "q", "max_results": 5, "snippet_max_length": 300});
    let long = "é".repeat(1050);
    for (objective, expected) in [
        (None, None),
        (Some(" \n\t "), None),
        (Some("  why  "), Some("why".to_string())),
        (Some(long.as_str()), Some("é".repeat(1000))),
    ] {
        let mut want = base.clone();
        if let Some(o) = expected {
            want["objective"] = o.into();
        }
        assert_eq!(keenable_request_body("q", 5, objective), want);
    }
}

#[test]
fn schema_objective_is_optional() {
    let schema = WebSearchTool::new().input_schema();
    assert_eq!(schema["properties"]["objective"]["type"], "string");
    assert_eq!(
        schema["properties"]["requests"]["items"]["required"],
        serde_json::json!(["query"])
    );
}
