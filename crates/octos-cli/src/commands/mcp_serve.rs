//! M7.2 — `octos mcp-serve` subcommand.
//!
//! Exposes octos as an MCP server so outer orchestrators can invoke it
//! as a sub-agent. See [`octos_agent::mcp_server`] for the transport and
//! session-level tool semantics.
//!
//! # Transports
//!
//! - `stdio` (default): JSON-RPC over stdin/stdout. Parent-trust auth.
//! - `http`: MCP Streamable HTTP served by the rmcp SDK. Requires a bearer
//!   token supplied via the `OCTOS_MCP_SERVER_TOKEN` environment variable.
//!
//! # Session dispatch (M7.2a)
//!
//! The [`RealSessionDispatch`] implementation wires outer MCP calls into
//! the existing [`Agent`](octos_agent::Agent) loop. Every `run_octos_session`
//! MCP invocation:
//!
//! 1. Loads [`ProfileConfig`](crate::profiles::ProfileConfig)-style config
//!    from disk (when present) and builds the LLM provider via the same
//!    factory chat/gateway use.
//! 2. Marks the session `Running` on the supplied
//!    [`SessionLifecycleObserver`](octos_agent::mcp_server::SessionLifecycleObserver).
//! 3. Constructs a single-shot [`Agent`](octos_agent::Agent) and runs the
//!    supplied prompt as a [`Task`](octos_core::Task) — the same code path
//!    the local chat command uses, including workspace-contract enforcement.
//! 4. Marks the session `Verifying`, resolves the contract artifact (either
//!    the caller-supplied `expected_artifact` or the workspace contract's
//!    primary artifact), then transitions to `Ready`/`Failed` with the
//!    aggregate outcome.
//!
//! Failures carry a typed prefix (`config_error:`, `llm_error:`,
//! `contract_failed:`, `artifact_missing:`, `session_failed:`) so outer
//! orchestrators can branch on category without scraping English text.
//! Native ARC input additionally uses `arc_task_invalid:` and
//! `artifact_schema_invalid:`; see `docs/ARC_AGENT_TASK_MCP.md`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use clap::{Args, ValueEnum};
use eyre::{Result, WrapErr};
use octos_agent::arc_task::{
    ARC_AGENT_TASK_SCHEMA_V1, parse_arc_agent_task_input, validate_arc_artifact_location,
    validate_arc_response,
};
use octos_agent::mcp_server::{
    McpServer, McpServerError, McpSessionCost, McpSessionDispatch, McpSessionOutcome,
    OCTOS_MCP_SERVER_TOKEN_ENV, SessionLifecycleObserver,
};
use octos_agent::task_supervisor::{TaskLifecycleState, TaskSupervisor};
use octos_agent::validators::{
    ValidatorInvocation, ValidatorOutcome, ValidatorPhase, ValidatorRunner,
    run_workspace_validators,
};
use octos_agent::{
    Agent, AgentConfig, ApprovalPolicy, EffectivePermissions, HarnessEvent, SandboxConfig,
    SandboxMode, ToolPolicy, ToolRegistry, create_sandbox,
};
use octos_core::{AgentId, Task, TaskContext, TaskKind};
use octos_llm::LlmProvider;
use octos_memory::EpisodeStore;
use serde_json::Value;

use super::Executable;
use crate::config::Config;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum McpTransport {
    Stdio,
    Http,
}

/// Run octos as an MCP server for outer orchestrators.
#[derive(Debug, Args)]
pub struct McpServeCommand {
    /// Transport to bind. `stdio` (default) uses parent-trust auth; `http`
    /// requires a bearer token via `OCTOS_MCP_SERVER_TOKEN`.
    #[arg(long, value_enum, default_value_t = McpTransport::Stdio)]
    pub transport: McpTransport,

    /// Bind address for the HTTP transport. Defaults to 127.0.0.1:0 (ephemeral).
    #[arg(long, default_value = "127.0.0.1:4033")]
    pub bind: SocketAddr,

    /// Working directory (defaults to current directory).
    #[arg(short, long)]
    pub cwd: Option<PathBuf>,

    /// Data directory for episodes, memory, sessions (defaults to $OCTOS_HOME or ~/.octos).
    #[arg(long)]
    pub data_dir: Option<PathBuf>,

    /// Path to config file.
    #[arg(long)]
    pub config: Option<PathBuf>,
}

impl Executable for McpServeCommand {
    fn execute(self) -> Result<()> {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_stack_size(8 * 1024 * 1024)
            .build()
            .wrap_err("failed to create tokio runtime")?
            .block_on(self.run_async())
    }
}

