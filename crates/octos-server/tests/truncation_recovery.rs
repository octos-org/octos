use std::{sync::Arc, time::Duration};

use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use octos_harness::{Agent, AgentConfig, CancellationToken, Effort, Options, Session};
use octos_llm::{HttpProvider, Protocol};
use serde_json::{Value, json};

#[tokio::test]
async fn deepseek_chat_retries_truncation_once_with_reasoning_disabled() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let chat = move |Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            let effort = &body["reasoning_effort"];
            tx.send((effort.clone(), body["max_tokens"].clone()))
                .unwrap();
            let (text, finish) = match effort.as_str() {
                Some("low") => ("", "length"),
                Some("none") => ("done", "stop"),
                _ => return (StatusCode::BAD_REQUEST, "invalid reasoning_effort").into_response(),
            };
            let event = json!({
                "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": finish}]
            });
            (
                [("content-type", "text/event-stream")],
                format!("data: {event}\n\ndata: [DONE]\n\n"),
            )
                .into_response()
        }
    };
    let app = Router::new().route("/v1/chat/completions", post(chat));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = HttpProvider::new(Protocol::OpenAi, &url, None, "deepseek-v4.1-flash").unwrap();
    let config = AgentConfig {
        context_window: 131_072,
        model: Options {
            effort: Some(Effort::Low),
            max_output_tokens: 16_384,
            ..Default::default()
        },
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let mut session = Session::new(dir.path()).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        Agent::new(Arc::new(provider), config).turn(
            &mut session,
            "continue",
            &(),
            &CancellationToken::new(),
        ),
    )
    .await;
    server.abort();
    assert_eq!(requests.try_recv().unwrap(), (json!("low"), json!(16_384)));
    assert_eq!(requests.try_recv().unwrap(), (json!("none"), json!(32_768)));
    assert!(requests.try_recv().is_err());
    assert_eq!(result.unwrap().unwrap().text, "done");
}
