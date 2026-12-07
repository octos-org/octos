//! Integration test: `octos serve --host-managed` (UPCR-2026-036), real binary.
//! Unix-only (descriptor passing, process control). Serial CI step:
//! `cargo test -p octos-cli --features api --test serve_host_managed -- --test-threads=1`.

#[cfg(all(unix, feature = "api"))]
#[path = "support/serve_process.rs"]
mod serve_process;

#[cfg(all(unix, feature = "api"))]
#[allow(unsafe_code)]
mod serve_host_managed {
    use super::serve_process::{octos_binary, serial_guard};
    use axum::{Json, extract::State, response::IntoResponse};
    use futures::{SinkExt, StreamExt};
    use octos_server::api::host_managed::{STDIN_HANDSHAKE_TIMEOUT, read_tokens_from_reader};
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Cursor, Read, Write};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    const HOST: &str = "host-managed-e2e-host-token-0123456789abcdef";
    const EXTERNAL: &str = "host-managed-e2e-external-token-0123456789ab";
    const DOC_URL: &str = "https://github.com/octos-org/octos/blob/main/docs/HOST_MANAGED_SERVE.md";
    const ENV_CLEAR: &str = "OCTOS_AUTH_TOKEN OCTOS_HOST_EXTERNAL_TOKEN \
        OCTOS_INSTANCE_DATA_DIR OCTOS_HOME OCTOS_DATA_DIR OCTOS_SOLO_LOGIN";

    fn command(data_dir: &std::path::Path) -> Command {
        let dir = data_dir.to_str().unwrap();
        let mut cmd = Command::new(octos_binary());
        cmd.args(["serve", "--host-managed", "--port", "0", "--data-dir", dir])
            .args(["--instance-data-dir", dir])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("NO_COLOR", "1");
        ENV_CLEAR.split_whitespace().for_each(|k| {
            cmd.env_remove(k);
        });
        cmd
    }

    fn send_tokens(child: &mut Child, external: &str) {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "{HOST}\n{external}").unwrap();
        stdin.flush().unwrap();
    }

    fn announced_port(child: &mut Child) -> u16 {
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .try_for_each(|l| tx.send(l));
        });
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let line = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("no listener");
            assert!(
                !line.contains("Pairing code") && !line.contains("pair="),
                "{line}"
            );
            if let Some(origin) = line.strip_prefix("Listening: http://127.0.0.1:") {
                return origin.trim().parse().unwrap();
            }
        }
    }

    fn stop_child(child: &mut Child) {
        drop(child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    struct Stalled(std::sync::mpsc::Receiver<()>);
    impl Read for Stalled {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Ok(0)
        }
    }

    fn verify_handshake_and_help(dir: &std::path::Path) {
        let read =
            |s: &str| read_tokens_from_reader(Cursor::new(s.to_owned()), STDIN_HANDSHAKE_TIMEOUT);
        assert_eq!(STDIN_HANDSHAKE_TIMEOUT, Duration::from_secs(60));
        assert_eq!(format!("{STDIN_HANDSHAKE_TIMEOUT:?}"), "60s");
        for (input, ext) in [
            (format!("{HOST}\n{EXTERNAL}\n"), Some(EXTERNAL.into())),
            (format!("{HOST}\n\n"), None),
        ] {
            assert_eq!(read(&input).unwrap(), (Some(HOST.into()), ext));
        }
        for (s, want) in [
            ("", "EOF"),
            ("\n", "empty"),
            (&format!("{HOST}\n"), "EOF"),
            (&format!("{HOST}\n{EXTERNAL}"), "EOF"),
        ] {
            let err = read(s).unwrap_err().to_string();
            assert!(err.contains(want), "input={s:?} err={err}");
        }
        let (_tx, rx) = std::sync::mpsc::channel();
        let reader = BufReader::new(Cursor::new(format!("{HOST}\n")).chain(Stalled(rx)));
        let err = read_tokens_from_reader(reader, Duration::from_millis(20))
            .unwrap_err()
            .to_string();
        assert!(err.contains("timed out after 20ms"), "{err}");
        let mut c = command(dir).stderr(Stdio::piped()).spawn().unwrap();
        writeln!(c.stdin.take().unwrap(), "{HOST}").unwrap();
        let out = c.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains("EOF") && err.contains("external token"),
            "{err}"
        );
        let mut c = command(dir).spawn().unwrap();
        send_tokens(&mut c, "");
        announced_port(&mut c);
        stop_child(&mut c);
        let out = Command::new(octos_binary())
            .args(["serve", "--help"])
            .output()
            .unwrap();
        let help = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success()
                && help.contains(DOC_URL)
                && !help.contains("`docs/HOST_MANAGED_SERVE.md`"),
            "{help}"
        );
    }

    type SeenTools = Arc<Mutex<Vec<Vec<String>>>>;

    async fn completion(
        State(seen): State<SeenTools>,
        Json(request): Json<Value>,
    ) -> axum::response::Response {
        let tools = request["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
            .collect();
        seen.lock().unwrap().push(tools);
        if request["stream"] == true {
            let chunk = r#"{"id":"c1","object":"chat.completion.chunk","model":"mock-model","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":null}]}"#;
            let done = r#"{"id":"c1","object":"chat.completion.chunk","model":"mock-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
            (
                [("content-type", "text/event-stream")],
                format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n"),
            )
                .into_response()
        } else {
            Json(json!({"id":"c1","object":"chat.completion","model":"mock-model","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})).into_response()
        }
    }

    /// Record the tool names sent by the real WebSocket turns.
    async fn mock_model() -> (u16, SeenTools) {
        let seen = SeenTools::default();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new()
            .route(
                "/v1/models",
                axum::routing::get(|| async {
                    Json(json!({"object":"list","data":[{"id":"mock-model","object":"model"}]}))
                }),
            )
            .route("/v1/chat/completions", axum::routing::post(completion))
            .with_state(seen.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (port, seen)
    }

    fn write_mock_profile(dir: &std::path::Path, model_port: u16) {
        std::fs::create_dir_all(dir.join("profiles")).unwrap();
        std::fs::write(
            dir.join("profiles/_main.json"),
            serde_json::json!({
                "id": "_main", "name": "Main", "enabled": true,
                "created_at": "2026-09-28T00:00:00Z", "updated_at": "2026-09-28T00:00:00Z",
                "config": {"llm": {"primary": {"family_id": "local", "model_id": "mock-model",
                    "route": {"base_url": format!("http://127.0.0.1:{model_port}/v1"), "api_type": "openai"}}}}
            })
            .to_string(),
        )
        .unwrap();
    }

    type Socket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// One JSON-RPC call; the response frame (result or error).
    async fn rpc(socket: &mut Socket, id: &str, method: &str, params: Value) -> Value {
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(60), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let Message::Text(text) = msg {
                let value: Value = serde_json::from_str(text.as_str()).unwrap();
                if value["id"] == id {
                    return value;
                }
            }
        }
    }

    /// Open the system conversation and start one turn over the real socket
    /// with `token`; return the tool names the model received for it.
    async fn tools_for_a_turn(port: u16, token: &str, seen: &SeenTools) -> Vec<String> {
        let before = seen.lock().unwrap().len();
        let mut req = format!("ws://127.0.0.1:{port}/api/ui-protocol/ws")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        let mut socket = tokio_tungstenite::connect_async(req).await.unwrap().0;
        let hello = rpc(&mut socket, "hello", "client_hello", json!({})).await;
        let methods = hello["result"]["capabilities"]["supported_methods"]
            .as_array()
            .unwrap();
        for method in ["skill/action/job/dismiss", "skill/action/job/retry"] {
            assert_eq!(methods.contains(&json!(method)), token == HOST);
        }
        let s = "_main:api:octosense#system";
        let open = json!({"session_id": s, "profile_id": "_main"});
        let turn = json!({"session_id": s, "turn_id": uuid::Uuid::now_v7().to_string(), "input": [{"kind": "text", "text": "hello"}]});
        for (id, method, params) in [("open", "session/open", open), ("turn", "turn/start", turn)] {
            let response = rpc(&mut socket, id, method, params).await;
            assert!(response.get("error").is_none(), "{method}: {response}");
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        while seen.lock().unwrap().len() == before {
            assert!(Instant::now() < deadline, "the model was never called");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        seen.lock().unwrap()[before].clone()
    }

    #[test]
    fn serve_host_managed_gives_an_external_turn_only_the_allowlisted_tools() {
        let _serial = serial_guard();
        let dir = tempfile::tempdir().unwrap();
        verify_handshake_and_help(dir.path());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (model_port, seen) = runtime.block_on(mock_model());
        write_mock_profile(dir.path(), model_port);
        let home = dir.path().join("fake-home");
        std::fs::create_dir_all(&home).unwrap();
        let mut cmd = command(dir.path());
        cmd.env("HOME", &home);
        let mut child = cmd.spawn().unwrap();
        send_tokens(&mut child, EXTERNAL);
        let port = announced_port(&mut child);
        let external = runtime.block_on(tools_for_a_turn(port, EXTERNAL, &seen));
        let host = runtime.block_on(tools_for_a_turn(port, HOST, &seen));
        // #3494 revert-red: drive the real `profile/sub_providers/upsert`
        // through an injected save failure — old profile and old keychain
        // secret must survive (fail closed). Profile `main` holds the lane
        // (`_main` fails the upsert's id validation).
        std::fs::write(
            dir.path().join("profiles/main.json"),
            serde_json::json!({"id":"main","name":"main","enabled":true,"config":{},
                "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"})
            .to_string(),
        )
        .unwrap();
        let mut req = format!("ws://127.0.0.1:{port}/api/ui-protocol/ws")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {HOST}").parse().unwrap());
        let mut socket = runtime
            .block_on(tokio_tungstenite::connect_async(req))
            .unwrap()
            .0;
        let upsert = |key: &str| {
            json!({"profile_id": "main", "api_key": key,
                "sub_provider": {"key": "lane-a", "provider": "openai", "api_key_env": "PROVIDER_KEY"}})
        };
        let first = runtime.block_on(rpc(
            &mut socket,
            "u1",
            "profile/sub_providers/upsert",
            upsert("sk-old"),
        ));
        assert!(first.get("error").is_none(), "{first}");
        let profile_file = dir.path().join("profiles/main.json");
        std::fs::remove_file(&profile_file).unwrap();
        std::fs::create_dir(&profile_file).unwrap();
        let second = runtime.block_on(rpc(
            &mut socket,
            "u2",
            "profile/sub_providers/upsert",
            upsert("sk-new"),
        ));
        assert!(second.get("error").is_some(), "{second}");
        assert!(!profile_file.is_file(), "old profile must be untouched");
        let secret_file = home.join(".octos/secrets/PROVIDER_KEY::main");
        assert_eq!(
            std::fs::read_to_string(secret_file).ok().as_deref(),
            Some("sk-old")
        );
        stop_child(&mut child);
        // Exactly the allowlist the server offers (those it has registered),
        // nothing else: no shell, spawn, peer_*, send_file, task, MCP or
        // plugin tool.
        let allowlist = "read_file write_file edit_file diff_edit apply_patch glob grep list_dir \
            code_structure check_workspace_contract web_search web_fetch ask_user_question \
            recall recall_memory memory_search memory_load view_image view_video tool_search";
        assert!(
            !external.is_empty(),
            "the external turn has its read/write tools"
        );
        let mut expected: Vec<&str> = allowlist
            .split_whitespace()
            .filter(|t| host.iter().any(|h| h == t))
            .collect();
        let mut got: Vec<&str> = external.iter().map(String::as_str).collect();
        got.sort_unstable();
        expected.sort_unstable();
        assert_eq!(
            got, expected,
            "the external turn gets every allowlisted tool the host has"
        );
        // #2862: the host's own turn runs the fixed compact dispatcher
        // surface; assert it keeps the core read/write tools.
        assert!(
            ["read_file", "write_file", "edit_file"]
                .iter()
                .all(|w| host.iter().any(|h| h == w)),
            "host: {host:?}"
        );
    }
}