impl McpServeCommand {
    async fn run_async(self) -> Result<()> {
        let cwd = match self.cwd.clone() {
            Some(p) => p,
            None => std::env::current_dir().wrap_err("failed to get current directory")?,
        };
        let ctx = super::resolve_command_context(self.data_dir.clone())?;
        let data_dir = ctx.data_dir.clone();

        // Load config — same precedence as chat/gateway: project-local
        // `.octos/config.json` wins over the resolved config_home. Missing
        // config is fine for stdio mode; the LLM factory will fail later
        // if no provider is configured.
        let config = if let Some(ref config_path) = self.config {
            Config::from_file(config_path)?
        } else {
            Config::load_with_context(&cwd, &ctx)?
        };

        // Capture the sandbox + tool-policy config before `config` is moved into
        // the LLM factory. The per-session tool registry uses the sandbox to
        // confine shell/exec/file tools to the workspace and the policies so an
        // external caller gets no looser a tool surface than local chat (see the
        // security note on `RealSessionDispatch`).
        let sandbox = config.sandbox.clone();
        let tool_policy = config.tool_policy.clone();
        let tool_policy_by_provider = config.tool_policy_by_provider.clone();
        // Resolved for the per-provider policy fallback (model id wins at
        // session time). Matches chat: explicit `provider`, else inferred from
        // the configured model.
        let provider_name = config
            .provider
            .clone()
            .or_else(|| {
                config
                    .model
                    .as_deref()
                    .and_then(crate::config::detect_provider)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let factory = AgentLlmFactory::from_config(config)
            .wrap_err("failed to build LLM factory from config")?;
        let dispatch_config = SessionDispatchConfig {
            cwd: cwd.clone(),
            data_dir: data_dir.clone(),
            max_iterations: 20,
            sandbox,
            tool_policy,
            tool_policy_by_provider,
            provider_name,
        };
        let dispatch: Arc<dyn McpSessionDispatch> =
            Arc::new(RealSessionDispatch::new(dispatch_config, factory));
        let supervisor = Arc::new(TaskSupervisor::new());
        let server = McpServer::new(dispatch, supervisor);

        // Install a lightweight event sink that forwards typed harness events
        // to the tracing subsystem. Operators can pipe logs into the same
        // harness audit tooling the rest of the runtime uses.
        server
            .set_event_sink(|event: HarnessEvent| {
                tracing::info!(target: "mcp_serve_audit", ?event, "mcp-serve audit");
            })
            .await;

        match self.transport {
            McpTransport::Stdio => {
                tracing::info!("octos mcp-serve: stdio transport");
                server.serve_stdio().await
            }
            McpTransport::Http => {
                let token = std::env::var(OCTOS_MCP_SERVER_TOKEN_ENV).map_err(|_| {
                    eyre::eyre!("{OCTOS_MCP_SERVER_TOKEN_ENV} must be set for the http transport")
                })?;
                if token.trim().is_empty() {
                    eyre::bail!("{OCTOS_MCP_SERVER_TOKEN_ENV} must not be empty");
                }
                tracing::info!(
                    bind = %self.bind,
                    "octos mcp-serve: http transport (bearer token required)",
                );
                serve_http(server, self.bind, token).await
            }
        }
    }
}

/// Maximum accepted HTTP request body for the MCP transport (1 MiB), restoring
/// the explicit cap the hand-rolled endpoint enforced. The auth middleware
/// bounds every body before rmcp reads it, so a bearer-holding client cannot
/// exhaust memory with a large or chunked POST.
#[cfg(feature = "api")]
const MAX_HTTP_BODY_BYTES: usize = 1_048_576;

/// Slow-client and connection bounds for the HTTP transport (#1598). A client
/// that trickles its request headers or body is disconnected or answered with
/// 408 instead of pinning a connection forever, and at most `max_connections`
/// connections are served at once; further clients wait in the kernel accept
/// backlog until a slot frees.
#[cfg(feature = "api")]
#[derive(Debug, Clone, Copy)]
struct HttpLimits {
    header_read: std::time::Duration,
    body_read: std::time::Duration,
    max_connections: usize,
}

#[cfg(feature = "api")]
const HTTP_LIMITS: HttpLimits = HttpLimits {
    header_read: std::time::Duration::from_secs(10),
    body_read: std::time::Duration::from_secs(30),
    max_connections: 64,
};

/// rmcp tower service (from octos-agent) behind a bearer-token gate. Extracted
/// from [`serve_http`] so the gate can be exercised by an integration test
/// without binding a well-known port.
///
/// Returns the [`CancellationToken`](tokio_util::sync::CancellationToken) that
/// tears down live SSE sessions; [`serve_http`] cancels it on shutdown.
#[cfg(feature = "api")]
fn mcp_http_router(
    server: McpServer,
    token: String,
    allow_non_loopback: bool,
    body_read: std::time::Duration,
) -> (axum::Router, tokio_util::sync::CancellationToken) {
    use std::sync::Arc;

    use axum::extract::{Request, State};
    use axum::http::StatusCode;
    use axum::http::header::{AUTHORIZATION, CONNECTION, CONTENT_LENGTH};
    use axum::middleware::{self, Next};
    use axum::response::{IntoResponse, Response};
    use axum::{Router, body::Body};

    /// Single gate in front of the rmcp service: reject a missing/wrong bearer
    /// token (401) before touching the body, then bound the body. A *declared*
    /// oversized `Content-Length` is rejected (413) before any bytes are read;
    /// otherwise the body is buffered with a cap — which also makes an
    /// over-limit *chunked* body (no `Content-Length`) surface as 413 instead of
    /// the 500 rmcp would map a mid-read length-limit error to. A body that
    /// does not finish arriving within `body_read` gets 408.
    async fn gate(
        State(gate): State<Arc<(String, std::time::Duration)>>,
        request: Request,
        next: Next,
    ) -> Response {
        let (token, body_read) = (&gate.0, gate.1);
        let provided = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        let authorized =
            octos_agent::mcp_server::parse_bearer_token(provided).is_some_and(|candidate| {
                octos_core::constant_time_eq(candidate.as_bytes(), token.as_bytes())
            });
        if !authorized {
            // Close, so an unauthenticated client cannot keep the slot alive.
            return (
                StatusCode::UNAUTHORIZED,
                [(CONNECTION, "close")],
                "authentication required",
            )
                .into_response();
        }
        // Fast-reject a *declared* oversized body before reading any of it, so a
        // bearer holder cannot pin a connection open by announcing a huge
        // `Content-Length` and then trickling (or never sending) the body.
        let declared_over_limit = request
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
            .is_some_and(|len| len > MAX_HTTP_BODY_BYTES);
        if declared_over_limit {
            return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
        }
        // Chunked / unknown-length bodies are still bounded during the read.
        let (parts, body) = request.into_parts();
        match tokio::time::timeout(body_read, axum::body::to_bytes(body, MAX_HTTP_BODY_BYTES)).await
        {
            Ok(Ok(bytes)) => {
                next.run(Request::from_parts(parts, Body::from(bytes)))
                    .await
            }
            Ok(Err(_)) => (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response(),
            Err(_) => (StatusCode::REQUEST_TIMEOUT, "request body read timed out").into_response(),
        }
    }

    let (service, cancel) = server.streamable_http_service(allow_non_loopback);
    let router = Router::new()
        .fallback_service(service)
        .layer(middleware::from_fn_with_state(
            Arc::new((token, body_read)),
            gate,
        ));
    (router, cancel)
}

/// Serve `app` on `listener` until `shutdown` resolves, then drain open
/// connections. Replaces `axum::serve`, which installs no hyper timer and so
/// cannot time out a client that never finishes its request headers (#1598).
#[cfg(feature = "api")]
async fn serve_mcp_connections(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    limits: HttpLimits,
    shutdown: impl std::future::Future<Output = ()>,
) {
    use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
    use hyper_util::server::conn::auto::Builder;
    use hyper_util::server::graceful::GracefulShutdown;
    use hyper_util::service::TowerToHyperService;

    let slots = Arc::new(tokio::sync::Semaphore::new(limits.max_connections));
    let graceful = GracefulShutdown::new();
    // HTTP/1 only: the auto builder's HTTP/2-preface sniff runs before any
    // hyper timer, so a client that connects and sends nothing would hold a
    // slot forever. rmcp's Streamable HTTP clients speak HTTP/1.1.
    let mut builder = Builder::new(TokioExecutor::new()).http1_only();
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read);
    tokio::pin!(shutdown);
    loop {
        // Take a slot BEFORE accepting, so excess clients queue in the kernel
        // backlog instead of each costing a task and buffers.
        if slots.available_permits() == 0 {
            tracing::warn!(
                max_connections = limits.max_connections,
                "mcp-serve http connection limit reached; new clients wait in the accept backlog"
            );
        }
        let slot = tokio::select! {
            slot = slots.clone().acquire_owned() => slot.expect("semaphore is never closed"),
            () = &mut shutdown => break,
        };
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    // e.g. EMFILE: back off instead of spinning on the error.
                    tracing::warn!(%error, "mcp-serve http accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        let connection = builder
            .serve_connection(TokioIo::new(stream), TowerToHyperService::new(app.clone()))
            .into_owned();
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(%error, "mcp-serve http connection ended with an error");
            }
            drop(slot);
        });
    }
    graceful.shutdown().await;
}

