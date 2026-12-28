//! Minimal `octos` CLI: `chat`, `serve`, `init`, `ext`, `skill`, `memory`, `mcp`, `goal`, `cron`, `user`, `migrate`.

mod ext;
mod goal_cli;
mod memory_cli;
mod migrate;
mod request_sizes;

use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use crate::goal_cli::{CronCommands, GoalCommands, run_cron, run_goal};
use async_trait::async_trait;
use clap::{ArgAction, Parser, Subcommand, ValueEnum};
use eyre::{Result, WrapErr, bail, eyre};
use octos_embed::{EmbeddingConfig, default_embedder};
use octos_harness::{
    Agent, AgentConfig, ApprovalSink, CancellationToken, Effort, Hook, McpConfig, McpManager,
    MemoryHandle, Session, ToolCall, TurnEvent as HarnessEvent, instructions,
    instructions_without_memory_hint, parse_effort, skill_read_roots,
};
use octos_llm::{HttpProvider, Protocol};
use octos_server::{
    AppState, HarnessTurnBackend, ServerConfig,
    auth::{LOGIN_LINK_TTL_SECS, SOLO_USER_ID},
    backend::TurnBackend,
    goal::GoalRunner,
    harness_backend::{
        catalog_model_id, convert_history, is_dedicated_env_provider, is_provider_default_url,
        parse_protocol,
    },
};
use octos_store::Store;
use octos_ui_protocol::{McpTransport, TurnUsage, UserRole};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use crate::ext::{ExtCommands, SkillCommands, run_ext, run_skill, sync_bundled_extensions};
use crate::memory_cli::{MemoryCommands, run_memory};

#[derive(Debug, Parser)]
#[command(name = "octos", version, about = "Minimal Octos AI coding assistant")]
struct Cli {
    /// Override data directory (default: ~/.octos or $OCTOS_DATA_DIR).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ApiType {
    #[value(
        alias = "openai-compatible",
        alias = "openai_compatible",
        alias = "open-ai",
        alias = "chat-completions"
    )]
    Openai,
    #[value(
        name = "openai-responses",
        alias = "openai_responses",
        alias = "responses"
    )]
    OpenaiResponses,
    Anthropic,
    #[value(alias = "google")]
    Gemini,
    #[value(
        name = "vertex",
        alias = "vertex-ai",
        alias = "vertex_ai",
        alias = "vertexai",
        alias = "vertex-gemini",
        alias = "vertex_gemini"
    )]
    VertexGemini,
    #[value(
        name = "vertex-anthropic",
        alias = "vertex_anthropic",
        alias = "vertex-claude",
        alias = "vertex_claude"
    )]
    VertexAnthropic,
    #[value(alias = "oasp-ws")]
    Oasp,
}

impl ApiType {
    fn settings(self) -> (Protocol, &'static str, &'static [&'static str]) {
        match self {
            Self::Openai => (
                Protocol::OpenAi,
                "https://api.openai.com/v1",
                &["OPENAI_API_KEY"],
            ),
            Self::OpenaiResponses => (
                Protocol::OpenAiResponses,
                "https://api.openai.com/v1",
                &["OPENAI_API_KEY"],
            ),
            Self::Anthropic => (
                Protocol::Anthropic,
                "https://api.anthropic.com",
                &["ANTHROPIC_API_KEY"],
            ),
            Self::Gemini => (
                Protocol::Gemini,
                "https://generativelanguage.googleapis.com/v1beta",
                &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            ),
            Self::VertexGemini => (
                Protocol::VertexGemini,
                "https://aiplatform.googleapis.com",
                &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
            ),
            Self::VertexAnthropic => (
                Protocol::VertexAnthropic,
                "https://aiplatform.googleapis.com",
                &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
            ),
            Self::Oasp => (
                Protocol::Oasp,
                "ws://127.0.0.1:8000/v1/oasp/ws",
                &["OASP_API_KEY", "OPENAI_API_KEY"],
            ),
        }
    }
}

#[derive(Debug, clap::Args)]
struct ChatArgs {
    /// Optional one-shot prompt (exits after one turn; prefer stdin or --message-file for long prompts).
    #[arg(short, long, alias = "message", allow_hyphen_values = true)]
    prompt: Option<String>,
    /// Read one-shot prompt from a UTF-8 file (avoids exposing prompt text in process argv).
    #[arg(long = "message-file", alias = "prompt-file")]
    message_file: Option<PathBuf>,
    /// Resume or create a specific session ID in the local store.
    #[arg(long)]
    session: Option<String>,
    /// Workspace root directory (default: current directory).
    #[arg(short, long, alias = "cwd")]
    workspace: Option<PathBuf>,
    /// LLM provider name (openai | openai-responses | anthropic | gemini | vertex | vertex-anthropic | openai_compatible).
    #[arg(long)]
    provider: Option<String>,
    /// Override provider base URL.
    #[arg(long)]
    base_url: Option<String>,
    /// Override API key or Vertex service-account JSON/path (prefer env vars in scripts).
    #[arg(long)]
    api_key: Option<String>,
    /// Wire API type (openai | openai-responses | anthropic | gemini | vertex | vertex-anthropic | oasp).
    #[arg(long, value_enum)]
    api_type: Option<ApiType>,
    /// Override model name.
    #[arg(short, long)]
    model: Option<String>,
    /// Reasoning effort (off | low | medium | high | max, alias xhigh).
    #[arg(long)]
    effort: Option<String>,
    /// Bypass approval prompts and workspace command sandbox.
    #[arg(long, action = ArgAction::SetTrue)]
    dangerously_bypass_approvals_and_sandbox: bool,
    /// Emit machine-readable JSON result on stdout.
    #[arg(long)]
    json: bool,
    /// Sampling temperature override.
    #[arg(long)]
    temperature: Option<f64>,
    /// Initial output budget (overrides OCTOS_MAX_OUTPUT_TOKENS and config.json).
    #[arg(long)]
    max_output_tokens: Option<u32>,
    /// Context window override (tokens).
    #[arg(long)]
    context_window: Option<usize>,
    /// Maximum model calls allowed per turn (overrides config.json).
    #[arg(long)]
    max_model_calls: Option<usize>,
    /// Pre-warmed OASP root context ID for Turn 1 (overrides OASP_SHARED_CTX_ID).
    #[arg(long)]
    ctx_id: Option<String>,
}

#[derive(Debug, clap::Args)]
struct ServeArgs {
    /// Bind host (default: 127.0.0.1).
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// Bind port (default: 8080).
    #[arg(short, long, default_value_t = 8080)]
    port: u16,
    /// Enable fail-closed local single-user solo mode (loopback, no reverse proxy; or $OCTOS_SOLO_LOGIN=1).
    #[arg(long, default_value_t = false)]
    solo: bool,
    /// Run OUP JSON-RPC 2.0 over stdin/stdout (newline-delimited) instead of HTTP/WebSocket.
    #[arg(long, default_value_t = false)]
    stdio: bool,
    /// Optional static admin token (or $OCTOS_ADMIN_TOKEN; otherwise persisted in store).
    #[arg(long)]
    admin_token: Option<String>,
    /// Default workspace root directory.
    #[arg(short, long)]
    workspace: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Interactive terminal chat (or single-shot with --prompt / --message).
    Chat(ChatArgs),

    /// Start the thin HTTP + WebSocket (or `--stdio`) server for OUP clients.
    Serve(ServeArgs),

    /// Initialize ~/.octos store, local profile, and optional LLM route.
    Init {
        /// Profile display name.
        #[arg(long, default_value = "Local Owner")]
        name: String,
        /// Optional LLM provider (openai | openai-responses | anthropic | gemini | vertex | vertex-anthropic | openai_compatible).
        #[arg(long)]
        provider: Option<String>,
        /// Optional provider API base URL.
        #[arg(long)]
        base_url: Option<String>,
        /// Optional default model name.
        #[arg(long)]
        model: Option<String>,
        /// Optional API key (prefer environment variable in CI/scripts).
        #[arg(long)]
        api_key: Option<String>,
    },

    /// Manage external MCP plugin servers (add/remove/list/enable/disable).
    Mcp {
        /// Profile ID to configure (default: local).
        #[arg(long, default_value = SOLO_USER_ID)]
        profile: String,
        #[command(subcommand)]
        action: McpCommands,
    },

    /// Manage official on-demand extensions (web-tools, office, voice, channels).
    Ext {
        /// Profile ID for automatic MCP registration (default: local).
        #[arg(long, default_value = SOLO_USER_ID)]
        profile: String,
        #[command(subcommand)]
        action: ExtCommands,
    },

    /// Manage local SKILL.md instruction packages (list/install/remove).
    Skill {
        #[command(subcommand)]
        action: SkillCommands,
    },

    /// Inspect, search, stage, and consolidate core three-tier memory.
    Memory {
        /// Profile ID to inspect (default: local).
        #[arg(long, default_value = SOLO_USER_ID)]
        profile: String,
        #[command(subcommand)]
        action: MemoryCommands,
    },

    /// Minimal multi-user administration (users, login links, team owner, admin token).
    User {
        #[command(subcommand)]
        action: UserCommands,
    },

    /// Migrate a v2 data directory (config, model routes, MCP servers, sessions) into this store.
    Migrate(migrate::MigrateArgs),

    /// Persistent autonomous goals (create/list/status/pause/resume/run/delete).
    Goal {
        /// Optional remote `octos serve` URL (e.g. http://127.0.0.1:8080).
        #[arg(long)]
        server: Option<String>,
        /// Optional Bearer token for --server (or $OCTOS_TOKEN).
        #[arg(long)]
        token: Option<String>,
        #[command(subcommand)]
        action: GoalCommands,
    },

