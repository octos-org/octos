//! Actual MCP transport -> adapter -> agent history -> main-model HTTP request.
use super::*;
use octos_core::AgentId;
use octos_llm::openai::{ModelHints, OpenAIProvider};
use octos_memory::EpisodeStore;
use rmcp::model::{ServerCapabilities, ServerInfo};
use rmcp::service::{RequestContext, serve_client, serve_server};
use rmcp::{RoleServer, ServerHandler};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[derive(Clone, Default)]
struct CancelRecordingServer {
    calls: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    released: Arc<tokio::sync::Notify>,
    cancelled: Arc<std::sync::Mutex<Vec<rmcp::model::CancelledNotificationParam>>>,
    received_cancel: Arc<tokio::sync::Notify>,
}

impl ServerHandler for CancelRecordingServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        _request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        self.released.notified().await;
        Ok(
            serde_json::from_value(json!({"content":[{"type":"text","text":"LATE_RESULT"}]}))
                .unwrap(),
        )
    }

    async fn on_cancelled(
        &self,
        notification: rmcp::model::CancelledNotificationParam,
        _context: rmcp::service::NotificationContext<RoleServer>,
    ) {
        self.cancelled.lock().unwrap().push(notification);
        self.received_cancel.notify_one();
    }
}

async fn wire_pair(server: impl ServerHandler) -> (McpService, tokio::task::JoinHandle<()>) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        serve_server(server, tokio::io::split(server_io))
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let service = Arc::new(
        serve_client(ClientInfo::default(), tokio::io::split(client_io))
            .await
            .unwrap(),
    );
    (service, server_task)
}

fn cancel_recording_tool(service: Arc<RunningService<RoleClient, ClientInfo>>) -> McpTool {
    McpTool {
        approval: None,
        name: "slow".into(),
        description: "A slow remote call".into(),
        input_schema: json!({"type": "object", "properties": {}}),
        service,
        concurrency_class: crate::tools::ConcurrencyClass::Safe,
        workspace: None,
    }
}

#[tokio::test]
async fn turn_cancel_sends_cancelled_notification_for_in_flight_mcp_call() {
    let server = CancelRecordingServer::default();
    let (service, _server) = wire_pair(server.clone()).await;
    let tool = cancel_recording_tool(service.clone());
    let limit = Duration::from_secs(5);

    server.released.notify_one();
    let normal = timeout(limit, tool.execute(&json!({})))
        .await
        .unwrap()
        .unwrap();
    assert!(normal.output.contains("LATE_RESULT"));
    assert!(server.cancelled.lock().unwrap().is_empty());
    server.started.notified().await;

    let token = tokio_util::sync::CancellationToken::new();
    let ctx = crate::tools::ToolContext {
        turn_cancel: Some(token.clone()),
        ..crate::tools::ToolContext::zero()
    };
    let call = tokio::spawn(async move { tool.execute_with_context(&ctx, &json!({})).await });
    timeout(limit, server.started.notified()).await.unwrap();
    token.cancel();
    let result = timeout(limit, call).await.unwrap().unwrap().unwrap();
    assert!(!result.success);
    assert!(result.output.contains("notifications/cancelled"));
    assert!(result.output.contains("may still finish"));
    timeout(limit, server.received_cancel.notified())
        .await
        .unwrap();
    assert!(server.cancelled.lock().unwrap()[0].request_id.is_some());

    // Let any surviving remote work finish and check the same connection still works.
    server.released.notify_waiters();
    server.released.notify_one();
    let tool = cancel_recording_tool(service);
    let followup = timeout(limit, tool.execute(&json!({})))
        .await
        .unwrap()
        .unwrap();
    assert!(followup.output.contains("LATE_RESULT"));
    assert_eq!(server.cancelled.lock().unwrap().len(), 1);
}

#[derive(Default)]
struct PendingApproval(tokio::sync::Notify);

#[async_trait]
impl McpChatApproval for PendingApproval {
    async fn authorize(&self, _: &str, _: &Value) -> Result<McpChatPermit> {
        self.0.notified().await;
        Ok(McpChatPermit {
            dispatch_guard: Box::new(()),
            revoked: Default::default(),
        })
    }
}

