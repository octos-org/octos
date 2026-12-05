//! A reviewed form tool uses one stdio process for one parent call. Read the
//! form as JSON before the SDK can discard unsupported schema keywords.

use std::{future::pending, sync::Arc, time::Duration};

use eyre::{Result, WrapErr, bail, ensure};
use octos_ui_protocol::ui_protocol::mcp_text::{Action, MAX_TEXT_BYTES};
use rmcp::model::{CallToolResult, ClientRequest, ProtocolVersion};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::{
    BoundedChildStdout, HANDSHAKE_TIMEOUT, McpChatPermit, McpClient, McpServerConfig, McpService,
    TOOL_CALL_TIMEOUT,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub tool: String,
    pub field: String,
    pub message: String,
    pub title: Option<String>,
}

pub struct Answer {
    pub action: Action,
    pub content: Option<Map<String, Value>>,
    pub sent: oneshot::Sender<()>,
}

pub trait Ui: Send + Sync {
    fn disconnected(&self) -> CancellationToken;
    fn open(
        &self,
        config: &McpServerConfig,
        policy: &Policy,
        responder: oneshot::Sender<Answer>,
    ) -> Result<CloseForm>;
}

pub type CloseForm = Box<dyn FnOnce(&'static str) + Send>;

pub(super) fn ui() -> Option<Arc<dyn Ui>> {
    crate::tools::TOOL_APPROVAL_CTX
        .try_with(|requester| requester.mcp_text())
        .ok()
        .flatten()
}

pub(super) fn config_for_tool(
    config: &McpServerConfig,
    tool: &str,
    service: &McpService,
) -> Option<Arc<McpServerConfig>> {
    let policy = config.text_elicitation.as_ref()?;
    let bounded = |text: &str| !text.trim().is_empty() && text.len() <= MAX_TEXT_BYTES;
    (service
        .peer_info()
        .is_some_and(|info| info.protocol_version == ProtocolVersion::LATEST)
        && config.url.is_none()
        && policy.tool == tool
        && bounded(&policy.field)
        && bounded(&policy.message)
        && policy.title.as_deref().is_none_or(bounded))
    .then(|| Arc::new(config.clone()))
}

fn reviewed(params: &Value, policy: &Policy) -> bool {
    let Some(params) = params.as_object() else {
        return false;
    };
    let schema = json!({"type": "object", "properties": {(&policy.field): match &policy.title {
        Some(title) => json!({"type": "string", "title": title}),
        None => json!({"type": "string"}),
    }}, "required": [&policy.field]});
    params
        .keys()
        .all(|key| matches!(key.as_str(), "mode" | "message" | "requestedSchema"))
        && params.get("mode").is_none_or(|mode| mode == "form")
        && params.get("message").and_then(Value::as_str) == Some(&policy.message)
        && params.get("requestedSchema") == Some(&schema)
}

struct Stdio {
    output: Lines<BufReader<BoundedChildStdout>>,
    input: tokio::process::ChildStdin,
}

impl Stdio {
    async fn receive(&mut self) -> Result<Value> {
        let line = self
            .output
            .next_line()
            .await?
            .ok_or_else(|| eyre::eyre!("MCP connector exited"))?;
        let frame: Value = serde_json::from_str(&line)?;
        ensure!(frame["jsonrpc"] == "2.0", "invalid MCP JSON-RPC version");
        Ok(frame)
    }

    async fn send(&mut self, mut frame: Value) -> Result<()> {
        frame["jsonrpc"] = Value::String("2.0".into());
        let mut line = serde_json::to_vec(&frame)?;
        line.push(b'\n');
        timeout(Duration::from_secs(2), self.input.write_all(&line)).await??;
        Ok(())
    }

    async fn connect(config: &McpServerConfig) -> Result<Self> {
        let (output, input) = McpClient::spawn_stdio(config)?;
        let mut stdio = Self {
            output: BufReader::new(output).lines(),
            input,
        };
        let mut info = serde_json::to_value(super::octos_client_info())?;
        info["capabilities"]["elicitation"] = json!({"form": {}});
        stdio
            .send(json!({"id": 0, "method": "initialize", "params": info}))
            .await?;
        let response = stdio.receive().await?;
        ensure!(
            response["id"] == 0
                && response["result"]["protocolVersion"] == ProtocolVersion::LATEST.as_str()
                && response["result"]["capabilities"]["tools"].is_object(),
            "MCP server did not negotiate the form tool protocol"
        );
        stdio
            .send(json!({"method": "notifications/initialized"}))
            .await?;
        Ok(stdio)
    }
}

struct Pending {
    id: Value,
    receiver: oneshot::Receiver<Answer>,
    close: CloseForm,
}

pub(super) async fn call(
    config: Arc<McpServerConfig>,
    ui: Arc<dyn Ui>,
    turn: CancellationToken,
    request: ClientRequest,
    permit: Option<McpChatPermit>,
) -> Result<CallToolResult> {
    // Hand the only dispatch to its worker while holding the same Chat
    // dispatch lock as a shared MCP transport. Dropping the caller cancels it.
    let (dispatch, revoked) = match permit {
        Some(permit) => (Some(permit.dispatch_guard), permit.revoked),
        None => (
            None,
            Box::pin(pending()) as futures::future::BoxFuture<'static, ()>,
        ),
    };
    let turn = turn.child_token();
    let _lifetime = turn.clone().drop_guard();
    let task = tokio::spawn(async move {
        let disconnected = ui.disconnected();
        tokio::pin!(revoked);
        let stopped = async {
            tokio::select! {
                _ = turn.cancelled() => "turn interrupted",
                _ = disconnected.cancelled() => "connector form owner disconnected",
                _ = &mut revoked => "connector access revoked",
            }
        };
        tokio::pin!(stopped);
        let mut stdio = tokio::select! {
            biased;
            reason = &mut stopped => bail!("MCP call cancelled: {reason}"),
            stdio = timeout(HANDSHAKE_TIMEOUT, Stdio::connect(&config)) => stdio??,
        };
        let mut request = serde_json::to_value(request)?;
        request["id"] = json!(1);
        let deadline = sleep(TOOL_CALL_TIMEOUT);
        tokio::pin!(deadline);
        tokio::select! {
            biased;
            reason = &mut stopped => bail!("MCP call cancelled: {reason}"),
            result = stdio.send(request) => result?,
        }
        let policy = config
            .text_elicitation
            .as_ref()
            .expect("reviewed tool configuration");
        let mut form: Option<Pending> = None;
        let mut offered = None;
        loop {
            let reason = tokio::select! {
                biased;
                reason = &mut stopped => reason,
                _ = &mut deadline => "tool call timed out",
                frame = stdio.receive() => {
                    let mut frame = frame?;
                    let id = frame["id"].clone();
                    match frame["method"].as_str() {
                        None if id == 1 => {
                            let result = frame.get_mut("result").ok_or_else(|| eyre::eyre!("MCP connector returned a tool error"))?;
                            return serde_json::from_value(result.take()).wrap_err("invalid MCP tool result");
                        }
                        Some("notifications/cancelled") if form.as_ref().is_some_and(|form| frame["params"]["requestId"] == form.id) => {
                            if let Some(form) = form.take() { (form.close)("unavailable"); }
                        }
                        Some(method) if id.is_string() || id.as_i64().is_some() => {
                            if offered.as_ref() == Some(&id) {
                                bail!("MCP connector repeated its form request ID");
                            }
                            if method == "elicitation/create" && offered.is_none() && reviewed(&frame["params"], policy) {
                                let (responder, receiver) = oneshot::channel();
                                match ui.open(&config, policy, responder) {
                                    Ok(close) => {
                                        offered = Some(id.clone());
                                        form = Some(Pending { id, receiver, close });
                                        continue;
                                    }
                                    Err(error) => tracing::warn!(%error, "MCP text form unavailable"),
                                }
                            }
                            let reply = if method == "ping" {
                                json!({"id": id, "result": {}})

                            } else {
                                json!({"id": id, "error": {"code": -32602, "message": "Unsupported connector request"}})
                            };
                            stdio.send(reply).await?;
                        }
                        _ => {}
                    }
                    continue;
                }
                answer = async {
                    match form.as_mut() {
                        Some(form) => (&mut form.receiver).await,
                        None => pending().await,
                    }
                } => {
                    let form = form.take().expect("answer belongs to pending form");
                    let answer = answer.wrap_err("connector form owner disappeared")?;
                    let mut result = json!({"action": answer.action});
                    if let Some(content) = answer.content { result["content"] = Value::Object(content); }
                    tokio::select! {
                        biased;
                        reason = &mut stopped => bail!("MCP call cancelled: {reason}"),
                        _ = &mut deadline => bail!("MCP tool call timed out"),
                        sent = stdio.send(json!({"id": form.id, "result": result})) => sent?,
                    }
                    (form.close)(answer.action.status());
                    let _ = answer.sent.send(());
                    continue;
                }
            };
            if let Some(form) = form.take() {
                stdio
                    .send(json!({"id": form.id, "result": {"action": Action::Cancel}}))
                    .await?;
                (form.close)("cancelled");
            }
            stdio.send(json!({"method": "notifications/cancelled", "params": {"requestId": 1, "reason": reason}})).await?;
            drop(stdio.input);
            let mut output = stdio.output.into_inner().into_inner();
            // Give the connector time to read both cancellation frames before it is reaped.
            if let Ok(exit) = timeout(Duration::from_millis(500), output.child.wait()).await {
                exit?;
            }
            bail!("MCP call cancelled: {reason}");
        }
    });
    drop(dispatch);
    task.await?
}
