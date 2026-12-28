use std::sync::atomic::AtomicUsize;

use reqwest::header::{HeaderName, HeaderValue};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::*;
use crate::{Message, Options, Role, StopReason};

#[test]
fn direct_route_defaults_match_the_catalog_without_rewriting_model_ids() {
    for suffix in [
        "",
        "/v1/",
        "/v1/chat/completions",
        "/v1/chat/completions?test=1",
    ] {
        let url = format!("https://api.orcarouter.ai{suffix}");
        let model = "kimi/kimi-k2.6";
        assert_eq!(
            crate::catalog_model_id(&url, model),
            "orcarouter/kimi/kimi-k2.6"
        );
        let provider = HttpProvider::new(Protocol::OpenAi, &url, None, model).unwrap();
        let mut options = Options::default();
        provider.resolve_output_budget(&mut options);
        assert_eq!(options.max_output_tokens, 32_768);
        assert_eq!(provider.model.as_ref(), model);
        options.max_output_tokens = 12_345;
        provider.resolve_output_budget(&mut options);
        assert_eq!(options.max_output_tokens, 12_345);
    }
    let id = crate::catalog_model_id(
        "https://openrouter.ai/api/v1/chat/completions",
        "minimax/minimax-m4",
    );
    assert_eq!(crate::model_limits(&id).unwrap().max_output_tokens, 524_288);
    for url in [
        "https://api.orcarouter.ai/proxy/v1/chat/completions",
        "https://api.orcarouter.ai:444/v1",
        "https://api.orcarouter.ai.example.org/v1",
    ] {
        assert_eq!(
            crate::catalog_model_id(url, "kimi/kimi-k2.6"),
            "kimi/kimi-k2.6"
        );
    }
    for (url, id) in [
        ("https://api.anthropic.com/v1/messages", "anthropic/m"),
        ("https://api.openai.com/v1/responses", "openai/m"),
        ("wss://infer.gaac.cloud/v1/oasp/ws", "gaac/m"),
        (
            "https://openrouter.ai/api/v1/chat/completions",
            "openrouter/m",
        ),
    ] {
        assert_eq!(crate::catalog_model_id(url, "m"), id);
    }
}

#[test]
fn parse_retry_after_and_max_retries_policy() {
    let mut h = HeaderMap::new();
    assert_eq!(parse_retry_after(&h), None);

    h.insert(RETRY_AFTER, HeaderValue::from_static("5"));
    assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(5)));

    h.insert(RETRY_AFTER, HeaderValue::from_static("1.5"));
    assert_eq!(parse_retry_after(&h), Some(Duration::from_millis(1500)));

    h.insert(RETRY_AFTER, HeaderValue::from_static("120"));
    assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(30)));

    h.insert(RETRY_AFTER, HeaderValue::from_static("not-a-number"));
    assert_eq!(parse_retry_after(&h), None);

    h.insert(RETRY_AFTER, HeaderValue::from_static("-3"));
    assert_eq!(parse_retry_after(&h), None);

    let ms_header = HeaderName::from_static("retry-after-ms");
    h.insert(ms_header.clone(), HeaderValue::from_static("250"));
    assert_eq!(parse_retry_after(&h), Some(Duration::from_millis(250)));

    h.insert(ms_header, HeaderValue::from_static("99999"));
    assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(30)));

    // RFC 7231 IMF-fixdate Retry-After parsing (delta + clamping + past dates + invalid dates)
    let mut date_hdr = HeaderMap::new();
    let base = UNIX_EPOCH + Duration::from_secs(1_760_000_000); // Thu, 09 Oct 2025 08:53:20 GMT
    date_hdr.insert(
        RETRY_AFTER,
        HeaderValue::from_static("Thu, 09 Oct 2025 08:53:32 GMT"),
    );
    assert_eq!(
        parse_retry_after_at(&date_hdr, base),
        Some(Duration::from_secs(12))
    );
    date_hdr.insert(
        RETRY_AFTER,
        HeaderValue::from_static("Thu, 09 Oct 2025 08:55:00 GMT"),
    );
    assert_eq!(
        parse_retry_after_at(&date_hdr, base),
        Some(Duration::from_secs(30))
    );
    date_hdr.insert(
        RETRY_AFTER,
        HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
    );
    assert_eq!(parse_retry_after_at(&date_hdr, base), Some(Duration::ZERO));
    date_hdr.insert(
        RETRY_AFTER,
        HeaderValue::from_static("Sun, 31 Feb 2025 08:00:00 GMT"),
    );
    assert_eq!(parse_retry_after_at(&date_hdr, base), None);

    // Gemini endpoint must not duplicate ?alt=sse when already present.
    let gemini = HttpProvider::new(
        Protocol::Gemini,
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse",
        Some("k".into()),
        "models/gemini-3-pro",
    )
    .unwrap();
    let alt_count = gemini
        .endpoint
        .query_pairs()
        .filter(|(k, _)| k == "alt")
        .count();
    assert_eq!(alt_count, 1);

    // Legacy Gemini /v1beta/openai URLs normalize cleanly to native /v1beta.
    let legacy_gemini = HttpProvider::new(
        Protocol::Gemini,
        "https://generativelanguage.googleapis.com/v1beta/openai",
        Some("k".into()),
        "gemini-2.5-pro",
    )
    .unwrap();
    assert_eq!(
        legacy_gemini.endpoint.as_str(),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );

    assert_eq!(
        max_retries_for(
            &Error::Http {
                status: 429,
                message: "rate limited".into()
            },
            OVERLOAD_MAX_RETRIES,
        ),
        7
    );
    assert_eq!(
        max_retries_for(
            &Error::Http {
                status: 529,
                message: "overloaded".into()
            },
            2,
        ),
        2
    );
    assert_eq!(
        max_retries_for(
            &Error::Http {
                status: 500,
                message: "internal".into()
            },
            OVERLOAD_MAX_RETRIES,
        ),
        3
    );
    assert_eq!(
        max_retries_for(
            &Error::Http {
                status: 499,
                message: "closed".into()
            },
            OVERLOAD_MAX_RETRIES,
        ),
        3
    );
    assert_eq!(
        max_retries_for(&Error::Interrupted("eof".into()), OVERLOAD_MAX_RETRIES),
        3
    );
}