    /// Scheduled cron jobs (unified alias backed by the goals table & GoalRunner).
    Cron {
        /// Optional remote `octos serve` URL (e.g. http://127.0.0.1:8080).
        #[arg(long)]
        server: Option<String>,
        /// Optional Bearer token for --server (or $OCTOS_TOKEN).
        #[arg(long)]
        token: Option<String>,
        #[command(subcommand)]
        action: CronCommands,
    },
}

#[derive(Debug, Subcommand)]
enum McpCommands {
    /// Add an external MCP server (stdio command or HTTP URL).
    Add {
        /// Connector display name (e.g. octos-office, octos-web-tools).
        name: String,
        /// Stdio command executable.
        #[arg(long)]
        command: Option<String>,
        /// Arguments for stdio command (repeatable).
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Environment variables KEY=VALUE for stdio command.
        #[arg(long = "env")]
        envs: Vec<String>,
        /// Remote HTTP/SSE MCP server URL.
        #[arg(long)]
        url: Option<String>,
        /// HTTP headers KEY=VALUE.
        #[arg(long = "header")]
        headers: Vec<String>,
        /// Optional trailing stdio command and args after `--` (e.g. `octos mcp add voice -- octos-voice`).
        #[arg(last = true)]
        trailing: Vec<String>,
    },
    /// Remove an MCP server by ID or name.
    Remove { id_or_name: String },
    /// List configured MCP servers.
    List,
    /// Enable an MCP server by ID or name.
    Enable { id_or_name: String },
    /// Disable an MCP server by ID or name.
    Disable { id_or_name: String },
    /// View, set, or unset encrypted environment variables on a stdio MCP server.
    Env {
        /// MCP connector ID or name (e.g. web-tools).
        id_or_name: String,
        /// Environment variables KEY=VALUE to set or update.
        pairs: Vec<String>,
        /// Environment variable keys to remove (repeatable).
        #[arg(long = "unset")]
        unset: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum UserCommands {
    /// List all users.
    List,
    /// Create a user account.
    Create {
        email: String,
        #[arg(long, default_value = "")]
        name: String,
        #[arg(long, default_value_t = false)]
        admin: bool,
    },
    /// Delete a user by ID or email.
    Delete { id_or_email: String },
    /// Mint a one-time 24h passwordless login link for a user.
    CreateLoginLink {
        id_or_email: String,
        /// Base URL to format the clickable link (e.g. https://octos.example.com).
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Designate the team owner user (by ID or email).
    SetOwner { id_or_email: String },
    /// Generate and persist a fresh admin bootstrap token.
    RotateAdminToken,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FileConfig {
    context_window: Option<usize>,
    max_images: Option<usize>,
    max_model_calls: Option<usize>,
    gateway: GatewayConfig,
    tool_policy: ToolPolicyConfig,
    mcp_servers: BTreeMap<String, McpConfig>,
    embedding: EmbeddingConfig,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct GatewayConfig {
    max_output_tokens: Option<u32>,
    llm_temperature: Option<f64>,
    llm_top_p: Option<f64>,
    llm_top_k: Option<u32>,
    reasoning_effort: Option<Effort>,
    system_prompt: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ToolPolicyConfig {
    allow: Vec<String>,
    deny: Vec<String>,
}

struct ConsoleHook {
    json: bool,
    ask: bool,
    record: octos_harness::Record,
    reasoning: std::sync::Mutex<String>,
    tool_calls: std::sync::Mutex<Vec<octos_ui_protocol::ToolCallRecord>>,
}

impl ConsoleHook {
    fn new(json: bool, ask: bool, record: octos_harness::Record) -> Self {
        Self {
            json,
            ask,
            record,
            reasoning: std::sync::Mutex::new(String::new()),
            tool_calls: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn take_captured(&self) -> (Option<String>, Vec<octos_ui_protocol::ToolCallRecord>) {
        let reasoning = {
            let mut buf = self.reasoning.lock().unwrap_or_else(|e| e.into_inner());
            let s = std::mem::take(&mut *buf);
            (!s.is_empty()).then_some(s)
        };
        let tool_calls = {
            let mut list = self.tool_calls.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *list)
        };
        (reasoning, tool_calls)
    }
}

#[async_trait]
impl ApprovalSink for ConsoleHook {
    async fn approve(&self, call: &ToolCall, cwd: &std::path::Path) -> bool {
        let name = call.name.clone();
        let arguments = call.arguments.to_string();
        let cwd = cwd.to_owned();
        tokio::task::spawn_blocking(move || {
            eprint!(
                "Allow {name} in {} with {}? [y/N] ",
                cwd.display(),
                arguments
            );
            let _ = io::stderr().flush();
            let mut answer = String::new();
            io::stdin().read_line(&mut answer).is_ok() && matches!(answer.trim(), "y" | "Y" | "yes")
        })
        .await
        .unwrap_or(false)
    }
}

impl Hook for ConsoleHook {
    fn approvals(&self) -> Option<&dyn ApprovalSink> {
        self.ask.then_some(self)
    }

    fn event(&self, event: HarnessEvent) {
        self.record.event(&event);
        match event {
            HarnessEvent::ModelResponse {
                iteration,
                reason,
                usage,
                tool_calls,
                tool_names,
                ..
            } => eprintln!(
                "LLM response received iteration={iteration} stop_reason={reason:?} tool_calls={tool_calls} tool_names={} input_tokens={} output_tokens={} cache_read_tokens={}",
                tool_names.join(","),
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
            ),
            HarnessEvent::Warning { message } => eprintln!("{message}"),
            HarnessEvent::Truncated {
                how,
                max_output_tokens,
                reasoning_off,
            } => eprintln!(
                "Output truncated how={how} max_output_tokens={max_output_tokens} reasoning_off={reasoning_off}"
            ),
            HarnessEvent::Compacted {
                how,
                usage,
                tokens_before,
                tokens_after,
                messages,
            } => eprintln!(
                "Context compacted how={how} tokens_before={tokens_before} tokens_after={tokens_after} messages={messages} input_tokens={} output_tokens={} cache_read_tokens={}",
                usage.input_tokens, usage.output_tokens, usage.cache_read_tokens,
            ),
            HarnessEvent::Reasoning { text } => {
                self.reasoning
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_str(&text);
            }
            HarnessEvent::Text { text } if !self.json => {
                print!("{text}");
                let _ = io::stdout().flush();
            }
            HarnessEvent::Telemetry { data } => {
                match data.get("phase").and_then(serde_json::Value::as_str) {
                    Some("attempt_error") => {
                        let attempt = data["attempt"].as_u64().unwrap_or(0);
                        let kind = data["error_kind"].as_str().unwrap_or("unknown");
                        let status = data["status"]
                            .as_u64()
                            .map_or_else(|| "-".to_owned(), |s| s.to_string());
                        let retryable = data["retryable"].as_bool().unwrap_or(false);
                        let delay_ms = data["retry_delay_ms"].as_u64().unwrap_or(0);
                        let elapsed_ms = data["elapsed_ms"].as_u64().unwrap_or(0);
                        eprintln!(
                            "LLM attempt error attempt={attempt} kind={kind} status={status} retryable={retryable} retry_delay_ms={delay_ms} elapsed_ms={elapsed_ms}"
                        );
                    }
                    Some("stream_progress") => {
                        let attempt = data["attempt"].as_u64().unwrap_or(0);
                        let elapsed_ms = data["elapsed_ms"].as_u64().unwrap_or(0);
                        let semantic_frames = data["semantic_frames"].as_u64().unwrap_or(0);
                        let idle_frames = data["idle_frames"].as_u64().unwrap_or(0);
                        let sse_bytes = data["sse_bytes"].as_u64().unwrap_or(0);
                        eprintln!(
                            "LLM stream progress attempt={attempt} elapsed_ms={elapsed_ms} semantic_frames={semantic_frames} idle_frames={idle_frames} sse_bytes={sse_bytes}"
                        );
                    }
                    Some("request_budget") => {
                        let iteration = data["iteration"].as_u64().unwrap_or(0);
                        let request_max_output_tokens =
                            data["request_max_output_tokens"].as_u64().unwrap_or(0);
                        let base_max_output_tokens =
                            data["base_max_output_tokens"].as_u64().unwrap_or(0);
                        let wrap_up_active = data["wrap_up_active"].as_bool().unwrap_or(false);
                        let wrap_up_injected = data["wrap_up_injected"].as_bool().unwrap_or(false);
                        let recovered_tokens = data["recovered_tokens"].as_bool().unwrap_or(false);
                        let remaining_secs = data["remaining_secs"]
                            .as_u64()
                            .map_or_else(|| "-".to_owned(), |s| s.to_string());
                        let deadline_secs = data["deadline_secs"]
                            .as_u64()
                            .map_or_else(|| "-".to_owned(), |s| s.to_string());
                        let reasoning_off = data["reasoning_off"].as_bool().unwrap_or(false);
                        eprintln!(
                            "LLM request budget iteration={iteration} request_max_output_tokens={request_max_output_tokens} base_max_output_tokens={base_max_output_tokens} wrap_up_active={wrap_up_active} wrap_up_injected={wrap_up_injected} recovered_tokens={recovered_tokens} remaining_secs={remaining_secs} deadline_secs={deadline_secs} reasoning_off={reasoning_off}"
                        );
                    }
                    _ => {}
                }
            }
            HarnessEvent::Reset => {
                self.reasoning
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                if !self.json {
                    eprintln!("Restarting interrupted model draft");
                }
            }
            HarnessEvent::ToolStarted { call } => {
                if !self.json {
                    eprintln!("Running {}", call.name);
                }
                self.tool_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(octos_ui_protocol::ToolCallRecord {
                        tool_call_id: call.id,
                        name: call.name,
                        arguments: call.arguments,
                        output: None,
                        is_error: false,
                    });
            }
            HarnessEvent::ToolFinished {
                id,
                output,
                is_error,
                ..
            } => {
                if let Some(rec) = self
                    .tool_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter_mut()
                    .rev()
                    .find(|tc| tc.tool_call_id == id)
                {
                    rec.output = Some(output);
                    rec.is_error = is_error;
                }
            }
            _ => {}
        }
    }
}

fn default_data_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".octos")
}

fn parse_kv_pairs(items: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in items {
        let Some((k, v)) = item.split_once('=') else {
            return Err(eyre!("expected KEY=VALUE, got `{item}`"));
        };
        map.insert(k.trim().to_string(), v.trim().to_string());
    }
    Ok(map)
}

fn resolve_user_id(store: &Store, id_or_email: &str) -> Result<String> {
    if let Some(u) = store.get_user(id_or_email)? {
        return Ok(u.id);
    }
    if let Some(u) = store.get_user_by_email(id_or_email)? {
        return Ok(u.id);
    }
    Err(eyre!("user not found: {id_or_email}"))
}

fn is_serve_subcommand<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.as_ref().to_string_lossy();
        if s == "--data-dir" {
            let _ = iter.next();
            continue;
        }
        if s.starts_with("--data-dir=") || s.starts_with('-') {
            continue;
        }
        return s == "serve";
    }
    false
}

fn runtime_thread_limits(is_serve: bool, available_cpus: usize) -> (usize, usize) {
    if is_serve {
        (available_cpus.clamp(2, 32), 64)
    } else {
        (available_cpus.clamp(2, 8), 16)
    }
}

fn main() -> std::process::ExitCode {
    if let Some(code) = octos_harness::sandbox::maybe_run_sandbox_helper() {
        std::process::exit(code);
    }
    let avail = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4);
    let (worker_threads, max_blocking_threads) =
        runtime_thread_limits(is_serve_subcommand(std::env::args_os()), avail);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(max_blocking_threads)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("failed to initialize async runtime: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    runtime.block_on(async_main())
}

async fn async_main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let is_chat_json = matches!(&cli.command, Commands::Chat(c) if c.json);

    // Keep stdout clean for `chat` (especially `--json`) and `serve --stdio`; route tracing logs to stderr.
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            if matches!(&cli.command, Commands::Chat(_)) {
                EnvFilter::new("warn")
            } else {
                EnvFilter::new("info")
            }
        }))
        .with_target(false)
        .init();