/// Serve the MCP Streamable HTTP transport on `bind`, gating every request
/// behind the bearer token. The rmcp tower service (built in octos-agent) is
/// mounted in axum here; bearer auth is an axum middleware in front of it.
/// Requires the `api` feature (axum); the canonical install includes it.
#[cfg(feature = "api")]
async fn serve_http(server: McpServer, bind: SocketAddr, token: String) -> Result<()> {
    // A loopback bind keeps rmcp's DNS-rebinding Host guard. An explicit
    // non-loopback bind opts into cross-host exposure, so disable the guard —
    // the bearer token is then the sole authenticator.
    let allow_non_loopback = !bind.ip().is_loopback();
    if allow_non_loopback {
        tracing::warn!(
            %bind,
            "octos mcp-serve http bound to a non-loopback address; the DNS-rebinding Host \
             guard is disabled and the bearer token is the only authenticator"
        );
    }

    let (app, cancel) = mcp_http_router(server, token, allow_non_loopback, HTTP_LIMITS.body_read);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .wrap_err_with(|| format!("failed to bind MCP server on {bind}"))?;
    let addr = listener.local_addr().unwrap_or(bind);
    tracing::info!(%addr, "octos mcp-serve http bound (streamable HTTP, bearer required)");

    // Serve until Ctrl+C. On shutdown, cancel the rmcp service so live SSE
    // sessions terminate immediately — otherwise the graceful drain would block
    // on those long-lived streams.
    serve_mcp_connections(listener, app, HTTP_LIMITS, async move {
        let _ = tokio::signal::ctrl_c().await;
        cancel.cancel();
    })
    .await;
    Ok(())
}