pub(super) async fn spawn_mock_http_server(
    responses: Vec<String>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cl = hits.clone();
    let server = tokio::spawn(async move {
        for resp in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            hits_cl.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (format!("http://{addr}"), hits, server)
}

pub(super) fn sample_request() -> Request {
    Request {
        system: "sys".into(),
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
        options: Options {
            max_output_tokens: 128,
            ..Options::default()
        },
        context_id: None,
    }
}

#[tokio::test]
async fn http_provider_survives_five_consecutive_529_and_fails_fast_on_403() {
    let overload_body = r#"{"type":"error","error":{"type":"overloaded"}}"#;
    let overload = format!(
        "HTTP/1.1 529 Overloaded\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        overload_body.len(),
        overload_body
    );
    let sse_body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"survived\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let ok_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        sse_body.len(),
        sse_body
    );

    let mut responses = vec![overload.to_owned(); 5];
    responses.push(ok_resp);
    let (base_url, hits, server) = spawn_mock_http_server(responses).await;

    let provider = HttpProvider::new(Protocol::OpenAi, &base_url, None, "test-model")
        .unwrap()
        .with_retry_base_delay(Duration::from_millis(1));
    let events: Vec<_> = provider.stream(sample_request()).collect().await;
    server.await.unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 6);
    let resets = events
        .iter()
        .filter(|e| matches!(e, Ok(Event::Reset)))
        .count();
    assert_eq!(resets, 5);
    // Only the attempt that was answered says how much it sent.
    let sent: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Ok(Event::Telemetry(telemetry)) => telemetry["request_bytes"].as_u64(),
            _ => None,
        })
        .collect();
    assert!(sent.len() == 1 && sent[0] > 0, "{sent:?}");
    assert!(events.iter().any(|e| matches!(
        e,
        Ok(Event::Done {
            reason: StopReason::EndTurn,
            ..
        })
    )));

    // Non-retryable 403 must fail immediately on the first attempt.
    let forbidden = concat!(
        "HTTP/1.1 403 Forbidden\r\n",
        "Content-Length: 9\r\n",
        "Connection: close\r\n\r\n",
        "forbidden"
    );
    let (base_url_403, hits_403, server_403) =
        spawn_mock_http_server(vec![forbidden.to_owned()]).await;
    let provider_403 = HttpProvider::new(Protocol::OpenAi, &base_url_403, None, "test-model")
        .unwrap()
        .with_retry_base_delay(Duration::from_millis(1));
    let events_403: Vec<_> = provider_403.stream(sample_request()).collect().await;
    server_403.await.unwrap();

    assert_eq!(hits_403.load(Ordering::SeqCst), 1);
    assert!(matches!(
        events_403.last(),
        Some(Err(Error::Http { status: 403, .. }))
    ));
}

