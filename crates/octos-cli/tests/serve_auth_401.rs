//! Integration test: the typed auth-401 distinction (issue #3494). A real
//! serve reads planted users + auth_sessions: an EXPIRED session token gets
//! 401 with the RFC 6750 `WWW-Authenticate` hint exactly once (the eager
//! cleanup makes a second probe plain unknown); forged/revoked/unknown
//! tokens and the admin middleware stay uniform; no token appears in logs.
//! Serial with the other serve tests (shared binary build + process churn).
#[path = "support/serve_process.rs"]
mod serve_process;
use serde_json::{Value, json};
use std::io::Write;
fn write_json(path: &std::path::Path, value: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, value.to_string()).unwrap();
}
fn plant_state(data_dir: &std::path::Path) -> std::time::Instant {
    let started = std::time::Instant::now();
    write_json(
        &data_dir.join("users/alice.json"),
        &json!({"id": "alice", "email": "a@x.io", "name": "Alice", "role": "user",
            "created_at": "2026-01-01T00:00:00Z", "last_login_at": null}),
    );
    let session = |expires: String| {
        json!({"user_id": "alice", "role": "user", "account_created_at": "2026-01-01T00:00:00Z",
            "created_at": "2026-01-01T00:00:00Z", "expires_at": expires})
    };
    write_json(
        &data_dir.join("auth_sessions.json"),
        &json!({
            "expired-tok": session((chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339()),
            "live-tok": session("2099-01-01T00:00:00Z".to_string())
        }),
    );
    started
}
fn probe(url: &str, token: Option<&str>) -> (u16, bool) {
    let mut req = reqwest::blocking::Client::new().get(url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req.send().unwrap();
    let hinted = resp
        .headers()
        .get("www-authenticate")
        .is_some_and(|v| v.to_str().unwrap_or("").contains("invalid_token"));
    (resp.status().as_u16(), hinted)
}
#[test]
fn expired_session_gets_the_rfc6750_hint_once_forged_stays_uniform() {
    let _serial = serve_process::serial_guard();
    let dir = tempfile::tempdir().unwrap();
    let planted_at = plant_state(dir.path());
    let port = serve_process::find_free_port();
    let (marker, _cleanup) = serve_process::spawn_with_cleanup(
        serve_process::serve_command(port, dir.path()),
        dir.path(),
    );
    let base = format!("http://127.0.0.1:{port}");
    serve_process::wait_ready(&base);
    let elapsed = planted_at.elapsed();
    if elapsed < std::time::Duration::from_secs(31) {
        std::thread::sleep(std::time::Duration::from_secs(31) - elapsed);
    }
    assert_ne!(
        probe(&format!("{base}/api/my/profile"), Some("live-tok")).0,
        401,
        "live must authenticate"
    );
    assert_eq!(
        probe(&format!("{base}/api/my/profile"), Some("expired-tok")),
        (401, true),
        "expired first probe carries the hint"
    );
    assert_eq!(
        probe(&format!("{base}/api/my/profile"), Some("expired-tok")),
        (401, false),
        "cleaned-up probe stays uniform"
    );
    assert_eq!(
        probe(&format!("{base}/api/my/profile"), Some("forged-tok")),
        (401, false),
        "forged stays uniform"
    );
    assert_eq!(
        probe(&format!("{base}/api/admin/profiles"), Some("expired-tok")),
        (401, false),
        "admin stays uniform"
    );
    assert_eq!(
        probe(&format!("{base}/api/ui-protocol/ws"), Some("expired-tok")).0,
        401,
        "ws shares the middleware"
    );
    let logs = serve_process::read_dir_logs_concat(&dir.path().join("logs"));
    for token in ["expired-tok", "live-tok", "forged-tok"] {
        assert!(!logs.contains(token), "log leaked {token}");
    }
    drop(_cleanup);
    serve_process::kill_gateways(&marker);
}