/// Builds without the `api` feature lack axum, so the HTTP transport is
/// unavailable; stdio still works.
#[cfg(not(feature = "api"))]
async fn serve_http(_server: McpServer, _bind: SocketAddr, _token: String) -> Result<()> {
    eyre::bail!(
        "the http transport for `octos mcp-serve` requires building octos with the `api` \
         feature (the canonical install includes it); use `--transport stdio` otherwise"
    )
}

// ---- M7.2a: real session dispatch ----

/// Runtime configuration for the session-level dispatch.
#[derive(Debug, Clone)]
pub struct SessionDispatchConfig {
    /// Working directory passed to every spawned [`Agent`]. This is the
    /// workspace root enforced by the workspace-contract checks.
    pub cwd: PathBuf,
    /// Data directory used for episode/memory persistence.
    pub data_dir: PathBuf,
    /// Maximum number of tool-call iterations per MCP session.
    pub max_iterations: u32,
    /// Sandbox policy applied to the per-session tool registry. Each MCP call
    /// runs agent tool calls (shell/exec/file) on behalf of an outer
    /// orchestrator that is only parent-trusted (stdio) or bearer-token
    /// authenticated (http) — never fully trusted. Confining shell/exec to the
    /// workspace via the OS sandbox is what stops `run_octos_session` from
    /// reading, writing, or executing outside `cwd`. Defaults to
    /// [`SandboxMode::Auto`](octos_agent::SandboxMode) via
    /// [`SandboxConfig::default`].
    pub sandbox: SandboxConfig,
    /// Operator-configured global tool deny/allow policy. Applied to the
    /// MCP-served registry so a server that denies e.g. `shell`/`bash` locally
    /// doesn't re-expose those tools to an external caller (parity with chat).
    pub tool_policy: Option<ToolPolicy>,
    /// Full per-provider tool-policy map (config `tool_policy_by_provider`),
    /// resolved per session against the built provider's `model_id()` — with a
    /// fallback to [`Self::provider_name`] — so a model-scoped deny is honoured
    /// even when the config relies on a provider default model.
    pub tool_policy_by_provider: HashMap<String, ToolPolicy>,
    /// Configured provider name, the fallback key when resolving the
    /// per-provider tool policy (model id wins over provider name).
    pub provider_name: String,
}

impl SessionDispatchConfig {
    /// Build the sandbox backend for this session's tool registry, applying the
    /// MCP approval posture first. Returns the effective [`SandboxConfig`] and
    /// the constructed backend so the caller can fail closed when a sandbox was
    /// requested but no backend is available on this host.
    ///
    /// The MCP-served agent runs under [`ApprovalPolicy::Never`]: there is no
    /// interactive approver in server mode, so any tool call that would prompt
    /// fails at the tool boundary rather than silently proceeding. Auto mode
    /// resolves to `sandbox-exec` on macOS / `bwrap` on Linux.
    fn sandbox_backend(&self) -> (SandboxConfig, Box<dyn octos_agent::Sandbox>) {
        let permissions = self.permissions();
        let effective = permissions.apply_to_sandbox(&self.sandbox);
        let backend = create_sandbox(&effective);
        (effective, backend)
    }

    /// The MCP-served agent's effective permissions: workspace-write, but with
    /// a fail-closed approval policy (no interactive approver exists server-side).
    fn permissions(&self) -> EffectivePermissions {
        EffectivePermissions::workspace_write().with_approval_policy(ApprovalPolicy::Never)
    }
}

/// Factory that yields a ready-to-use LLM provider for each session.
///
/// Production builds build a provider from a [`Config`] file (matching the
/// chat/gateway code path). Tests inject a scripted provider so they never
/// need network access.
pub struct AgentLlmFactory {
    inner: AgentLlmFactoryKind,
}

enum AgentLlmFactoryKind {
    /// A provider that can be cloned (behind an Arc) for each session.
    Shared(Arc<dyn LlmProvider>),
    /// A lazy factory that reads config on demand. Used by the production
    /// `McpServeCommand::run_async` path.
    Config(Box<Config>),
}

impl AgentLlmFactory {
    /// Build from a loaded config — used by the production path.
    pub fn from_config(config: Config) -> Result<Self> {
        Ok(Self {
            inner: AgentLlmFactoryKind::Config(Box::new(config)),
        })
    }