#[tokio::test]
async fn with_overload_retries_fails_over_primary_fast_into_backup() {
    let overload_body = r#"{"type":"error","error":{"type":"overloaded"}}"#;
    let overload = format!(
        "HTTP/1.1 529 Overloaded\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        overload_body.len(),
        overload_body
    );
    let sse_body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"from-backup\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let ok_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        sse_body.len(),
        sse_body
    );

    // Primary returns 529 on all 3 attempts (1 initial + 2 retries), then FallbackProvider switches.
    let (primary_url, primary_hits, primary_srv) = spawn_mock_http_server(vec![overload; 3]).await;
    let (backup_url, backup_hits, backup_srv) = spawn_mock_http_server(vec![ok_resp]).await;

    let primary = HttpProvider::new(Protocol::OpenAi, &primary_url, None, "primary-model")
        .unwrap()
        .with_overload_retries(2)
        .with_retry_base_delay(Duration::from_millis(1));
    let backup = HttpProvider::new(Protocol::OpenAi, &backup_url, None, "backup-model")
        .unwrap()
        .with_retry_base_delay(Duration::from_millis(1));

    let fallback = crate::FallbackProvider::new(
        crate::NamedProvider::new("primary", Arc::new(primary)),
        vec![crate::NamedProvider::new("backup", Arc::new(backup))],
    );

    let events: Vec<_> = fallback.stream(sample_request()).collect().await;
    primary_srv.await.unwrap();
    backup_srv.await.unwrap();

    assert_eq!(primary_hits.load(Ordering::SeqCst), 3);
    assert_eq!(backup_hits.load(Ordering::SeqCst), 1);
    assert!(events.iter().any(|e| matches!(
        e,
        Ok(Event::TextDelta(text)) if text == "from-backup"
    )));
}

#[tokio::test]
async fn sse_ignores_empty_data_keepalive_and_comments_and_flushes_eof() {
    let sse_body = concat!(
        "\u{feff}: keepalive comment\r\n\r\n",
        "data:\r\n\r\n",
        "data:    \n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}"
    );
    let ok_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        sse_body.len(),
        sse_body
    );
    let (base_url, hits, server) = spawn_mock_http_server(vec![ok_resp]).await;
    let provider = HttpProvider::new(Protocol::OpenAi, &base_url, None, "test-model").unwrap();
    let events: Vec<_> = provider.stream(sample_request()).collect().await;
    server.await.unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Ok(Event::TextDelta(t)) if t == "hello"))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Ok(Event::Done {
            reason: StopReason::EndTurn,
            ..
        })
    )));
}

#[tokio::test]
async fn sse_rejects_oversized_line_without_oom() {
    let oversized = format!("data: {}", "a".repeat(MAX_SSE_LINE_BYTES + 128));
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        oversized.len(),
        oversized
    );
    let (base_url, hits, server) = spawn_mock_http_server(vec![resp]).await;
    let provider = HttpProvider::new(Protocol::OpenAi, &base_url, None, "test-model").unwrap();
    let events: Vec<_> = provider.stream(sample_request()).collect().await;
    server.await.unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(
        matches!(
            events.last(),
            Some(Err(Error::Protocol(msg))) if msg.contains("byte limit")
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn sse_semantic_idle_timeout_ignores_keepalives_and_anthropic_pings() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = vec![0u8; 4096];
        let _ = socket.read(&mut buf).await;
        let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
        if socket.write_all(header.as_bytes()).await.is_err() {
            return;
        }
        for frame in [
            ": keepalive\n\n",
            "data:\n\n",
            "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        ]
        .into_iter()
        .cycle()
        .take(40)
        {
            let chunk = format!("{:x}\r\n{}\r\n", frame.len(), frame);
            if socket.write_all(chunk.as_bytes()).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    });

    let provider = HttpProvider::new(Protocol::Anthropic, &format!("http://{addr}"), None, "test")
        .unwrap()
        .with_stream_idle_timeout(Duration::from_millis(90));
    let body = wire::request(provider.protocol, &provider.model, &sample_request(), false);
    let (tx, _rx) = mpsc::channel(16);
    let err = tokio::time::timeout(Duration::from_secs(2), provider.attempt(&body, 10, 1, &tx))
        .await
        .expect("semantic idle timeout must fire promptly")
        .expect_err("keepalive-only stream must time out");
    assert!(
        matches!(err.error, Error::Interrupted(ref msg) if msg.contains("timed out")),
        "{:?}",
        err.error
    );
    server.abort();
}

#[tokio::test]
async fn mid_stream_error_redacts_url_query_and_api_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = vec![0u8; 4096];
        let _ = socket.read(&mut buf).await;
        // Claim Content-Length: 500, send only partial body, then close socket.
        let resp = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream\r\n",
            "Content-Length: 500\r\n",
            "Connection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\n"
        );
        let _ = socket.write_all(resp.as_bytes()).await;
        let _ = socket.shutdown().await;
    });

    let url = format!("http://{addr}/v1?api_key=url-query-secret-xyz");
    let provider = HttpProvider::new(
        Protocol::OpenAi,
        &url,
        Some("sk-header-secret-xyz".into()),
        "test-model",
    )
    .unwrap();
    let body = wire::request(provider.protocol, &provider.model, &sample_request(), false);
    let (tx, _rx) = mpsc::channel(16);
    let err = provider
        .attempt(&body, 10, 1, &tx)
        .await
        .expect_err("truncated body must error mid-stream");
    server.await.unwrap();

    let msg = err.error.to_string();
    assert!(!msg.contains("url-query-secret-xyz"), "leaked query: {msg}");
    assert!(!msg.contains("sk-header-secret-xyz"), "leaked key: {msg}");
}

