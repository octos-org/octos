use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

use async_trait::async_trait;
use octos_kernel::{Budget, Failure, Output, Tools};
pub use octos_kernel::{TurnError, TurnEvent, TurnResult};
use octos_llm::{Effort, LlmProvider, Message, Options, ToolCall, ToolSpec, Usage};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    McpManager,
    board::{BoardHandle, tools::BoardTools},
    context,
    exec::Commands,
    memory::{MemoryHandle, MemoryTools},
    tools, workflow,
    workspace::Workspace,
};

const DEFAULT_PROMPT: &str = "You are an agent working in the workspace specified in <environment>. \
When the user selects a skill, read its instructions first and use its workflow for the requested work. \
When the user revises the task, follow the latest instruction where it conflicts with earlier requests. Preserve completed deliverables. Continue only for outstanding user requirements. \
When starting a workflow, decide whether success will satisfy the request. Plan follow-up actions only for additional user requirements. Reuse completed deliverables directly and report any limitations. \
For coding tasks, inspect only the relevant files and symbols needed to understand the task—batching independent read-only calls—then move promptly to a minimal working implementation. \
Prefer targeted edits for existing code; batch related edits together (via `edit_file` `edits`, a multi-file `apply_patch`, or multiple edit calls in one turn) and include the targeted build or test call in the same turn when practical—check that every edit succeeded before relying on a passing test. \
Run targeted builds or tests for affected packages first; when a check fails, diagnose the root cause and fix every reported defect before re-running. \
If external network or registry access is unavailable, do not retry it—solve the task locally. \
Before finishing, verify the final deliverables through their real entry points from a clean state (checking edge cases, relevant tests, and reference outputs when available). When optimization is explicitly requested, measure baseline and updated performance on the same inputs while preserving correctness, and stop once requirements are met; then report concisely what changed and what you verified.";

/// Assemble the deterministic, prefix-cache-stable system prompt sent to the model.
///
/// Injects a static `<environment>` block containing only immutable session-level facts
/// (canonical workspace root, OS/architecture, executor shell, and execution mode) — never
/// timestamps, PIDs, or mutable git state — so prompt prefixes stay byte-identical across
/// turns and OASP system-root caches.
fn compose_system_prompt(
    base_prompt: &str,
    workspace_root: &Path,
    sandbox: bool,
    unrestricted_host: bool,
    instructions: &str,
) -> String {
    let raw_root = workspace_root.display().to_string();
    let safe_root = raw_root
        .replace(['\r', '\n', '\0'], " ")
        .replace("</environment>", "</_environment>");
    let mode = if sandbox {
        "sandboxed (writes confined to workspace)"
    } else if unrestricted_host {
        "unrestricted host bypass (no sandbox)"
    } else {
        "unsandboxed (workspace-confined shell cwd)"
    };
    let env_block = format!(
        "<environment>\n\
         Working directory: {safe_root}\n\
         Platform: {}/{}\n\
         Shell: {}\n\
         Execution mode: {mode}\n\
         </environment>",
        std::env::consts::OS,
        std::env::consts::ARCH,
        crate::sandbox::effective_shell_name(sandbox),
    );
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if !base_prompt.is_empty() {
        parts.push(base_prompt);
    }
    parts.push(&env_block);
    if !instructions.is_empty() {
        parts.push(instructions);
    }
    parts.join("\n\n")
}

#[derive(Clone)]
pub struct AgentConfig {
    pub system_prompt: String,
    pub context_window: usize,
    pub model: Options,
    pub max_model_calls: usize,
    pub max_images: usize,
    pub sandbox: bool,
    pub require_approval: bool,
    /// Explicit CLI-only host bypass (`--dangerously-bypass-approvals-and-sandbox`).
    /// When `true` alongside `sandbox = false`, preserves container/application env vars,
    /// allows valid external `cwd` paths in `exec_command`, and enables command spill-to-file.
    /// Always `false` by default and never set by `octos-server` (including `PermissionProfile::Full`).
    pub unrestricted_host: bool,
    /// None enables every built-in and connected MCP tool; Some restricts both to the named allowlist.
    pub tools: Option<Vec<String>>,
    /// Built-in tool names explicitly disabled for this turn (e.g. `web_search`, `web_fetch` when web access is off).
    pub disabled_tools: Vec<String>,
    pub compaction: Compaction,
    /// Ask a provider that keeps contexts between requests for one a
    /// session. Other providers have none to ask for.
    pub contexts: bool,
    /// Have the context kept ready after a turn, for the next one. Of use
    /// only where the next turn runs on the same provider.
    pub keep_between_turns: bool,
    /// Whether to append workspace/user session instructions (`AGENTS.md`,
    /// `MEMORY.md`, skills) onto `system_prompt`. Disabled in strict notebook mode.
    pub include_session_instructions: bool,
    /// Optional soft time budget per turn in seconds (`OCTOS_DEADLINE_SECS`).
    /// Inject a one-time reminder without changing the output budget by default.
    pub deadline_secs: Option<u64>,
    /// Optional per-request limit during wrap-up (OCTOS_WRAP_UP_MAX_OUTPUT_TOKENS).
    pub wrap_up_max_output_tokens: Option<u32>,
    /// Optional model-level upper limit on `max_output_tokens` (e.g., from `model_catalog.json`).
    /// Bounds automatic `MaxTokens` recovery growth so retries never overshoot a provider's API
    /// limit, while preserving explicit caller overrides above the catalog cap.
    pub max_output_tokens_cap: Option<u32>,
    /// Optional domain allowlist enabling controlled outbound HTTP/HTTPS inside sandboxed
    /// commands through a local loopback SSRF-checked proxy (`OCTOS_SANDBOX_NET_ALLOW`).
    pub sandbox_network_allowlist: Vec<String>,
    /// Optional OCI container sandbox configuration (`OCTOS_SANDBOX_BACKEND=container`),
    /// isolating `exec_command` inside per-tenant Kiri/Docker/Kata/gVisor containers.
    pub container_sandbox: Option<crate::container::ContainerSandboxConfig>,
    /// Optional command-prefix execution policy (`allow_prefixes` / `deny_prefixes`).
    /// `<workspace>/.octos/exec_policy.json` is automatically merged for `deny_prefixes` only.
    pub exec_policy: crate::exec_policy::ExecPolicyRules,
    /// Maximum consecutive read-only exploration steps before graceful wrap-up.
    /// Resets automatically whenever a mutating tool succeeds or new user input arrives.
    pub max_read_only_calls: Option<usize>,
    /// Maximum cumulative output tokens across a single turn before graceful wrap-up.
    pub max_turn_output_tokens: Option<u64>,
    /// Maximum compactions permitted within a single turn before graceful wrap-up.
    pub max_compactions_per_turn: Option<usize>,
    /// Optional cap on uninterrupted reasoning bytes per model call before emitting
    /// visible text or a tool call (`OCTOS_MAX_REASONING_BYTES`, unset by default).
    /// By default, model reasoning is governed by `max_output_tokens`, `effort`,
    /// periodic repetition detection, and turn-level budgets rather than a fixed byte cap.
    pub max_reasoning_bytes_per_call: Option<usize>,
    /// Optional cap on uninterrupted wall-clock seconds spent in reasoning before emitting
    /// visible text or a tool call (`OCTOS_MAX_REASONING_SECS`, unset by default).
    pub max_reasoning_secs_per_call: Option<u64>,
}