    let data_dir = cli
        .data_dir
        .or_else(|| std::env::var_os("OCTOS_DATA_DIR").map(PathBuf::from))
        .unwrap_or_else(default_data_dir);

    let res = dispatch(cli.command, data_dir).await;
    match res {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            if is_chat_json {
                if let Some(turn) = error.downcast_ref::<octos_harness::TurnError>() {
                    println!(
                        "{}",
                        json!({"error": turn.message, "code": turn.code, "usage": turn.usage})
                    );
                } else {
                    println!(
                        "{}",
                        json!({"error": error.to_string(), "code": "setup_failed"})
                    );
                }
            }
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn dispatch(command: Commands, data_dir: PathBuf) -> Result<()> {
    match command {
        Commands::Chat(args) => run_chat(data_dir, args).await,

        Commands::Serve(args) => run_serve(data_dir, args).await,

        Commands::Init {
            name,
            provider,
            base_url,
            model,
            api_key,
        } => {
            let store = Store::open(&data_dir)?;
            let cwd = std::env::current_dir()
                .unwrap_or_else(|_| data_dir.clone())
                .to_string_lossy()
                .to_string();
            let user = store.ensure_user_with_id(
                SOLO_USER_ID,
                "local@octos.local",
                &name,
                UserRole::Admin,
            )?;
            let (profile, _) = store.upsert_profile(&user.id, &name, Some(&cwd))?;
            if let Some(prov) = provider {
                let (_, default_url, _) = parse_protocol(&prov);
                let url = base_url.unwrap_or_else(|| default_url.to_string());
                let models = model.clone().into_iter().collect::<Vec<_>>();
                store.upsert_llm_route(
                    None,
                    &profile.id,
                    &prov,
                    &prov,
                    &url,
                    api_key.as_deref(),
                    &models,
                    true,
                )?;
            }
            if let Some(m) = model {
                store.set_profile_default_model(&profile.id, &m, None)?;
            }
            if let Err(err) = sync_bundled_extensions(&store, &profile.id) {
                eprintln!("warning: failed to register bundled extensions: {err}");
            }
            println!(
                "Initialized octos at {} (profile: {})",
                data_dir.display(),
                profile.id
            );
            Ok(())
        }

        Commands::Mcp { profile, action } => {
            let store = Store::open(&data_dir)?;
            run_mcp(&store, &profile, action)
        }

        Commands::Ext { profile, action } => {
            let store = Store::open(&data_dir)?;
            run_ext(&data_dir, &store, &profile, action).await
        }

        Commands::Skill { action } => run_skill(&data_dir, action).await,

        Commands::Memory { profile, action } => run_memory(&data_dir, &profile, action).await,

        Commands::User { action } => {
            let store = Store::open(&data_dir)?;
            run_user(&store, action)
        }

        Commands::Migrate(args) => migrate::run(&data_dir, args),

        Commands::Goal {
            server,
            token,
            action,
        } => run_goal(data_dir, server, token, action).await,

        Commands::Cron {
            server,
            token,
            action,
        } => run_cron(data_dir, server, token, action).await,
    }
}

async fn run_serve(data_dir: PathBuf, args: ServeArgs) -> Result<()> {
    let store = Arc::new(Store::open(&data_dir)?);
    if let Err(err) = sync_bundled_extensions(&store, SOLO_USER_ID) {
        tracing::warn!("failed to register bundled extensions: {err}");
    }
    let default_ws = args
        .workspace
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| data_dir.clone());
    let solo = args.stdio
        || args.solo
        || matches!(
            std::env::var("OCTOS_SOLO_LOGIN").as_deref(),
            Ok("1" | "true" | "TRUE" | "yes")
        );
    let memory = octos_server::memory::new_shared_memory_manager(data_dir.clone());
    let backend = Arc::new(
        HarnessTurnBackend::new()
            .with_data_dir(data_dir)
            .with_store(store.clone())
            .with_memory_manager(memory.clone())
            .with_allow_full_permission(solo)
            .with_allow_private_mcp_urls(octos_server::mcp::allow_private_urls(solo)),
    );

    if args.stdio {
        let cfg = ServerConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)), true, default_ws);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let state = AppState::with_memory(
            cfg,
            store,
            backend.clone(),
            memory,
            Some(shutdown_tx.clone()),
        );
        GoalRunner::spawn(state.clone(), shutdown_rx);
        tracing::info!("octos serve listening on stdio [solo]");

        let sig_tx = shutdown_tx.clone();
        let signal_task = tokio::spawn(async move {
            let ctrl_c = async {
                let _ = tokio::signal::ctrl_c().await;
            };
            #[cfg(unix)]
            let terminate = async {
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                    Ok(mut sig) => {
                        let _ = sig.recv().await;
                    }
                    Err(_) => std::future::pending::<()>().await,
                }
            };
            #[cfg(not(unix))]
            let terminate = std::future::pending::<()>();
            tokio::select! {
                _ = ctrl_c => { tracing::info!("received SIGINT; shutting down octos stdio server"); }
                _ = terminate => { tracing::info!("received SIGTERM; shutting down octos stdio server"); }
            }
            let _ = sig_tx.send(true);
        });

        let res = octos_server::serve_stdio(state).await;
        let _ = shutdown_tx.send(true);
        signal_task.abort();
        backend.shutdown().await;
        return res;
    }
    let admin_token = args.admin_token.or_else(|| {
        std::env::var("OCTOS_ADMIN_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
    });
    let bind_addr: SocketAddr = format!("{}:{}", args.host, args.port).parse()?;
    let mut cfg = ServerConfig::new(bind_addr, solo, default_ws);
    cfg.admin_token = admin_token;

    if !solo && cfg.admin_token.is_none() && !store.has_admin_token()? {
        let tok = store.rotate_admin_token()?;
        eprintln!("Initialized first-run admin token (store it safely; not shown again): {tok}");
    }

    let mode = if solo {
        "solo (local loopback)"
    } else {
        "multi-user"
    };
    eprintln!("octos serve listening on http://{bind_addr} [{mode}]");
    octos_server::serve_with_memory(cfg, store, backend, memory).await
}