    /// Build from a preconstructed provider — used by integration tests.
    pub fn scripted(provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            inner: AgentLlmFactoryKind::Shared(provider),
        }
    }

    fn build_provider(&self) -> Result<Arc<dyn LlmProvider>, McpServerError> {
        match &self.inner {
            AgentLlmFactoryKind::Shared(p) => Ok(p.clone()),
            AgentLlmFactoryKind::Config(config) => {
                let provider_name = config
                    .provider
                    .clone()
                    .or_else(|| {
                        config
                            .model
                            .as_deref()
                            .and_then(crate::config::detect_provider)
                            .map(String::from)
                    })
                    .ok_or_else(|| {
                        McpServerError::SessionFailed(
                            "config_error: no LLM provider configured (set provider or model in config.json)".into(),
                        )
                    })?;
                let model = config.model.clone();
                let base_url = config.base_url.clone();
                super::chat::create_provider(&provider_name, config, model, base_url)
                    .map_err(|err| McpServerError::SessionFailed(format!("config_error: {err}")))
            }
        }
    }
}

/// Session dispatch that wires MCP calls into the real agent loop.
///
/// Each `run_session` call:
///
/// * Emits `Running` on the supplied observer.
/// * Builds a fresh [`Agent`] sharing the process-level LLM factory but with
///   per-call episode/memory state so sessions do not alias.
/// * Runs the supplied prompt as a [`Task`], which exercises the full
///   build-messages → call-llm → tool-use → end-turn loop.
/// * Emits `Verifying`, resolves the contract artifact (either the
///   `expected_artifact` field from the MCP input or the workspace contract's
///   primary artifact), and transitions to `Ready`/`Failed`.
///
/// # Sandboxing
///
/// The per-session [`ToolRegistry`] is built with
/// [`ToolRegistry::with_builtins_and_sandbox`] using the
/// [`SessionDispatchConfig::sandbox`] policy (default
/// [`SandboxMode::Auto`](octos_agent::SandboxMode)). This confines
/// `shell`/`exec_command`/`bash` and the file tools to the workspace `cwd`,
/// exactly as `octos chat`/`octos gateway` do. Without it the outer MCP caller
/// — which is only parent-trusted (stdio) or bearer-authenticated (http) — can
/// drive `run_octos_session` to read, write, and execute anywhere the octos
/// process can reach.
pub struct RealSessionDispatch {
    config: SessionDispatchConfig,
    factory: AgentLlmFactory,
}

impl RealSessionDispatch {
    /// Production constructor.
    pub fn new(config: SessionDispatchConfig, factory: AgentLlmFactory) -> Self {
        Self { config, factory }
    }

    /// Alias used by integration tests for visibility.
    pub fn new_for_test(config: SessionDispatchConfig, factory: AgentLlmFactory) -> Self {
        Self::new(config, factory)
    }
}