/// What is done about a session that no longer fits the context window.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Compaction {
    /// Older messages are cut down in place; no model call.
    Trim,
    /// The model writes an anti-amnesia summary of the older part; see `summary`.
    #[default]
    Summary,
}

impl AgentConfig {
    /// A role may choose its effort unless the parent has disabled reasoning,
    /// including after recovery from an interrupted or truncated request.
    pub(crate) fn worker_model(&self, effort: Option<Effort>, reasoning_off: bool) -> Options {
        let mut model = self.model.clone();
        model.effort = if reasoning_off {
            Some(Effort::Off)
        } else {
            effort.or(model.effort)
        };
        model
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        let limits = octos_llm::ModelLimits::default();
        Self {
            system_prompt: DEFAULT_PROMPT.into(),
            context_window: limits.context_window,
            model: Options {
                max_output_tokens: limits.max_output_tokens,
                ..Options::default()
            },
            max_model_calls: 512,
            max_images: 20,
            sandbox: true,
            require_approval: true,
            unrestricted_host: false,
            tools: None,
            disabled_tools: Vec::new(),
            // Default to anti-amnesia Summary compaction; opt out with OCTOS_COMPACTION=trim.
            compaction: match std::env::var("OCTOS_COMPACTION").as_deref() {
                Ok("trim") => Compaction::Trim,
                _ => Compaction::Summary,
            },
            // OCTOS_CONTEXTS=0 sends every request whole, as before.
            contexts: std::env::var("OCTOS_CONTEXTS").as_deref() != Ok("0"),
            keep_between_turns: true,
            include_session_instructions: true,
            deadline_secs: std::env::var("OCTOS_DEADLINE_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&s| s > 0),
            wrap_up_max_output_tokens: std::env::var("OCTOS_WRAP_UP_MAX_OUTPUT_TOKENS")
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .filter(|&n| n > 0),
            max_output_tokens_cap: None,
            sandbox_network_allowlist: crate::exec::net_proxy::allowlist_from_env(),
            container_sandbox: crate::container::ContainerSandboxConfig::from_env(),
            exec_policy: crate::exec_policy::ExecPolicyRules::default(),
            max_read_only_calls: Some(40),
            max_turn_output_tokens: Some(524_288),
            max_compactions_per_turn: Some(12),
            max_reasoning_bytes_per_call: std::env::var("OCTOS_MAX_REASONING_BYTES")
                .ok()
                .and_then(|raw| raw.trim().parse::<usize>().ok())
                .filter(|&n| n > 0),
            max_reasoning_secs_per_call: std::env::var("OCTOS_MAX_REASONING_SECS")
                .ok()
                .and_then(|raw| raw.trim().parse::<u64>().ok())
                .filter(|&n| n > 0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserQuestion {
    pub id: String,
    pub question: String,
    pub options: Vec<String>,
    pub multi_select: bool,
}

#[async_trait]
pub trait ApprovalSink: Send + Sync {
    async fn approve(&self, call: &ToolCall, workspace: &Path) -> bool;
}

#[async_trait]
pub trait QuestionSink: Send + Sync {
    async fn ask(&self, questions: Vec<UserQuestion>) -> Option<Value>;
}

pub trait Hook: Send + Sync {
    fn event(&self, _event: TurnEvent) {}
    fn pending_input(&self) -> Option<&crate::PendingInput> {
        None
    }
    fn on_input(&self, _text: &str) {}
    fn on_follow_up(&self, _text: &str) {}
    fn follow_up_mode(&self) -> octos_kernel::QueueDeliveryMode {
        octos_kernel::QueueDeliveryMode::OneAtATime
    }
    fn approvals(&self) -> Option<&dyn ApprovalSink> {
        None
    }
    fn questions(&self) -> Option<&dyn QuestionSink> {
        None
    }
}

/// Optional resolver mapping a requested subagent model name to a configured provider.
pub type SubagentModelResolver = Arc<dyn Fn(&str) -> Option<Arc<dyn LlmProvider>> + Send + Sync>;

impl Hook for () {}

pub struct Session {
    pub(crate) workspace: Workspace,
    pub(crate) commands: Commands,
    history: Vec<Message>,
    pub usage: Usage,
    instructions: String,
    /// How many images the model has turned out to accept, once it refused some.
    vision: Mutex<Option<usize>>,
    /// Server-side context maintained by a provider supporting [`SessionControl`].
    pub(super) context: Option<Context>,
    /// Optional server-side context snapshot to seed into the provider on the next turn.
    pending_snapshot: Option<octos_llm::ContextSnapshot>,
    /// Optional provider work-group id (e.g. OASP correlated group with straggler_boost).
    group_id: Option<String>,
    /// History message indices created by [`Session::fork`] that should be pinned as
    /// OASP semantic `branch_point` anchors (`l1.5` RAM).
    fork_points: Vec<usize>,
    /// Bounded LRU file-read cache (mtime/len validated) returning `[FILE_UNCHANGED]`
    /// on redundant in-context re-reads; cleared on compaction.
    pub(crate) file_cache: Arc<tools::file_cache::FileStateCache>,
    /// Cumulative deterministic ledger of read and modified paths rendered into
    /// compacted summaries as `<read-files>` / `<modified-files>`.
    pub(crate) file_tracker: Arc<Mutex<crate::context_aging::FileTracker>>,
    /// Session-scoped bounded key-value store for `run_code` (`store`/`load`).
    pub(crate) codemode_store: Arc<crate::codemode::CodeModeStore>,
    /// Latest structured plan emitted via `update_plan` (preserved across compaction).
    pub(crate) plan: Arc<Mutex<Vec<octos_kernel::PlanItem>>>,
    /// Optional parent KV prefix `(system, declared_tools)` inherited by an OASP
    /// forked child session so `OaspProvider::reuse` hits the forked KV cache even
    /// while execution remains strictly confined to the child's allowed tools.
    pub(crate) fork_kv_prefix: Option<(String, Vec<ToolSpec>)>,
    /// Append-only list of dynamically activated MCP tool names (via `tool_search`)
    /// so subsequent steps and turns retain loaded schemas without prompt-cache churn.
    pub(crate) active_mcp_tools: Arc<Mutex<Vec<String>>>,
}

/// A context a provider keeps for a session. The provider is told to drop
/// it when the session ends.
pub(super) struct Context {
    provider: Arc<dyn LlmProvider>,
    id: String,
    /// The provider has been told already, by a caller that waited for it.
    over: bool,
}

impl Context {
    /// Tell the provider something about the context, without waiting for it.
    pub(super) fn tell(&self, what: Told) {
        let (provider, id) = (self.provider.clone(), self.id.clone());
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            let Some(control) = provider.control() else {
                return;
            };
            let _ = match what {
                Told::ToolsRun => control.hint_tool_wait(&id, TOOL_WAIT).await,
                Told::Prefetch => control.prefetch_context(&id).await,
                Told::Idle => control.pin_context(&id, IDLE).await,
                Told::Over => control.drop_context(&id).await,
            };
        });
    }
}

pub(super) enum Told {
    ToolsRun,
    Prefetch,
    Idle,
    Over,
}

/// How long the tools of a reply are taken to run, for a provider that asks.
const TOOL_WAIT: Duration = Duration::from_secs(15);
/// How long a session's context is kept ready between turns.
const IDLE: Duration = Duration::from_secs(600);

impl Drop for Context {
    fn drop(&mut self) {
        if !self.over {
            self.tell(Told::Over);
        }
    }
}

impl Session {
    pub fn new(workspace: impl AsRef<Path>) -> eyre::Result<Self> {
        Ok(Self {
            workspace: Workspace::new(workspace.as_ref())?,
            commands: Commands::default(),
            history: Vec::new(),
            usage: Usage::default(),
            instructions: String::new(),
            vision: Mutex::new(None),
            context: None,
            pending_snapshot: None,
            group_id: None,
            fork_points: Vec::new(),
            file_cache: Arc::new(tools::file_cache::FileStateCache::default()),
            file_tracker: Arc::new(Mutex::new(crate::context_aging::FileTracker::default())),
            codemode_store: Arc::new(crate::codemode::CodeModeStore::default()),
            plan: Arc::new(Mutex::new(Vec::new())),
            fork_kv_prefix: None,
            active_mcp_tools: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// End the session, kill and reap any spawned command groups, and wait until its
    /// provider has let go of the context it kept for it. Dropping a session tells the
    /// provider too, without waiting: a process about to exit may be gone before that.
    pub async fn close(mut self) -> Result<(), octos_llm::Error> {
        self.commands.stop_all_and_wait().await;
        let Some(mut context) = self.context.take() else {
            return Ok(());
        };
        context.over = true;
        match context.provider.control() {
            Some(control) => control.drop_context(&context.id).await,
            None => Ok(()),
        }
    }

    /// Snapshot the current provider-side server context, if available.
    pub fn context_snapshot(&self) -> Option<octos_llm::ContextSnapshot> {
        let context = self.context.as_ref()?;
        let control = context.provider.control()?;
        control.snapshot_context(&context.id)
    }

    /// Seed the next turn with a persisted server-side context snapshot when the
    /// loaded history length matches `snapshot.known_messages`.
    pub fn with_seeded_context(mut self, snapshot: octos_llm::ContextSnapshot) -> Self {
        self.pending_snapshot = Some(snapshot);
        self
    }

    /// Pin the provider-side context for idle retention between invocations and
    /// wait for the provider to acknowledge it, without dropping the context.
    pub async fn pin_context(&self) -> Result<(), octos_llm::Error> {
        let Some(context) = &self.context else {
            return Ok(());
        };
        match context.provider.control() {
            Some(control) => control.pin_context(&context.id, IDLE).await,
            None => Ok(()),
        }
    }

    /// Detach the provider-side context without asking the provider to drop it
    /// (for cross-process session resumption).
    pub fn detach_context(&mut self) {
        if let Some(mut context) = self.context.take() {
            context.over = true;
        }
    }

    /// Attach a provider work-group id (e.g. OASP correlated group with straggler_boost).
    pub(crate) fn with_group_id(mut self, group_id: Option<String>) -> Self {
        self.group_id = group_id;
        self
    }

    /// Fork this session's history, instructions, and (when supported by the
    /// provider) its server-side context via [`SessionControl::create_context`].
    pub async fn fork(&self) -> eyre::Result<Self> {
        let context = if let Some(parent) = &self.context
            && let Some(control) = parent.provider.control()
            && let Ok(id) = control.create_context(Some(&parent.id)).await
        {
            Some(Context {
                provider: parent.provider.clone(),
                id,
                over: false,
            })
        } else {
            None
        };
        let mut fork_points = self.fork_points.clone();
        if let Some(last_idx) = self.history.len().checked_sub(1)
            && !fork_points.contains(&last_idx)
        {
            fork_points.push(last_idx);
        }
        Ok(Self {
            workspace: Workspace::new(self.workspace.root())?
                .with_read_roots(self.workspace.read_root_paths()),
            commands: Commands::default(),
            history: self.history.clone(),
            usage: Usage::default(),
            instructions: self.instructions.clone(),
            vision: Mutex::new(*self.vision.lock().unwrap_or_else(|e| e.into_inner())),
            context,
            pending_snapshot: None,
            group_id: self.group_id.clone(),
            fork_points,
            file_cache: Arc::new(tools::file_cache::FileStateCache::default()),
            file_tracker: Arc::new(Mutex::new(
                self.file_tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            )),
            codemode_store: Arc::new(crate::codemode::CodeModeStore::default()),
            plan: Arc::new(Mutex::new(
                self.plan.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            )),
            fork_kv_prefix: self.fork_kv_prefix.clone(),
            active_mcp_tools: Arc::new(Mutex::new(
                self.active_mcp_tools
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            )),
        })
    }

    /// Grant read-only access to additional directories (such as installed skill trees)
    /// while keeping all writes strictly confined to the session workspace.
    pub fn with_read_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.workspace = self.workspace.with_read_roots(roots);
        self
    }

    pub fn with_history(mut self, history: Vec<Message>) -> Self {
        self.file_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scan_history(&history);
        seed_active_mcp_from_history(&self.active_mcp_tools, &history);
        self.history = history;
        self
    }

    /// Replace model-visible messages and retire any provider context built
    /// from the old messages. Workspace and running commands stay attached.
    pub fn replace_history(&mut self, history: Vec<Message>) {
        self.invalidate_context();
        self.file_cache.clear();
        let mut tracker = self.file_tracker.lock().unwrap_or_else(|e| e.into_inner());
        *tracker = crate::context_aging::FileTracker::default();
        tracker.scan_history(&history);
        seed_active_mcp_from_history(&self.active_mcp_tools, &history);
        self.history = history;
    }

    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = instructions.into();
        self
    }

    /// Replace session instructions (e.g. after `MEMORY.md` edit/delete) and retire
    /// any server-side KV context built from the old instructions. Returns `true`
    /// when instructions actually changed.
    pub fn set_instructions(&mut self, instructions: impl Into<String>) -> bool {
        let next = instructions.into();
        if self.instructions == next {
            return false;
        }
        self.instructions = next;
        self.invalidate_context();
        true
    }

    /// Retire the provider prefix without interrupting commands or losing history.
    pub fn invalidate_context(&mut self) {
        self.context = None;
        self.pending_snapshot = None;
    }

    pub fn history(&self) -> &[Message] {
        &self.history
    }
    pub fn plan(&self) -> Vec<octos_kernel::PlanItem> {
        self.plan.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn workspace(&self) -> &Path {
        self.workspace.root()
    }

    /// Synchronously kill all command process groups spawned in this session.
    pub fn stop_all_commands(&self) {
        self.commands.stop_all();
    }

    /// Kill all command process groups spawned in this session and wait briefly for reaping.
    pub async fn stop_all_commands_and_wait(&self) {
        self.commands.stop_all_and_wait().await;
    }
}

pub struct Agent {
    pub(crate) provider: Arc<dyn LlmProvider>,
    pub(crate) config: AgentConfig,
    pub(crate) mcp: McpManager,
    pub(crate) extra_tools: Vec<Arc<dyn Tools>>,
    pub(crate) extensions: Vec<Arc<dyn crate::extensions::AgentExtension>>,
    pub(crate) memory: Option<MemoryHandle>,
    pub(crate) board: Option<BoardHandle>,
    pub(crate) subagent_model_resolver: Option<SubagentModelResolver>,
}

impl Agent {
    pub fn new(provider: Arc<dyn LlmProvider>, config: AgentConfig) -> Self {
        Self {
            provider,
            config,
            mcp: McpManager::default(),
            extra_tools: Vec::new(),
            extensions: Vec::new(),
            memory: None,
            board: None,
            subagent_model_resolver: None,
        }
    }

    /// Run group creation and termination in the same task. The kernel can
    /// drop a tool during an RPC, approval, or worker turn. Dropping its sender
    /// must still cancel the group, even if the create reply arrives later.
    pub(crate) async fn start_work_group(
        &self,
        spec: octos_llm::WorkGroupSpec,
    ) -> (
        Option<String>,
        impl FnOnce(Option<&'static str>) -> futures::future::BoxFuture<'static, ()>,
    ) {
        let (created, ready) = tokio::sync::oneshot::channel();
        let (finish, decision) = tokio::sync::oneshot::channel::<Option<&'static str>>();
        let task = self.config.contexts.then(|| {
            let provider = self.provider.clone();
            tokio::spawn(async move {
                let Some(control) = provider.control() else {
                    return;
                };
                let Ok(Some(id)) = control.create_work_group_with_spec(spec).await else {
                    return;
                };
                let _ = created.send(id.clone());
                let close = match decision.await {
                    Ok(None) => control.seal_work_group(&id),
                    Ok(reason) => control.cancel_work_group(&id, reason),
                    Err(_) => control.cancel_work_group(&id, Some("turn cancelled")),
                };
                let _ = tokio::time::timeout(Duration::from_secs(5), close).await;
            })
        });
        let group_id = ready.await.ok();
        (group_id, move |reason| {
            let _ = finish.send(reason);
            Box::pin(async move {
                if let Some(task) = task {
                    let _ = task.await;
                }
            })
        })
    }

    pub fn with_extension(mut self, ext: Arc<dyn crate::extensions::AgentExtension>) -> Self {
        self.extensions.push(ext);
        self
    }

    pub fn with_extensions(
        mut self,
        exts: Vec<Arc<dyn crate::extensions::AgentExtension>>,
    ) -> Self {
        self.extensions.extend(exts);
        self
    }

    pub fn with_subagent_model_resolver(mut self, resolver: SubagentModelResolver) -> Self {
        self.subagent_model_resolver = Some(resolver);
        self
    }

    pub fn with_mcp(mut self, mcp: McpManager) -> Self {
        self.mcp = mcp;
        self
    }

    pub fn with_tools(mut self, tools: Arc<dyn Tools>) -> Self {
        self.extra_tools.push(tools);
        self
    }

    pub fn with_memory(mut self, memory: MemoryHandle) -> Self {
        self.memory = Some(memory);
        self
    }

    pub fn with_board(mut self, board: BoardHandle) -> Self {
        self.board = Some(board);
        self
    }

    pub async fn turn(
        &self,
        session: &mut Session,
        prompt: impl Into<String>,
        hook: &dyn Hook,
        cancel: &CancellationToken,
    ) -> Result<TurnResult, TurnError> {
        self.turn_blocks(
            session,
            vec![octos_llm::Block::Text {
                text: prompt.into(),
            }],
            hook,
            cancel,
        )
        .await
    }

    /// Run a turn with multimodal user content `blocks` (e.g. text + attached images).
    pub async fn turn_blocks(
        &self,
        session: &mut Session,
        blocks: Vec<octos_llm::Block>,
        hook: &dyn Hook,
        cancel: &CancellationToken,
    ) -> Result<TurnResult, TurnError> {
        let start_history_len = session.history.len();
        let budget = Budget::new(self.config.max_model_calls)
            .with_read_only_limit(self.config.max_read_only_calls)
            .with_max_output_tokens(self.config.max_turn_output_tokens)
            .with_deadline_duration(self.config.deadline_secs.map(Duration::from_secs))
            .with_max_compactions(self.config.max_compactions_per_turn);
        let result = self
            .run(session, blocks, hook, cancel, false, &budget)
            .await;
        // Reap any turn-scoped foreground commands (including auto-yielded ones) on both
        // normal completion and cancellation; explicit `background=true` daemons survive.
        session.commands.stop_foreground_and_wait().await;
        if let Err((code, _)) = &result {
            // Keep session history structurally valid after a failed or interrupted turn:
            // - If the turn failed before any assistant/tool step was committed, drop the
            //   unanswered user turn so follow-ups do not stack consecutive User messages.
            // - If tool rounds ran and left a trailing User(ToolResult) or steered User
            //   message, close the turn with a concise Assistant boundary marker while
            //   keeping all paired ToolCall/ToolResult history intact.
            // Retire any server-side KV continuation context so the next turn does not
            // replay against a stale or mismatched prefix.
            if session.history.len() == start_history_len + 1
                && session
                    .history
                    .last()
                    .is_some_and(|m| m.role == octos_llm::Role::User)
            {
                session.history.truncate(start_history_len);
            } else if session.history.len() > start_history_len
                && session
                    .history
                    .last()
                    .is_some_and(|m| m.role == octos_llm::Role::User)
            {
                session.history.push(octos_llm::Message::text(
                    octos_llm::Role::Assistant,
                    format!("[Previous turn stopped before final response: {code}]"),
                ));
            }
            session.invalidate_context();
        } else if let (true, Some(context)) = (self.config.keep_between_turns, &session.context) {
            // Another turn may follow after a while.
            context.tell(Told::Idle);
        }
        let usage = budget.usage();
        session.usage += usage;
        let result = result
            .map(|text| TurnResult { text, usage })
            .map_err(|(code, message)| TurnError {
                code,
                message,
                usage,
            });
        hook.event(TurnEvent::Terminal {
            result: result.clone(),
        });
        result
    }

    /// One run of the kernel loop with this product's tools and policy
    /// attached. A subagent is the same with `child` set: no subagent tool of
    /// its own, and a share of the parent's budget.
    async fn run(
        &self,
        session: &mut Session,
        blocks: Vec<octos_llm::Block>,
        hook: &dyn Hook,
        cancel: &CancellationToken,
        child: bool,
        budget: &Budget,
    ) -> Result<String, Failure> {
        self.run_with_overrides(
            session, blocks, hook, cancel, child, budget, None, None, None, None, None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_with_overrides(
        &self,
        session: &mut Session,
        blocks: Vec<octos_llm::Block>,
        hook: &dyn Hook,
        cancel: &CancellationToken,
        child: bool,
        budget: &Budget,
        mcp_override: Option<&McpManager>,
        tools_override: Option<&[String]>,
        model_override: Option<Options>,
        board_override: Option<&BoardHandle>,
        provider_override: Option<Arc<dyn LlmProvider>>,
    ) -> Result<String, Failure> {
        let Session {
            workspace,
            commands,
            history,
            instructions,
            vision,
            context,
            pending_snapshot,
            group_id,
            fork_points,
            file_cache,
            file_tracker,
            codemode_store,
            plan,
            fork_kv_prefix,
            active_mcp_tools,
            ..
        } = session;
        let active_provider = provider_override.unwrap_or_else(|| self.provider.clone());
        let vision = &*vision;
        let active_mcp = mcp_override.unwrap_or(&self.mcp);
        let active_board = board_override.or(self.board.as_ref());
        let intersected_tools =
            intersect_tool_allowlist(self.config.tools.as_deref(), tools_override);
        let active_tools = intersected_tools.as_deref();
        let mut session_instructions = if self.config.include_session_instructions {
            instructions.clone()
        } else {
            String::new()
        };
        for ext in &self.extensions {
            if let Some(append) = ext.before_agent_start(workspace.root()) {
                if !session_instructions.is_empty() {
                    session_instructions.push_str("\n\n");
                }
                session_instructions.push_str(&append);
            }
        }
        // Defer full MCP JSON schemas when > MCP_DEFER_THRESHOLD tools are connected
        // without an explicit narrow allowlist, keeping Turn-1 prompt tokens small.
        let mcp_deferred = active_tools.is_none()
            && !crate::codemode::tool_disabled(&self.config.disabled_tools, "tool_search")
            && active_mcp.eligible_count(active_tools, &self.config.disabled_tools)
                > MCP_DEFER_THRESHOLD;
        if mcp_deferred {
            let catalog =
                active_mcp.catalog_summary(active_tools, &self.config.disabled_tools);
            if !catalog.is_empty() {
                if !session_instructions.is_empty() {
                    session_instructions.push_str("\n\n");
                }
                session_instructions.push_str(&catalog);
            }
        }
        let mut system = compose_system_prompt(
            &self.config.system_prompt,
            workspace.root(),
            self.config.sandbox,
            self.config.unrestricted_host,
            session_instructions.as_str(),
        );
        let mut specs = tools::specs(active_tools, child);
        if !self.config.disabled_tools.is_empty() {
            specs.retain(|spec| !self.config.disabled_tools.iter().any(|d| d == &spec.name));
        }
        // When an MCP connector (e.g. `octos-web-tools`) already provides a dedicated
        // multi-engine `mcp__*__web_search` tool and no API key is configured for the
        // built-in DuckDuckGo fallback, hide the shadowed built-in `web_search` so the
        // model consistently calls the real MCP search tool.
        let has_builtin_search_key = std::env::var("OCTOS_SEARCH_API_URL")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
            || std::env::var("BRAVE_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
            || std::env::var("TAVILY_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
        if !has_builtin_search_key
            && active_mcp
                .specs()
                .iter()
                .any(|s| s.name.ends_with("__web_search"))
        {
            specs.retain(|spec| spec.name != "web_search");
        }
        let mut subagent_specs = Vec::new();
        specs.retain(|spec| {
            if matches!(spec.name.as_str(), "subagent" | "subagent_batch") {
                subagent_specs.push(spec.clone());
                false
            } else {
                true
            }
        });
        let parent_snapshot = (!subagent_specs.is_empty()).then(|| {
            Arc::new(Mutex::new(subagent::ParentForkSnapshot {
                history: history.clone(),
                context_id: context.as_ref().map(|c| c.id.clone()),
                system: system.clone(),
                declared: Vec::new(),
                file_tracker: file_tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            }))
        });
        let reasoning_off = AtomicBool::default();
        let subagent = (!subagent_specs.is_empty()).then(|| Subagent {
            reasoning_off: &reasoning_off,
            specs: subagent_specs,
            agent: self,
            workspace: workspace.root(),
            read_roots: workspace.read_root_paths(),
            instructions,
            host: hook,
            budget,
            parent_snapshot: parent_snapshot
                .clone()
                .expect("parent_snapshot initialized when subagent enabled"),
            semaphore: Arc::new(tokio::sync::Semaphore::new(
                subagent::MAX_SUBAGENT_CONCURRENCY,
            )),
        });
        let driver_infos = active_mcp.workflow_driver_infos();
        let workflow_runner = (!child && !driver_infos.is_empty())
            .then(|| active_tools.is_none_or(|allowed| allowed.iter().any(|n| n == "workflow_run")))
            .filter(|&allowed| allowed)
            .map(|_| workflow::WorkflowRunner {
                spec: tools::workflow_run_spec(&driver_infos),
                drivers: driver_infos,
                reasoning_off: &reasoning_off,
                reply_only: Default::default(),
                agent: self,
                workspace: workspace.root(),
                read_roots: workspace.read_root_paths(),
                instructions,
                host: hook,
                budget,
            });
        let ask_user = hook
            .questions()
            .filter(|_| !child)
            .filter(|_| {
                active_tools.is_none_or(|allowed| allowed.iter().any(|name| name == "ask_user"))
            })
            .map(|sink| AskUser {
                spec: tools::ask_user_spec(),
                sink,
            });
        let plan_tool = (!child
            && active_tools.is_none_or(|allowed| allowed.iter().any(|name| name == "update_plan")))
        .then(|| tools::plan::PlanTool {
            spec: tools::plan::update_plan_spec(),
            plan: plan.clone(),
            host: hook,
        });
        let builtin = Builtin {
            specs,
            workspace,
            commands,
            vision,
            config: &self.config,
            allow_unknown: active_tools.is_none(),
            file_cache: file_cache.clone(),
        };
        let memory_tools = self.memory.as_ref().map(|handle| MemoryTools {
            handle,
            allowed: active_tools,
        });
        let board_tools = active_board.map(|handle| BoardTools {
            handle,
            allowed: active_tools,
        });
        let codemode_allowed = crate::codemode::CodeModeTool::resolve_allowed(
            active_tools,
            &self.config.disabled_tools,
            active_board.is_some(),
            self.memory.is_some(),
            Some(active_mcp),
        );
        let codemode_tool = (!codemode_allowed.is_empty()
            && active_tools.is_none_or(|allowed| allowed.iter().any(|name| name == "run_code")))
        .then(|| crate::codemode::CodeModeTool {
            workspace,
            commands,
            sandbox: self.config.sandbox,
            unrestricted_host: self.config.unrestricted_host,
            file_tracker: file_tracker.clone(),
            store: codemode_store.clone(),
            board: active_board,
            memory: self.memory.as_ref(),
            mcp: Some(active_mcp),
            allowed_tools: codemode_allowed,
        });
        let mcp = McpTools {
            disabled: &self.config.disabled_tools,
            mcp: active_mcp,
            workspace,
            allowed: active_tools,
            deferred: mcp_deferred,
            active: active_mcp_tools.clone(),
        };
        let ext_tools = crate::extensions::ExtensionTools {
            extensions: &self.extensions,
            allowed: active_tools,
        };
        let mut tools: Vec<&dyn Tools> = vec![&builtin];
        tools.extend(memory_tools.as_ref().map(|m| m as &dyn Tools));
        tools.extend(board_tools.as_ref().map(|b| b as &dyn Tools));
        tools.extend(codemode_tool.as_ref().map(|c| c as &dyn Tools));
        tools.extend(subagent.as_ref().map(|subagent| subagent as &dyn Tools));
        tools.extend(workflow_runner.as_ref().map(|runner| runner as &dyn Tools));
        tools.extend(ask_user.as_ref().map(|ask_user| ask_user as &dyn Tools));
        tools.extend(plan_tool.as_ref().map(|plan_tool| plan_tool as &dyn Tools));
        tools.push(&mcp);
        if !self.extensions.is_empty() {
            tools.push(&ext_tools);
        }
        for extra in &self.extra_tools {
            if active_tools.is_none_or(|allowed| {
                extra
                    .specs()
                    .iter()
                    .any(|spec| allowed.iter().any(|name| name == &spec.name))
            }) {
                tools.push(extra.as_ref());
            }
        }
        let mut declared: Vec<ToolSpec> = tools.iter().flat_map(|tools| tools.specs()).collect();
        let mut request_tools: Option<Vec<ToolSpec>> = None;
        if let Some((parent_system, parent_declared)) = fork_kv_prefix.as_ref()
            && context.is_some()
        {
            system = parent_system.clone();
            declared = parent_declared.clone();
            request_tools = Some(parent_declared.clone());
        }

        // A context of this provider, for a provider that keeps contexts.
        let held = context.as_ref();
        if !held.is_some_and(|held| Arc::ptr_eq(&held.provider, &active_provider)) {
            *context = None;
            let control = active_provider.control().filter(|_| self.config.contexts);
            if let Some(control) = control {
                let created = if child {
                    match control
                        .create_context_with_system_root(&system, &declared)
                        .await
                    {
                        Ok(Some(id)) => Ok(id),
                        Ok(None) | Err(_) => control.create_context(None).await,
                    }
                } else {
                    control.create_context(None).await
                };
                if let Ok(id) = created {
                    if let Some(gid) = group_id.as_deref() {
                        control.bind_context_group(&id, gid);
                    }
                    *context = Some(Context {
                        provider: active_provider.clone(),
                        id,
                        over: false,
                    });
                }
            }
        }
        if let Some(snap_lock) = &parent_snapshot {
            let mut snap = snap_lock.lock().unwrap_or_else(|e| e.into_inner());
            snap.context_id = context.as_ref().map(|c| c.id.clone());
            snap.declared = declared.clone();
        }
        if let Some(snapshot) = pending_snapshot.take()
            && !child
            && history.len() == snapshot.known_messages
            && let Some(ctx) = context.as_ref()
            && let Some(control) = active_provider.control()
        {
            control.seed_context(
                &ctx.id,
                snapshot,
                system.clone(),
                declared.clone(),
                history.clone(),
            );
            // Warm cold L2/L3 KV anchors back into L1 HBM while preparing the turn.
            ctx.tell(Told::Prefetch);
        }
        let context = &*context;
        let fixed = context::estimate_text(&system)
            + declared
                .iter()
                .map(|s| context::estimate_text(&s.parameters.to_string()) + 24)
                .sum::<usize>();
        let mut active_model = model_override.unwrap_or_else(|| self.config.model.clone());
        // Small windows must bound the actual request as well as the history reserve.
        if let Some(limit) = small_window_output_limit(self.config.context_window, fixed) {
            active_model.max_output_tokens = active_model.max_output_tokens.min(limit);
        }
        let mut effective_exec_policy =
            crate::exec_policy::ExecPolicyRules::load(workspace.root(), None);
        effective_exec_policy.merge(self.config.exec_policy.clone());
        let policy = Policy {
            reasoning_off: &reasoning_off,
            config: &self.config,
            host: hook,
            workspace: workspace.root(),
            system: &system,
            vision,
            fixed,
            provider: active_provider.clone(),
            context: context.as_ref(),
            budget,
            cancel,
            file_cache: file_cache.clone(),
            file_tracker: file_tracker.clone(),
            plan: plan.clone(),
            extensions: &self.extensions,
            exec_policy: effective_exec_policy,
            parent_snapshot,
            state: Mutex::new(State {
                task: history.len(),
                base_model: active_model.clone(),
                model: active_model.clone(),
                image_limit: vision
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .unwrap_or(self.config.max_images),
                started_at: Some(std::time::Instant::now()),
                deadline_nudged: false,
                fork_points: fork_points.clone(),
                ..State::default()
            }),
        };
        let mut hooks: Vec<&dyn octos_kernel::Hook> = vec![&policy];
        if let Some(runner) = &workflow_runner {
            hooks.push(runner);
        }
        let kernel = octos_kernel::Agent {
            provider: &*active_provider,
            system: system.clone(),
            options: active_model,
            tools,
            request_tools,
            hooks,
            context: context.as_ref().map(|context| context.id.clone()),
        };
        let result = kernel.run_blocks(history, blocks, cancel, budget).await;
        let pending = {
            let mut state = policy.state.lock().unwrap_or_else(|e| e.into_inner());
            *fork_points = std::mem::take(&mut state.fork_points);
            state.bg_summary.take()
        };
        if let Some(bg) = pending {
            bg.handle.abort();
            let _ = bg.handle.await;
        }
        result
    }
}

/// Intersect an optional per-worker tool allowlist override with the parent agent's
/// configured tool allowlist so overrides can only narrow (never widen) capabilities.
pub(crate) fn intersect_tool_allowlist(
    parent: Option<&[String]>,
    override_tools: Option<&[String]>,
) -> Option<Vec<String>> {
    match (parent, override_tools) {
        (None, None) => None,
        (Some(p), None) => Some(p.to_vec()),
        (None, Some(o)) => Some(o.to_vec()),
        (Some(p), Some(o)) => Some(
            o.iter()
                .filter(|tool| p.iter().any(|allowed| allowed == *tool))
                .cloned()
                .collect(),
        ),
    }
}

/// The tools of this crate: files, search, patches and commands in the workspace.
struct Builtin<'a> {
    specs: Vec<ToolSpec>,
    workspace: &'a Workspace,
    commands: &'a Commands,
    vision: &'a Mutex<Option<usize>>,
    config: &'a AgentConfig,
    allow_unknown: bool,
    file_cache: Arc<tools::file_cache::FileStateCache>,
}

#[async_trait]
impl Tools for Builtin<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.clone()
    }

    /// With no tool list configured, a name nothing declares is still asked
    /// about and then reported as unknown, as it was before the split.
    fn accepts(&self, name: &str) -> bool {
        if self.config.disabled_tools.iter().any(|d| d == name) {
            return false;
        }
        self.allow_unknown
            && !matches!(
                name,
                "subagent"
                    | "subagent_batch"
                    | "ask_user"
                    | "update_plan"
                    | "workflow_run"
                    | "run_code"
                    | "memory_search"
                    | "memory_load"
                    | "memory_note"
                    | "record_memory_use"
                    | "board_post"
                    | "board_read"
                    | "board_task_create"
                    | "board_task_list"
                    | "board_task_claim"
                    | "board_task_update"
                    | "peer_spawn"
                    | "peer_fork"
                    | "peer_send_input"
                    | "peer_list"
                    | "peer_gather"
                    | "peer_respond"
                    | "peer_close"
                    | "peer_reopen"
                    | "goal_create"
                    | "goal_list"
                    | "goal_update"
                    | "goal_delete"
                    | "tool_search"
            )
    }

    fn read_only(&self, call: &ToolCall) -> bool {
        tools::read_only(call)
    }

    fn mutates_state(&self, call: &ToolCall) -> bool {
        if tools::read_only(call) {
            return false;
        }
        if call.name == "exec_command"
            && let Some(cmd) = call
                .arguments
                .get("cmd")
                .and_then(Value::as_str)
                .or_else(|| call.arguments.get("command").and_then(Value::as_str))
            && stall::is_read_only_shell_command(cmd)
        {
            return false;
        }
        true
    }

    async fn run(&self, call: &ToolCall, _cancel: &CancellationToken) -> Output {
        let images = self
            .vision
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or(self.config.max_images)
            > 0;
        let run = tools::run_with_policy_and_network(
            self.workspace,
            self.commands,
            call,
            self.config.sandbox,
            self.config.unrestricted_host,
            &self.config.sandbox_network_allowlist,
            self.config.container_sandbox.as_ref(),
            images,
            Some(self.file_cache.clone()),
        );
        let out = tools::output(run.await);
        tools::spill::apply_spill_to_output(self.workspace, &call.name, out)
    }
}

/// When more than this many MCP tools are connected (and no narrow allowlist is set),
/// switch MCP schemas to deferred on-demand loading via `tool_search`.
const MCP_DEFER_THRESHOLD: usize = 10;

fn seed_active_mcp_from_history(active: &Arc<Mutex<Vec<String>>>, history: &[Message]) {
    let mut list = active.lock().unwrap_or_else(|e| e.into_inner());
    for msg in history {
        for block in &msg.blocks {
            if let octos_llm::Block::ToolCall(call) = block
                && call.name.starts_with("mcp__")
                && !list.iter().any(|existing| existing == &call.name)
            {
                list.push(call.name.clone());
            }
        }
    }
}

fn tool_search_spec() -> ToolSpec {
    ToolSpec {
        name: "tool_search".into(),
        description: "Search connected MCP tools and load their full parameter schemas into \
             this session so you can call them on the next step. Pass `query` (keywords like \
             \"gmail send\" or \"calendar events\"), `server` (connector name like \
             \"google-calendar-mcp\"), and/or exact `names`."
            .into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search keywords matching server name, tool name, or description."
                },
                "server": {
                    "type": "string",
                    "description": "Optional MCP server/connector name filter."
                },
                "names": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional exact MCP tool names (`mcp__server__tool` or `remote_name`)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 25,
                    "description": "Maximum tools to load (default 10, max 25)."
                }
            }
        }),
    }
}

/// Connected MCP tools filtered by `AgentConfig::tools` when an allowlist is set.
/// In deferred mode (`deferred == true`), exposes `tool_search`, core `web_search`/`web_fetch`,
/// and any MCP tools activated in `active` during this session.
struct McpTools<'a> {
    disabled: &'a [String],
    mcp: &'a McpManager,
    workspace: &'a Workspace,
    allowed: Option<&'a [String]>,
    deferred: bool,
    active: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Tools for McpTools<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        if !self.deferred {
            let mut specs = self.mcp.specs();
            specs.retain(|spec| !crate::codemode::tool_disabled(self.disabled, &spec.name));
            if let Some(allowed) = self.allowed {
                specs.retain(|spec| allowed.contains(&spec.name));
            }
            return specs;
        }
        let mut specs = vec![tool_search_spec()];
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for web in self.mcp.eager_web_specs(self.allowed, self.disabled) {
            if seen.insert(web.name.clone()) {
                specs.push(web);
            }
        }
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        for name in active.iter() {
            if !seen.contains(name)
                && let Some(spec) = self.mcp.eligible_spec(name, self.allowed, self.disabled)
            {
                seen.insert(spec.name.clone());
                specs.push(spec);
            }
        }
        specs
    }