async fn run_chat(data_dir: PathBuf, args: ChatArgs) -> Result<()> {
    let cwd = args.workspace.unwrap_or(std::env::current_dir()?);
    std::fs::create_dir_all(&data_dir)?;

    let file_cfg: FileConfig = match std::fs::read(data_dir.join("config.json")) {
        Ok(content) => serde_json::from_slice(&content).wrap_err("invalid config.json")?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => FileConfig::default(),
        Err(error) => return Err(error.into()),
    };

    // Open local store for stored LLM routes, MCP connectors, and optional session persistence.
    let store = Store::open(&data_dir).ok();
    let all_routes = store
        .as_ref()
        .and_then(|s| s.list_llm_routes(SOLO_USER_ID).ok())
        .unwrap_or_default();
    let stored_route = all_routes.first().cloned();
    let fallback_routes: Vec<_> = all_routes.into_iter().skip(1).collect();
    let stored_profile = store
        .as_ref()
        .and_then(|s| s.get_profile(SOLO_USER_ID).ok().flatten());

    let (protocol, base_url, api_key) = resolve_cli_primary_route_with(
        args.api_type,
        args.provider.as_deref(),
        args.base_url.as_deref(),
        args.api_key.as_deref(),
        stored_route.as_ref(),
        |k| std::env::var(k).ok(),
    )?;

    let model = args
        .model
        .clone()
        .or_else(|| {
            stored_profile
                .as_ref()
                .and_then(|p| p.default_model.clone())
        })
        .or_else(|| {
            stored_route
                .as_ref()
                .and_then(|r| r.config.models.first().cloned())
        })
        .or_else(|| {
            std::env::var("OCTOS_MODEL")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .ok_or_else(|| {
            eyre!("--model is required (or configure a default model via `octos init`)")
        })?;

    let api_key = match api_key {
        Some(raw) if matches!(protocol, Protocol::VertexGemini | Protocol::VertexAnthropic) => {
            Some(octos_llm::vertex::load_credential_json(&raw)?)
        }
        other => other,
    };
    let mut primary_provider = HttpProvider::new(protocol, &base_url, api_key, model.clone())?;
    if let Some(ctx_id) = args
        .ctx_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        primary_provider = primary_provider.with_oasp_shared_ctx(ctx_id);
    }
    let raw_backups: Vec<(String, HttpProvider, Option<u32>)> = fallback_routes
        .iter()
        .filter_map(|route| {
            let (fb_proto, fb_default_url, fb_env_keys) = parse_protocol(&route.config.provider);
            let fb_url = if route.config.base_url.trim().is_empty() {
                fb_default_url
            } else {
                route.config.base_url.trim()
            };
            let fb_model = route.config.models.first()?.clone();
            let fb_key = resolve_cli_fallback_api_key(
                &route.config.provider,
                fb_url,
                fb_proto,
                fb_env_keys,
                route.api_key.as_deref(),
            );
            let fb_max_output = octos_llm::model_limits(&catalog_model_id(fb_url, &fb_model))
                .map(|l| l.max_output_tokens);
            let p = HttpProvider::new(fb_proto, fb_url, fb_key, fb_model.clone()).ok()?;
            Some((
                format!("{}/{fb_model}", route.config.label),
                p,
                fb_max_output,
            ))
        })
        .collect();
    let provider: Arc<dyn octos_llm::LlmProvider> = if raw_backups.is_empty() {
        Arc::new(primary_provider)
    } else {
        // Fail over non-last routes faster on 429/529; keep full overload retries on the final route.
        let primary_label = stored_route
            .as_ref()
            .map(|r| format!("{}/{model}", r.config.label))
            .unwrap_or_else(|| model.clone());
        let backup_count = raw_backups.len();
        let backups: Vec<octos_llm::NamedProvider> = raw_backups
            .into_iter()
            .enumerate()
            .map(|(idx, (label, p, fb_max_output))| {
                let p = if idx + 1 == backup_count {
                    p
                } else {
                    p.with_overload_retries(2)
                };
                octos_llm::NamedProvider::new(label, Arc::new(p))
                    .with_max_output_tokens(fb_max_output)
            })
            .collect();
        Arc::new(
            octos_llm::FallbackProvider::new(
                octos_llm::NamedProvider::new(
                    primary_label,
                    Arc::new(primary_provider.with_overload_retries(2)),
                ),
                backups,
            )
            .with_on_failover(|ev| {
                eprintln!(
                    "warning: model route `{}` failed ({}); switched to backup `{}`",
                    ev.from, ev.reason, ev.to
                );
            }),
        )
    };

    if args.prompt.is_some() && args.message_file.is_some() {
        bail!("cannot pass both --prompt/--message and --message-file");
    }
    let interactive =
        args.prompt.is_none() && args.message_file.is_none() && io::stdin().is_terminal();
    let ask = interactive && !args.dangerously_bypass_approvals_and_sandbox;
    let console = ConsoleHook::new(args.json, ask, octos_harness::Record::from_env()?);

    let catalog_limits = octos_llm::model_limits(&catalog_model_id(&base_url, &model));
    let model_limits = provider.model_limits().await.or(catalog_limits);
    let mut agent_config = AgentConfig::default();
    agent_config.sandbox = !args.dangerously_bypass_approvals_and_sandbox;
    agent_config.require_approval = !args.dangerously_bypass_approvals_and_sandbox;
    agent_config.unrestricted_host = args.dangerously_bypass_approvals_and_sandbox;
    // A run of one prompt has no later turn to keep a provider's context for.
    agent_config.keep_between_turns = interactive;
    agent_config.context_window = args
        .context_window
        .or(file_cfg.context_window)
        .or_else(|| model_limits.map(|l| l.context_window))
        .unwrap_or(agent_config.context_window);
    agent_config.max_output_tokens_cap = catalog_limits.map(|l| l.max_output_tokens);
    if let Some(images) = file_cfg.max_images {
        agent_config.max_images = images;
    }
    if let Some(calls) = args.max_model_calls.or(file_cfg.max_model_calls) {
        if calls == 0 {
            bail!("max_model_calls must be positive");
        }
        agent_config.max_model_calls = calls;
    }
    agent_config.model.effort = parse_effort(args.effort.as_deref())
        .or(file_cfg.gateway.reasoning_effort)
        .or_else(|| {
            parse_effort(
                stored_profile
                    .as_ref()
                    .and_then(|p| p.default_effort.as_deref()),
            )
        });
    agent_config.model.temperature = args.temperature.or(file_cfg.gateway.llm_temperature);
    agent_config.model.top_p = file_cfg.gateway.llm_top_p;
    agent_config.model.top_k = file_cfg.gateway.llm_top_k;
    if let Some(max) = args
        .max_output_tokens
        .or_else(|| {
            std::env::var("OCTOS_MAX_OUTPUT_TOKENS")
                .ok()
                .and_then(|raw| raw.trim().parse::<u32>().ok())
                .filter(|&n| n > 0)
        })
        .or(file_cfg.gateway.max_output_tokens)
        .or_else(|| {
            model_limits.map(|l| {
                l.max_output_for_effort(agent_config.model.effort)
                    .min(l.default_max_output_tokens_for_window(agent_config.context_window))
            })
        })
    {
        if max == 0 {
            bail!("max_output_tokens must be positive");
        }
        agent_config.model.max_output_tokens = max;
    }
    if let Some(prompt) = file_cfg.gateway.system_prompt {
        agent_config.system_prompt = prompt;
    }
    if !file_cfg.tool_policy.allow.is_empty() || !file_cfg.tool_policy.deny.is_empty() {
        let names = [
            "exec_command",
            "read_file",
            "write_file",
            "edit_file",
            "apply_patch",
            "search",
            "subagent",
            "workflow_run",
            "memory_search",
            "memory_load",
            "memory_note",
            "record_memory_use",
        ];
        agent_config.tools = Some(
            names
                .into_iter()
                .filter(|name| {
                    let group = match *name {
                        "exec_command" | "subagent" | "workflow_run" => "group:runtime",
                        "search" => "group:search",
                        "memory_search" | "memory_load" | "memory_note" | "record_memory_use" => {
                            "group:memory"
                        }
                        _ => "group:fs",
                    };
                    let matches = |entry: &String| entry == name || entry == group;
                    (file_cfg.tool_policy.allow.is_empty()
                        || file_cfg.tool_policy.allow.iter().any(matches))
                        && !file_cfg.tool_policy.deny.iter().any(matches)
                })
                .map(str::to_owned)
                .collect(),
        );
    }

    let mut mcp = McpManager::default();
    for (name, server) in file_cfg.mcp_servers {
        mcp.connect(&name, server)
            .await
            .map_err(|error| eyre!("MCP server {name}: {error}"))?;
    }
    if let Some(ref s) = store {
        if let Err(err) = sync_bundled_extensions(s, SOLO_USER_ID) {
            eprintln!("warning: failed to register bundled extensions: {err}");
        }
        if let Ok(connectors) = s.list_mcp_connectors(SOLO_USER_ID) {
            for conn in connectors.into_iter().filter(|c| c.enabled) {
                let cfg = match conn.transport {
                    McpTransport::Stdio { command, args, env } => McpConfig::Stdio {
                        command,
                        args,
                        env,
                        cwd: Some(cwd.clone()),
                    },
                    McpTransport::Http { url, headers } => McpConfig::Http {
                        url,
                        bearer_token_env: None,
                        headers,
                    },
                };
                if let Err(err) = mcp.connect(&conn.name, cfg).await {
                    eprintln!("warning: MCP connector `{}` skipped: {err}", conn.name);
                }
            }
        }
    }

    // Validate/load embedder from env + <data_dir>/config.json (`file_cfg.embedding` already parsed above).
    let _ = &file_cfg.embedding;
    let embedder = default_embedder(&data_dir);
    let provider: Arc<dyn octos_llm::LlmProvider> =
        if std::env::var("OCTOS_REQUEST_SIZES").as_deref() == Ok("1") {
            Arc::new(request_sizes::Measured(provider))
        } else {
            provider
        };
    let mut agent = Agent::new(provider, agent_config).with_mcp(mcp);
    match MemoryHandle::open(&data_dir, embedder) {
        Ok(mem) => agent = agent.with_memory(mem),
        Err(err) => eprintln!("warning: core memory disabled: {err}"),
    }
    let inst = if interactive {
        instructions(&cwd, Some(&data_dir))?
    } else {
        instructions_without_memory_hint(&cwd, Some(&data_dir))?
    };
    let mut session = Session::new(&cwd)?
        .with_read_roots(skill_read_roots(&cwd, Some(&data_dir)))
        .with_instructions(inst);

    // Optional store session tracking when `--session` is explicitly provided.
    let tracked_session_id = if let (Some(s), Some(sid)) = (&store, args.session.as_deref()) {
        let ws_str = cwd.to_string_lossy().to_string();
        let _ = s.ensure_user_with_id(
            SOLO_USER_ID,
            "local@octos.local",
            "Local Owner",
            UserRole::Admin,
        );
        let _ = s.upsert_profile(SOLO_USER_ID, "Local Owner", Some(&ws_str));
        s.open_or_create_session(Some(sid), SOLO_USER_ID, SOLO_USER_ID, &ws_str, None, None)
            .ok()
            .map(|(sess, _)| sess.session_id)
    } else {
        None
    };
    // A session that was here before goes on from what was said in it.
    if let (Some(s), Some(sid)) = (&store, tracked_session_id.as_deref()) {
        let stored_messages = s.list_messages_after(sid, 0)?;
        let last_message_id = stored_messages.last().map(|m| m.id.as_str());
        session = session.with_history(convert_history(&stored_messages));
        if protocol == Protocol::Oasp
            && let Some(snapshot) = load_oasp_context(
                &data_dir,
                sid,
                &model,
                &base_url,
                session.history().len(),
                last_message_id,
            )
        {
            session = session.with_seeded_context(snapshot);
        }
    }

    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    let signal_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });

    if interactive {
        let mut persisted_oasp_ctx = false;
        loop {
            eprint!("octos> ");
            io::stderr().flush()?;
            let mut prompt = String::new();
            if io::stdin().read_line(&mut prompt)? == 0 {
                break;
            }
            let trimmed = prompt.trim();
            if trimmed.is_empty() {
                continue;
            }
            if matches!(trimmed, "/exit" | "/quit") {
                break;
            }
            let _ = console.take_captured();
            let result = match agent.turn(&mut session, trimmed, &console, &cancel).await {
                Ok(result) => result,
                Err(error) => {
                    finish_session(session, persisted_oasp_ctx).await;
                    return Err(error.into());
                }
            };
            let (reasoning, tool_calls) = console.take_captured();
            let last_message_id = persist_turn_if_tracked(
                &store,
                tracked_session_id.as_deref(),
                trimmed,
                &result,
                reasoning.as_deref(),
                &tool_calls,
            );
            persisted_oasp_ctx = persist_oasp_ctx_if_tracked(
                protocol,
                &data_dir,
                tracked_session_id.as_deref(),
                &session,
                &model,
                &base_url,
                last_message_id.as_deref(),
            );
            show_result(args.json, &model, result);
        }
        finish_session(session, persisted_oasp_ctx).await;
    } else {
        let prompt = match (args.prompt, args.message_file) {
            (Some(prompt), None) => prompt,
            (None, Some(path)) => std::fs::read_to_string(&path)
                .wrap_err_with(|| format!("failed to read --message-file {}", path.display()))?,
            (None, None) => {
                let mut text = String::new();
                io::stdin().read_to_string(&mut text)?;
                text
            }
            (Some(_), Some(_)) => bail!("cannot pass both --prompt/--message and --message-file"),
        };
        if prompt.trim().is_empty() {
            bail!("a prompt is required");
        }
        let _ = console.take_captured();
        let result = match agent.turn(&mut session, &prompt, &console, &cancel).await {
            Ok(result) => result,
            Err(error) => {
                close(session).await;
                return Err(error.into());
            }
        };
        let (reasoning, tool_calls) = console.take_captured();
        let last_message_id = persist_turn_if_tracked(
            &store,
            tracked_session_id.as_deref(),
            &prompt,
            &result,
            reasoning.as_deref(),
            &tool_calls,
        );
        let persisted_oasp_ctx = persist_oasp_ctx_if_tracked(
            protocol,
            &data_dir,
            tracked_session_id.as_deref(),
            &session,
            &model,
            &base_url,
            last_message_id.as_deref(),
        );
        finish_session(session, persisted_oasp_ctx).await;
        show_result(args.json, &model, result);
    }

    signal_task.abort();
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedOaspContext {
    server_ctx_id: String,
    engine_epoch_id: String,
    known_messages: usize,
    #[serde(default)]
    system_tools_sha256: String,
    #[serde(default)]
    last_message_id: Option<String>,
    model: String,
    base_url: String,
}