#[async_trait]
impl McpSessionDispatch for RealSessionDispatch {
    async fn run_session(
        &self,
        contract: &str,
        input: &Value,
        observer: &dyn SessionLifecycleObserver,
    ) -> Result<McpSessionOutcome, McpServerError> {
        observer.mark_state(TaskLifecycleState::Running);

        // Native ARC input is parsed and workspace-validated before the LLM
        // provider or agent loop is constructed. If `arc_task` is absent, the
        // original free-form prompt path remains byte-for-byte compatible.
        let arc_request = match parse_arc_agent_task_input(input, &self.config.cwd) {
            Ok(request) => request,
            Err(error) => {
                observer.mark_state(TaskLifecycleState::Failed);
                return Err(McpServerError::InvalidParams(error.to_string()));
            }
        };
        let prompt = input
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Run the {contract} contract"));
        let expected_artifact = arc_request
            .as_ref()
            .map(|request| request.expected_artifact.clone())
            .or_else(|| {
                input
                    .get("expected_artifact")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
            });
        let artifact_name = arc_request
            .as_ref()
            .map(|request| request.artifact_name.as_str())
            .or_else(|| input.get("artifact_name").and_then(Value::as_str))
            .unwrap_or("primary");

        // Build the LLM provider and the per-session agent.
        let llm = self.factory.build_provider()?;
        let memory = Arc::new(
            EpisodeStore::open(&self.config.data_dir)
                .await
                .map_err(|err| {
                    McpServerError::SessionFailed(format!(
                        "config_error: open episode store: {err}"
                    ))
                })?,
        );
        // Confine shell/exec/file tools to the workspace. `with_builtins`
        // alone installs `NoSandbox`, which let an outer MCP caller drive
        // `shell`/`exec_command` to read, write, or execute anywhere the octos
        // process could (the M7.2 session-dispatch RCE). The OS sandbox
        // restricts writes to `cwd`.
        let permissions = self.config.permissions();
        let (effective_sandbox_config, sandbox) = self.config.sandbox_backend();
        // Fail closed: unlike local chat/gateway (where the human runs their own
        // commands), the mcp-serve caller is only parent-trusted (stdio) or
        // bearer-token authenticated (http). If the operator wanted a sandbox but
        // this host has no backend (Auto → NoSandbox), refuse the session rather
        // than silently running an external caller's tools unsandboxed. An
        // explicit `sandbox.mode = "none"` opt-out is respected.
        if let Some(refusal) = sandbox.refusal() {
            // The resolution already refused (an explicit mode unhonorable on
            // this host, or sandbox.fail_closed): refuse the session with the
            // typed remediation instead of building one whose every tool call
            // refuses one by one.
            return Err(McpServerError::SessionFailed(format!(
                "session_failed: {refusal}"
            )));
        }
        if effective_sandbox_config.enabled
            && effective_sandbox_config.mode != SandboxMode::None
            && sandbox.is_noop()
        {
            return Err(McpServerError::SessionFailed(
                "session_failed: no sandbox backend available on this host; refusing to run \
                 tools unsandboxed on the mcp-serve path (set sandbox.mode = \"none\" to opt out)"
                    .to_string(),
            ));
        }
        let mut registry =
            ToolRegistry::with_builtins_and_permissions(&self.config.cwd, sandbox, permissions);
        // Apply the operator's global tool deny/allow policy (parity with chat)
        // so a server that denies command tools doesn't re-expose them, then the
        // model-scoped policy resolved against the provider we actually built
        // (`llm.model_id()` — not the raw config model, which is empty when only
        // a provider is configured, so a policy keyed to the provider default
        // model would otherwise be skipped).
        if let Some(policy) = &self.config.tool_policy {
            registry.apply_policy(policy);
        }
        let provider_policy = self
            .config
            .tool_policy_by_provider
            .get(llm.model_id())
            .or_else(|| {
                self.config
                    .tool_policy_by_provider
                    .get(&self.config.provider_name)
            })
            .cloned();
        if let Some(policy) = provider_policy {
            registry.set_provider_policy(policy);
        }
        let tools = Arc::new(registry);
        let agent_config = AgentConfig {
            max_iterations: self.config.max_iterations,
            // Skip episode persistence — MCP sessions are short-lived and
            // the outer orchestrator owns durability. Writing episodes from
            // every MCP call would also bloat the memory store.
            save_episodes: false,
            ..Default::default()
        };
        let mut agent = Agent::new_shared(
            AgentId::new("mcp-serve"),
            llm.clone(),
            tools.clone(),
            memory,
        )
        .with_config(agent_config);
        if let Some(request) = &arc_request {
            agent = agent.with_system_prompt(request.task.system_prompt.clone());
        }

        // Review A F-004: propagate the workspace policy's declarative
        // compaction contract onto the MCP-served child Agent. Parity with
        // the local chat + session-actor wiring — the MCP-served child
        // session must honour the same preflight-token budget and preserved
        // artifacts declared in workspace_policy.toml.
        if let Ok(Some(workspace_policy)) = octos_agent::read_workspace_policy(&self.config.cwd) {
            if let Some(compaction_policy) = workspace_policy.compaction.clone() {
                use octos_agent::compaction::CompactionRunner;
                use octos_agent::workspace_policy::CompactionSummarizerKind;
                let runner = match compaction_policy.summarizer {
                    CompactionSummarizerKind::LlmIterative => {
                        CompactionRunner::with_provider(compaction_policy, llm.clone())
                    }
                    CompactionSummarizerKind::Extractive => {
                        CompactionRunner::new(compaction_policy)
                    }
                }
                .with_workspace_policy(&workspace_policy);
                agent = agent
                    .with_compaction_runner(Arc::new(runner))
                    .with_compaction_workspace(workspace_policy);
            }
        }

        // Run the task — this is the same code path the local chat command
        // uses. Any LLM/tool errors surface as `eyre::Report`.
        let task = if let Some(request) = &arc_request {
            Task::new(
                TaskKind::Custom {
                    name: ARC_AGENT_TASK_SCHEMA_V1.to_string(),
                    params: request.execution_params(),
                },
                TaskContext {
                    working_dir: self.config.cwd.clone(),
                    ..Default::default()
                },
            )
        } else {
            Task::new(
                TaskKind::Custom {
                    name: contract.to_string(),
                    params: input.clone(),
                },
                TaskContext {
                    working_dir: self.config.cwd.clone(),
                    working_memory: vec![octos_core::Message {
                        role: octos_core::MessageRole::User,
                        content: prompt,
                        media: vec![],
                        tool_calls: None,
                        tool_call_id: None,
                        reasoning_content: None,
                        client_message_id: None,
                        thread_id: None,
                        timestamp: chrono::Utc::now(),
                        source: None,
                        participant: None,
                    }],
                    ..Default::default()
                },
            )
        };

        let task_result = match agent.run_task(&task).await {
            Ok(result) => result,
            Err(err) => {
                observer.mark_state(TaskLifecycleState::Failed);
                return Ok(McpSessionOutcome {
                    final_state: TaskLifecycleState::Failed,
                    artifact_path: None,
                    artifact_content: None,
                    validator_results: Vec::new(),
                    cost: McpSessionCost::default(),
                    error: Some(format!("llm_error: {err}")),
                });
            }
        };

        // `run_task` reports budget exhaustion and other soft terminal failures
        // as `Ok(TaskResult { success: false, .. })`. Do not verify a pre-existing
        // artifact in that case: accepting stale output would turn an
        // unsuccessful ARC attempt into Ready.
        if !task_result.success {
            observer.mark_state(TaskLifecycleState::Failed);
            let detail = task_result.output.trim();
            let error = if detail.is_empty() {
                "session_failed: agent task reported unsuccessful completion without an explanatory message"
                    .to_string()
            } else {
                format!("session_failed: agent task reported unsuccessful completion: {detail}")
            };
            return Ok(McpSessionOutcome {
                final_state: TaskLifecycleState::Failed,
                artifact_path: None,
                artifact_content: None,
                validator_results: Vec::new(),
                cost: McpSessionCost::from(&task_result.token_usage),
                error: Some(error),
            });
        }

        observer.mark_state(TaskLifecycleState::Verifying);

        // Run completion-phase workspace validators when a policy is
        // defined. Results are surfaced via `validator_results` so MCP
        // callers see the same typed outcomes the local spawn pipeline
        // records in its ledger. Missing policy → empty vec (not an error).
        let validator_results = run_completion_validators(
            &self.config.cwd,
            contract,
            &tools,
            &effective_sandbox_config,
        )
        .await;

        // Resolve the contract artifact. Precedence:
        //   1. Explicit `expected_artifact` from the MCP input.
        //   2. Workspace contract artifact entry (`artifact_name`).
        //   3. First file in `files_to_send`.
        let artifact_path = resolve_artifact_path(
            &self.config.cwd,
            expected_artifact.as_deref(),
            artifact_name,
            &task_result.files_to_send,
        );

        let cost = McpSessionCost::from(&task_result.token_usage);

        // Any required validator failure blocks terminal success — mirrors
        // the local `enforce_spawn_task_contract` path.
        let required_validator_failed = validator_results
            .iter()
            .any(|outcome| !outcome.required_gate_passed());
        if required_validator_failed {
            observer.mark_state(TaskLifecycleState::Failed);
            return Ok(McpSessionOutcome {
                final_state: TaskLifecycleState::Failed,
                artifact_path: None,
                artifact_content: None,
                validator_results,
                cost,
                error: Some(
                    "contract_failed: required completion-phase validator failed; hint: inspect the validator_results entries with status != pass before delivering the artifact".into(),
                ),
            });
        }

        match artifact_path {
            Some(path) if path.exists() => {
                // Populate artifact_content only for small text-like files so
                // we do not blow up the MCP response. Callers that need
                // binary bytes should read `artifact_path` themselves.
                if arc_request.is_some()
                    && let Err(error) = validate_arc_artifact_location(&self.config.cwd, &path)
                {
                    observer.mark_state(TaskLifecycleState::Failed);
                    return Ok(McpSessionOutcome {
                        final_state: TaskLifecycleState::Failed,
                        artifact_path: None,
                        artifact_content: None,
                        validator_results,
                        cost,
                        error: Some(error.to_string()),
                    });
                }
                let artifact_content = read_small_text_artifact(&path);
                if let Some(response_schema) = arc_request
                    .as_ref()
                    .and_then(|request| request.task.response_schema.as_ref())
                {
                    let validation = artifact_content
                        .as_deref()
                        .ok_or_else(|| {
                            "artifact_schema_invalid: expected a UTF-8 JSON artifact no larger than 64 KiB"
                                .to_string()
                        })
                        .and_then(|content| {
                            serde_json::from_str::<Value>(content)
                                .map_err(|error| {
                                    format!(
                                        "artifact_schema_invalid: artifact is not valid JSON: {error}"
                                    )
                                })
                        })
                        .and_then(|artifact| {
                            validate_arc_response(response_schema, &artifact)
                                .map_err(|error| error.to_string())
                        });
                    if let Err(error) = validation {
                        observer.mark_state(TaskLifecycleState::Failed);
                        return Ok(McpSessionOutcome {
                            final_state: TaskLifecycleState::Failed,
                            artifact_path: None,
                            artifact_content: None,
                            validator_results,
                            cost,
                            error: Some(error),
                        });
                    }
                }
                observer.mark_state(TaskLifecycleState::Ready);
                Ok(McpSessionOutcome {
                    final_state: TaskLifecycleState::Ready,
                    artifact_path: Some(path.display().to_string()),
                    artifact_content,
                    validator_results,
                    cost,
                    error: None,
                })
            }
            Some(path) => {
                observer.mark_state(TaskLifecycleState::Failed);
                Ok(McpSessionOutcome {
                    final_state: TaskLifecycleState::Failed,
                    artifact_path: None,
                    artifact_content: None,
                    validator_results,
                    cost,
                    error: Some(format!(
                        "artifact_missing: expected artifact at '{}' but the file is not present; hint: ensure the agent writes the contract artifact before returning",
                        path.display()
                    )),
                })
            }
            None => {
                // No artifact path could be resolved. If the task itself
                // succeeded we still treat this as a contract violation —
                // MCP callers expect a concrete deliverable.
                observer.mark_state(TaskLifecycleState::Failed);
                let hint = if task_result.success {
                    "contract_failed: agent finished without declaring an artifact_path; hint: pass `expected_artifact` in the MCP input or declare the contract artifact in the workspace policy"
                } else {
                    "session_failed: agent loop halted before producing an artifact; hint: check the agent max_iterations budget and LLM provider errors"
                };
                Ok(McpSessionOutcome {
                    final_state: TaskLifecycleState::Failed,
                    artifact_path: None,
                    artifact_content: None,
                    validator_results,
                    cost,
                    error: Some(hint.to_string()),
                })
            }
        }
    }
}