    fn accepts(&self, name: &str) -> bool {
        if self.deferred && name == "tool_search" {
            return true;
        }
        self.mcp.has_eligible_tool(name, self.allowed, self.disabled)
    }

    fn read_only(&self, call: &ToolCall) -> bool {
        if call.name == "tool_search" {
            return true;
        }
        self.mcp.is_read_only(&call.name)
    }

    async fn run(&self, call: &ToolCall, cancel: &CancellationToken) -> Output {
        if call.name == "tool_search" {
            let query = call.arguments.get("query").and_then(Value::as_str);
            let server = call.arguments.get("server").and_then(Value::as_str);
            let names: Vec<String> = call
                .arguments
                .get("names")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let limit = call
                .arguments
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(10);
            let matched = self.mcp.search(
                query,
                server,
                &names,
                limit,
                self.allowed,
                self.disabled,
            );
            if matched.is_empty() {
                return Output::ok(
                    "No matching MCP tools found. Try broader keywords or specify `server` from `<mcp-tools>`.",
                );
            }
            {
                let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
                for spec in &matched {
                    if !active.iter().any(|existing| existing == &spec.name) {
                        active.push(spec.name.clone());
                    }
                }
            }
            let mut lines = vec![format!(
                "Loaded {} MCP tool schema(s). They are now active and callable directly:",
                matched.len()
            )];
            for spec in matched {
                let first_line = spec
                    .description
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim();
                let short_desc: String = first_line.chars().take(160).collect();
                if short_desc.is_empty() {
                    lines.push(format!("- `{}`", spec.name));
                } else {
                    lines.push(format!("- `{}`: {short_desc}", spec.name));
                }
            }
            return Output::ok(lines.join("\n"));
        }

        if crate::codemode::tool_disabled(self.disabled, &call.name)
            || self
                .allowed
                .is_some_and(|allowed| !allowed.contains(&call.name))
        {
            return Output::error("tool is unavailable");
        }
        if self.deferred {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if !active.iter().any(|existing| existing == &call.name) {
                active.push(call.name.clone());
            }
        }
        let out = self.mcp.run(call, cancel).await;
        tools::spill::apply_spill_to_output(self.workspace, &call.name, out)
    }
}

