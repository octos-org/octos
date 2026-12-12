use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use eyre::{Result, bail, eyre};
use octos_llm::{Block, ToolCall, ToolSpec};
use rmcp::{
    RoleClient, ServiceExt,
    model::CallToolRequestParams,
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde::Deserialize;
use tokio::process::Command;

use crate::{context, tools, tools::Output};

#[derive(Clone, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum McpConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    #[serde(alias = "streamable_http")]
    Http {
        url: String,
        bearer_token_env: Option<String>,
    },
}

#[derive(Default)]
pub struct McpManager {
    tools: BTreeMap<String, RemoteTool>,
}

struct RemoteTool {
    remote_name: String,
    spec: ToolSpec,
    client: Arc<RunningService<RoleClient, ()>>,
}

impl McpManager {
    pub async fn connect(&mut self, name: &str, config: McpConfig) -> Result<usize> {
        let client = tokio::time::timeout(Duration::from_secs(25), async {
            let client = match config {
                McpConfig::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    let mut command = Command::new(command);
                    command
                        .args(args)
                        .env_clear()
                        .envs(std::env::vars_os().filter(|(key, _)| {
                            matches!(
                                key.to_str(),
                                Some(
                                    "PATH"
                                        | "HOME"
                                        | "USERPROFILE"
                                        | "SYSTEMROOT"
                                        | "HTTP_PROXY"
                                        | "HTTPS_PROXY"
                                        | "NO_PROXY"
                                        | "http_proxy"
                                        | "https_proxy"
                                        | "no_proxy"
                                )
                            )
                        }))
                        .envs(env);
                    if let Some(cwd) = cwd {
                        command.current_dir(cwd);
                    }
                    ().serve(TokioChildProcess::new(command)?).await?
                }
                McpConfig::Http {
                    url,
                    bearer_token_env,
                } => {
                    if !url.starts_with("https://") && !url.starts_with("http://") {
                        bail!("MCP URL must use HTTP or HTTPS");
                    }
                    let mut config = StreamableHttpClientTransportConfig::with_uri(url);
                    if let Some(key) = bearer_token_env {
                        config = config.auth_header(
                            std::env::var(&key)
                                .map_err(|_| eyre!("missing MCP credential {key}"))?,
                        );
                    }
                    ().serve(StreamableHttpClientTransport::from_config(config))
                        .await?
                }
            };
            Ok::<_, eyre::Report>(client)
        })
        .await??;
        let tools =
            tokio::time::timeout(Duration::from_secs(25), client.list_all_tools()).await??;
        let client = Arc::new(client);
        let mut pending = BTreeMap::new();
        for tool in tools {
            let remote_name = tool.name.into_owned();
            let local_name: String = format!("mcp__{name}__{remote_name}")
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                        c
                    } else {
                        '_'
                    }
                })
                .take(64)
                .collect();
            if self.tools.contains_key(&local_name) || pending.contains_key(&local_name) {
                bail!("duplicate MCP tool name {local_name}");
            }
            let spec = ToolSpec {
                name: local_name.clone(),
                description: tool.description.map(|s| s.into_owned()).unwrap_or_default(),
                parameters: serde_json::Value::Object((*tool.input_schema).clone()),
            };
            pending.insert(
                local_name,
                RemoteTool {
                    remote_name,
                    spec,
                    client: client.clone(),
                },
            );
        }
        let count = pending.len();
        self.tools.extend(pending);
        Ok(count)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|tool| tool.spec.clone()).collect()
    }

    pub(crate) async fn call(&self, call: &ToolCall) -> Result<Output> {
        let tool = self
            .tools
            .get(&call.name)
            .ok_or_else(|| eyre!("unknown MCP tool"))?;
        let args = call
            .arguments
            .as_object()
            .cloned()
            .ok_or_else(|| eyre!("MCP arguments must be an object"))?;
        let result = tokio::time::timeout(
            Duration::from_secs(180),
            tool.client.call_tool(
                CallToolRequestParams::new(tool.remote_name.clone()).with_arguments(args),
            ),
        )
        .await??;
        let mut content = Vec::new();
        let mut text = String::new();
        if let Some(structured) = result.structured_content {
            text.push_str(&structured.to_string());
        }
        for item in &result.content {
            if let Some(value) = item.as_text() {
                if text.len() < 24_000 {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(context::shorten(
                        &value.text,
                        24_000 - text.len().min(24_000),
                    ));
                }
            } else if let Some(image) = item.as_image()
                && content.len() < 4
                && image.data.len() <= 4 * 1024 * 1024
            {
                content.push(Block::Image {
                    media_type: image.mime_type.clone(),
                    data: image.data.clone(),
                });
            }
        }
        context::truncate(&mut text, 24_000);
        if !text.is_empty() || content.is_empty() {
            content.insert(0, Block::Text { text });
        }
        Ok(Output {
            content,
            is_error: result.is_error.unwrap_or(false),
        })
    }
}

#[async_trait::async_trait]
impl octos_kernel::Tools for McpManager {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs()
    }

    async fn run(
        &self,
        call: &ToolCall,
        _: &octos_kernel::CancellationToken,
    ) -> octos_kernel::Output {
        tools::output(self.call(call).await)
    }
}