/// Run completion-phase workspace validators and return their typed outcomes.
/// No policy or no completion validators returns an empty vector. Failures
/// during individual validators show up as `status != pass` entries in the
/// returned array — the dispatch blocks terminal success on required misses.
async fn run_completion_validators(
    workspace_root: &std::path::Path,
    contract: &str,
    tools: &Arc<ToolRegistry>,
    sandbox: &SandboxConfig,
) -> Vec<ValidatorOutcome> {
    let Ok(Some(policy)) = octos_agent::read_workspace_policy(workspace_root) else {
        return Vec::new();
    };
    if policy.validation.validators.is_empty() {
        return Vec::new();
    }
    // Run workspace command validators *through* the same sandbox the agent's
    // tools use — otherwise a workspace-declared completion command would be an
    // unsandboxed host-exec escape on the mcp-serve path (the validator runner
    // routes no-op sandboxes to a direct, injection-safe argv exec).
    let runner = ValidatorRunner::new(tools.clone(), workspace_root)
        .with_sandbox(Arc::from(create_sandbox(sandbox)));
    let invocation = ValidatorInvocation {
        phase: ValidatorPhase::Completion,
        workspace_root: workspace_root.to_path_buf(),
        repo_label: format!("mcp-serve/{contract}"),
        input_args: None,
        tool_output: None,
        spawn_only_files: Vec::new(),
    };
    run_workspace_validators(
        &runner,
        &invocation,
        &policy.validation.validators,
        Some(ValidatorPhase::Completion),
    )
    .await
}