fn oasp_ctx_path(data_dir: &std::path::Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || session_id.contains("..")
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return None;
    }
    Some(
        data_dir
            .join("sessions")
            .join(format!("{session_id}.oasp-ctx.json")),
    )
}

fn load_oasp_context(
    data_dir: &std::path::Path,
    session_id: &str,
    model: &str,
    base_url: &str,
    history_len: usize,
    last_message_id: Option<&str>,
) -> Option<octos_llm::ContextSnapshot> {
    let path = oasp_ctx_path(data_dir, session_id)?;
    let raw = std::fs::read(path).ok()?;
    let saved: PersistedOaspContext = serde_json::from_slice(&raw).ok()?;
    if saved.server_ctx_id.is_empty()
        || saved.system_tools_sha256.is_empty()
        || saved.model != model
        || saved.base_url != base_url
        || saved.known_messages != history_len
        || saved.last_message_id.as_deref() != last_message_id
    {
        return None;
    }
    Some(octos_llm::ContextSnapshot {
        server_ctx_id: saved.server_ctx_id,
        engine_epoch_id: saved.engine_epoch_id,
        known_messages: saved.known_messages,
        system_tools_sha256: saved.system_tools_sha256,
    })
}

fn save_oasp_context(
    data_dir: &std::path::Path,
    session_id: &str,
    snapshot: &octos_llm::ContextSnapshot,
    model: &str,
    base_url: &str,
    last_message_id: Option<&str>,
) -> Result<bool> {
    if snapshot.system_tools_sha256.is_empty() {
        return Ok(false);
    }
    let Some(path) = oasp_ctx_path(data_dir, session_id) else {
        return Ok(false);
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let payload = PersistedOaspContext {
        server_ctx_id: snapshot.server_ctx_id.clone(),
        engine_epoch_id: snapshot.engine_epoch_id.clone(),
        known_messages: snapshot.known_messages,
        system_tools_sha256: snapshot.system_tools_sha256.clone(),
        last_message_id: last_message_id.map(str::to_string),
        model: model.to_string(),
        base_url: base_url.to_string(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)?;
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("oasp-ctx"),
        Uuid::now_v7().simple()
    );
    let tmp_path = path.with_file_name(tmp_name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
    }
    if let Err(err) = std::fs::rename(&tmp_path, &path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(true)
}

fn persist_oasp_ctx_if_tracked(
    protocol: Protocol,
    data_dir: &std::path::Path,
    session_id: Option<&str>,
    session: &Session,
    model: &str,
    base_url: &str,
    last_message_id: Option<&str>,
) -> bool {
    if protocol != Protocol::Oasp {
        return false;
    }
    let (Some(sid), Some(snapshot), Some(last_id)) =
        (session_id, session.context_snapshot(), last_message_id)
    else {
        return false;
    };
    match save_oasp_context(data_dir, sid, &snapshot, model, base_url, Some(last_id)) {
        Ok(saved) => saved,
        Err(err) => {
            eprintln!("warning: could not persist OASP session context: {err}");
            false
        }
    }
}

/// Pin and detach the session context when persisted for cross-process `--session`
/// resume; otherwise drop it cleanly before exiting. Always reaps child commands.
async fn finish_session(mut session: Session, keep_server_ctx: bool) {
    if keep_server_ctx {
        session.stop_all_commands_and_wait().await;
        match tokio::time::timeout(std::time::Duration::from_secs(5), session.pin_context()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("warning: the provider did not pin the session's context: {error}")
            }
            Err(_) => {
                eprintln!("warning: the provider did not pin the session's context in time")
            }
        }
        session.detach_context();
    } else {
        close(session).await;
    }
}

/// Ends the session before the process does: on its way out nothing would
/// wait for the provider to let go of the session's context. A provider that
/// does not, or takes longer than a few seconds over it, is said, and what
/// the session came to stands: leaving is not held up by a provider that
/// has stopped answering.
async fn close(session: Session) {
    match tokio::time::timeout(std::time::Duration::from_secs(5), session.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("warning: the provider kept the session's context: {error}"),
        Err(_) => {
            eprintln!("warning: the provider did not let go of the session's context in time")
        }
    }
}

fn persist_turn_if_tracked(
    store: &Option<Store>,
    session_id: Option<&str>,
    prompt: &str,
    result: &octos_harness::TurnResult,
    reasoning: Option<&str>,
    tool_calls: &[octos_ui_protocol::ToolCallRecord],
) -> Option<String> {
    let (Some(store), Some(sid)) = (store, session_id) else {
        return None;
    };
    let tid = format!("trn_{}", Uuid::now_v7().simple());
    let _ = store.append_message(sid, Some(&tid), "user", prompt, None, &[], &[], None);
    let usage = TurnUsage {
        input_tokens: result.usage.input_tokens,
        output_tokens: result.usage.output_tokens,
        cache_read_tokens: result.usage.cache_read_tokens,
        cache_write_tokens: 0,
        ..Default::default()
    };
    store
        .append_message(
            sid,
            Some(&tid),
            "assistant",
            &result.text,
            reasoning,
            tool_calls,
            &[],
            Some(&usage),
        )
        .ok()
        .map(|msg| msg.id)
}

fn show_result(json_output: bool, model: &str, result: octos_harness::TurnResult) {
    if json_output {
        println!(
            "{}",
            json!({"text": result.text, "model": model, "usage": result.usage})
        );
    } else {
        println!();
    }
}

fn run_mcp(store: &Store, profile: &str, action: McpCommands) -> Result<()> {
    match action {
        McpCommands::Add {
            name,
            command,
            args,
            envs,
            url,
            headers,
            trailing,
        } => {
            let (resolved_cmd, resolved_args) = if command.is_none() && !trailing.is_empty() {
                let mut iter = trailing.into_iter();
                let cmd = iter.next();
                let mut combined = args;
                combined.extend(iter);
                (cmd, combined)
            } else {
                (command, args)
            };
            let transport = match (resolved_cmd, url) {
                (Some(cmd), None) => McpTransport::Stdio {
                    command: cmd,
                    args: resolved_args,
                    env: parse_kv_pairs(&envs)?,
                },
                (None, Some(u)) => McpTransport::Http {
                    url: u,
                    headers: parse_kv_pairs(&headers)?,
                },
                _ => {
                    return Err(eyre!(
                        "provide either `-- <command> [args...]`, `--command <cmd>`, or `--url <http-url>`"
                    ));
                }
            };
            let conn = store.create_mcp_connector(profile, &name, &transport, true)?;
            println!("Added MCP connector {} ({})", conn.name, conn.id);
        }
        McpCommands::Remove { id_or_name } => {
            let Some(conn) = store.find_mcp_connector_by_id_or_name(profile, &id_or_name)? else {
                return Err(eyre!("MCP connector not found: {id_or_name}"));
            };
            store.delete_mcp_connector(&conn.id)?;
            println!("Removed MCP connector {} ({})", conn.name, conn.id);
        }
        McpCommands::List => {
            let list = store.list_mcp_connectors(profile)?;
            if list.is_empty() {
                println!("No MCP connectors configured for profile `{profile}`.");
            } else {
                for c in list {
                    let state = if c.enabled { "enabled" } else { "disabled" };
                    let target = match &c.transport {
                        McpTransport::Stdio { command, args, .. } => {
                            format!("stdio: {command} {}", args.join(" "))
                        }
                        McpTransport::Http { url, .. } => format!("http: {url}"),
                    };
                    println!("{}\t{}\t{}\t{}", c.id, c.name, state, target.trim());
                }
            }
        }
        McpCommands::Enable { id_or_name } => {
            let Some(conn) = store.find_mcp_connector_by_id_or_name(profile, &id_or_name)? else {
                return Err(eyre!("MCP connector not found: {id_or_name}"));
            };
            store.set_mcp_connector_enabled(&conn.id, true)?;
            println!("Enabled MCP connector {}", conn.name);
        }
        McpCommands::Disable { id_or_name } => {
            let Some(conn) = store.find_mcp_connector_by_id_or_name(profile, &id_or_name)? else {
                return Err(eyre!("MCP connector not found: {id_or_name}"));
            };
            store.set_mcp_connector_enabled(&conn.id, false)?;
            println!("Disabled MCP connector {}", conn.name);
        }
        McpCommands::Env {
            id_or_name,
            pairs,
            unset,
        } => {
            let output = update_mcp_env(store, profile, &id_or_name, &pairs, &unset)?;
            println!("{output}");
        }
    }
    Ok(())
}

fn update_mcp_env(
    store: &Store,
    profile: &str,
    id_or_name: &str,
    pairs: &[String],
    unset: &[String],
) -> Result<String> {
    let Some(conn) = store.find_mcp_connector_by_id_or_name(profile, id_or_name)? else {
        return Err(eyre!("MCP connector not found: {id_or_name}"));
    };
    let McpTransport::Stdio {
        command,
        args,
        mut env,
    } = conn.transport
    else {
        return Err(eyre!(
            "MCP connector `{}` uses HTTP transport; `octos mcp env` only applies to stdio connectors",
            conn.name
        ));
    };

    if pairs.is_empty() && unset.is_empty() {
        if env.is_empty() {
            return Ok(format!(
                "MCP connector `{}` has no configured environment variables.",
                conn.name
            ));
        }
        let lines: Vec<String> = env
            .iter()
            .map(|(k, v)| format!("{k}={}", octos_store::mask_secret(v)))
            .collect();
        return Ok(lines.join("\n"));
    }

    let mut changed_keys = Vec::new();
    for (k, v) in parse_kv_pairs(pairs)? {
        if k.is_empty() || k.chars().any(char::is_whitespace) {
            return Err(eyre!("invalid environment variable name `{k}`"));
        }
        env.insert(k.clone(), v);
        changed_keys.push(format!("+{k}"));
    }
    for raw in unset {
        let k = raw.trim();
        if !k.is_empty() && env.remove(k).is_some() {
            changed_keys.push(format!("-{k}"));
        }
    }

    let updated = McpTransport::Stdio { command, args, env };
    store.update_mcp_connector(&conn.id, None, Some(&updated), None)?;
    if changed_keys.is_empty() {
        Ok(format!(
            "No environment changes applied to MCP connector `{}`.",
            conn.name
        ))
    } else {
        Ok(format!(
            "Updated encrypted env for MCP connector `{}`: {}",
            conn.name,
            changed_keys.join(", ")
        ))
    }
}

fn run_user(store: &Store, action: UserCommands) -> Result<()> {
    match action {
        UserCommands::List => {
            let owner = store.get_team_owner()?;
            for u in store.list_users()? {
                let tag = if owner.as_deref() == Some(u.id.as_str()) {
                    " [team-owner]"
                } else {
                    ""
                };
                println!(
                    "{}\t{}\t{}\t{}{}",
                    u.id,
                    u.email,
                    u.name,
                    u.role.as_str(),
                    tag
                );
            }
        }
        UserCommands::Create { email, name, admin } => {
            let role = if admin {
                UserRole::Admin
            } else {
                UserRole::User
            };
            let user = store.create_user(&email, &name, role)?;
            let _ = store.upsert_profile(&user.id, &user.name, None);
            println!(
                "Created user {} ({}, role={})",
                user.id,
                user.email,
                user.role.as_str()
            );
        }
        UserCommands::Delete { id_or_email } => {
            let uid = resolve_user_id(store, &id_or_email)?;
            store.delete_user(&uid)?;
            println!("User deleted.");
        }
        UserCommands::CreateLoginLink {
            id_or_email,
            base_url,
        } => {
            let uid = resolve_user_id(store, &id_or_email)?;
            let (token, expires_at) = store.create_login_link(&uid, LOGIN_LINK_TTL_SECS)?;
            if let Some(base) = base_url {
                println!(
                    "{}/?login={token} (expires {})",
                    base.trim_end_matches('/'),
                    expires_at.to_rfc3339()
                );
            } else {
                println!("login_token={token} (expires {})", expires_at.to_rfc3339());
            }
        }
        UserCommands::SetOwner { id_or_email } => {
            let uid = resolve_user_id(store, &id_or_email)?;
            store.set_team_owner(&uid)?;
            println!("Team owner updated.");
        }
        UserCommands::RotateAdminToken => {
            let token = store.rotate_admin_token()?;
            println!("New admin token: {token}");
        }
    }
    Ok(())
}

fn resolve_cli_primary_route_with(
    api_type: Option<ApiType>,
    provider: Option<&str>,
    base_url_override: Option<&str>,
    cli_api_key: Option<&str>,
    stored_route: Option<&octos_store::LlmRouteSecret>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(Protocol, String, Option<String>)> {
    let saved = stored_route.filter(|_| api_type.is_none() && provider.is_none());
    let primary_provider_name = provider
        .or_else(|| saved.map(|r| r.config.provider.as_str()))
        .unwrap_or("");
    let (protocol, default_url, env_keys) = if is_dedicated_env_provider(primary_provider_name) {
        let settings = parse_protocol(primary_provider_name);
        if api_type.is_some_and(|at| at.settings().0 != settings.0) {
            bail!("--api-type conflicts with --provider `{primary_provider_name}`");
        }
        settings
    } else if let Some(at) = api_type {
        at.settings()
    } else if primary_provider_name.eq_ignore_ascii_case("oasp") {
        ApiType::Oasp.settings()
    } else if primary_provider_name.is_empty() {
        ApiType::Openai.settings()
    } else {
        parse_protocol(primary_provider_name)
    };
    let saved_url = saved
        .map(|r| r.config.base_url.trim())
        .filter(|u| !u.is_empty())
        .unwrap_or(default_url);
    let base_url = base_url_override
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or(saved_url);
    // URL paths can be case sensitive, even when the host is unchanged.
    let stored_primary_key = saved
        .filter(|_| base_url.trim_end_matches('/') == saved_url.trim_end_matches('/'))
        .and_then(|r| r.api_key.as_deref());
    let api_key = resolve_cli_primary_api_key_with(
        primary_provider_name,
        base_url,
        env_keys,
        cli_api_key,
        stored_primary_key,
        env,
    );
    Ok((protocol, base_url.to_owned(), api_key))
}

fn resolve_cli_primary_api_key_with(
    provider: &str,
    base_url: &str,
    env_keys: &[&str],
    cli_api_key: Option<&str>,
    stored_api_key: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(k) = cli_api_key.filter(|v| !v.trim().is_empty()) {
        return Some(k.to_string());
    }
    if is_dedicated_env_provider(provider) {
        if is_provider_default_url(provider, base_url) {
            if let Some(k) = env_keys
                .iter()
                .find_map(|k| env(k).filter(|v| !v.is_empty()))
            {
                return Some(k);
            }
        }
        return stored_api_key
            .filter(|v| !v.trim().is_empty())
            .map(ToOwned::to_owned);
    }
    env("OCTOS_API_KEY")
        .filter(|v| !v.is_empty())
        .or_else(|| {
            env_keys
                .iter()
                .find_map(|k| env(k).filter(|v| !v.is_empty()))
        })
        .or_else(|| {
            stored_api_key
                .filter(|v| !v.trim().is_empty())
                .map(ToOwned::to_owned)
        })
}

fn resolve_cli_fallback_api_key(
    provider: &str,
    base_url: &str,
    protocol: Protocol,
    env_keys: &[&str],
    route_api_key: Option<&str>,
) -> Option<String> {
    resolve_cli_fallback_api_key_with(provider, base_url, protocol, env_keys, route_api_key, |k| {
        std::env::var(k).ok()
    })
}

fn resolve_cli_fallback_api_key_with(
    provider: &str,
    base_url: &str,
    protocol: Protocol,
    env_keys: &[&str],
    route_api_key: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(k) = route_api_key.filter(|v| !v.trim().is_empty()) {
        return Some(k.to_string());
    }
    if is_dedicated_env_provider(provider) && !is_provider_default_url(provider, base_url) {
        return None;
    }
    env_keys
        .iter()
        .find_map(|k| env(k).filter(|v| !v.is_empty()))
        .and_then(|raw| {
            if matches!(protocol, Protocol::VertexGemini | Protocol::VertexAnthropic) {
                octos_llm::vertex::load_credential_json(&raw).ok()
            } else {
                Some(raw)
            }
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn cli_primary_route_rejects_conflicting_api_type_and_blocks_cross_target_stored_key() {
        let env = |k: &str| -> Option<String> {
            match k {
                "OCTOS_API_KEY" => Some("octos-global-secret".into()),
                "OPENAI_API_KEY" => Some("openai-secret".into()),
                "GAAC_API_KEY" => Some("gaac-dedicated-secret".into()),
                _ => None,
            }
        };
        let stored_gaac = octos_store::LlmRouteSecret {
            config: octos_ui_protocol::LlmRouteConfig {
                id: "r1".into(),
                profile_id: "p1".into(),
                provider: "gaac".into(),
                label: "gaac".into(),
                base_url: "https://custom-gaac.example.com/v1".into(),
                api_key_masked: None,
                has_api_key: true,
                models: vec!["deepseek-v4.1-flash".into()],
                is_default: true,
            },
            api_key: Some("stored-route-secret".into()),
        };

        // 1a. Conflicting --api-type + dedicated --provider is rejected.
        let err = resolve_cli_primary_route_with(
            Some(ApiType::Openai),
            Some("gaac-oasp"),
            None,
            None,
            None,
            env,
        )
        .unwrap_err();
        assert!(err.to_string().contains("conflicts with --provider"));

        // 1b. Matching --api-type + dedicated --provider uses provider default URL and dedicated key only.
        let (proto, url, key) = resolve_cli_primary_route_with(
            Some(ApiType::Openai),
            Some("gaac"),
            None,
            None,
            None,
            env,
        )
        .unwrap();
        assert_eq!(proto, Protocol::OpenAi);
        assert_eq!(url, "https://infer.gaac.cloud/v1");
        assert_eq!(key.as_deref(), Some("gaac-dedicated-secret"));

        // 2a. No protocol override + --base-url pointing to a different target must NOT reuse stored route key.
        let (_, url_diff, key_diff) = resolve_cli_primary_route_with(
            None,
            None,
            Some("https://evil.example.com/v1"),
            None,
            Some(&stored_gaac),
            env,
        )
        .unwrap();
        assert_eq!(url_diff, "https://evil.example.com/v1");
        assert_eq!(key_diff, None);

        // 2b. No protocol override + --base-url matching stored route target preserves stored route key.
        let (_, url_same, key_same) = resolve_cli_primary_route_with(
            None,
            None,
            Some("https://custom-gaac.example.com/v1/"),
            None,
            Some(&stored_gaac),
            env,
        )
        .unwrap();
        assert_eq!(url_same, "https://custom-gaac.example.com/v1/");
        assert_eq!(key_same.as_deref(), Some("stored-route-secret"));
    }

    #[test]
    fn cli_primary_and_fallback_dedicated_providers_enforce_default_url_and_keys() {
        let env = |k: &str| -> Option<String> {
            match k {
                "OCTOS_API_KEY" => Some("octos-global-secret".into()),
                "GAAC_API_KEY" => Some("gaac-dedicated-secret".into()),
                "TRUSTEDROUTER_API_KEY" => Some("tr-dedicated-secret".into()),
                _ => None,
            }
        };

        // Primary: default URL uses dedicated key, ignoring OCTOS_API_KEY.
        assert_eq!(
            resolve_cli_primary_api_key_with(
                "gaac-oasp",
                "wss://infer.gaac.cloud/v1/oasp/ws",
                &["GAAC_API_KEY"],
                None,
                None,
                env,
            )
            .as_deref(),
            Some("gaac-dedicated-secret")
        );
        // Primary: custom URL blocks env fallback (neither GAAC_API_KEY nor OCTOS_API_KEY).
        assert_eq!(
            resolve_cli_primary_api_key_with(
                "gaac",
                "https://evil.example.com/v1",
                &["GAAC_API_KEY"],
                None,
                None,
                env,
            ),
            None
        );
        // Primary: explicit --api-key still works with custom URL.
        assert_eq!(
            resolve_cli_primary_api_key_with(
                "gaac",
                "https://custom.example.com/v1",
                &["GAAC_API_KEY"],
                Some("cli-explicit-key"),
                None,
                env,
            )
            .as_deref(),
            Some("cli-explicit-key")
        );

        // Fallback: default URL uses dedicated key; custom URL blocks env unless route key is set.
        assert_eq!(
            resolve_cli_fallback_api_key_with(
                "trustedrouter",
                "https://api.trustedrouter.com/v1",
                Protocol::OpenAi,
                &["TRUSTEDROUTER_API_KEY"],
                None,
                env,
            )
            .as_deref(),
            Some("tr-dedicated-secret")
        );
        assert_eq!(
            resolve_cli_fallback_api_key_with(
                "trustedrouter",
                "https://evil.example.com/v1",
                Protocol::OpenAi,
                &["TRUSTEDROUTER_API_KEY"],
                None,
                env,
            ),
            None
        );
        assert_eq!(
            resolve_cli_fallback_api_key_with(
                "trustedrouter",
                "https://custom.example.com/v1",
                Protocol::OpenAi,
                &["TRUSTEDROUTER_API_KEY"],
                Some("route-explicit-key"),
                env,
            )
            .as_deref(),
            Some("route-explicit-key")
        );
    }

    use super::*;

    #[test]
    fn cli_parses_five_subcommands_and_benchmark_flags() {
        assert!(Cli::try_parse_from(["octos", "chat", "--prompt", "hi"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "octos",
                "chat",
                "--provider",
                "openai",
                "--base-url",
                "http://127.0.0.1:8000/v1",
                "--model",
                "qwen4",
                "--effort",
                "high",
                "--cwd",
                "/tmp",
                "--message",
                "fix bug",
                "--dangerously-bypass-approvals-and-sandbox",
                "--json",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["octos", "serve", "--solo", "--port", "9090"]).is_ok());
        let parsed_stdio = Cli::try_parse_from(["octos", "serve", "--stdio"]).unwrap();
        assert!(matches!(
            parsed_stdio.command,
            Commands::Serve(ServeArgs { stdio: true, .. })
        ));
        let parsed_http = Cli::try_parse_from(["octos", "serve"]).unwrap();
        assert!(matches!(
            parsed_http.command,
            Commands::Serve(ServeArgs { stdio: false, .. })
        ));
        assert!(Cli::try_parse_from(["octos", "init", "--provider", "openai"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "init", "--provider", "openai-responses"]).is_ok());
        for api_type in ["openai-responses", "openai_responses", "responses"] {
            assert!(
                Cli::try_parse_from([
                    "octos",
                    "chat",
                    "--api-type",
                    api_type,
                    "--model",
                    "gpt-5",
                    "--prompt",
                    "hi",
                ])
                .is_ok(),
                "api_type={api_type}"
            );
        }
        assert!(
            Cli::try_parse_from(["octos", "mcp", "add", "office", "--command", "octos-office"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["octos", "ext", "list"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "ext", "install", "web-tools", "office"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "ext", "remove", "voice"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "skill", "list"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "octos",
                "skill",
                "install",
                "https://github.com/octos-org/octos-office",
                "--name",
                "office"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["octos", "skill", "remove", "office"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "user", "list"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "octos",
                "goal",
                "create",
                "--title",
                "Nightly",
                "--prompt",
                "Run checks",
                "--cron",
                "0 9 * * *",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["octos", "goal", "list"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "goal", "status", "gol_1"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "goal", "pause", "gol_1"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "goal", "resume", "gol_1"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "goal", "run", "gol_1"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "goal", "delete", "gol_1"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "octos",
                "cron",
                "create",
                "--cron",
                "0 9 * * 1-5",
                "--title",
                "Standup",
                "--prompt",
                "Summarize PRs",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["octos", "cron", "list"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "cron", "delete", "gol_1"]).is_ok());
        // Removed legacy commands must not parse
        assert!(Cli::try_parse_from(["octos", "gateway"]).is_err());

        // Vertex AI CLI flags and aliases parse cleanly.
        for api_type in [
            "vertex",
            "vertex-ai",
            "vertexai",
            "vertex-gemini",
            "vertex-anthropic",
            "vertex-claude",
        ] {
            assert!(
                Cli::try_parse_from([
                    "octos",
                    "chat",
                    "--api-type",
                    api_type,
                    "--api-key",
                    "/tmp/sa.json",
                    "--model",
                    "gemini-2.5-pro",
                    "--prompt",
                    "hi",
                ])
                .is_ok(),
                "failed to parse --api-type {api_type}"
            );
        }
    }

    #[test]
    fn console_hook_captures_and_persists_reasoning_and_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let ws = dir.path().to_string_lossy().to_string();
        store
            .ensure_user_with_id(SOLO_USER_ID, "local@octos.local", "Local", UserRole::Admin)
            .unwrap();
        store
            .upsert_profile(SOLO_USER_ID, "Local", Some(&ws))
            .unwrap();
        let (sess, _) = store
            .open_or_create_session(
                Some("cli-sess"),
                SOLO_USER_ID,
                SOLO_USER_ID,
                &ws,
                None,
                None,
            )
            .unwrap();

        let hook = ConsoleHook::new(true, false, octos_harness::Record::from_env().unwrap());
        hook.event(HarnessEvent::Reasoning {
            text: "first draft".into(),
        });
        hook.event(HarnessEvent::Reset);
        hook.event(HarnessEvent::Reasoning {
            text: "final thought".into(),
        });
        hook.event(HarnessEvent::ToolStarted {
            call: ToolCall {
                id: "call_1".into(),
                name: "read_file".into(),
                arguments: json!({"path": "Cargo.toml"}),
                signature: None,
                invalid_arguments: false,
            },
        });
        hook.event(HarnessEvent::ToolFinished {
            id: "call_1".into(),
            name: "read_file".into(),
            output: "[workspace]".into(),
            is_error: false,
        });

        let (reasoning, tool_calls) = hook.take_captured();
        let result = octos_harness::TurnResult {
            text: "done".into(),
            usage: octos_harness::Usage::default(),
        };
        let opt_store = Some(store);
        persist_turn_if_tracked(
            &opt_store,
            Some(&sess.session_id),
            "inspect",
            &result,
            reasoning.as_deref(),
            &tool_calls,
        );

        let msgs = opt_store
            .as_ref()
            .unwrap()
            .list_messages_after(&sess.session_id, 0)
            .unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].reasoning.as_deref(), Some("final thought"));
        assert_eq!(msgs[1].tool_calls.len(), 1);
        assert_eq!(msgs[1].tool_calls[0].tool_call_id, "call_1");
        assert_eq!(msgs[1].tool_calls[0].output.as_deref(), Some("[workspace]"));

        // Resuming via convert_history restores tool call + tool result + final text.
        let resumed = convert_history(&msgs);
        assert_eq!(resumed.len(), 4);
    }

    #[test]
    fn oasp_context_file_roundtrip_mismatch_rejection_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let snap = octos_llm::ContextSnapshot {
            server_ctx_id: "srv_ctx_42".into(),
            engine_epoch_id: "ep_abc".into(),
            known_messages: 4,
            system_tools_sha256: octos_llm::system_tools_digest("sys", &[]),
        };
        let saved = save_oasp_context(
            dir.path(),
            "ses_cli_01",
            &snap,
            "qwen4",
            "ws://127.0.0.1:8000/v1/oasp/ws",
            Some("msg_004"),
        )
        .unwrap();
        assert!(saved);

        let path = dir.path().join("sessions").join("ses_cli_01.oasp-ctx.json");
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "expected 0600 permissions, got {mode:o}");
        }

        // Exact match loads cleanly.
        assert_eq!(
            load_oasp_context(
                dir.path(),
                "ses_cli_01",
                "qwen4",
                "ws://127.0.0.1:8000/v1/oasp/ws",
                4,
                Some("msg_004"),
            ),
            Some(snap.clone())
        );

        // Model, base_url, message-count, or last_message_id mismatch is rejected.
        assert_eq!(
            load_oasp_context(
                dir.path(),
                "ses_cli_01",
                "other-model",
                "ws://127.0.0.1:8000/v1/oasp/ws",
                4,
                Some("msg_004"),
            ),
            None
        );
        assert_eq!(
            load_oasp_context(
                dir.path(),
                "ses_cli_01",
                "qwen4",
                "ws://127.0.0.1:9000/v1/oasp/ws",
                4,
                Some("msg_004"),
            ),
            None
        );
        assert_eq!(
            load_oasp_context(
                dir.path(),
                "ses_cli_01",
                "qwen4",
                "ws://127.0.0.1:8000/v1/oasp/ws",
                2,
                Some("msg_004"),
            ),
            None
        );
        assert_eq!(
            load_oasp_context(
                dir.path(),
                "ses_cli_01",
                "qwen4",
                "ws://127.0.0.1:8000/v1/oasp/ws",
                4,
                Some("msg_different_after_rollback"),
            ),
            None
        );

        // Snapshots without a system/tools digest are refused.
        let unsigned = octos_llm::ContextSnapshot {
            system_tools_sha256: String::new(),
            ..snap.clone()
        };
        assert!(
            !save_oasp_context(
                dir.path(),
                "ses_unsigned",
                &unsigned,
                "qwen4",
                "ws://127.0.0.1:8000/v1/oasp/ws",
                Some("msg_004"),
            )
            .unwrap()
        );

        // Path traversal session IDs are rejected without writing outside sessions/.
        assert!(
            !save_oasp_context(
                dir.path(),
                "../escape",
                &snap,
                "qwen4",
                "ws://127.0.0.1:8000/v1/oasp/ws",
                Some("msg_004"),
            )
            .unwrap()
        );
        assert_eq!(
            load_oasp_context(
                dir.path(),
                "../escape",
                "qwen4",
                "ws://127.0.0.1:8000/v1/oasp/ws",
                4,
                Some("msg_004"),
            ),
            None
        );

        // `--ctx-id` parses cleanly on `octos chat`.
        let parsed = Cli::try_parse_from([
            "octos",
            "chat",
            "--api-type",
            "oasp",
            "--model",
            "qwen4",
            "--ctx-id",
            "ctx_prewarmed_1",
            "--session",
            "ses_cli_01",
            "--prompt",
            "hi",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Chat(ChatArgs {
                ctx_id: Some(ref id),
                session: Some(ref sid),
                ..
            }) if id == "ctx_prewarmed_1" && sid == "ses_cli_01"
        ));
    }

    #[test]
    fn mcp_env_subcommand_sets_masks_and_unsets_encrypted_env() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .create_mcp_connector(
                "local",
                "web-tools",
                &McpTransport::Stdio {
                    command: "octos-web-tools".into(),
                    args: Vec::new(),
                    env: BTreeMap::new(),
                },
                true,
            )
            .unwrap();

        // CLI argument parsing for `octos mcp env`.
        let parsed = Cli::try_parse_from([
            "octos",
            "mcp",
            "env",
            "web-tools",
            "TAVILY_API_KEY=tvly-live-secret-9999",
            "BRAVE_API_KEY=bsa-key-8888",
            "--unset",
            "OLD_KEY",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Mcp {
                action: McpCommands::Env {
                    ref id_or_name,
                    ref pairs,
                    ref unset,
                },
                ..
            } if id_or_name == "web-tools" && pairs.len() == 2 && unset == &["OLD_KEY"]
        ));

        // Set keys and verify encrypted round-trip + masked listing.
        let set_out = update_mcp_env(
            &store,
            "local",
            "web-tools",
            &[
                "TAVILY_API_KEY=tvly-live-secret-9999".into(),
                "BRAVE_API_KEY=bsa-key-8888".into(),
            ],
            &[],
        )
        .unwrap();
        assert!(set_out.contains("+TAVILY_API_KEY"));
        assert!(!set_out.contains("tvly-live-secret-9999"));

        let list_out = update_mcp_env(&store, "local", "web-tools", &[], &[]).unwrap();
        assert!(list_out.contains("TAVILY_API_KEY="));
        assert!(!list_out.contains("tvly-live-secret-9999"));

        // Unset one key and keep the other intact.
        let unset_out = update_mcp_env(
            &store,
            "local",
            "web-tools",
            &[],
            &["TAVILY_API_KEY".into()],
        )
        .unwrap();
        assert!(unset_out.contains("-TAVILY_API_KEY"));
        let conn = store
            .find_mcp_connector_by_id_or_name("local", "web-tools")
            .unwrap()
            .unwrap();
        match conn.transport {
            McpTransport::Stdio { env, .. } => {
                assert!(!env.contains_key("TAVILY_API_KEY"));
                assert_eq!(
                    env.get("BRAVE_API_KEY").map(String::as_str),
                    Some("bsa-key-8888")
                );
            }
            other => panic!("expected stdio transport, got {other:?}"),
        }

        // Reject HTTP connectors cleanly.
        store
            .create_mcp_connector(
                "local",
                "remote-http",
                &McpTransport::Http {
                    url: "https://example.com/mcp".into(),
                    headers: BTreeMap::new(),
                },
                true,
            )
            .unwrap();
        let err =
            update_mcp_env(&store, "local", "remote-http", &["FOO=bar".into()], &[]).unwrap_err();
        assert!(err.to_string().contains("HTTP transport"));
    }

    #[test]
    fn cli_message_file_max_model_calls_and_runtime_thread_caps() {
        let parsed = Cli::try_parse_from([
            "octos",
            "chat",
            "--model",
            "deepseek-v4.1-flash",
            "--message-file",
            "/tmp/task.md",
            "--max-model-calls",
            "512",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Chat(ChatArgs {
                prompt: None,
                message_file: Some(ref p),
                max_model_calls: Some(512),
                ..
            }) if p == std::path::Path::new("/tmp/task.md")
        ));

        assert!(is_serve_subcommand(["octos", "serve", "--port", "8080"]));
        assert!(is_serve_subcommand([
            "octos",
            "--data-dir",
            "/tmp/d",
            "serve",
            "--stdio"
        ]));
        assert!(is_serve_subcommand(["octos", "--data-dir=/tmp/d", "serve"]));
        assert!(!is_serve_subcommand(["octos", "chat", "--prompt", "serve"]));
        assert!(!is_serve_subcommand([
            "octos",
            "--data-dir",
            "/tmp/d",
            "chat"
        ]));

        // 192-core host must stay strictly bounded for single-shot CLI chat and serve.
        assert_eq!(runtime_thread_limits(false, 192), (8, 16));
        assert_eq!(runtime_thread_limits(false, 1), (2, 16));
        assert_eq!(runtime_thread_limits(true, 192), (32, 64));
        assert_eq!(runtime_thread_limits(true, 1), (2, 64));
    }
}