#[tokio::test]
async fn stopped_turn_does_not_dispatch_after_late_approval() {
    let server = CancelRecordingServer::default();
    let (service, _server) = wire_pair(server.clone()).await;
    let mut tool = cancel_recording_tool(service.clone());
    let approval = Arc::new(PendingApproval::default());
    tool.approval = Some(approval.clone());
    let cancel = tokio_util::sync::CancellationToken::new();
    let ctx = crate::tools::ToolContext {
        turn_cancel: Some(cancel.clone()),
        ..crate::tools::ToolContext::zero()
    };
    let args = json!({});
    let mut call = tool.execute_with_context(&ctx, &args);
    assert!(futures::poll!(&mut call).is_pending());
    cancel.cancel();
    let stopped = futures::poll!(&mut call);
    approval.0.notify_one();
    let stopped_before_approval = stopped.is_ready();
    let result = match stopped {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => timeout(Duration::from_secs(5), call).await.unwrap(),
    };
    service.list_all_tools().await.unwrap();
    assert_eq!(server.calls.load(Ordering::SeqCst), 0);
    assert!(stopped_before_approval);
    assert!(!result.unwrap().success);
}

struct ScreenshotServer;
impl ServerHandler for ScreenshotServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        _request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        Ok(serde_json::from_value(json!({"content":[
            {"type":"text","text":"SCREENSHOT_RESULT"},
            {"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="},
            {"type":"resource","resource":{"uri":"report://screen","text":"RESOURCE_RESULT"}}
        ]}))
        .unwrap())
    }
}

#[tokio::test]
async fn should_send_mcp_screenshot_pixels_to_the_main_model() {
    let workspace = tempfile::tempdir().unwrap();
    let (service, server_task) = wire_pair(ScreenshotServer).await;
    let cancel = service.cancellation_token();
    let mut registry = ToolRegistry::new();
    registry.register(McpTool {
        approval: None,
        name: "screenshot".into(),
        description: "Take a screenshot".into(),
        input_schema: json!({"type":"object","properties":{}}),
        service,
        concurrency_class: crate::tools::ConcurrencyClass::Safe,
        workspace: Some(workspace.path().to_path_buf()),
    });

    let http = MockServer::start().await;
    let sequence = AtomicUsize::new(0);
    Mock::given(method("POST")).and(path("/chat/completions"))
        .respond_with(move |request: &wiremock::Request| {
            let first = sequence.fetch_add(1, Ordering::SeqCst) == 0;
            let mut message = if first {
                json!({"role":"assistant","content":null,"tool_calls":[{
                    "id":"call_screen_1","type":"function","function":{"name":"screenshot","arguments":"{}"}
                }]})
            } else { json!({"role":"assistant","content":"done"}) };
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let reason = if first { "tool_calls" } else { "stop" };
            if body["stream"] == true {
                if first { message["tool_calls"][0]["index"] = json!(0); }
                let chunk = json!({"choices":[{"index":0,"delta":message,"finish_reason":reason}]});
                ResponseTemplate::new(200).append_header("Content-Type", "text/event-stream")
                    .set_body_string(format!("data: {chunk}\n\ndata: [DONE]\n\n"))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({"choices":[{"message":message,"finish_reason":reason}]}))
            }
        }).expect(2).mount(&http).await;
    let mut hints = ModelHints::detect("deepseek-v4-flash");
    hints.retain_tool_images = true;
    let provider = Arc::new(
        OpenAIProvider::new("test", "deepseek-v4-flash")
            .with_base_url(http.uri())
            .with_hints(hints),
    );
    let memory = Arc::new(
        EpisodeStore::open(workspace.path().join(".memory"))
            .await
            .unwrap(),
    );
    let agent = crate::Agent::new(AgentId::new("mcp-image-test"), provider, registry, memory)
        .with_config(crate::AgentConfig {
            save_episodes: false,
            ..Default::default()
        });
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        agent.process_message("Take a screenshot.", &[], vec![]),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.content, "done");
    let requests = http.received_requests().await.unwrap();
    let next: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let messages = next["messages"].as_array().unwrap();
    assert!(
        messages.iter().any(|m| m["role"] == "tool"
            && m["tool_call_id"] == "call_screen_1"
            && m.to_string().contains("RESOURCE_RESULT")),
        "{messages:?}"
    );
    let urls: Vec<_> = messages
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter_map(|p| p["image_url"]["url"].as_str())
        .collect();
    assert_eq!(urls, ["data:image/png;base64,iVBORw0KGgo="]);
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .unwrap()
        .unwrap();
}