#[test]
fn openai_responses_endpoint_normalization_and_official_flag() {
    for (input, expected, official) in [
        (
            "https://api.openai.com",
            "https://api.openai.com/v1/responses",
            true,
        ),
        (
            "https://api.openai.com/",
            "https://api.openai.com/v1/responses",
            true,
        ),
        (
            "https://api.openai.com/v1",
            "https://api.openai.com/v1/responses",
            true,
        ),
        (
            "https://api.openai.com/v1/",
            "https://api.openai.com/v1/responses",
            true,
        ),
        (
            "https://api.openai.com/v1/responses",
            "https://api.openai.com/v1/responses",
            true,
        ),
        (
            "https://proxy.example.com/custom/v1",
            "https://proxy.example.com/custom/v1/responses",
            false,
        ),
        (
            "https://proxy.example.com/custom/responses",
            "https://proxy.example.com/custom/responses",
            false,
        ),
    ] {
        let p = HttpProvider::new(
            Protocol::OpenAiResponses,
            input,
            Some("sk-k".into()),
            "gpt-5",
        )
        .unwrap();
        assert_eq!(p.endpoint.as_str(), expected, "input={input}");
        assert_eq!(p.official, official, "input={input}");
    }
}

#[tokio::test]
async fn openai_responses_end_to_end_sse_and_reasoning_effort_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let captured_cl = captured.clone();

    let err_body = r#"{"error":{"message":"invalid reasoning.effort medium; supported: off, low, high, xhigh"}}"#;
    let bad_effort = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        err_body.len(),
        err_body
    );
    let sse_body = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\n",
        "event: response.reasoning_summary_text.delta\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"delta\":\"Thinking...\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"item_id\":\"msg_1\",\"delta\":\"Checking file.\"}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_1\",\"call_id\":\"call_42\",\"type\":\"function_call\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"README.md\\\"}\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"input_tokens_details\":{\"cached_tokens\":40},\"output_tokens\":25}}}\n\n",
    );
    let ok_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        sse_body.len(),
        sse_body
    );

    let server = tokio::spawn(async move {
        for resp in [bad_effort, ok_resp] {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            captured_cl
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    let mut req = sample_request();
    req.options.effort = Some(crate::Effort::Medium);
    req.tools = vec![crate::ToolSpec {
        name: "read_file".into(),
        description: "read a file".into(),
        parameters: serde_json::json!({"type": "object"}),
    }];

    let provider = HttpProvider::new(
        Protocol::OpenAiResponses,
        &format!("http://{addr}"),
        Some("sk-resp-token".into()),
        "gpt-5",
    )
    .unwrap()
    .with_retry_base_delay(Duration::from_millis(1));
    let events: Vec<_> = provider.stream(req).collect().await;
    server.await.unwrap();

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0].starts_with("POST /v1/responses HTTP/1.1\r\n"),
        "{}",
        requests[0]
    );
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-resp-token"),
        "{}",
        requests[0]
    );
    assert!(requests[0].contains("\"strict\":false"), "{}", requests[0]);
    assert!(
        requests[0].contains("\"effort\":\"medium\""),
        "{}",
        requests[0]
    );
    assert!(
        requests[1].contains("\"effort\":\"high\""),
        "{}",
        requests[1]
    );

    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert!(events.iter().any(|e| matches!(
        e,
        Ok(Event::ReasoningDelta(r)) if r == "Thinking..."
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        Ok(Event::TextDelta(t)) if t == "Checking file."
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        Ok(Event::Usage(u)) if u.input_tokens == 60 && u.cache_read_tokens == 40 && u.output_tokens == 25
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        Ok(Event::ToolCall(c)) if c.id == "call_42" && c.name == "read_file" && c.arguments["path"] == "README.md" && !c.invalid_arguments
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        Ok(Event::Done {
            reason: StopReason::ToolUse,
            ..
        })
    )));
}