/// Interactive `ask_user` tool backed by [`QuestionSink`].
///
/// Kept non-`read_only` so multiple `ask_user` calls in one batch execute serially,
/// while exempted from file/command approval prompts in [`Policy::permit`].
struct AskUser<'a> {
    spec: ToolSpec,
    sink: &'a dyn QuestionSink,
}

#[async_trait]
impl Tools for AskUser<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![self.spec.clone()]
    }

    async fn run(&self, call: &ToolCall, cancel: &CancellationToken) -> Output {
        let questions = match tools::parse_user_questions(&call.arguments) {
            Ok(questions) => questions,
            Err(err) => return Output::error(err.to_string()),
        };
        let answer = tokio::select! {
            _ = cancel.cancelled() => None,
            ans = self.sink.ask(questions) => ans,
        };
        match answer {
            Some(answers) => {
                let text =
                    serde_json::to_string_pretty(&answers).unwrap_or_else(|_| answers.to_string());
                tools::Output::text(text).into()
            }
            None => Output::error("user question cancelled or unavailable"),
        }
    }
}

/// Parse a reasoning effort level string (`off`/`none`/`low`/`medium`/`med`/`high`/`max`/`xhigh`).
pub fn parse_effort(raw: Option<&str>) -> Option<Effort> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some(Effort::Off),
        "low" => Some(Effort::Low),
        "medium" | "med" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "max" | "xhigh" => Some(Effort::Max),
        _ => None,
    }
}

mod policy;
pub(crate) mod stall;
pub(crate) mod subagent;

use policy::{Policy, State, small_window_output_limit};
pub(crate) use stall::is_read_only_shell_prefix;
pub(crate) use subagent::BudgetShare;
use subagent::Subagent;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_loops;
#[cfg(test)]
mod tests_recovery;