fn resolve_artifact_path(
    cwd: &std::path::Path,
    expected: Option<&std::path::Path>,
    artifact_name: &str,
    files_to_send: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(path) = expected {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        return Some(absolute);
    }
    if let Ok(Some(policy)) = octos_agent::read_workspace_policy(cwd) {
        if let Some(pattern) = policy.artifacts.entries.get(artifact_name) {
            let candidate = if std::path::Path::new(pattern).is_absolute() {
                PathBuf::from(pattern)
            } else {
                cwd.join(pattern)
            };
            // Only return a direct file match — globs are deliberately left
            // to the workspace-contract enforcement path. This keeps the
            // MCP dispatch cheap and dependency-free.
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    files_to_send.iter().find(|p| p.is_file()).cloned()
}

fn read_small_text_artifact(path: &std::path::Path) -> Option<String> {
    const MAX_INLINE_BYTES: u64 = 64 * 1024;
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_INLINE_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

#[cfg(test)]
#[cfg(feature = "api")]
mod http_limit_tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;

    struct NoDispatch;

    #[async_trait]
    impl McpSessionDispatch for NoDispatch {
        async fn run_session(
            &self,
            _: &str,
            _: &Value,
            _: &dyn SessionLifecycleObserver,
        ) -> Result<McpSessionOutcome, McpServerError> {
            unreachable!("the gate answers before rmcp dispatches")
        }
    }

    // #1598: trickled headers/bodies cannot pin a slot, and slots are capped.
    #[tokio::test]
    async fn slow_clients_time_out_and_connections_are_capped() {
        let limits = HttpLimits {
            header_read: Duration::from_secs(1),
            body_read: Duration::from_millis(300),
            max_connections: 1,
        };
        let server = McpServer::new(Arc::new(NoDispatch), Arc::new(TaskSupervisor::new()));
        let (app, _cancel) = mcp_http_router(server, "t".into(), false, limits.body_read);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve_mcp_connections(
            listener,
            app,
            limits,
            std::future::pending(),
        ));

        async fn send(addr: std::net::SocketAddr, request: &str) -> TcpStream {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            stream
        }
        async fn reply(stream: &mut TcpStream, wait: Duration) -> Option<String> {
            let mut buf = [0; 64];
            let n = tokio::time::timeout(wait, stream.read(&mut buf))
                .await
                .ok()?;
            Some(String::from_utf8_lossy(&buf[..n.unwrap_or(0)]).into_owned())
        }
        let head = "POST / HTTP/1.1\r\nHost: localhost\r\n";
        // A silent connection holds the only slot, so a complete request queues;
        // its 401 closes the connection, freeing the slot for the next client.
        let mut stalled = send(addr, "").await;
        let mut queued = send(addr, &format!("{head}\r\n")).await;
        let early = reply(&mut queued, Duration::from_millis(300)).await;
        assert_eq!(early, None, "second connection served past the cap");
        let closed = reply(&mut stalled, Duration::from_secs(5)).await;
        assert!(closed.is_some(), "silent connection was never timed out");
        let queued = reply(&mut queued, Duration::from_secs(5)).await.unwrap();
        assert!(queued.starts_with("HTTP/1.1 401"), "{queued}");
        // A trickled body is answered 408 instead of holding the slot.
        let auth = "Authorization: Bearer t\r\nContent-Length: 9\r\n\r\n{";
        let mut slow_body = send(addr, &format!("{head}{auth}")).await;
        let timed_out = reply(&mut slow_body, Duration::from_secs(5)).await.unwrap();
        assert!(timed_out.starts_with("HTTP/1.1 408"), "{timed_out}");
    }
}
