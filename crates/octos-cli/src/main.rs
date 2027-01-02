//! Minimal `octos` CLI: `chat`, `serve`, `init`, `ext`, `skill`, `memory`, `mcp`, `goal`, `cron`, `user`, `migrate`.

mod ext;
mod goal_cli;
mod helpers;
mod memory_cli;
mod migrate;
mod repl;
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
    auth::SOLO_USER_ID,
    backend::TurnBackend,
    goal::GoalRunner,
    harness_backend::{
        catalog_model_id, convert_history, is_dedicated_env_provider, parse_protocol,
    },
};
use octos_store::Store;
use octos_ui_protocol::{McpTransport, UserRole};
use serde::Deserialize;
use serde_json::json;
use tracing_subscriber::EnvFilter;

use crate::ext::{ExtCommands, SkillCommands, run_ext, run_skill, sync_bundled_extensions};
use crate::helpers::*;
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
            Self::Oasp => parse_protocol("oasp"),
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
    /// Serve a built Web UI from this directory alongside the API on the same port.
    #[arg(long, conflicts_with = "stdio")]
    web_dir: Option<PathBuf>,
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
    session_scopes: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl ConsoleHook {
    fn new(json: bool, ask: bool, record: octos_harness::Record) -> Self {
        Self {
            json,
            ask,
            record,
            reasoning: std::sync::Mutex::new(String::new()),
            tool_calls: std::sync::Mutex::new(Vec::new()),
            session_scopes: std::sync::Arc::default(),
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
        let call = call.clone();
        let cwd = cwd.to_owned();
        let scopes = self.session_scopes.clone();
        tokio::task::spawn_blocking(move || repl::prompt_cli_approval(&call, &cwd, &scopes))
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
            HarnessEvent::PlanUpdated { explanation, plan } if !self.json => {
                if let Some(exp) = explanation {
                    eprintln!("Plan updated: {exp}");
                }
                for item in plan {
                    let mark = match item.status.as_str() {
                        "completed" => "[x]",
                        "in_progress" => "[>]",
                        _ => "[ ]",
                    };
                    eprintln!("  {mark} {}", item.step);
                }
            }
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
    // Disable internal error eprintln! so a closed pipe or revoked terminal never panics an active turn.
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .log_internal_errors(false)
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
    cfg.web_dir = args.web_dir;

    if !solo && cfg.admin_token.is_none() && !store.has_admin_token()? {
        let tok = store.rotate_admin_token()?;
        eprintln!("Initialized first-run admin token (store it safely; not shown again): {tok}");
    }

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
    agent_config.exec_policy = octos_harness::ExecPolicyRules::load(&cwd, Some(&data_dir));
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
        if let Ok(raw_connectors) = s.list_mcp_connectors(SOLO_USER_ID) {
            let oauth_mgr = octos_server::mcp_oauth::McpOAuthManager::new();
            let connectors = oauth_mgr
                .resolve_connectors_with_oauth(s, raw_connectors, true)
                .await;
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
    let extensions = octos_harness::discover_extensions(&cwd, Some(&data_dir));
    if !extensions.is_empty() {
        agent = agent.with_extensions(extensions);
    }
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

    let checkpoints = octos_server::workspace_checkpoints::CheckpointManager::new(data_dir.clone());
    // Optional store session tracking when `--session` is provided (or auto-tracked in interactive mode).
    let effective_session_arg = args
        .session
        .clone()
        .or_else(|| interactive.then(|| format!("cli_{}", uuid::Uuid::now_v7().simple())));
    let tracked_session_id =
        if let (Some(s), Some(sid)) = (&store, effective_session_arg.as_deref()) {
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
    // A session that was here before goes on from its active branch.
    if let (Some(s), Some(sid)) = (&store, tracked_session_id.as_deref()) {
        let stored_messages = s.list_active_branch_messages(sid)?;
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
        eprintln!(
            "Octos interactive chat (type /help for commands, /review for diff review, /exit to quit)"
        );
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
            let (display_prompt, effective_prompt) = match repl::handle_repl_input(
                trimmed,
                &cwd,
                &data_dir,
                &mut session,
                store.as_ref(),
                tracked_session_id.as_deref(),
                &checkpoints,
            )? {
                repl::ReplAction::Exit => break,
                repl::ReplAction::Handled => continue,
                repl::ReplAction::RunPrompt { display, prompt } => (display, prompt),
            };
            if let Some(sid) = tracked_session_id.as_deref() {
                let tid = format!("trn_{}", uuid::Uuid::now_v7().simple());
                let _ = checkpoints.capture_before_turn(sid, &cwd, &tid, &display_prompt);
            }
            let _ = console.take_captured();
            let result = match agent
                .turn(&mut session, &effective_prompt, &console, &cancel)
                .await
            {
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
                &display_prompt,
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
        let raw_prompt = match (args.prompt, args.message_file) {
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
        if raw_prompt.trim().is_empty() {
            bail!("a prompt is required");
        }
        let prompt = octos_harness::try_expand_slash_command(&raw_prompt, &cwd, Some(&data_dir))
            .map(|(_, expanded)| expanded)
            .unwrap_or(raw_prompt);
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

#[cfg(test)]
mod tests;