/// R-12: a stdio frame past the cap must close initialization before the
/// child can leave normally. Event markers replace wall-clock assumptions.
#[cfg(unix)]
#[tokio::test]
async fn stdio_server_oversized_frame_fails_the_connection() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("oversized-server.sh");
    let cap_filled = dir.path().join("cap-filled");
    let pid_file = dir.path().join("child.pid");
    let stdin_eof = dir.path().join("stdin-eof");
    std::fs::write(
        &script,
        "#!/bin/sh\nset -eu\ndir=${0%/*}\nprintf '%s\\n' \"$$\" > \"$dir/child.pid\"\ndd if=/dev/zero bs=\"$1\" count=1 2>/dev/null\nprintf 'cap bytes written\\n' > \"$dir/cap-filled\"\ndd if=/dev/zero bs=1 count=1 2>/dev/null\nwhile IFS= read -r _; do :; done\nprintf 'stdin EOF\\n' > \"$dir/stdin-eof\"\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    let config = McpServerConfig {
        command: Some(script.to_str().unwrap().to_string()),
        args: vec![MCP_MAX_FRAME_BYTES.to_string()],
        env: HashMap::new(),
        url: None,
        headers: HashMap::new(),
        oauth: false,
        scopes: vec![],
        concurrency_class: None,
        id: None,
        name: None,
        enabled: true,
        allowlist_entry_id: None,
    };

    // No test timeout decides success: with a broken cap, the production
    // handshake timeout produces a different error and this test fails.
    let error = McpClient::connect_stdio(&config)
        .await
        .expect_err("an oversized frame must fail the connection");
    assert!(cap_filled.exists(), "the child must fill the cap first");
    let detail = format!("{error:?}");
    assert!(detail.contains("initialize"), "got: {detail}");
    let pid = std::fs::read_to_string(pid_file).unwrap();
    let exited = tokio::process::Command::new("/bin/sh")
        .args([
            "-c",
            "while kill -0 \"$1\" 2>/dev/null; do :; done",
            "wait",
            pid.trim(),
        ])
        .status();
    let status = tokio::time::timeout(Duration::from_secs(5), exited)
        .await
        .expect("connection error must reap the child")
        .unwrap();
    assert!(status.success(), "child did not exit: {status}");
    assert!(!stdin_eof.exists(), "child exited before connection error");
}

/// R-12: the frame cap fires at the read boundary itself — bytes past the
/// cap without a newline fail the read with the bounded-frame error, while
/// well-formed newline-delimited frames pass through untouched.
#[tokio::test]
async fn bounded_line_read_fails_oversized_frame() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (mut writer, reader) = tokio::io::duplex(MCP_MAX_FRAME_BYTES + 4096);
    let mut bounded = BoundedLineRead::new(reader);

    // Two well-formed frames pass through first.
    writer
        .write_all(b"{\"jsonrpc\":\"2.0\"}\n{}\n")
        .await
        .unwrap();
    let mut small = vec![0u8; 18];
    bounded.read_exact(&mut small).await.unwrap();
    assert_eq!(&small, b"{\"jsonrpc\":\"2.0\"}\n");

    // Then a frame with more than MCP_MAX_FRAME_BYTES before any newline.
    let big = vec![b'a'; MCP_MAX_FRAME_BYTES + 1];
    writer.write_all(&big).await.unwrap();
    let mut sink = vec![0u8; MCP_MAX_FRAME_BYTES + 256];
    let error = bounded
        .read(&mut sink)
        .await
        .expect_err("oversized frame must fail the read");
    assert!(
        error.to_string().contains("oversized MCP frame"),
        "unexpected error: {error}"
    );
}

/// R-12: a frame exactly at the cap followed by its newline is still valid.
#[tokio::test]
async fn bounded_line_read_allows_frame_at_cap() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (mut writer, reader) = tokio::io::duplex(MCP_MAX_FRAME_BYTES + 4096);
    let mut bounded = BoundedLineRead::new(reader);

    let mut frame = vec![b'a'; MCP_MAX_FRAME_BYTES];
    frame.push(b'\n');
    writer.write_all(&frame).await.unwrap();
    let mut out = vec![0u8; MCP_MAX_FRAME_BYTES + 1];
    bounded
        .read_exact(&mut out)
        .await
        .expect("cap-sized frame reads");
    assert_eq!(out, frame);
}
