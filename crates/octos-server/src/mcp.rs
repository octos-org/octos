//! External MCP connector manager (stdio + HTTP JSON-RPC probe) and minimal local SKILL.md scanner.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use octos_store::Store;
use octos_ui_protocol::{
    McpConnectorConfig, McpConnectorStatus, McpToolInfo, McpTransport, SkillSummary,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::RwLock;

#[derive(Debug, Clone)]
struct CachedMcpState {
    state: String,
    tools: Vec<McpToolInfo>,
    error: Option<String>,
}

/// Tracks live connection status and discovered tools for configured external MCP servers.
pub struct McpManager {
    http: reqwest::Client,
    cache: RwLock<HashMap<String, CachedMcpState>>,
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl McpManager {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            cache: RwLock::new(HashMap::new()),
        }
    }

    pub async fn status_list(
        &self,
        store: &Store,
        profile_id: &str,
    ) -> eyre::Result<Vec<McpConnectorStatus>> {
        let connectors = store.list_mcp_connectors(profile_id)?;
        let cache = self.cache.read().await;
        let mut out = Vec::with_capacity(connectors.len());
        for c in connectors {
            let status = if !c.enabled {
                McpConnectorStatus {
                    connector: c,
                    state: "disabled".into(),
                    tools: Vec::new(),
                    error: None,
                }
            } else if let Some(hit) = cache.get(&c.id) {
                McpConnectorStatus {
                    connector: c,
                    state: hit.state.clone(),
                    tools: hit.tools.clone(),
                    error: hit.error.clone(),
                }
            } else {
                McpConnectorStatus {
                    connector: c,
                    state: "disconnected".into(),
                    tools: Vec::new(),
                    error: None,
                }
            };
            out.push(status);
        }
        Ok(out)
    }

    pub async fn reconnect(&self, connector: McpConnectorConfig) -> McpConnectorStatus {
        if !connector.enabled {
            self.cache.write().await.remove(&connector.id);
            return McpConnectorStatus {
                connector,
                state: "disabled".into(),
                tools: Vec::new(),
                error: None,
            };
        }

        let probed = match &connector.transport {
            McpTransport::Http { url, headers } => self.probe_http(url, headers).await,
            McpTransport::Stdio { command, args, env } => {
                self.probe_stdio(command, args, env).await
            }
        };

        let cached = match probed {
            Ok(tools) => CachedMcpState {
                state: "connected".into(),
                tools,
                error: None,
            },
            Err(err) => CachedMcpState {
                state: "error".into(),
                tools: Vec::new(),
                error: Some(err.to_string()),
            },
        };
        self.cache
            .write()
            .await
            .insert(connector.id.clone(), cached.clone());
        McpConnectorStatus {
            connector,
            state: cached.state,
            tools: cached.tools,
            error: cached.error,
        }
    }

    pub async fn remove_cached(&self, id: &str) {
        self.cache.write().await.remove(id);
    }

    async fn probe_http(
        &self,
        url: &str,
        headers: &std::collections::BTreeMap<String, String>,
    ) -> eyre::Result<Vec<McpToolInfo>> {
        let init_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "octos", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        let mut req = self.http.post(url).json(&init_body);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            eyre::bail!("MCP HTTP initialize failed: {}", resp.status());
        }
        let session_hdr = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);

        let list_body = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        });
        let mut list_req = self.http.post(url).json(&list_body);
        for (k, v) in headers {
            list_req = list_req.header(k, v);
        }
        if let Some(sid) = session_hdr {
            list_req = list_req.header("mcp-session-id", sid);
        }
        let list_resp = list_req.send().await?;
        if !list_resp.status().is_success() {
            eyre::bail!("MCP HTTP tools/list failed: {}", list_resp.status());
        }
        let val: Value = list_resp.json().await?;
        Ok(parse_mcp_tools(&val))
    }

    async fn probe_stdio(
        &self,
        command: &str,
        args: &[String],
        env: &std::collections::BTreeMap<String, String>,
    ) -> eyre::Result<Vec<McpToolInfo>> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .envs(env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| eyre::eyre!("missing child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| eyre::eyre!("missing child stdout"))?;
        let mut reader = BufReader::new(stdout).lines();

        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "octos", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        stdin
            .write_all(format!("{}\n", serde_json::to_string(&init)?).as_bytes())
            .await?;
        stdin.flush().await?;

        let _ = tokio::time::timeout(Duration::from_secs(5), reader.next_line()).await??;

        let list = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        });
        stdin
            .write_all(format!("{}\n", serde_json::to_string(&list)?).as_bytes())
            .await?;
        stdin.flush().await?;

        let line = tokio::time::timeout(Duration::from_secs(5), reader.next_line())
            .await??
            .ok_or_else(|| eyre::eyre!("MCP server closed stdout"))?;
        let _ = child.kill().await;
        let val: Value = serde_json::from_str(&line)?;
        Ok(parse_mcp_tools(&val))
    }
}

fn parse_mcp_tools(val: &Value) -> Vec<McpToolInfo> {
    val["result"]["tools"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let name = t.get("name")?.as_str()?.to_string();
                    Some(McpToolInfo {
                        name,
                        description: t
                            .get("description")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        input_schema: t.get("inputSchema").cloned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Scan a workspace and optional data directory for `SKILL.md` / `AGENTS.md` files (read-only).
pub fn list_local_skills(roots: &[&Path]) -> Vec<SkillSummary> {
    let mut out = Vec::new();
    for root in roots {
        if !root.exists() {
            continue;
        }
        for filename in ["AGENTS.md", "SKILL.md"] {
            let candidate = root.join(filename);
            if candidate.is_file() {
                out.push(SkillSummary {
                    name: filename.to_string(),
                    path: candidate.to_string_lossy().to_string(),
                    description: first_non_empty_line(&candidate),
                });
            }
        }
        let skills_dir = root.join("skills");
        if let Ok(rd) = std::fs::read_dir(&skills_dir) {
            for entry in rd.flatten() {
                let p = entry.path().join("SKILL.md");
                if p.is_file() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    out.push(SkillSummary {
                        name,
                        path: p.to_string_lossy().to_string(),
                        description: first_non_empty_line(&p),
                    });
                }
            }
        }
    }
    out
}

fn first_non_empty_line(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("---"))
        .map(|l| l.trim_start_matches('#').trim().chars().take(120).collect())
}

pub fn new_shared_mcp_manager() -> Arc<McpManager> {
    Arc::new(McpManager::new())
}
