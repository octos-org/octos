pub(crate) fn emit_v2_progress(stage: &str, message: &str, progress: Option<f64>) {
    let event = serde_json::json!({
        "type": "progress",
        "stage": stage,
        "message": message,
        "progress": progress,
    });
    match serde_json::to_string(&event) {
        Ok(line) => eprintln!("{line}"),
        Err(_) => eprintln!("[{stage}] {message}"),
    }
}
