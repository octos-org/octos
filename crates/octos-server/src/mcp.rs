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
        let mut out = Vec::with_capacity(connectors.len());
        for c in connectors {
            if !c.enabled {
                out.push(McpConnectorStatus {
                    connector: c,
                    state: "disabled".into(),
                    tools: Vec::new(),
                    error: None,
                });
                continue;
            }
            let cached = self.cache.read().await.get(&c.id).cloned();
            if let Some(hit) = cached {
                out.push(McpConnectorStatus {
                    connector: c,
                    state: hit.state,
                    tools: hit.tools,
                    error: hit.error,
                });
            } else {
                // Lazily probe newly added enabled connectors on first status query.
                out.push(self.reconnect(c).await);
            }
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
    let mut lines = text.lines().map(str::trim);
    if lines.next() == Some("---") {
        let mut frontmatter_desc = None;
        for line in lines.by_ref() {
            if line == "---" {
                break;
            }
            if let Some(rest) = line.strip_prefix("description:") {
                let v = rest.trim().trim_matches('"').trim_matches('\'');
                if !v.is_empty() {
                    frontmatter_desc = Some(v.chars().take(120).collect());
                }
            }
        }
        if frontmatter_desc.is_some() {
            return frontmatter_desc;
        }
        return lines
            .find(|l| !l.is_empty())
            .map(|l| l.trim_start_matches('#').trim().chars().take(120).collect());
    }
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("---"))
        .map(|l| l.trim_start_matches('#').trim().chars().take(120).collect())
}

const MAX_SKILL_BYTES: usize = 512 * 1024;

/// Validate a skill directory name against path traversal and invalid characters.
pub fn validate_skill_name(raw: &str) -> eyre::Result<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 64 {
        eyre::bail!("skill name must be 1..=64 characters");
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        eyre::bail!("invalid skill name `{name}`: path separators are not allowed");
    }
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if !first_ok || !rest_ok {
        eyre::bail!(
            "invalid skill name `{name}`: use ASCII letters, digits, `-`, or `_` starting with a letter/digit"
        );
    }
    Ok(name.to_string())
}

/// Infer a safe skill directory name from a git URL or local file/directory path.
pub fn infer_skill_name(source: &str) -> String {
    let trimmed = source.trim().trim_end_matches(['/', '\\']);
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let mut segment = without_git
        .rsplit(['/', '\\', ':'])
        .next()
        .unwrap_or("skill");
    if segment.eq_ignore_ascii_case("skill.md") {
        segment = without_git
            .rsplit(['/', '\\', ':'])
            .nth(1)
            .unwrap_or("skill");
    }
    let without_ext = segment
        .strip_suffix(".md")
        .or_else(|| segment.strip_suffix(".MD"))
        .unwrap_or(segment);
    let sanitized: String = without_ext
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = sanitized.trim_matches(['-', '_']);
    if cleaned.is_empty() {
        "skill".to_string()
    } else {
        cleaned.chars().take(64).collect()
    }
}

/// Install a `SKILL.md` from a local file/directory, raw URL, or Git repository into
/// `<data_dir>/skills/<name>/SKILL.md`.
pub async fn install_skill(
    data_dir: &Path,
    source: &str,
    name_override: Option<&str>,
) -> eyre::Result<SkillSummary> {
    let source = source.trim();
    if source.is_empty() || source.contains('\0') {
        eyre::bail!("skill source cannot be empty");
    }
    let inferred = infer_skill_name(source);
    let name = validate_skill_name(name_override.unwrap_or(&inferred))?;
    let content = fetch_skill_markdown(source).await?;
    if content.trim().is_empty() {
        eyre::bail!("SKILL.md from `{source}` is empty");
    }
    if content.len() > MAX_SKILL_BYTES {
        eyre::bail!("SKILL.md exceeds maximum allowed size ({MAX_SKILL_BYTES} bytes)");
    }

    let skills_root = data_dir.join("skills");
    let dest_dir = skills_root.join(&name);
    std::fs::create_dir_all(&dest_dir)?;
    let dest_file = dest_dir.join("SKILL.md");
    std::fs::write(&dest_file, &content)?;
    Ok(SkillSummary {
        name,
        path: dest_file.to_string_lossy().to_string(),
        description: first_non_empty_line(&dest_file),
    })
}

/// Remove `<data_dir>/skills/<name>` with strict path-traversal protection.
pub fn remove_skill(data_dir: &Path, name: &str) -> eyre::Result<bool> {
    let name = validate_skill_name(name)?;
    let skills_root = data_dir.join("skills");
    let target = skills_root.join(&name);
    if !target.exists() {
        return Ok(false);
    }
    let canon_root = std::fs::canonicalize(&skills_root)?;
    let canon_target = std::fs::canonicalize(&target)?;
    if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
        eyre::bail!("refusing to remove path outside skills directory");
    }
    std::fs::remove_dir_all(&canon_target)?;
    Ok(true)
}

async fn fetch_skill_markdown(source: &str) -> eyre::Result<String> {
    let is_remote = source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("git@");
    if !is_remote {
        let p = Path::new(source);
        let file = if p.is_dir() {
            p.join("SKILL.md")
        } else {
            p.to_path_buf()
        };
        if !file.is_file() {
            eyre::bail!("no SKILL.md found at {}", file.display());
        }
        return Ok(std::fs::read_to_string(&file)?);
    }

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;

    // Fast path 1: direct markdown URL.
    if source.ends_with(".md") || source.contains("raw.githubusercontent.com") {
        let resp = http.get(source).send().await?;
        if resp.status().is_success() {
            return Ok(resp.text().await?);
        }
        eyre::bail!("failed to download `{source}`: HTTP {}", resp.status());
    }

    // Fast path 2: GitHub repository -> raw SKILL.md on main/master.
    if let Some((owner, repo)) = parse_github_owner_repo(source) {
        for branch in ["main", "master"] {
            let raw_url =
                format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/SKILL.md");
            if let Ok(resp) = http.get(&raw_url).send().await
                && resp.status().is_success()
                && let Ok(text) = resp.text().await
                && !text.trim().is_empty()
            {
                return Ok(text);
            }
        }
    }

    // Fallback: shallow git clone into a temporary directory and read SKILL.md.
    let tmp_dir =
        std::env::temp_dir().join(format!("octos-skill-{}", uuid::Uuid::now_v7().simple()));
    let status = Command::new("git")
        .args(["clone", "--depth", "1", source])
        .arg(&tmp_dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .await;
    let result = match status {
        Ok(out) if out.status.success() => {
            let candidate = tmp_dir.join("SKILL.md");
            if candidate.is_file() {
                std::fs::read_to_string(&candidate).map_err(eyre::Report::from)
            } else {
                Err(eyre::eyre!(
                    "repository `{source}` does not contain SKILL.md"
                ))
            }
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(eyre::eyre!(
                "git clone failed for `{source}`: {}",
                err.trim()
            ))
        }
        Err(e) => Err(eyre::eyre!("failed to invoke git: {e}")),
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);
    result
}

fn parse_github_owner_repo(raw: &str) -> Option<(String, String)> {
    let url = url::Url::parse(raw).ok()?;
    if url.host_str()? != "github.com" {
        return None;
    }
    let mut segs = url.path_segments()?;
    let owner = segs.next()?.trim();
    let repo = segs.next()?.trim().trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() || segs.next().is_some_and(|s| !s.is_empty()) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

pub fn new_shared_mcp_manager() -> Arc<McpManager> {
    Arc::new(McpManager::new())
}
