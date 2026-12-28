use axum::{Json, Router, http::StatusCode, routing::post};
use octos_server::auth::SOLO_USER_ID;
use octos_store::Store;
use serde_json::Value;
use std::time::Duration;

#[tokio::test]
async fn stored_backup_retries_only_when_the_request_can_change() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new()
        .route("/primary/chat/completions", post(|| async { StatusCode::NOT_FOUND }))
        .route("/backup/chat/completions",post(move |Json(body):Json<Value>| {
            let tx=tx.clone();
            async move {
                tx.send((body["max_tokens"].as_u64().unwrap(),body["reasoning_effort"].as_str().map(str::to_owned))).unwrap();
                ([("content-type","text/event-stream")], "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n")
            }
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    {
        let store = Store::open(&data).unwrap();
        store.upsert_profile(SOLO_USER_ID, "test", None).unwrap();
        for (label, model, primary) in [
            ("primary", "deepseek-v4.1-flash", true),
            ("backup", "dashscope/qwen3-coder-flash", false),
        ] {
            store
                .upsert_llm_route(
                    None,
                    SOLO_USER_ID,
                    "openai",
                    label,
                    &format!("{base}/{label}"),
                    None,
                    &[model.into()],
                    primary,
                )
                .unwrap();
        }
    }
    for (budget, effort, expected) in [
        ("262144", None, vec![(65536, None)]),
        ("65536", None, vec![(65536, None)]),
        ("32768", None, vec![(32768, None), (65536, None)]),
        (
            "262144",
            Some("low"),
            vec![
                (65536, Some("low".to_owned())),
                (65536, Some("off".to_owned())),
            ],
        ),
    ] {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_octos"));
        cmd.current_dir(tmp.path())
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", "/usr/bin:/bin")
            .args(["chat", "--data-dir"])
            .arg(&data)
            .args(["--prompt", "test", "--json", "--max-output-tokens", budget]);
        let measure = budget == "32768";
        if measure {
            cmd.env("OCTOS_REQUEST_SIZES", "1");
        }
        if let Some(effort) = effort {
            cmd.args(["--effort", effort]);
        }
        let out = tokio::time::timeout(Duration::from_secs(20), cmd.kill_on_drop(true).output())
            .await
            .unwrap()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let sizes: Vec<_> = stderr
            .lines()
            .filter_map(|line| line.strip_prefix("LLM request sizes "))
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect();
        assert_eq!(sizes.len(), if measure { expected.len() } else { 0 });
        for entry in sizes {
            assert!(entry["tool_count"].as_u64().unwrap() > 0);
            assert!(entry.as_object().unwrap().values().all(Value::is_u64));
        }
        assert!(!String::from_utf8_lossy(&out.stdout).contains("LLM request sizes"));
        assert!(!out.status.success(), "{stderr}");
        assert!(
            stderr.contains("Output truncated how=stop max_output_tokens=65536 "),
            "{stderr}"
        );
        let got: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(got, expected, "{stderr}");
    }
    server.abort();
}
