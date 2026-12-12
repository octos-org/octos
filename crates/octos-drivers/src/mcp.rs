//! Tools from an MCP server started as a child process, for the minimal
//! entry. The server speaks JSON-RPC on its standard input and output, one
//! message a line; of the protocol only what tools need is used here:
//! `initialize`, `tools/list` and `tools/call`.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use eyre::{Result, WrapErr, bail, eyre};
use octos_kernel::{CancellationToken, Extension, Tool, ToolCall, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

/// Seconds a server has to start and to list its tools.
const START_SECS: u64 = 25;
/// Seconds one tool call may take.
const CALL_SECS: u64 = 180;
/// Bytes of a result the model is given.
const OUTPUT_LIMIT: usize = 30_000;

/// The tools of one running server.
pub struct Mcp(Vec<Arc<dyn Tool>>);

impl Extension for Mcp {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.0.clone()
    }
}

/// One request at a time: a request is written and its response read while
/// the lock is held.
struct Server {
    pipes: Mutex<(ChildStdin, Lines<BufReader<ChildStdout>>, u64)>,
    /// Killed when the server is dropped.
    _child: Child,
}

struct Remote {
    server: Arc<Server>,
    /// The tool's name on the server.
    name: String,
    spec: ToolSpec,
}

/// Start the server `spec` names, `NAME=COMMAND LINE`, and list its tools.
/// The model sees each as `mcp__NAME__TOOL`.
pub async fn start(spec: &str) -> Result<Mcp> {
    let Some((name, line)) = spec.split_once('=') else {
        bail!("--mcp takes NAME=COMMAND, as in --mcp files=\"npx some-mcp-server\"");
    };
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(line)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .wrap_err_with(|| format!("cannot start MCP server {name}"))?;
    let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
        bail!("MCP server {name} has no pipes");
    };
    let server = Arc::new(Server {
        pipes: Mutex::new((input, BufReader::new(output).lines(), 0)),
        _child: child,
    });
    let listed = tokio::time::timeout(Duration::from_secs(START_SECS), list(&server));
    let listed = listed.await.map_err(|_| eyre!("timed out"));
    let listed = listed.and_then(|listed| listed);
    let listed = listed.wrap_err_with(|| format!("MCP server {name} did not list its tools"))?;
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    for tool in listed {
        // A declaration the model's endpoint would refuse fails here, not on
        // every request of the session.
        let (Some(remote), true) = (tool["name"].as_str(), tool["inputSchema"].is_object()) else {
            bail!("MCP server {name} lists a tool without a name or an input schema: {tool}");
        };
        let local: String = format!("mcp__{name}__{remote}")
            .chars()
            .map(|c| match c {
                c if c.is_ascii_alphanumeric() || c == '-' || c == '_' => c,
                _ => '_',
            })
            .take(64)
            .collect();
        tools.push(Arc::new(Remote {
            server: server.clone(),
            name: remote.to_string(),
            spec: ToolSpec {
                name: local,
                description: tool["description"].as_str().unwrap_or_default().into(),
                input_schema: tool["inputSchema"].clone(),
            },
        }));
    }
    Ok(Mcp(tools))
}

/// Greet the server and read all pages of its tool list.
async fn list(server: &Server) -> Result<Vec<Value>> {
    let hello = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": {"name": "octos-minimal", "version": env!("CARGO_PKG_VERSION")},
    });
    server.request("initialize", hello).await?;
    server
        .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await?;
    let mut tools = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let params = match &cursor {
            Value::Null => json!({}),
            cursor => json!({"cursor": cursor}),
        };
        let mut page = server.request("tools/list", params).await?;
        if let Some(listed) = page["tools"].as_array_mut() {
            tools.append(listed);
        }
        cursor = page["nextCursor"].take();
        if cursor.is_null() {
            return Ok(tools);
        }
    }
}

impl Server {
    async fn send(&self, message: Value) -> Result<()> {
        let mut pipes = self.pipes.lock().await;
        pipes.0.write_all(format!("{message}\n").as_bytes()).await?;
        Ok(pipes.0.flush().await?)
    }

    /// The result of one request. Lines that are not its response, such as
    /// the server's own notifications, are passed over.
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let mut pipes = self.pipes.lock().await;
        pipes.2 += 1;
        let id = pipes.2;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        pipes.0.write_all(format!("{message}\n").as_bytes()).await?;
        pipes.0.flush().await?;
        loop {
            let Some(line) = pipes.1.next_line().await? else {
                bail!("the server closed its output");
            };
            let Ok(mut reply) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            // A request of the server's own may carry the same number.
            if reply["id"].as_u64() != Some(id) || reply.get("method").is_some() {
                continue;
            }
            if let Some(error) = reply.get("error") {
                bail!("{method} failed: {error}");
            }
            return Ok(reply["result"].take());
        }
    }
}

#[async_trait]
impl Tool for Remote {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn execute(&self, call: &ToolCall, cancel: &CancellationToken) -> ToolOutput {
        let params = json!({"name": self.name, "arguments": call.arguments});
        let result = tokio::select! {
            result = self.server.request("tools/call", params) => result,
            () = tokio::time::sleep(Duration::from_secs(CALL_SECS)) => {
                Err(eyre!("no result after {CALL_SECS} seconds"))
            }
            () = cancel.cancelled() => return ToolOutput::error("Operation aborted"),
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => return ToolOutput::error(format!("{}: {error:#}", self.spec.name)),
        };
        let mut text = String::new();
        for item in result["content"].as_array().into_iter().flatten() {
            if !text.is_empty() {
                text.push('\n');
            }
            match item["text"].as_str() {
                Some(part) => text.push_str(part),
                None => text.push_str(&format!("[{} content left out]", item["type"])),
            }
        }
        if text.is_empty() {
            text = result["structuredContent"].to_string();
        }
        if text.len() > OUTPUT_LIMIT {
            let mut end = OUTPUT_LIMIT;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text.push_str("\n[... cut ...]");
        }
        ToolOutput {
            content: text,
            is_error: result["isError"].as_bool() == Some(true),
            ..ToolOutput::default()
        }
    }
}
