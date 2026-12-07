/// Serialize a plugin-protocol-v2 stderr event; on failure print the
/// human-readable fallback so the stream still carries the signal.
pub(crate) fn emit_v2_event_line(event: &serde_json::Value, fallback: &str) {
    match serde_json::to_string(event) {
        Ok(line) => eprintln!("{line}"),
        Err(_) => eprintln!("{fallback}"),
    }
}

pub(crate) fn emit_v2_progress(stage: &str, message: &str, progress: Option<f64>) {
    let event = serde_json::json!({
        "type": "progress",
        "stage": stage,
        "message": message,
        "progress": progress,
    });
    emit_v2_event_line(&event, &format!("[{stage}] {message}"));
}
