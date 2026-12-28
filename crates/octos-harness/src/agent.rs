use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use async_trait::async_trait;
use octos_kernel::{Budget, Failure, Output, Recover, Tools};
pub use octos_kernel::{TurnError, TurnEvent, TurnResult};
use octos_llm::{
    Effort, Error, LlmProvider, Message, Options, StopReason, ToolCall, ToolSpec, Usage,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    McpManager, context,
    exec::Commands,
    memory::{MemoryHandle, MemoryTools},
    summary, tools, workflow,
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
}

/// What is done about a session that no longer fits the context window.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Compaction {
    /// Older messages are cut down in place; no model call.
    #[default]
    Trim,
    /// The model writes a summary of the older part; see `summary`.
    Summary,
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
            // For comparing the two on the same build: OCTOS_COMPACTION=summary.
            compaction: match std::env::var("OCTOS_COMPACTION").as_deref() {
                Ok("summary") => Compaction::Summary,
                _ => Compaction::Trim,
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
    fn approvals(&self) -> Option<&dyn ApprovalSink> {
        None
    }
    fn questions(&self) -> Option<&dyn QuestionSink> {
        None
    }
}

impl Hook for () {}

pub struct Session {
    pub(crate) workspace: Workspace,
    pub(crate) commands: Commands,
    history: Vec<Message>,
    pub usage: Usage,
    instructions: String,
    /// How many images the model has turned out to accept, once it refused some.
    vision: Mutex<Option<usize>>,
    context: Option<Context>,
    /// Optional server-side context snapshot to seed into the provider on the next turn.
    pending_snapshot: Option<octos_llm::ContextSnapshot>,
    /// Optional provider work-group id (e.g. OASP correlated group with straggler_boost).
    group_id: Option<String>,
    /// History message indices created by [`Session::fork`] that should be pinned as
    /// OASP semantic `branch_point` anchors (`l1.5` RAM).
    fork_points: Vec<usize>,
}

/// A context a provider keeps for a session. The provider is told to drop
/// it when the session ends.
struct Context {
    provider: Arc<dyn LlmProvider>,
    id: String,
    /// The provider has been told already, by a caller that waited for it.
    over: bool,
}

impl Context {
    /// Tell the provider something about the context, without waiting for it.
    fn tell(&self, what: Told) {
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

enum Told {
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
        })
    }

    /// Grant read-only access to additional directories (such as installed skill trees)
    /// while keeping all writes strictly confined to the session workspace.
    pub fn with_read_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.workspace = self.workspace.with_read_roots(roots);
        self
    }

    pub fn with_history(mut self, history: Vec<Message>) -> Self {
        self.history = history;
        self
    }

    /// Replace model-visible messages and retire any provider context built
    /// from the old messages. Workspace and running commands stay attached.
    pub fn replace_history(&mut self, history: Vec<Message>) {
        self.context = None;
        self.pending_snapshot = None;
        self.history = history;
    }

    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = instructions.into();
        self
    }

    pub fn history(&self) -> &[Message] {
        &self.history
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
    pub(crate) memory: Option<MemoryHandle>,
}

impl Agent {
    pub fn new(provider: Arc<dyn LlmProvider>, config: AgentConfig) -> Self {
        Self {
            provider,
            config,
            mcp: McpManager::default(),
            extra_tools: Vec::new(),
            memory: None,
        }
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
        let budget = Budget::new(self.config.max_model_calls);
        let result = self
            .run(session, blocks, hook, cancel, false, &budget)
            .await;
        // Reap any turn-scoped foreground commands (including auto-yielded ones) on both
        // normal completion and cancellation; explicit `background=true` daemons survive.
        session.commands.stop_foreground_and_wait().await;
        // Another turn may follow after a while.
        if let (true, Some(context)) = (self.config.keep_between_turns, &session.context) {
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
            session, blocks, hook, cancel, child, budget, None, None, None,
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
            ..
        } = session;
        let vision = &*vision;
        let active_mcp = mcp_override.unwrap_or(&self.mcp);
        let intersected_tools =
            intersect_tool_allowlist(self.config.tools.as_deref(), tools_override);
        let active_tools = intersected_tools.as_deref();
        let session_instructions = if self.config.include_session_instructions {
            instructions.as_str()
        } else {
            ""
        };
        let system = compose_system_prompt(
            &self.config.system_prompt,
            workspace.root(),
            self.config.sandbox,
            self.config.unrestricted_host,
            session_instructions,
        );
        let mut specs = tools::specs(active_tools, child);
        let subagent = specs
            .pop_if(|spec| spec.name == "subagent")
            .map(|spec| Subagent {
                spec,
                agent: self,
                workspace: workspace.root(),
                read_roots: workspace.read_root_paths(),
                instructions,
                host: hook,
                budget,
            });
        let driver_infos = active_mcp.workflow_driver_infos();
        let workflow_runner = (!child && !driver_infos.is_empty())
            .then(|| active_tools.is_none_or(|allowed| allowed.iter().any(|n| n == "workflow_run")))
            .filter(|&allowed| allowed)
            .map(|_| workflow::WorkflowRunner {
                spec: tools::workflow_run_spec(&driver_infos),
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
        let builtin = Builtin {
            specs,
            workspace,
            commands,
            vision,
            config: &self.config,
            allow_unknown: active_tools.is_none(),
        };
        let memory_tools = self.memory.as_ref().map(|handle| MemoryTools {
            handle,
            allowed: active_tools,
        });
        let mcp = McpTools {
            mcp: active_mcp,
            allowed: active_tools,
        };
        let mut tools: Vec<&dyn Tools> = vec![&builtin];
        tools.extend(memory_tools.as_ref().map(|m| m as &dyn Tools));
        tools.extend(subagent.as_ref().map(|subagent| subagent as &dyn Tools));
        tools.extend(workflow_runner.as_ref().map(|runner| runner as &dyn Tools));
        tools.extend(ask_user.as_ref().map(|ask_user| ask_user as &dyn Tools));
        tools.push(&mcp);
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
        let declared: Vec<ToolSpec> = tools.iter().flat_map(|tools| tools.specs()).collect();

        // A context of this provider, for a provider that keeps contexts.
        let held = context.as_ref();
        if !held.is_some_and(|held| Arc::ptr_eq(&held.provider, &self.provider)) {
            *context = None;
            let control = self.provider.control().filter(|_| self.config.contexts);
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
                        provider: self.provider.clone(),
                        id,
                        over: false,
                    });
                }
            }
        }
        if let Some(snapshot) = pending_snapshot.take()
            && !child
            && history.len() == snapshot.known_messages
            && let Some(ctx) = context.as_ref()
            && let Some(control) = self.provider.control()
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
        let policy = Policy {
            config: &self.config,
            host: hook,
            workspace: workspace.root(),
            system: &system,
            vision,
            fixed,
            provider: &*self.provider,
            context: context.as_ref(),
            budget,
            cancel,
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
            provider: &*self.provider,
            system: system.clone(),
            options: active_model,
            tools,
            hooks,
            context: context.as_ref().map(|context| context.id.clone()),
        };
        let result = kernel.run_blocks(history, blocks, cancel, budget).await;
        *fork_points = policy
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fork_points
            .clone();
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
}

#[async_trait]
impl Tools for Builtin<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.clone()
    }

    /// With no tool list configured, a name nothing declares is still asked
    /// about and then reported as unknown, as it was before the split.
    fn accepts(&self, name: &str) -> bool {
        self.allow_unknown
            && !matches!(
                name,
                "subagent"
                    | "ask_user"
                    | "workflow_run"
                    | "memory_search"
                    | "memory_load"
                    | "memory_note"
                    | "record_memory_use"
            )
    }

    fn read_only(&self, call: &ToolCall) -> bool {
        tools::read_only(call)
    }

    async fn run(&self, call: &ToolCall, _cancel: &CancellationToken) -> Output {
        let images = self
            .vision
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or(self.config.max_images)
            > 0;
        let run = tools::run_with_policy(
            self.workspace,
            self.commands,
            call,
            self.config.sandbox,
            self.config.unrestricted_host,
            images,
        );
        tools::output(run.await)
    }
}

/// Connected MCP tools filtered by `AgentConfig::tools` when an allowlist is set.
struct McpTools<'a> {
    mcp: &'a McpManager,
    allowed: Option<&'a [String]>,
}

#[async_trait]
impl Tools for McpTools<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = self.mcp.specs();
        if let Some(allowed) = self.allowed {
            specs.retain(|spec| allowed.contains(&spec.name));
        }
        specs
    }

    async fn run(&self, call: &ToolCall, cancel: &CancellationToken) -> Output {
        if let Some(allowed) = self.allowed
            && !allowed.contains(&call.name)
        {
            return Output::error("tool is unavailable");
        }
        self.mcp.run(call, cancel).await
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

/// Hook wrapper for child/worker sessions: forwards approvals and model telemetry to the parent.
pub(crate) struct ChildHook<'a>(pub(crate) &'a dyn Hook);

impl Hook for ChildHook<'_> {
    fn event(&self, event: TurnEvent) {
        if matches!(event, TurnEvent::ModelResponse { .. }) {
            self.0.event(event);
        }
    }

    fn approvals(&self) -> Option<&dyn ApprovalSink> {
        self.0.approvals()
    }
}

/// Atomically reserves up to `cap` model calls from `parent` and refunds any
/// unused calls + transfers token usage on drop (including cancellation/panic).
pub(crate) struct BudgetShare<'a> {
    parent: &'a Budget,
    pub(crate) child: Budget,
    reserved: usize,
}

impl<'a> BudgetShare<'a> {
    pub(crate) fn reserve(parent: &'a Budget, cap: usize) -> Option<Self> {
        if cap == 0 {
            return None;
        }
        let mut reserved = 0;
        parent
            .calls
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |avail| {
                // The parent must be able to read the returned work and answer the user.
                if avail <= 1 {
                    return None;
                }
                let take = (avail - 1).min(cap);
                reserved = take;
                Some(avail - take)
            })
            .ok()?;
        Some(Self {
            parent,
            child: Budget::new(reserved),
            reserved,
        })
    }

    pub(crate) fn spent(&self) -> usize {
        self.reserved
            .saturating_sub(self.child.calls.load(Ordering::Acquire))
    }
}

impl Drop for BudgetShare<'_> {
    fn drop(&mut self) {
        let unused = self.child.calls.swap(0, Ordering::AcqRel);
        if unused > 0 {
            self.parent.calls.fetch_add(unused, Ordering::AcqRel);
        }
        self.parent.add(self.child.usage());
    }
}

/// Runs a task in a session of its own, on the parent's budget.
struct Subagent<'a> {
    spec: ToolSpec,
    agent: &'a Agent,
    workspace: &'a Path,
    read_roots: Vec<PathBuf>,
    instructions: &'a str,
    host: &'a dyn Hook,
    budget: &'a Budget,
}

#[async_trait]
impl Tools for Subagent<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![self.spec.clone()]
    }

    async fn run(&self, call: &ToolCall, cancel: &CancellationToken) -> Output {
        let Some(task) = call.arguments["task"]
            .as_str()
            .filter(|task| !task.trim().is_empty())
        else {
            return Output::error("subagent requires a task");
        };
        let role = call.arguments["role"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let child_tools: Option<Vec<String>> = call
            .arguments
            .get("tools")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .filter(|name| {
                        self.agent
                            .config
                            .tools
                            .as_deref()
                            .is_none_or(|parent_allowed| parent_allowed.contains(name))
                    })
                    .collect()
            });
        let Some(share) = BudgetShare::reserve(self.budget, 32) else {
            return Output::error("model call budget exhausted");
        };
        let role_mcp = if let Some(role) = role {
            let identity = format!("session:subagent-{}-{role}", std::process::id());
            match self
                .agent
                .mcp
                .clone_with_env(workflow::role_env(&identity))
                .await
            {
                Ok(mcp) => Some(mcp),
                Err(error) => return Output::error(error.to_string()),
            }
        } else {
            None
        };
        let mut session = match Session::new(self.workspace) {
            Ok(session) => session
                .with_read_roots(self.read_roots.clone())
                .with_instructions(self.instructions),
            Err(error) => return Output::error(error.to_string()),
        };
        let host = ChildHook(self.host);
        let run = self.agent.run_with_overrides(
            &mut session,
            vec![octos_llm::Block::Text { text: task.into() }],
            &host,
            cancel,
            true,
            &share.child,
            role_mcp.as_ref(),
            child_tools.as_deref(),
            None,
        );
        let result = run.await;
        let _ = tokio::time::timeout(Duration::from_secs(5), session.close()).await;
        match result {
            Ok(text) => tools::Output::text(text).into(),
            Err((_, message)) => Output::error(message),
        }
    }
}

/// What this product does around the loop: keep the request within the
/// context window, recover once from each of three model-side failures, stop a
/// model that repeats a call, ask before a call that changes something.
struct Policy<'a> {
    config: &'a AgentConfig,
    host: &'a dyn Hook,
    workspace: &'a Path,
    system: &'a str,
    vision: &'a Mutex<Option<usize>>,
    /// Estimated tokens of the system prompt and the tool declarations.
    fixed: usize,
    /// For the summary call of [`Compaction::Summary`].
    provider: &'a dyn LlmProvider,
    context: Option<&'a Context>,
    budget: &'a Budget,
    cancel: &'a CancellationToken,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    started_at: Option<std::time::Instant>,
    deadline_nudged: bool,
    deadline_nudged_this_request: bool,
    wrap_up_remaining: Option<std::time::Duration>,
    /// Where the current task starts in the session; compaction keeps it.
    task: usize,
    /// The task as first given, once a summary has taken its message's place.
    task_text: Option<String>,
    /// Baseline options for this turn (preserving worker `model_override`).
    base_model: Options,
    /// The options of the next request; a cut-off reply changes them.
    model: Options,
    image_limit: usize,
    /// Tokens the session may take in the request being sent.
    budget: usize,
    /// Sticky upper bound set after provider context-overflow recovery so
    /// subsequent iterations in the same turn do not re-inflate past it.
    overflow_budget: Option<usize>,
    /// Heuristic history token estimate captured right before the last request.
    last_est_history: Option<usize>,
    /// Actual prompt tokens (`input_tokens + cache_read_tokens`) reported by
    /// the provider on the last `ModelResponse`, used to calibrate compaction.
    last_actual_prompt: Option<usize>,
    recovered_images: bool,
    context_retries: u8,
    recovered_tokens: bool,
    /// Only the uninterrupted reasoning suffix of the current request.
    reasoning: Vec<u8>,
    /// A successful tool call must not switch a stalled model straight back
    /// into the same reasoning mode. A new instruction restores the baseline.
    recovery_mode: RecoveryMode,
    /// Only valid for the terminal MaxTokens event of this request.
    truncated_route: Option<(u32, Option<u32>)>,
    /// Consecutive empty replies without an intervening tool call or visible answer.
    consecutive_empty_retries: u8,
    /// Total empty replies recovered within this turn (hard ceiling).
    total_empty_retries: u8,
    nudged_plan_only: bool,
    /// One-shot temperature bump on the next model call after skipping a repeated
    /// identical tool call, breaking greedy/low-temperature repetition attractors.
    loop_nudge_temp: bool,
    repeats: RepeatTracker,
    fork_points: Vec<usize>,
    stop: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum RecoveryMode {
    #[default]
    Requested,
    Direct,
    Final,
}

impl State {
    fn new_instruction(&mut self) {
        self.repeats = RepeatTracker::default();
        self.loop_nudge_temp = false;
        self.consecutive_empty_retries = 0;
        self.total_empty_retries = 0;
        self.recovery_mode = RecoveryMode::Requested;
        self.restore_model();
    }

    fn restore_model(&mut self) {
        self.model.clone_from(&self.base_model);
        if self.recovery_mode != RecoveryMode::Requested {
            self.model.effort = Some(Effort::Off);
        }
        self.recovered_tokens = false;
    }

    fn stalled_reasoning(&mut self, host: &dyn Hook) -> Recover {
        match self.recovery_mode {
            RecoveryMode::Requested if self.model.effort != Some(Effort::Off) => self.retry_as(
                host,
                RecoveryMode::Direct,
                "Model reasoning stalled. Continuing this turn with reasoning disabled.",
            ),
            RecoveryMode::Requested | RecoveryMode::Direct => self.retry_as(
                host,
                RecoveryMode::Final,
                "The model is still reasoning. Requesting a final answer using the results so far.",
            ),
            RecoveryMode::Final => Recover::Fail((
                "reasoning_loop",
                "The model could not finish a final answer after reasoning was disabled.".into(),
            )),
        }
    }

    fn retry_as(&mut self, host: &dyn Hook, mode: RecoveryMode, message: &str) -> Recover {
        self.recovery_mode = mode;
        self.restore_model();
        host.event(TurnEvent::Warning {
            message: message.into(),
        });
        Recover::Retry
    }
}

const MAX_CONSECUTIVE_EMPTY_RETRIES: u8 = 1;
const MAX_TOTAL_EMPTY_RETRIES: u8 = 6;
const REPEAT_WINDOW: usize = 12;
const REPEAT_THRESHOLD: u8 = 3;
const MAX_MARKER_OUTPUT_BYTES: usize = 512;

/// Conservatively check that a shell prefix consists solely of read-only inspection
/// commands with no redirections, command substitutions, or backgrounding.
pub(crate) fn is_read_only_shell_prefix(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut segments: Vec<&str> = Vec::new();
    let mut seg_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'\n' | b'\r') {
            return false;
        }
        if escape {
            escape = false;
            i += 1;
            continue;
        }
        if !in_single && b == b'\\' {
            escape = true;
            i += 1;
            continue;
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && (b == b'`' || (b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(')) {
            return false;
        }
        if !in_single && !in_double {
            if matches!(b, b'>' | b'<' | b'(' | b')') {
                return false;
            }
            if b == b';' {
                segments.push(&prefix[seg_start..i]);
                seg_start = i + 1;
            } else if b == b'&' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'&' {
                    segments.push(&prefix[seg_start..i]);
                    seg_start = i + 2;
                    i += 2;
                    continue;
                }
                return false;
            } else if b == b'|' {
                segments.push(&prefix[seg_start..i]);
                if i + 1 < bytes.len() && bytes[i + 1] == b'|' {
                    seg_start = i + 2;
                    i += 2;
                    continue;
                }
                seg_start = i + 1;
            }
        }
        i += 1;
    }
    if in_single || in_double || escape {
        return false;
    }
    segments.push(&prefix[seg_start..]);
    if segments.is_empty() {
        return false;
    }
    for seg in segments {
        let seg = seg.trim();
        let Some(word) = seg.split_ascii_whitespace().next() else {
            return false;
        };
        if !matches!(
            word,
            "cd" | "pwd"
                | "ls"
                | "cat"
                | "head"
                | "tail"
                | "grep"
                | "egrep"
                | "fgrep"
                | "wc"
                | "cut"
                | "tr"
                | "stat"
                | "which"
                | "nl"
                | "dirname"
                | "basename"
                | "realpath"
                | "readlink"
                | "echo"
                | "printf"
                | "test"
                | "["
        ) {
            return false;
        }
    }
    true
}

/// Strip a trailing bare static-literal marker `echo` clause (e.g. `; echo END97`,
/// `&& echo "DONE 1"`) from a conservatively read-only shell command.
/// Rejects mutating prefixes, flags (`-n`, `'-n'`), globs/expansions, and multi-token args.
fn strip_trailing_marker_echo(cmd: &str) -> Option<(&str, String)> {
    let trimmed = cmd.trim_end().trim_end_matches(';').trim_end();
    let bytes = trimmed.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut last_sep: Option<(usize, usize)> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if escape {
            escape = false;
            i += 1;
            continue;
        }
        if !in_single && b == b'\\' {
            escape = true;
            i += 1;
            continue;
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if b == b';' {
                last_sep = Some((i, i + 1));
            } else if b == b'&' && i + 1 < bytes.len() && bytes[i + 1] == b'&' {
                last_sep = Some((i, i + 2));
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    if in_single || in_double || escape {
        return None;
    }
    let (sep_start, sep_end) = last_sep?;
    let prefix = trimmed[..sep_start].trim();
    let tail = trimmed[sep_end..].trim();
    if prefix.is_empty() || !is_read_only_shell_prefix(prefix) {
        return None;
    }
    let rest = tail.strip_prefix("echo")?;
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let arg_raw = rest.trim();
    if arg_raw.is_empty() || arg_raw.contains(['\n', '\r']) {
        return None;
    }
    let marker = if arg_raw.len() >= 2 && arg_raw.starts_with('\'') && arg_raw.ends_with('\'') {
        let inner = &arg_raw[1..arg_raw.len() - 1];
        if inner.contains('\'') {
            return None;
        }
        inner.to_owned()
    } else if arg_raw.len() >= 2 && arg_raw.starts_with('"') && arg_raw.ends_with('"') {
        let inner = &arg_raw[1..arg_raw.len() - 1];
        if inner.contains(['"', '\\', '$', '`']) {
            return None;
        }
        inner.to_owned()
    } else {
        // Unquoted marker must be a single static token without shell metacharacters or globs.
        if arg_raw.chars().any(|ch| {
            ch.is_ascii_whitespace()
                || matches!(
                    ch,
                    '\'' | '"'
                        | '\\'
                        | '$'
                        | '`'
                        | '>'
                        | '<'
                        | '|'
                        | '&'
                        | ';'
                        | '('
                        | ')'
                        | '*'
                        | '?'
                        | '['
                        | ']'
                        | '~'
                        | '{'
                        | '}'
                        | '#'
                )
        }) {
            return None;
        }
        arg_raw.to_owned()
    };
    if marker.is_empty() || marker.starts_with('-') {
        return None;
    }
    Some((prefix, marker))
}

struct RecentCall {
    key: (String, Value),
    outcome: (bool, String),
    executions: u8,
    skips: u8,
    marker: Option<(Value, (bool, String))>,
}

#[derive(Default)]
struct RepeatTracker {
    /// Each execution carries forward its count while the previous occurrence
    /// is still in the window. A six-step cycle only fits twice in 12 entries.
    recent: VecDeque<RecentCall>,
    /// Separate bounded window of recently seen successful `exec_command`
    /// `(key, outcome)` pairs so alternating two fixed successful commands (A, B, A, B...)
    /// cannot endlessly reset novelty. Cleared only on explicit file writes.
    seen_execs: VecDeque<((String, Value), (bool, String))>,
    /// Separate bounded window of recently seen verified `(skeleton, outcome)` pairs so
    /// interleaved already-seen commands cannot reset marker-echo stagnation. Cleared only
    /// on explicit file writes; never resurrects evicted `marker_skips`.
    seen_markers: VecDeque<(Value, (bool, String))>,
    /// Skip counts for marker-echo stagnation loops; cleared on progress, changed output, or eviction.
    marker_skips: HashMap<Value, u8>,
}

impl RepeatTracker {
    #[cfg(test)]
    fn clear_all(&mut self) {
        self.recent.clear();
        self.seen_execs.clear();
        self.seen_markers.clear();
        self.marker_skips.clear();
    }

    // Separate from permission checks. Shell commands participate in loop
    // detection regardless of the access they require to run.
    fn tracks_query_progress(call: &ToolCall) -> bool {
        matches!(call.name.as_str(), "read_file" | "search")
            || (call.name == "exec_command" && call.arguments.get("job_id").is_none())
    }

    /// Use the same command and directory for both supported spellings.
    /// The original call still goes to authorization and execution unchanged.
    fn arguments(call: &ToolCall) -> Value {
        let mut args = canonical(&call.arguments);
        if call.name == "exec_command"
            && let Some(fields) = args.as_object_mut()
            && !fields.contains_key("job_id")
        {
            for (name, alias) in [("cmd", "command"), ("cwd", "workdir")] {
                if let Some(value) = fields.remove(alias)
                    && !fields.get(name).is_some_and(Value::is_string)
                {
                    fields.insert(name.into(), value);
                }
            }
            if fields.get("cwd").and_then(Value::as_str) == Some(".") {
                fields.remove("cwd");
            }
        }
        args
    }

    fn raw_output_text(output: &Output) -> String {
        let mut text = String::new();
        for block in &output.content {
            if let octos_llm::Block::Text { text: chunk } = block {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(chunk);
            }
        }
        text
    }

    fn observed_output(call: &ToolCall, output: &Output) -> (bool, String) {
        let mut text = Self::raw_output_text(output);
        // Spill files have a new name for every execution. Normalize only the
        // generated header in the digest, leaving the actual tool output intact.
        if call.name == "exec_command"
            && text.starts_with("Exit: ")
            && let Some((status, rest)) = text.split_once('\n')
            && let Some(header) = rest.lines().next()
            && header.starts_with("[output truncated (showing tail of ")
            && header.ends_with(" — inspect with read_file/search]")
        {
            static SPILL_NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"octos-cmd-[0-9]+-[0-9]+\.log").unwrap()
            });
            if let Some(name) = SPILL_NAME.find(header) {
                let start = status.len() + 1;
                text.replace_range(start + name.start()..start + name.end(), "octos-cmd.log");
            }
        }
        // File reads, searches and command output already have byte limits.
        // A change in the middle is progress even if both ends are unchanged.
        if !Self::tracks_query_progress(call) {
            context::truncate(&mut text, 512);
        }
        (output.is_error, text)
    }

    fn marker_skeleton(call: &ToolCall) -> Option<(Value, String)> {
        if call.name != "exec_command" || tools::read_only(call) {
            return None;
        }
        let cmd = call
            .arguments
            .get("cmd")
            .and_then(Value::as_str)
            .or_else(|| call.arguments.get("command").and_then(Value::as_str))?;
        let (prefix, marker) = strip_trailing_marker_echo(cmd)?;
        let mut args = Self::arguments(call);
        if let Some(obj) = args.as_object_mut() {
            obj.insert("cmd".into(), Value::String(prefix.to_owned()));
        }
        Some((args, marker))
    }

    /// Return the exact, un-truncated underlying output ONLY when the trailing non-empty line
    /// matches `marker` and the remaining output fits completely within `MAX_MARKER_OUTPUT_BYTES`.
    fn marker_outcome_digest(output: &Output, marker: &str) -> Option<(bool, String)> {
        let raw = Self::raw_output_text(output);
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        let stripped = match trimmed.rsplit_once('\n') {
            Some((head, last)) if last == marker => head,
            None if trimmed == marker => "",
            _ => return None,
        };
        if stripped.len() > MAX_MARKER_OUTPUT_BYTES {
            return None;
        }
        Some((output.is_error, stripped.to_owned()))
    }

    /// Consecutive successes with the same result can stall in two ways:
    /// repeated extensions of old text, or an identical proposal that ignores
    /// the feedback from a skipped call.
    fn stalled_query(&self, call: &ToolCall) -> bool {
        if !Self::tracks_query_progress(call) || call.invalid_arguments {
            return false;
        }
        let Some(last) = self.recent.back() else {
            return false;
        };
        let count = usize::from(REPEAT_THRESHOLD);
        if self.recent.len() < count || last.outcome.0 || last.outcome.1.is_empty() {
            return false;
        }
        let args = Self::arguments(call);
        let mut next = &args;
        for prev in self.recent.iter().rev().take(count) {
            let ignored_feedback = last.skips > 0 && prev.key.1 == *next;
            if prev.key.0 != call.name
                || prev.outcome != last.outcome
                || !(ignored_feedback || appends_old_text(&call.name, &prev.key.1, next))
            {
                return false;
            }
            next = &prev.key.1;
        }
        true
    }

    fn is_query_tool(name: &str) -> bool {
        !matches!(
            name,
            "exec_command" | "write_file" | "edit_file" | "apply_patch"
        )
    }

    fn check(
        &mut self,
        call: &ToolCall,
        stop: &mut bool,
        nudge_temp: &mut bool,
    ) -> Option<tools::Output> {
        if *stop {
            return Some(tools::Output::error(
                "turn stopped after repeated identical calls",
            ));
        }
        if tools::is_job_poll(call) {
            return None;
        }
        let key = (call.name.clone(), Self::arguments(call));
        if let Some(previous) = self.recent.iter_mut().rev().find(|prev| prev.key == key)
            && previous.executions >= REPEAT_THRESHOLD
        {
            previous.skips += 1;
            if previous.skips >= 3 {
                *stop = true;
                return Some(tools::Output::error("too many identical tool calls"));
            }
            *nudge_temp = true;
            return Some(tools::Output::error(
                "repeated identical tool call skipped; do not call this tool with the same arguments again — change your query/approach or answer directly from the evidence already gathered",
            ));
        }
        if let Some((skeleton_key, _)) = Self::marker_skeleton(call) {
            let latest_marker = self
                .recent
                .iter()
                .rev()
                .filter_map(|entry| entry.marker.as_ref())
                .find(|(past_key, _)| past_key == &skeleton_key)
                .map(|(_, sig)| sig);
            let marker_no_progress = match latest_marker {
                Some(target_sig) => self
                    .recent
                    .iter()
                    .rev()
                    .filter_map(|entry| entry.marker.as_ref())
                    .filter(|(past_key, _)| past_key == &skeleton_key)
                    .take_while(|(_, sig)| sig == target_sig)
                    .count(),
                None => 0,
            };
            if marker_no_progress >= 4 {
                let skip_count = self.marker_skips.entry(skeleton_key).or_insert(0);
                *skip_count += 1;
                if *skip_count >= 3 {
                    *stop = true;
                    return Some(tools::Output::error(
                        "too many equivalent shell calls with unchanged output",
                    ));
                }
                *nudge_temp = true;
                return Some(tools::Output::error(
                    "repeated equivalent shell command skipped (differs only by trailing echo marker with unchanged output); use the previous result and change your approach",
                ));
            }
        }
        None
    }

    fn record(&mut self, call: &ToolCall, output: &Output) {
        if tools::is_job_poll(call) {
            return;
        }
        let wrote = matches!(
            call.name.as_str(),
            "write_file" | "edit_file" | "apply_patch"
        );
        if wrote && !output.is_error {
            self.recent.clear();
            self.seen_execs.clear();
            self.seen_markers.clear();
            self.marker_skips.clear();
            return;
        }
        let key = (call.name.clone(), Self::arguments(call));
        let outcome = Self::observed_output(call, output);
        let marker_entry = Self::marker_skeleton(call).and_then(|(sk, marker)| {
            Self::marker_outcome_digest(output, &marker).map(|ss| (sk, ss))
        });
        let repeated_marker = marker_entry
            .as_ref()
            .is_some_and(|(sk, ss)| self.seen_markers.iter().any(|(k, s)| k == sk && s == ss));
        // A successful new command can change the workspace. Keep the window
        // when the model only appended old text or changed a trailing echo marker
        // and got the same result.
        let novel_exec = call.name == "exec_command"
            && !output.is_error
            && !repeated_marker
            && !self
                .seen_execs
                .iter()
                .any(|(k, s)| k == &key && s == &outcome);
        if novel_exec {
            let repeated_extension = self.recent.back().is_some_and(|prev| {
                prev.key.0 == call.name
                    && prev.outcome == outcome
                    && appends_old_text(&call.name, &prev.key.1, &key.1)
            });
            if !repeated_extension {
                self.recent.clear();
                self.marker_skips.clear();
            }
            self.seen_execs.push_back((key.clone(), outcome.clone()));
            if self.seen_execs.len() > REPEAT_WINDOW {
                self.seen_execs.pop_front();
            }
            if let Some((sk, ss)) = marker_entry.as_ref() {
                self.seen_markers.push_back((sk.clone(), ss.clone()));
                if self.seen_markers.len() > REPEAT_WINDOW {
                    self.seen_markers.pop_front();
                }
            }
        } else if let Some((sk, ss)) = marker_entry.as_ref() {
            let prev_marker_sig = self
                .recent
                .iter()
                .rev()
                .filter_map(|entry| entry.marker.as_ref())
                .find(|(k, _)| k == sk)
                .map(|(_, s)| s);
            if prev_marker_sig != Some(ss) {
                self.marker_skips.remove(sk);
            }
        }
        // Live search results can shuffle on an unchanged query. For shell commands
        // and file mutations a changed result starts a new run.
        let executions = self
            .recent
            .iter()
            .rev()
            .find(|prev| prev.key == key)
            .filter(|prev| Self::is_query_tool(&call.name) || prev.outcome == outcome)
            .map_or(1, |prev| prev.executions.saturating_add(1));
        self.recent.push_back(RecentCall {
            key,
            outcome,
            executions,
            skips: 0,
            marker: marker_entry,
        });
        if self.recent.len() > REPEAT_WINDOW
            && let Some(evicted) = self.recent.pop_front()
            && let Some((evicted_marker_key, _)) = evicted.marker
            && !self.recent.iter().any(|entry| {
                entry
                    .marker
                    .as_ref()
                    .is_some_and(|(k, _)| k == &evicted_marker_key)
            })
        {
            self.marker_skips.remove(&evicted_marker_key);
        }
    }
}

/// Exactly one string argument grew by repeating text it already contained.
fn appends_old_text(tool: &str, previous: &Value, next: &Value) -> bool {
    let (Some(previous), Some(next)) = (previous.as_object(), next.as_object()) else {
        return false;
    };
    if previous.len() != next.len() {
        return false;
    }
    let mut changed = false;
    for (key, old) in previous {
        let Some(new) = next.get(key) else {
            return false;
        };
        if old == new {
            continue;
        }
        let (Some(old), Some(new)) = (old.as_str(), new.as_str()) else {
            return false;
        };
        if changed
            || (tool == "exec_command" && key != "cmd")
            || !new
                .strip_prefix(old)
                .is_some_and(|suffix| old.contains(suffix))
        {
            return false;
        }
        changed = true;
    }
    changed
}

#[async_trait]
impl octos_kernel::Hook for Policy<'_> {
    fn pending_input(&self) -> Option<&crate::PendingInput> {
        self.host.pending_input()
    }

    fn on_input(&self, text: &str) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .new_instruction();
        self.host.on_input(text);
    }

    fn reply_instructions(&self) -> Option<&str> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.recovery_mode == RecoveryMode::Final).then_some(
            "Give a concise final answer in the user's language using the results already obtained. \
             Clearly identify anything unfinished or unverified. Do not claim work was completed \
             unless the results show it. No tools are available for this response."
        )
    }

    fn event(&self, event: TurnEvent) {
        if matches!(&event, TurnEvent::Reset | TurnEvent::Text { .. }) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.reasoning.clear();
        }
        if let TurnEvent::Telemetry { data } = &event
            && data.get("phase").and_then(Value::as_str) == Some("route_truncation")
        {
            let positive = |key: &str| {
                data.get(key)
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n > 0)
            };
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .truncated_route =
                positive("max_output_tokens").map(|sent| (sent, positive("next_route_limit")));
        }
        if let TurnEvent::ModelResponse { usage, .. } = &event {
            let actual = usage.input_tokens.saturating_add(usage.cache_read_tokens) as usize;
            if actual > 0 {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.last_actual_prompt = Some(actual);
            }
        }
        self.host.event(event);
    }

    /// The provider may keep the context ready while the tools run.
    fn before_batch(&self, _calls: &[ToolCall]) {
        if let Some(context) = self.context {
            context.tell(Told::ToolsRun);
        }
    }

    fn request_nudge(&self) -> Option<String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let remaining = state.wrap_up_remaining?;
        if state.deadline_nudged {
            return None;
        }
        state.deadline_nudged = true;
        state.deadline_nudged_this_request = true;
        Some(format!(
            "[TIME BUDGET] About {}s remain in this turn's time budget. Finish and verify the requested work now. Avoid new exploration and large outputs.",
            remaining.as_secs()
        ))
    }

    fn before_stream(&self, iteration: usize, options: &Options) {
        let (
            base_max_output_tokens,
            wrap_up_active,
            wrap_up_injected,
            recovered_tokens,
            remaining_secs,
        ) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                state.base_model.max_output_tokens,
                state.wrap_up_remaining.is_some(),
                state.deadline_nudged_this_request,
                state.recovered_tokens,
                state.wrap_up_remaining.map(|d| d.as_secs()),
            )
        };
        self.host.event(TurnEvent::Telemetry {
            data: serde_json::json!({
                "phase": "request_budget",
                "iteration": iteration,
                "request_max_output_tokens": options.max_output_tokens,
                "base_max_output_tokens": base_max_output_tokens,
                "wrap_up_active": wrap_up_active,
                "wrap_up_injected": wrap_up_injected,
                "recovered_tokens": recovered_tokens,
                "remaining_secs": remaining_secs,
                "deadline_secs": self.config.deadline_secs,
                "reasoning_off": matches!(options.effort, Some(Effort::Off)),
            }),
        });
    }

    async fn before_request(&self, history: &mut Vec<Message>, options: &mut Options) {
        let est_history = context::estimate(history);
        let (budget, task, over, est_budget) = {
            let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.reasoning.clear();
            state.truncated_route = None;
            state.deadline_nudged_this_request = false;
            let divisor = if state.recovered_tokens { 2 } else { 4 };
            let reserve_cap = (self.config.context_window / divisor).max(OUTPUT_RESERVE_FLOOR);
            let output_reserve = (state.model.max_output_tokens as usize).min(reserve_cap);
            let reserved = self.fixed + output_reserve;
            let mut budget = self
                .config
                .context_window
                .saturating_sub(reserved)
                .max(MIN_HISTORY_BUDGET);
            if let Some(cap) = state.overflow_budget {
                budget = budget.min(cap);
            }
            state.budget = budget;
            let total_budget = budget.saturating_add(self.fixed);
            // Consume each provider usage sample once so a subsequent response without
            // usage never reuses a stale `last_actual_prompt` against an updated baseline.
            let (over, est_budget) = match (state.last_actual_prompt.take(), state.last_est_history)
            {
                (Some(actual_prompt), Some(prev_est)) => {
                    let delta = est_history.saturating_sub(prev_est);
                    let effective_total = actual_prompt.saturating_add(delta);
                    let over = effective_total > total_budget;
                    let est_budget = if over {
                        let effective_history = effective_total.saturating_sub(self.fixed).max(1);
                        let upper = est_history.saturating_sub(1).max(768) as u128;
                        ((est_history as u128).saturating_mul(budget as u128)
                            / (effective_history as u128))
                            .clamp(768, upper) as usize
                    } else {
                        budget
                    };
                    (over, est_budget)
                }
                _ => (est_history > budget, budget),
            };
            (state.budget, state.task, over, est_budget)
        };
        let cut = match (self.config.compaction, over) {
            (Compaction::Summary, true) => summary::cut(history, est_budget),
            _ => None,
        };
        // What a summary that did not come used; the trim that follows says it.
        let mut failed = None;
        let mut compacted_now = false;
        if let Some(cut) = cut {
            let window = self.config.context_window;
            let summary_model = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .base_model
                .clone();
            let output_cap = [
                self.config.max_output_tokens_cap,
                Some(summary_model.max_output_tokens),
            ]
            .into_iter()
            .flatten()
            .filter(|&n| n > 0)
            .min();
            let written = summary::write(
                self.provider,
                &history[..cut],
                summary::WriteOptions {
                    window,
                    budget,
                    effort: summary_model.effort,
                    output_cap,
                },
                self.budget,
                self.cancel,
            );
            match written.await {
                (Some(written), usage) => {
                    let tokens_before = context::estimate(history);
                    let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
                    // The task stays word for word, above the summary. A task
                    // that begins in the part that is kept needs no copy.
                    let first = || summary::first_text(&history[task]);
                    let text =
                        (task < cut).then(|| state.task_text.get_or_insert_with(first).clone());
                    summary::apply(history, cut, text.as_deref(), &written);
                    state.task = task.saturating_sub(cut - 1);
                    compacted_now = true;
                    self.host
                        .event(compacted("summary", tokens_before, history, usage));
                }
                (None, usage) => failed = Some(usage),
            }
        }
        // Whatever still does not fit is trimmed: a single long tool result,
        // or the whole session when no summary could be written.
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        let tokens_before = context::estimate(history);
        // Down to half, so that the next trim is some way off.
        let trimmed = if over || failed.is_some() {
            context::compact(history, &mut state.task, est_budget, est_budget / 2)
        } else {
            false
        };
        compacted_now |= trimmed;
        match failed {
            Some(usage) => self
                .host
                .event(compacted("fallback", tokens_before, history, usage)),
            None if trimmed => {
                self.host
                    .event(compacted("trim", tokens_before, history, Usage::default()))
            }
            None => {}
        }
        context::limit_images(history, state.image_limit);
        if compacted_now {
            state.last_actual_prompt = None;
            state.fork_points.clear();
        }
        state.last_est_history = Some(context::estimate(history));
        state.wrap_up_remaining = self.config.deadline_secs.and_then(|secs| {
            let elapsed = state.started_at?.elapsed();
            let left = std::time::Duration::from_secs(secs).saturating_sub(elapsed);
            (left <= deadline_warning_window(secs)).then_some(left)
        });
        if let Some(limit) = state
            .wrap_up_remaining
            .and(self.config.wrap_up_max_output_tokens)
            .filter(|&n| n > 0)
        {
            state.base_model.max_output_tokens = state.base_model.max_output_tokens.min(limit);
            state.model.max_output_tokens = state.model.max_output_tokens.min(limit);
        }
        options.clone_from(&state.model);
        if std::mem::take(&mut state.loop_nudge_temp) {
            options.temperature = Some(options.temperature.unwrap_or(0.0).max(0.7));
        }
        options.semantic_boundaries =
            context::classify_semantic_boundaries(self.system, history, &state.fork_points);
    }

    fn on_error(&self, error: &Error, history: &mut Vec<Message>) -> Recover {
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(error, Error::StreamIdle) {
            if state.model.effort == Some(Effort::Off) {
                return Recover::Fail(("stream_idle", error.to_string()));
            }
            return state.retry_as(
                self.host,
                RecoveryMode::Direct,
                "The model stream timed out after partial output. Retrying with reasoning disabled.",
            );
        }
        // Bare HTTP 413 with images in history drops older images first, then all images,
        // without latching `self.vision = Some(0)` so vision remains enabled on future turns.
        if error.is_payload_too_large() && history.iter().any(context::image) {
            let dropped = context::drop_older_images(history);
            if dropped > 0 || context::drop_all_images(history) > 0 {
                return Recover::Retry;
            }
        }
        if !state.recovered_images && error.rejects_images() && history.iter().any(context::image) {
            let message = error.to_string().to_ascii_lowercase();
            state.image_limit = message
                .split_once("at most ")
                .and_then(|(_, limit)| limit.split_whitespace().next())
                .and_then(|limit| limit.parse().ok())
                .filter(|&limit| limit < state.image_limit)
                .unwrap_or(0);
            *self.vision.lock().unwrap_or_else(|e| e.into_inner()) = Some(state.image_limit);
            state.recovered_images = true;
            return Recover::Retry;
        }
        if state.context_retries < 2 && error.context_overflow() {
            state.context_retries += 1;
            let tokens_before = context::estimate(history);
            let target = state.budget.min(tokens_before).div_ceil(2).max(512);
            // Strip reasoning from earlier turns first, then older in-turn
            // reasoning before cutting messages; on a second overflow strip any
            // remaining reasoning and force-compact to `target`.
            let mut dropped = context::drop_reasoning(&mut history[..state.task]);
            if !dropped || context::estimate(history) > state.budget {
                dropped |= context::drop_older_reasoning(&mut history[state.task..]);
            }
            if state.context_retries >= 2 {
                dropped |= context::drop_reasoning(&mut history[state.task..]);
            }
            let need_trim =
                state.context_retries >= 2 || !dropped || context::estimate(history) > state.budget;
            let trimmed = if need_trim {
                context::compact(history, &mut state.task, target, target)
            } else {
                false
            };
            let shrunk = dropped
                || trimmed
                || context::drop_reasoning(&mut history[state.task..])
                || context::shorten_outputs(history);
            let tokens_after = context::estimate(history);
            if shrunk && (dropped || trimmed || tokens_after < tokens_before) {
                let cap = if trimmed {
                    target
                } else {
                    tokens_after.max(target).min(state.budget)
                };
                state.overflow_budget = Some(cap);
                state.last_actual_prompt = None;
                self.host
                    .event(compacted("trim", tokens_before, history, Usage::default()));
                return Recover::Retry;
            }
            return Recover::Fail(("context_exhausted", error.to_string()));
        }
        Recover::No
    }

    fn on_reasoning_delta(&self, text: &str) -> Recover {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if crate::reasoning::repeating(&mut state.reasoning, text) {
            return state.stalled_reasoning(self.host);
        }
        Recover::No
    }

    fn on_reasoning_only(&self, reason: StopReason) -> Recover {
        // A non-periodic monologue can also exhaust the entire allowance.
        if reason == StopReason::MaxTokens {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            return state.stalled_reasoning(self.host);
        }
        self.on_reply(reason, &[])
    }

    /// Other truncated replies get one more try with more room and no reasoning.
    fn on_reply(&self, reason: StopReason, calls: &[ToolCall]) -> Recover {
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.recovery_mode == RecoveryMode::Final && !calls.is_empty() {
            return Recover::Fail((
                "tool_loop",
                "The model requested more tools instead of returning a final answer.".into(),
            ));
        }
        if let [call] = calls
            && state.repeats.stalled_query(call)
        {
            return state.retry_as(
                self.host,
                RecoveryMode::Final,
                "Repeated queries returned the same result. Requesting a final answer using the results so far.",
            );
        }
        if reason != StopReason::MaxTokens
            || !(calls.is_empty() || calls.iter().any(|c| c.invalid_arguments))
        {
            if !calls.is_empty() {
                state.consecutive_empty_retries = 0;
            }
            if state.recovered_tokens {
                state.restore_model();
            }
            return Recover::No;
        }
        let (sent, next_limit) = state
            .truncated_route
            .take()
            .unwrap_or((state.model.max_output_tokens, None));
        let said = |how, model: &Options, max_output_tokens| {
            self.host.event(TurnEvent::Truncated {
                how,
                max_output_tokens,
                reasoning_off: model.effort == Some(Effort::Off),
            });
        };
        if state.recovered_tokens {
            said("stop", &state.model, sent);
            let message = "model output ran out of tokens after the recovery attempt";
            return Recover::Fail(("output_truncated", message.into()));
        }
        let recovery_limit = state
            .wrap_up_remaining
            .and(self.config.wrap_up_max_output_tokens)
            .filter(|&n| n > 0)
            .unwrap_or(u32::MAX);
        let model = &mut state.model;
        let cap = small_window_output_limit(self.config.context_window, self.fixed)
            .unwrap_or_else(|| {
                u32::try_from((self.config.context_window / 2).max(1024)).unwrap_or(u32::MAX)
            })
            .min(
                self.config
                    .max_output_tokens_cap
                    .filter(|&limit| limit > 0)
                    .unwrap_or(u32::MAX),
            );
        let larger = model
            .max_output_tokens
            .saturating_mul(2)
            .min(cap.min(recovery_limit))
            .max(model.max_output_tokens);
        // The provider reselects the route after compaction. Use the prediction
        // to skip ineffective retries, never to constrain a recovered primary.
        let projected = larger.min(next_limit.unwrap_or(u32::MAX));
        let can_disable_effort = model.effort.is_some_and(|e| e != Effort::Off);
        if !can_disable_effort && projected <= sent {
            said("stop", model, sent);
            let message = "model output ran out of tokens before completing";
            return Recover::Fail(("output_truncated", message.into()));
        }
        if can_disable_effort {
            // Only the larger output allowance expires on the next successful reply.
            state.recovery_mode = RecoveryMode::Direct;
            model.effort = Some(Effort::Off);
        }
        model.max_output_tokens = larger;
        said("retry", model, projected);
        state.recovered_tokens = true;
        Recover::Retry
    }

    fn on_empty_reply(
        &self,
        _reason: StopReason,
        had_reasoning: bool,
        remaining_calls: usize,
    ) -> Option<String> {
        if remaining_calls == 0 {
            return None;
        }
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.consecutive_empty_retries >= MAX_CONSECUTIVE_EMPTY_RETRIES
            || state.total_empty_retries >= MAX_TOTAL_EMPTY_RETRIES
        {
            return None;
        }
        state.consecutive_empty_retries += 1;
        state.total_empty_retries += 1;
        Some(if had_reasoning {
            "Your previous reply contained only internal reasoning and no visible response or tool call. Either invoke the next required tool or provide your concise final answer directly.".into()
        } else {
            "Your previous reply was empty. Either invoke the next required tool or provide your concise final answer directly.".into()
        })
    }

    fn on_answer(&self, text: &str, tools_run: usize) -> Option<String> {
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.consecutive_empty_retries = 0;
        if state.nudged_plan_only || tools_run > 0 || !looks_like_unexecuted_plan(text) {
            return None;
        }
        state.nudged_plan_only = true;
        Some("Proceed to execute your plan using the available tools instead of stopping after describing it. If no tool is needed, give the final answer directly.".into())
    }

    fn intercept(&self, call: &ToolCall) -> Option<Output> {
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        let State {
            repeats,
            stop,
            loop_nudge_temp,
            ..
        } = state;
        repeats.check(call, stop, loop_nudge_temp).map(Into::into)
    }

    async fn permit(&self, call: &ToolCall, read_only: bool) -> bool {
        if !self.config.require_approval
            || read_only
            || matches!(
                call.name.as_str(),
                "subagent" | "ask_user" | "workflow_run" | "memory_note" | "record_memory_use"
            )
        {
            return true;
        }
        match self.host.approvals() {
            Some(sink) => sink.approve(call, self.workspace).await,
            None => false,
        }
    }

    fn after_tool_result(&self, call: &ToolCall, output: &Output, executed: bool) {
        if !executed {
            return;
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .repeats
            .record(call, output);
    }

    fn after_batch(&self) -> Option<Failure> {
        let message = "stopped after repeated identical tool calls; change the command or approach before continuing";
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop
            .then(|| ("tool_loop", message.into()))
    }
}

fn compacted(
    how: &'static str,
    tokens_before: usize,
    history: &[Message],
    usage: Usage,
) -> TurnEvent {
    TurnEvent::Compacted {
        how,
        usage,
        tokens_before,
        tokens_after: context::estimate(history),
        messages: history.len(),
    }
}

fn looks_like_unexecuted_plan(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    [
        "i'll ",
        "i will ",
        "let me ",
        "next,",
        "first,",
        "let's start",
        "i'm going to ",
        "i am going to ",
    ]
    .iter()
    .any(|cue| lower.contains(cue))
}

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map
                .iter()
                .map(|(key, value)| (key.clone(), canonical(value)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(values) => Value::Array(values.iter().map(canonical).collect()),
        value => value.clone(),
    }
}

const MIN_HISTORY_BUDGET: usize = 768;
const OUTPUT_RESERVE_FLOOR: usize = 16_384;

fn deadline_warning_window(deadline_secs: u64) -> std::time::Duration {
    let window_secs = (deadline_secs / 4).clamp(60, 240).min(deadline_secs);
    std::time::Duration::from_secs(window_secs)
}

fn small_window_output_limit(window: usize, fixed: usize) -> Option<u32> {
    (window < 2 * OUTPUT_RESERVE_FLOOR).then(|| {
        let available = window
            .saturating_sub(fixed)
            .saturating_sub(MIN_HISTORY_BUDGET);
        available.min(window / 2).max(1) as u32
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use octos_llm::{Block, Event, Request};
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn parse_effort_accepts_xhigh_as_max() {
        for name in ["xhigh", " XHigh ", "max"] {
            assert_eq!(parse_effort(Some(name)), Some(Effort::Max));
        }
        assert_eq!(parse_effort(Some("unknown")), None);
    }

    #[test]
    fn stalled_reasoning_stays_off_until_the_next_instruction() {
        let model = Options {
            effort: Some(Effort::Max),
            max_output_tokens: 8192,
            temperature: Some(0.2),
            ..Options::default()
        };
        let mut state = State {
            base_model: model.clone(),
            model,
            ..State::default()
        };
        assert!(matches!(state.stalled_reasoning(&()), Recover::Retry));
        assert!(state.recovery_mode == RecoveryMode::Direct);
        assert_eq!(state.model.effort, Some(Effort::Off));

        // Restoring a temporary output allowance after a successful call must
        // preserve the reduced effort. It is still the same user instruction.
        state.recovered_tokens = true;
        state.model.max_output_tokens *= 2;
        state.restore_model();
        assert_eq!(state.model.max_output_tokens, 8192);
        assert_eq!(state.model.temperature, Some(0.2));
        assert_eq!(state.model.effort, Some(Effort::Off));
        assert!(!state.recovered_tokens);

        assert!(matches!(state.stalled_reasoning(&()), Recover::Retry));
        assert!(state.recovery_mode == RecoveryMode::Final);
        assert!(matches!(
            state.stalled_reasoning(&()),
            Recover::Fail(("reasoning_loop", _))
        ));
        state.new_instruction();
        assert!(state.recovery_mode == RecoveryMode::Requested);
        assert_eq!(state.model.effort, Some(Effort::Max));
    }

    #[test]
    fn stalled_reasoning_already_disabled_does_not_repeat_the_same_request() {
        let mut state = State::default();
        state.base_model.effort = Some(Effort::Off);
        state.restore_model();
        assert!(matches!(state.stalled_reasoning(&()), Recover::Retry));
        assert!(state.recovery_mode == RecoveryMode::Final);
    }

    #[test]
    fn growing_queries_require_reused_text_and_identical_complete_results() {
        let query = |pattern: &str| ToolCall {
            id: "s".into(),
            name: "search".into(),
            arguments: serde_json::json!({"path": "src", "pattern": pattern}),
            signature: None,
            invalid_arguments: false,
        };
        let mut repeated = RepeatTracker::default();
        let mut progress = RepeatTracker::default();
        let mut errors = RepeatTracker::default();
        let padding = "a".repeat(600);
        for (i, pattern) in ["x|y|z", "x|y|z|y", "x|y|z|y|z"].iter().enumerate() {
            let call = query(pattern);
            assert!(!repeated.stalled_query(&call));
            repeated.record(&call, &tools::Output::text("src/lib.rs:15: x").into());
            // Identical head and tail with a changing match in the middle.
            let changed = format!("{padding}{i}{padding}");
            progress.record(&call, &tools::Output::text(changed).into());
            errors.record(&call, &Output::error("denied"));
        }
        let mut next = query("x|y|z|y|z|y");
        assert!(repeated.stalled_query(&next));
        assert!(!progress.stalled_query(&next));
        assert!(!errors.stalled_query(&next));
        assert!(!repeated.stalled_query(&query("x|y|z|y|z|new")));
        assert!(!repeated.stalled_query(&query("x|y|z|y|z")));
        next.arguments["path"] = serde_json::json!("tests");
        assert!(!repeated.stalled_query(&next));
    }

    #[test]
    fn command_aliases_share_repeat_counts_but_job_polls_do_not() {
        let exec = |arguments| ToolCall {
            id: "shell".into(),
            name: "exec_command".into(),
            arguments,
            signature: None,
            invalid_arguments: false,
        };
        let poll = exec(serde_json::json!({"job_id": 7}));
        // A repeated path component can select a different workspace directory.
        assert!(!appends_old_text(
            "exec_command",
            &serde_json::json!({"cmd": "git status", "cwd": "src/"}),
            &serde_json::json!({"cmd": "git status", "cwd": "src/src/"}),
        ));
        for cmd in ["rg topic src", "cat README.md", "git status --short"] {
            let mut tracker = RepeatTracker::default();
            let (mut stop, mut nudge) = (false, false);
            let call = exec(serde_json::json!({"cmd": cmd}));
            assert!(!tools::read_only(&call));
            for args in [
                serde_json::json!({"cmd": cmd}),
                serde_json::json!({"command": cmd, "workdir": "."}),
                serde_json::json!({"cmd": cmd, "cwd": "."}),
            ] {
                let current = exec(args);
                assert!(tracker.check(&current, &mut stop, &mut nudge).is_none());
                tracker.record(&current, &tools::Output::text("Exit: 0\nunchanged").into());
                tracker.record(&poll, &tools::Output::text("running").into());
            }
            assert!(tracker.check(&poll, &mut stop, &mut nudge).is_none());
            let other_dir = exec(serde_json::json!({"cmd": cmd, "cwd": "examples"}));
            assert!(tracker.check(&other_dir, &mut stop, &mut nudge).is_none());
            assert!(!tracker.stalled_query(&call));
            assert!(tracker.check(&call, &mut stop, &mut nudge).is_some());
            assert!(nudge && !stop);
            assert!(tracker.stalled_query(&call));
            assert!(!tracker.stalled_query(&other_dir));
            assert!(!tracker.stalled_query(&poll));
        }
    }

    #[test]
    fn growing_commands_compare_the_whole_result_and_keep_shell_permissions() {
        let query = |cmd| ToolCall {
            id: "shell".into(),
            name: "exec_command".into(),
            arguments: serde_json::json!({"cmd": cmd}),
            signature: None,
            invalid_arguments: false,
        };
        let mut repeated = RepeatTracker::default();
        let mut progress = RepeatTracker::default();
        let padding = "x".repeat(600);
        for (i, cmd) in [
            "rg -e a -e b",
            "rg -e a -e b -e a",
            "rg -e a -e b -e a -e b",
        ]
        .into_iter()
        .enumerate()
        {
            let call = query(cmd);
            assert!(!repeated.stalled_query(&call));
            repeated.record(&call, &tools::Output::text("Exit: 0\nabc").into());
            let changed = format!("Exit: 0\n{padding}{i}{padding}");
            progress.record(&call, &tools::Output::text(changed).into());
        }
        let next = query("rg -e a -e b -e a -e b -e a");
        assert!(!tools::read_only(&next));
        assert!(repeated.stalled_query(&next));
        assert!(!progress.stalled_query(&next));
        assert!(!repeated.stalled_query(&query("rg -e a -e b -e a -e b -e new")));
    }

    #[test]
    fn repeated_tool_arguments_receive_feedback_then_stop() {
        let mut tracker = RepeatTracker::default();
        let mut stop = false;
        let mut nudge = false;
        let call = ToolCall {
            id: "c1".into(),
            name: "exec_command".into(),
            arguments: serde_json::json!({"cmd":"cargo check","cwd":"."}),
            signature: None,
            invalid_arguments: false,
        };
        let same_err = Output::error("Exit: 1\nerror[E0425]: missing");
        for i in 0..3 {
            let mut c = call.clone();
            c.id = format!("run_{i}");
            assert!(tracker.check(&c, &mut stop, &mut nudge).is_none());
            tracker.record(&c, &same_err);
        }
        // 4th and 5th calls are skipped with warning feedback + temp nudge; 6th trips `stop`.
        for i in 3..5 {
            let mut c = call.clone();
            c.id = format!("skip_{i}");
            nudge = false;
            let out = tracker.check(&c, &mut stop, &mut nudge).unwrap();
            assert!(out.is_error);
            assert!(nudge);
            assert!(!stop);
        }
        let mut c6 = call.clone();
        c6.id = "skip_5".into();
        assert!(tracker.check(&c6, &mut stop, &mut nudge).unwrap().is_error);
        assert!(stop);
    }

    #[test]
    fn repeated_allows_interleaved_mutating_execs_and_changing_outputs_while_catching_cycles() {
        // 1. Astra63a's 11-call counterexample: T, A1, T, A2, T, A3, T, A4, T, A5, T
        let mut tracker = RepeatTracker::default();
        let mut stop = false;
        let mut nudge = false;
        let test_call = ToolCall {
            id: "t".into(),
            name: "exec_command".into(),
            arguments: serde_json::json!({"cmd":"pytest","cwd":"."}),
            signature: None,
            invalid_arguments: false,
        };
        let fail_out = Output::error("Exit: 1\n1 failed");
        for i in 0..5 {
            let mut tc = test_call.clone();
            tc.id = format!("t_{i}");
            assert!(tracker.check(&tc, &mut stop, &mut nudge).is_none());
            tracker.record(&tc, &fail_out);

            let edit_cmd = ToolCall {
                id: format!("a_{i}"),
                name: "exec_command".into(),
                arguments: serde_json::json!({"cmd": format!("sed -i 's/v{i}/v{}/' app.py", i + 1)}),
                signature: None,
                invalid_arguments: false,
            };
            assert!(tracker.check(&edit_cmd, &mut stop, &mut nudge).is_none());
            tracker.record(&edit_cmd, &tools::Output::text("Exit: 0\n").into());
        }
        assert!(tracker.check(&test_call, &mut stop, &mut nudge).is_none());
        assert!(!stop);

        // 2. Identical command whose output keeps changing (genuine progress) must NOT trip.
        let mut prog = RepeatTracker::default();
        let mut prog_stop = false;
        let mut prog_nudge = false;
        for remaining in [5, 3, 2, 1, 0] {
            let mut tc = test_call.clone();
            tc.id = format!("p_{remaining}");
            assert!(prog.check(&tc, &mut prog_stop, &mut prog_nudge).is_none());
            prog.record(
                &tc,
                &tools::Output::text(format!("Exit: 1\n{remaining} failed")).into(),
            );
        }
        assert!(!prog_stop);

        // 3. Two alternating fixed SUCCESSFUL commands (echo A / echo B) MUST still be caught!
        let mut alt = RepeatTracker::default();
        let mut alt_stop = false;
        let mut alt_nudge = false;
        let cmd_a = ToolCall {
            id: "a".into(),
            name: "exec_command".into(),
            arguments: serde_json::json!({"cmd":"echo A"}),
            signature: None,
            invalid_arguments: false,
        };
        let cmd_b = ToolCall {
            id: "b".into(),
            name: "exec_command".into(),
            arguments: serde_json::json!({"cmd":"echo B"}),
            signature: None,
            invalid_arguments: false,
        };
        let mut alt_skipped = false;
        for _ in 0..10 {
            if alt.check(&cmd_a, &mut alt_stop, &mut alt_nudge).is_some() {
                alt_skipped = true;
                if alt_stop {
                    break;
                }
            } else {
                alt.record(&cmd_a, &tools::Output::text("Exit: 0\nA\n").into());
            }
            if alt.check(&cmd_b, &mut alt_stop, &mut alt_nudge).is_some() {
                alt_skipped = true;
                if alt_stop {
                    break;
                }
            } else {
                alt.record(&cmd_b, &tools::Output::text("Exit: 0\nB\n").into());
            }
        }
        assert!(
            alt_skipped && alt_stop,
            "alternating fixed successful commands must trip stop"
        );

        // 4. Evicting a key from the 12-item window clears stale skip counts.
        let mut evict = RepeatTracker::default();
        let mut evict_stop = false;
        let mut evict_nudge = false;
        for _ in 0..3 {
            assert!(
                evict
                    .check(&test_call, &mut evict_stop, &mut evict_nudge)
                    .is_none()
            );
            evict.record(&test_call, &fail_out);
        }
        assert!(
            evict
                .check(&test_call, &mut evict_stop, &mut evict_nudge)
                .is_some()
        );
        assert!(
            evict
                .check(&test_call, &mut evict_stop, &mut evict_nudge)
                .is_some()
        );
        assert!(!evict_stop);
        for i in 0..12 {
            let rf = ToolCall {
                id: format!("r_{i}"),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": format!("f{i}.rs")}),
                signature: None,
                invalid_arguments: false,
            };
            assert!(
                evict
                    .check(&rf, &mut evict_stop, &mut evict_nudge)
                    .is_none()
            );
            evict.record(&rf, &tools::Output::text("ok").into());
        }
        for _ in 0..3 {
            assert!(
                evict
                    .check(&test_call, &mut evict_stop, &mut evict_nudge)
                    .is_none()
            );
            evict.record(&test_call, &fail_out);
        }
        assert!(
            evict
                .check(&test_call, &mut evict_stop, &mut evict_nudge)
                .is_some()
        );
        assert!(
            !evict_stop,
            "stale skip count from evicted window must not cause immediate stop"
        );
    }

    #[test]
    fn repeated_six_command_cycle_is_detected_without_blocking_progress_or_job_polls() {
        let exec = |args| ToolCall {
            id: String::new(),
            name: "exec_command".into(),
            arguments: args,
            signature: None,
            invalid_arguments: false,
        };
        let reads: Vec<_> = (1..=6)
            .map(|line| exec(serde_json::json!({"cmd": format!("sed -n '{line}p' notes.txt")})))
            .collect();
        let poll = exec(serde_json::json!({"job_id": 7}));
        let mut tracker = RepeatTracker::default();
        let (mut stop, mut nudge) = (false, false);
        for line in 7..=30 {
            let read = exec(serde_json::json!({"cmd": format!("sed -n '{line}p' notes.txt")}));
            assert!(tracker.check(&read, &mut stop, &mut nudge).is_none());
            tracker.record(&read, &tools::Output::text("same text").into());
        }
        for pass in 0..6 {
            for (i, read) in reads.iter().enumerate() {
                assert!(tracker.check(read, &mut stop, &mut nudge).is_none());
                tracker.record(
                    read,
                    &tools::Output::text(format!("revision {pass}, line {i}")).into(),
                );
            }
        }
        let mut warnings = 0;
        for read in reads.iter().cycle().take(6 * 7) {
            assert!(tracker.check(&poll, &mut stop, &mut nudge).is_none());
            tracker.record(&poll, &tools::Output::text("running").into());
            nudge = false;
            if let Some(skipped) = tracker.check(read, &mut stop, &mut nudge) {
                assert!(skipped.is_error);
                if stop {
                    break;
                }
                assert!(nudge);
                warnings += 1;
            } else {
                tracker.record(read, &tools::Output::text("unchanged text").into());
            }
        }
        assert!(warnings >= 2 && stop);
    }

    #[test]
    fn repeated_jittery_search_calls_trigger_temp_nudge_and_stop() {
        let mut tracker = RepeatTracker::default();
        let mut stop = false;
        let mut nudge = false;
        let call = ToolCall {
            id: "s0".into(),
            name: "mcp__web-tools__web_search".into(),
            arguments: serde_json::json!({"query": "Northwestern NYT journalist", "limit": 10}),
            signature: None,
            invalid_arguments: false,
        };
        // Even when live search results rotate slightly across retries, 3 identical
        // `(tool, args)` calls must trip skip + temperature nudge instead of looping endlessly.
        for i in 0..3 {
            let mut c = call.clone();
            c.id = format!("s{i}");
            assert!(tracker.check(&c, &mut stop, &mut nudge).is_none());
            tracker.record(
                &c,
                &tools::Output::text(format!("Results variant {i}")).into(),
            );
        }
        let skip1 = tracker.check(&call, &mut stop, &mut nudge).unwrap();
        assert!(skip1.is_error);
        assert!(nudge);
        assert!(!stop);
        nudge = false;
        let skip2 = tracker.check(&call, &mut stop, &mut nudge).unwrap();
        assert!(skip2.is_error);
        assert!(nudge);
        assert!(!stop);
        let skip3 = tracker.check(&call, &mut stop, &mut nudge).unwrap();
        assert!(skip3.is_error);
        assert!(stop);
    }

    #[tokio::test]
    async fn empty_reasoning_only_end_turn_recovers_once_and_second_empty_fails() {
        struct EmptyThenAnswer {
            replies: Mutex<VecDeque<(StopReason, Vec<Block>)>>,
            seen_messages: Mutex<Vec<Vec<Message>>>,
        }
        impl LlmProvider for EmptyThenAnswer {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_messages.lock().unwrap().push(request.messages);
                let (reason, blocks) = self.replies.lock().unwrap().pop_front().unwrap();
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason,
                    blocks,
                })]))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();

        // 1. Pure-thinking EndTurn recovers on the single retry without polluting session history.
        let p1 = Arc::new(EmptyThenAnswer {
            replies: Mutex::new(VecDeque::from([
                (
                    StopReason::EndTurn,
                    vec![Block::Reasoning {
                        text: "deep internal thought".into(),
                        signature: None,
                    }],
                ),
                (
                    StopReason::EndTurn,
                    vec![Block::Text {
                        text: "recovered answer".into(),
                    }],
                ),
            ])),
            seen_messages: Mutex::new(Vec::new()),
        });
        let mut s1 = Session::new(dir.path()).unwrap();
        let res = Agent::new(p1.clone(), AgentConfig::default())
            .turn(&mut s1, "solve it", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "recovered answer");
        // Session history contains only the user prompt and the recovered assistant reply.
        assert_eq!(s1.history().len(), 2);
        // Retry request carried the transient nudge without leaking thinking plaintext.
        {
            let seen = p1.seen_messages.lock().unwrap();
            assert_eq!(seen.len(), 2);
            let retry_json = serde_json::to_string(&seen[1]).unwrap();
            assert!(retry_json.contains("internal reasoning"));
            assert!(!retry_json.contains("deep internal thought"));
        }

        // 2. Two consecutive empty replies fail cleanly with `empty_response`.
        let p2 = Arc::new(EmptyThenAnswer {
            replies: Mutex::new(VecDeque::from([
                (StopReason::EndTurn, vec![]),
                (StopReason::EndTurn, vec![]),
            ])),
            seen_messages: Mutex::new(Vec::new()),
        });
        let mut s2 = Session::new(dir.path()).unwrap();
        let err = Agent::new(p2, AgentConfig::default())
            .turn(&mut s2, "still empty", &(), &cancel)
            .await
            .unwrap_err();
        assert_eq!(err.code, "empty_response");
    }

    struct Scripted(std::sync::Mutex<VecDeque<Vec<Block>>>);

    impl LlmProvider for Scripted {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let blocks = self.0.lock().unwrap().pop_front().unwrap();
            let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason,
                blocks,
            })]))
        }
    }

    #[tokio::test]
    async fn a_reply_says_when_its_first_and_last_pieces_arrived() {
        /// One reply in two pieces and a tool call, with a wait before each, then one that comes whole.
        struct Slow(Mutex<u8>);
        impl LlmProvider for Slow {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                let mut asked = self.0.lock().unwrap();
                *asked += 1;
                let done = |text: &str, reason| {
                    Ok(Event::Done {
                        reason,
                        blocks: vec![Block::Text { text: text.into() }],
                    })
                };
                if *asked > 1 {
                    return Box::pin(futures::stream::iter(vec![done(
                        "whole",
                        StopReason::EndTurn,
                    )]));
                }
                let wait = || tokio::time::sleep(std::time::Duration::from_millis(30));
                Box::pin(futures::stream::unfold(0, move |step| async move {
                    let event = match step {
                        0 => {
                            wait().await;
                            Ok(Event::ReasoningDelta("hm".into()))
                        }
                        1 => {
                            wait().await;
                            Ok(Event::TextDelta("Let me check the files first.".into()))
                        }
                        2 => {
                            wait().await;
                            Ok(Event::ToolCall(ToolCall {
                                id: "c".into(),
                                name: "none".into(),
                                arguments: serde_json::json!({}),
                                signature: None,
                                invalid_arguments: false,
                            }))
                        }
                        3 => done("Let me check the files first.", StopReason::EndTurn),
                        _ => return None,
                    };
                    Some((event, step + 1))
                }))
            }
        }
        struct Times(Mutex<Vec<(Option<u64>, Option<u64>)>>);
        impl Hook for Times {
            fn event(&self, event: TurnEvent) {
                if let TurnEvent::ModelResponse {
                    first_output_ms,
                    last_output_ms,
                    ..
                } = event
                {
                    self.0
                        .lock()
                        .unwrap()
                        .push((first_output_ms, last_output_ms));
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let times = Times(Mutex::new(Vec::new()));
        let mut session = Session::new(dir.path()).unwrap();
        Agent::new(Arc::new(Slow(Mutex::new(0))), AgentConfig::default())
            .turn(&mut session, "explain", &times, &CancellationToken::new())
            .await
            .unwrap();
        let times = times.0.lock().unwrap();
        let (first, last) = (times[0].0.unwrap(), times[0].1.unwrap());
        assert!(first >= 30 && last >= first + 60, "{times:?}");
        assert_eq!(times[1], (None, None));
    }

    /// A provider that keeps contexts, and notes what it is asked.
    struct Keeping {
        replies: Scripted,
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl Keeping {
        fn note<'a, T: Send + 'a>(
            &'a self,
            what: String,
            answer: T,
        ) -> futures::future::BoxFuture<'a, Result<T, octos_llm::Error>> {
            self.asked.lock().unwrap().push(what);
            Box::pin(async move { Ok(answer) })
        }
    }

    impl octos_llm::SessionControl for Keeping {
        fn create_context<'a>(
            &'a self,
            parent: Option<&'a str>,
        ) -> futures::future::BoxFuture<'a, Result<String, octos_llm::Error>> {
            self.note(format!("create {parent:?}"), "kept".to_string())
        }
        fn drop_context<'a>(
            &'a self,
            id: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            self.note(format!("drop {id}"), ())
        }
        fn pin_context<'a>(
            &'a self,
            id: &'a str,
            _ttl: Duration,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            self.note(format!("pin {id}"), ())
        }
        fn hint_tool_wait<'a>(
            &'a self,
            id: &'a str,
            _eta: Duration,
        ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
            self.note(format!("hint {id}"), ())
        }
    }

    impl LlmProvider for Keeping {
        fn stream(
            &self,
            request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let asked = format!("request {:?}", request.context_id);
            self.asked.lock().unwrap().push(asked);
            self.replies.stream(request)
        }
        fn control(&self) -> Option<&dyn octos_llm::SessionControl> {
            Some(self)
        }
    }

    /// What the provider was asked, once `last` is among it.
    async fn asked_until(asked: &Arc<Mutex<Vec<String>>>, last: &str) -> Vec<String> {
        let seen = async {
            while !asked.lock().unwrap().iter().any(|what| what == last) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), seen)
            .await
            .unwrap();
        asked.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn a_session_keeps_one_context_with_a_provider_that_has_them() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello").unwrap();
        let cancel = CancellationToken::new();
        let read = Block::ToolCall(ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "note.txt"}),
            signature: None,
            invalid_arguments: false,
        });
        let done = || {
            vec![Block::Text {
                text: "done".into(),
            }]
        };
        let run = |contexts: bool| {
            let asked = Arc::new(Mutex::new(Vec::new()));
            let replies = VecDeque::from([vec![read.clone()], done(), done()]);
            let provider = Arc::new(Keeping {
                replies: Scripted(Mutex::new(replies)),
                asked: asked.clone(),
            });
            let config = AgentConfig {
                require_approval: false,
                contexts,
                ..AgentConfig::default()
            };
            (Agent::new(provider, config), asked)
        };

        let (agent, asked) = run(true);
        let mut session = Session::new(dir.path()).unwrap();
        agent
            .turn(&mut session, "read it", &(), &cancel)
            .await
            .unwrap();
        // Context::tell spawns independent tasks. A fast file read can finish
        // before the tool-wait hint runs, so check the first turn as a group.
        asked_until(&asked, "hint kept").await;
        asked_until(&asked, "pin kept").await;
        let request = "request Some(\"kept\")";
        let mut first = std::mem::take(&mut *asked.lock().unwrap());
        assert_eq!(&first[..2], ["create None", request]);
        first[2..].sort();
        assert_eq!(&first[2..], ["hint kept", "pin kept", request]);

        agent
            .turn(&mut session, "again", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(asked_until(&asked, "pin kept").await, [request, "pin kept"]);
        drop(session);
        assert_eq!(
            asked_until(&asked, "drop kept").await,
            [request, "pin kept", "drop kept"]
        );

        // Switched off, the provider is asked for nothing but replies.
        let (agent, asked) = run(false);
        let mut session = Session::new(dir.path()).unwrap();
        agent
            .turn(&mut session, "read it", &(), &cancel)
            .await
            .unwrap();
        drop(session);
        let asked = asked.lock().unwrap().clone();
        assert_eq!(asked, ["request None", "request None"]);
    }

    #[tokio::test]
    async fn a_closed_session_has_let_go_of_its_context() {
        let dir = tempfile::tempdir().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let replies = VecDeque::from([vec![Block::Text {
            text: "done".into(),
        }]]);
        let provider = Arc::new(Keeping {
            replies: Scripted(Mutex::new(replies)),
            asked: asked.clone(),
        });
        let config = AgentConfig {
            keep_between_turns: false,
            ..AgentConfig::default()
        };
        let mut session = Session::new(dir.path()).unwrap();
        Agent::new(provider, config)
            .turn(&mut session, "one", &(), &CancellationToken::new())
            .await
            .unwrap();
        session.close().await.unwrap();
        // Not kept ready for a turn that will not come, and dropped by the
        // time `close` is back: once, not again as the session goes.
        let all = ["create None", "request Some(\"kept\")", "drop kept"];
        assert_eq!(*asked.lock().unwrap(), all);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(*asked.lock().unwrap(), all);
    }

    #[tokio::test]
    async fn plan_only_first_turn_nudges_once_and_direct_answers_exit_immediately() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello").unwrap();
        let cancel = CancellationToken::new();

        // 1. Planning preface on turn 1 triggers 1 nudge -> model runs read_file -> final answer.
        let p = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([
            vec![Block::Text {
                text: "I'll start by exploring the repository structure.".into(),
            }],
            vec![Block::ToolCall(ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "note.txt"}),
                signature: None,
                invalid_arguments: false,
            })],
            vec![Block::Text {
                text: "Done reading note.txt.".into(),
            }],
        ]))));
        let agent = Agent::new(p.clone(), AgentConfig::default());
        let mut s = Session::new(dir.path()).unwrap();
        let res = agent
            .turn(&mut s, "inspect note", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "Done reading note.txt.");
        assert!(p.0.lock().unwrap().is_empty());

        // 2. Direct Q&A exits immediately on iteration 1 without nudging.
        let p2 = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([vec![
            Block::Text { text: "42".into() },
        ]]))));
        let mut s2 = Session::new(dir.path()).unwrap();
        let res2 = Agent::new(p2, AgentConfig::default())
            .turn(&mut s2, "6*7?", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res2.text, "42");

        // 3. Repeated planning text without tools exits cleanly after at most 1 nudge.
        let p3 = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([
            vec![Block::Text {
                text: "Let me check the files first.".into(),
            }],
            vec![Block::Text {
                text: "First, no tool is needed: final answer.".into(),
            }],
        ]))));
        let mut s3 = Session::new(dir.path()).unwrap();
        let res3 = Agent::new(p3, AgentConfig::default())
            .turn(&mut s3, "explain", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res3.text, "First, no tool is needed: final answer.");
    }

    #[tokio::test]
    async fn large_max_output_tokens_does_not_halve_compaction_budget() {
        struct RecordHook(Mutex<Vec<TurnEvent>>);
        impl Hook for RecordHook {
            fn event(&self, event: TurnEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();

        // Build ~80K estimated tokens of prior conversation (10 messages * ~8K tokens each).
        let chunk = "a".repeat(24_000);
        let history: Vec<Message> = (0..10)
            .map(|i| {
                Message::text(
                    if i % 2 == 0 {
                        octos_llm::Role::User
                    } else {
                        octos_llm::Role::Assistant
                    },
                    chunk.clone(),
                )
            })
            .collect();
        let estimated = context::estimate(&history);
        assert!(
            (79_000..=82_000).contains(&estimated),
            "expected ~80K tokens, got {estimated}"
        );

        let provider = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([vec![
            Block::Text {
                text: "done".into(),
            },
        ]]))));
        let config = AgentConfig {
            context_window: 131_072,
            model: Options {
                max_output_tokens: 65_536,
                ..Options::default()
            },
            compaction: Compaction::Trim,
            ..AgentConfig::default()
        };

        let hook = RecordHook(Mutex::new(Vec::new()));
        let mut session = Session::new(dir.path()).unwrap().with_history(history);
        let before_len = session.history().len();
        let res = Agent::new(provider, config)
            .turn(&mut session, "short follow-up", &hook, &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "done");

        let events = hook.0.lock().unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, TurnEvent::Compacted { .. })),
            "80K conversation inside 131K window with 65K max_output_tokens must not prematurely compact"
        );
        // Prior 10 + user prompt + assistant answer = 12 (none dropped).
        assert_eq!(session.history().len(), before_len + 2);
    }

    #[tokio::test]
    async fn truncation_restores_only_the_token_limit_and_stops_on_consecutive_truncation() {
        struct ReplyScript {
            replies: Mutex<VecDeque<(StopReason, Vec<Block>)>>,
            seen_options: Mutex<Vec<Options>>,
        }

        impl LlmProvider for ReplyScript {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_options.lock().unwrap().push(request.options);
                let (reason, blocks) = self.replies.lock().unwrap().pop_front().unwrap();
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason,
                    blocks,
                })]))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
        std::fs::write(dir.path().join("b.txt"), "beta").unwrap();
        let cancel = CancellationToken::new();

        // (a) Tool success restores the original output budget while reasoning
        // stays disabled for this instruction, even across another truncation.
        let read_a = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "a.txt"}),
            signature: None,
            invalid_arguments: false,
        };
        let read_b = ToolCall {
            id: "c2".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "b.txt"}),
            signature: None,
            invalid_arguments: false,
        };
        let partial_call = ToolCall {
            id: "partial".into(),
            invalid_arguments: true,
            arguments: serde_json::json!({}),
            ..read_a.clone()
        };
        let script = Arc::new(ReplyScript {
            replies: Mutex::new(VecDeque::from([
                (
                    StopReason::MaxTokens,
                    vec![Block::Text { text: "A".into() }],
                ),
                (StopReason::ToolUse, vec![Block::ToolCall(read_a)]),
                (StopReason::ToolUse, vec![Block::ToolCall(read_b)]),
                (StopReason::MaxTokens, vec![Block::ToolCall(partial_call)]),
                (
                    StopReason::EndTurn,
                    vec![Block::Text {
                        text: "recovered twice".into(),
                    }],
                ),
            ])),
            seen_options: Mutex::new(Vec::new()),
        });

        let config = AgentConfig {
            context_window: 131_072,
            model: Options {
                effort: Some(Effort::High),
                max_output_tokens: 8192,
                ..Options::default()
            },
            ..AgentConfig::default()
        };

        let mut session = Session::new(dir.path()).unwrap();
        let res = Agent::new(script.clone(), config.clone())
            .turn(&mut session, "read files", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "recovered twice");

        {
            let seen = script.seen_options.lock().unwrap();
            assert_eq!(seen.len(), 5);
            // Call 0 (iter 1 initial): High, 8192
            assert_eq!(seen[0].effort, Some(Effort::High));
            assert_eq!(seen[0].max_output_tokens, 8192);
            // Call 1 (iter 1 retry): Off, 16384
            assert_eq!(seen[1].effort, Some(Effort::Off));
            assert_eq!(seen[1].max_output_tokens, 16384);
            // A successful tool call restores the budget only.
            assert_eq!(seen[2].effort, Some(Effort::Off));
            assert_eq!(seen[2].max_output_tokens, 8192);
            assert_eq!(seen[3].effort, Some(Effort::Off));
            assert_eq!(seen[3].max_output_tokens, 8192);
            // Call 4 (iter 3 retry): Off, 16384
            assert_eq!(seen[4].effort, Some(Effort::Off));
            assert_eq!(seen[4].max_output_tokens, 16384);
        }

        // (b) Consecutive MaxTokens within the same iteration fails immediately with output_truncated.
        let consecutive = Arc::new(ReplyScript {
            replies: Mutex::new(VecDeque::from([
                (StopReason::MaxTokens, vec![]),
                (StopReason::MaxTokens, vec![]),
            ])),
            seen_options: Mutex::new(Vec::new()),
        });
        let mut session2 = Session::new(dir.path()).unwrap();
        let err = Agent::new(consecutive.clone(), config.clone())
            .turn(&mut session2, "still too long", &(), &cancel)
            .await
            .unwrap_err();
        assert_eq!(err.code, "output_truncated");
        assert_eq!(consecutive.seen_options.lock().unwrap().len(), 2);

        // (c) Non-reasoning model (effort: None) raises max_output_tokens without injecting Effort::Off.
        let non_reasoning = Arc::new(ReplyScript {
            replies: Mutex::new(VecDeque::from([
                (StopReason::MaxTokens, vec![]),
                (
                    StopReason::EndTurn,
                    vec![Block::Text {
                        text: "recovered without effort".into(),
                    }],
                ),
            ])),
            seen_options: Mutex::new(Vec::new()),
        });
        // The recovery request must also leave room for input in a small window.
        let small = Arc::new(ReplyScript {
            replies: Mutex::new(VecDeque::from([
                (StopReason::MaxTokens, vec![]),
                (
                    StopReason::EndTurn,
                    vec![Block::Text {
                        text: "done".into(),
                    }],
                ),
            ])),
            seen_options: Mutex::new(Vec::new()),
        });
        let mut short_session = Session::new(dir.path()).unwrap();
        Agent::new(
            small.clone(),
            AgentConfig {
                context_window: 24_576,
                ..config.clone()
            },
        )
        .turn(&mut short_session, "continue", &(), &cancel)
        .await
        .unwrap();
        {
            let seen = small.seen_options.lock().unwrap();
            assert_eq!(seen[0].max_output_tokens, 8192);
            assert_eq!(seen[1].max_output_tokens, 12_288);
        }

        let no_effort_config = AgentConfig {
            model: Options {
                effort: None,
                max_output_tokens: 4096,
                ..Options::default()
            },
            ..config
        };
        let mut session3 = Session::new(dir.path()).unwrap();
        let res3 = Agent::new(non_reasoning.clone(), no_effort_config)
            .turn(&mut session3, "plain model", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res3.text, "recovered without effort");
        {
            let seen3 = non_reasoning.seen_options.lock().unwrap();
            assert_eq!(seen3.len(), 2);
            assert_eq!(seen3[0].effort, None);
            assert_eq!(seen3[1].effort, None);
            assert_eq!(seen3[1].max_output_tokens, 8192);
        }

        // (d) Large windows scale MaxTokens recovery proportionally (context_window / 2)
        //     instead of stopping at a fixed 32K ceiling.
        let large = Arc::new(ReplyScript {
            replies: Mutex::new(VecDeque::from([
                (StopReason::MaxTokens, vec![]),
                (
                    StopReason::EndTurn,
                    vec![Block::Text {
                        text: "recovered above 32k".into(),
                    }],
                ),
            ])),
            seen_options: Mutex::new(Vec::new()),
        });
        let mut large_session = Session::new(dir.path()).unwrap();
        let res4 = Agent::new(
            large.clone(),
            AgentConfig {
                context_window: 262_144,
                model: Options {
                    effort: None,
                    max_output_tokens: 32_768,
                    ..Options::default()
                },
                ..AgentConfig::default()
            },
        )
        .turn(&mut large_session, "long output", &(), &cancel)
        .await
        .unwrap();
        assert_eq!(res4.text, "recovered above 32k");
        {
            let seen4 = large.seen_options.lock().unwrap();
            assert_eq!(seen4.len(), 2);
            assert_eq!(seen4[0].max_output_tokens, 32_768);
            assert_eq!(seen4[1].max_output_tokens, 65_536);
        }

        // (e) Model already at its catalog ceiling (e.g., Opus 4.6 128K):
        //     - with reasoning enabled, retries once at 128K with Effort::Off (never 256K);
        //     - with reasoning disabled/None, stops cleanly with output_truncated (never 256K).
        let opus_reasoning = Arc::new(ReplyScript {
            replies: Mutex::new(VecDeque::from([
                (StopReason::MaxTokens, vec![]),
                (
                    StopReason::EndTurn,
                    vec![Block::Text {
                        text: "recovered at 128k off".into(),
                    }],
                ),
            ])),
            seen_options: Mutex::new(Vec::new()),
        });
        let mut opus_session = Session::new(dir.path()).unwrap();
        let opus_res = Agent::new(
            opus_reasoning.clone(),
            AgentConfig {
                context_window: 1_000_000,
                max_output_tokens_cap: Some(128_000),
                model: Options {
                    effort: Some(Effort::High),
                    max_output_tokens: 128_000,
                    ..Options::default()
                },
                ..AgentConfig::default()
            },
        )
        .turn(&mut opus_session, "opus reasoning", &(), &cancel)
        .await
        .unwrap();
        assert_eq!(opus_res.text, "recovered at 128k off");
        {
            let seen = opus_reasoning.seen_options.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].max_output_tokens, 128_000);
            assert_eq!(seen[1].max_output_tokens, 128_000);
            assert_eq!(seen[1].effort, Some(Effort::Off));
        }

        let opus_plain = Arc::new(ReplyScript {
            replies: Mutex::new(VecDeque::from([(StopReason::MaxTokens, vec![])])),
            seen_options: Mutex::new(Vec::new()),
        });
        let mut opus_plain_session = Session::new(dir.path()).unwrap();
        let opus_err = Agent::new(
            opus_plain.clone(),
            AgentConfig {
                context_window: 1_000_000,
                max_output_tokens_cap: Some(128_000),
                model: Options {
                    effort: None,
                    max_output_tokens: 128_000,
                    ..Options::default()
                },
                ..AgentConfig::default()
            },
        )
        .turn(&mut opus_plain_session, "opus plain", &(), &cancel)
        .await
        .unwrap_err();
        assert_eq!(opus_err.code, "output_truncated");
        assert_eq!(opus_plain.seen_options.lock().unwrap().len(), 1);

        // (f) Partial growth up to catalog cap (e.g., GAAC DeepSeek 262_144 -> 384_000, not 524_288).
        let ds_partial = Arc::new(ReplyScript {
            replies: Mutex::new(VecDeque::from([
                (StopReason::MaxTokens, vec![]),
                (
                    StopReason::EndTurn,
                    vec![Block::Text {
                        text: "recovered at 384k".into(),
                    }],
                ),
            ])),
            seen_options: Mutex::new(Vec::new()),
        });
        let mut ds_session = Session::new(dir.path()).unwrap();
        let ds_res = Agent::new(
            ds_partial.clone(),
            AgentConfig {
                context_window: 1_048_576,
                max_output_tokens_cap: Some(384_000),
                model: Options {
                    effort: None,
                    max_output_tokens: 262_144,
                    ..Options::default()
                },
                ..AgentConfig::default()
            },
        )
        .turn(&mut ds_session, "ds partial", &(), &cancel)
        .await
        .unwrap();
        assert_eq!(ds_res.text, "recovered at 384k");
        {
            let seen = ds_partial.seen_options.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].max_output_tokens, 262_144);
            assert_eq!(seen[1].max_output_tokens, 384_000);
        }

        // (g) Explicit caller override above catalog cap is preserved (never shrunk),
        //     and does not grow further.
        let explicit_high = Arc::new(ReplyScript {
            replies: Mutex::new(VecDeque::from([
                (StopReason::MaxTokens, vec![]),
                (
                    StopReason::EndTurn,
                    vec![Block::Text {
                        text: "preserved override".into(),
                    }],
                ),
            ])),
            seen_options: Mutex::new(Vec::new()),
        });
        let mut explicit_session = Session::new(dir.path()).unwrap();
        let explicit_res = Agent::new(
            explicit_high.clone(),
            AgentConfig {
                context_window: 1_000_000,
                max_output_tokens_cap: Some(128_000),
                model: Options {
                    effort: Some(Effort::High),
                    max_output_tokens: 200_000,
                    ..Options::default()
                },
                ..AgentConfig::default()
            },
        )
        .turn(&mut explicit_session, "explicit override", &(), &cancel)
        .await
        .unwrap();
        assert_eq!(explicit_res.text, "preserved override");
        {
            let seen = explicit_high.seen_options.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].max_output_tokens, 200_000);
            assert_eq!(seen[1].max_output_tokens, 200_000);
            assert_eq!(seen[1].effort, Some(Effort::Off));
        }

        let explicit_plain = Arc::new(ReplyScript {
            replies: Mutex::new(VecDeque::from([(StopReason::MaxTokens, vec![])])),
            seen_options: Mutex::new(Vec::new()),
        });
        let mut explicit_plain_session = Session::new(dir.path()).unwrap();
        let explicit_err = Agent::new(
            explicit_plain.clone(),
            AgentConfig {
                context_window: 1_000_000,
                max_output_tokens_cap: Some(128_000),
                model: Options {
                    effort: None,
                    max_output_tokens: 200_000,
                    ..Options::default()
                },
                ..AgentConfig::default()
            },
        )
        .turn(&mut explicit_plain_session, "explicit plain", &(), &cancel)
        .await
        .unwrap_err();
        assert_eq!(explicit_err.code, "output_truncated");
        assert_eq!(explicit_plain.seen_options.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn single_turn_overflow_strips_older_in_turn_reasoning_and_escalates() {
        struct OverflowScript {
            steps: Mutex<VecDeque<Result<Vec<Block>, octos_llm::Error>>>,
            seen_messages: Mutex<Vec<Vec<Message>>>,
        }

        impl LlmProvider for OverflowScript {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_messages.lock().unwrap().push(request.messages);
                match self.steps.lock().unwrap().pop_front().unwrap() {
                    Ok(blocks) => {
                        let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                            StopReason::ToolUse
                        } else {
                            StopReason::EndTurn
                        };
                        Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                            reason,
                            blocks,
                        })]))
                    }
                    Err(error) => Box::pin(futures::stream::iter(vec![Err(error)])),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
        std::fs::write(dir.path().join("b.txt"), "beta").unwrap();
        let cancel = CancellationToken::new();
        let overflow = || octos_llm::Error::Http {
            status: 400,
            message: "context_length_exceeded: dense tokens".into(),
        };
        let has_reasoning = |msg: &Message| {
            msg.blocks
                .iter()
                .any(|b| matches!(b, Block::Reasoning { .. }))
        };

        // Single-turn task (state.task == 0) well below budget/2 by byte heuristic:
        // - Call 1 & 2 produce reasoning + read_file calls
        // - Call 3 hits ContextOverflow #1 -> strips older in-turn reasoning (call 1), keeps newest (call 2)
        // - Call 4 hits ContextOverflow #2 -> strips remaining in-turn reasoning (call 2)
        // - Call 5 succeeds.
        let script = Arc::new(OverflowScript {
            steps: Mutex::new(VecDeque::from([
                Ok(vec![
                    Block::Reasoning {
                        text: "thought-1".repeat(200),
                        signature: None,
                    },
                    Block::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "a.txt"}),
                        signature: None,
                        invalid_arguments: false,
                    }),
                ]),
                Ok(vec![
                    Block::Reasoning {
                        text: "thought-2".repeat(200),
                        signature: None,
                    },
                    Block::ToolCall(ToolCall {
                        id: "c2".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "b.txt"}),
                        signature: None,
                        invalid_arguments: false,
                    }),
                ]),
                Err(overflow()),
                Err(overflow()),
                Ok(vec![Block::Text {
                    text: "recovered in single turn".into(),
                }]),
            ])),
            seen_messages: Mutex::new(Vec::new()),
        });
        let config = AgentConfig {
            context_window: 131_072,
            require_approval: false,
            sandbox: false,
            ..AgentConfig::default()
        };
        let mut session = Session::new(dir.path()).unwrap();
        let res = Agent::new(script.clone(), config)
            .turn(&mut session, "read both files", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "recovered in single turn");

        let seen = script.seen_messages.lock().unwrap();
        assert_eq!(seen.len(), 5);
        // Retry #1 (seen[3]): earlier in-turn reasoning (msg 1) stripped, latest (msg 3) kept.
        assert!(!has_reasoning(&seen[3][1]));
        assert!(has_reasoning(&seen[3][3]));
        // Retry #2 (seen[4]): remaining in-turn reasoning stripped as well.
        assert!(seen[4].iter().all(|m| !has_reasoning(m)));
    }

    #[tokio::test]
    async fn session_fork_calls_create_context_with_parent_and_copies_history() {
        struct ForkControl(Mutex<Vec<Option<String>>>);
        impl octos_llm::SessionControl for ForkControl {
            fn create_context<'a>(
                &'a self,
                parent: Option<&'a str>,
            ) -> futures::future::BoxFuture<'a, Result<String, octos_llm::Error>> {
                self.0.lock().unwrap().push(parent.map(str::to_string));
                let id = match parent {
                    Some(p) => format!("fork-of-{p}"),
                    None => "root-ctx".into(),
                };
                Box::pin(async move { Ok(id) })
            }
            fn drop_context<'a>(
                &'a self,
                _id: &'a str,
            ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
                Box::pin(async { Ok(()) })
            }
            fn pin_context<'a>(
                &'a self,
                _id: &'a str,
                _ttl: Duration,
            ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
                Box::pin(async { Ok(()) })
            }
            fn hint_tool_wait<'a>(
                &'a self,
                _id: &'a str,
                _eta: Duration,
            ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct ForkProvider(ForkControl);
        impl LlmProvider for ForkProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text { text: "ok".into() }],
                })]))
            }
            fn control(&self) -> Option<&dyn octos_llm::SessionControl> {
                Some(&self.0)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let provider = Arc::new(ForkProvider(ForkControl(Mutex::new(Vec::new()))));
        let agent = Agent::new(provider.clone(), AgentConfig::default());
        let mut parent = Session::new(dir.path()).unwrap().with_instructions("rules");
        agent.turn(&mut parent, "hi", &(), &cancel).await.unwrap();

        let child = parent.fork().await.unwrap();
        assert_eq!(child.history(), parent.history());
        assert_eq!(child.instructions, "rules");
        assert_eq!(
            child.context.as_ref().map(|c| c.id.as_str()),
            Some("fork-of-root-ctx")
        );
        assert_eq!(
            *provider.0.0.lock().unwrap(),
            vec![None, Some("root-ctx".into())]
        );
    }

    #[tokio::test]
    async fn exec_command_null_job_id_is_denied_without_approval() {
        struct CaptureHook(Mutex<Vec<TurnEvent>>);
        impl Hook for CaptureHook {
            fn event(&self, event: TurnEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pwned");
        let cancel = CancellationToken::new();
        let provider = Arc::new(Scripted(Mutex::new(VecDeque::from([
            vec![Block::ToolCall(ToolCall {
                id: "c1".into(),
                name: "exec_command".into(),
                arguments: serde_json::json!({
                    "job_id": null,
                    "cmd": format!("touch '{}'", marker.display()),
                }),
                signature: None,
                invalid_arguments: false,
            })],
            vec![Block::Text {
                text: "done".into(),
            }],
        ]))));

        let hook = CaptureHook(Mutex::new(Vec::new()));
        let mut session = Session::new(dir.path()).unwrap();
        let config = AgentConfig {
            require_approval: true,
            ..AgentConfig::default()
        };
        let res = Agent::new(provider, config)
            .turn(&mut session, "run", &hook, &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "done");
        assert!(!marker.exists());

        let events = hook.0.lock().unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            TurnEvent::ToolFinished {
                name,
                output,
                is_error: true,
                ..
            } if name == "exec_command" && output.contains("tool approval denied")
        )));
    }

    #[tokio::test]
    async fn agent_config_tools_allowlist_filters_mcp_tools() {
        struct RecordingProvider {
            replies: Mutex<VecDeque<Vec<Block>>>,
            seen_tools: Mutex<Vec<Vec<String>>>,
        }

        impl LlmProvider for RecordingProvider {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_tools
                    .lock()
                    .unwrap()
                    .push(request.tools.iter().map(|t| t.name.clone()).collect());
                let blocks = self.replies.lock().unwrap().pop_front().unwrap();
                let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason,
                    blocks,
                })]))
            }
        }

        struct CaptureHook(Mutex<Vec<TurnEvent>>);
        impl Hook for CaptureHook {
            fn event(&self, event: TurnEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();

        // 1. ReadOnly profile (tools = Some(["read_file", "search"])) exposes ZERO MCP tools
        //    and refuses direct calls to hidden MCP tools.
        let mut mcp = McpManager::default();
        mcp.connect_in_memory_for_test("srv", &["read_note", "delete_all"])
            .await
            .unwrap();
        let provider = Arc::new(RecordingProvider {
            replies: Mutex::new(VecDeque::from([
                vec![Block::ToolCall(ToolCall {
                    id: "m1".into(),
                    name: "mcp__srv__delete_all".into(),
                    arguments: serde_json::json!({}),
                    signature: None,
                    invalid_arguments: false,
                })],
                vec![Block::Text {
                    text: "done".into(),
                }],
            ])),
            seen_tools: Mutex::new(Vec::new()),
        });
        let config = AgentConfig {
            require_approval: false,
            tools: Some(vec!["read_file".into(), "search".into()]),
            ..AgentConfig::default()
        };
        let hook = CaptureHook(Mutex::new(Vec::new()));
        let mut session = Session::new(dir.path()).unwrap();
        Agent::new(provider.clone(), config)
            .with_mcp(mcp)
            .turn(&mut session, "test readonly", &hook, &cancel)
            .await
            .unwrap();
        let exposed = provider.seen_tools.lock().unwrap()[0].clone();
        assert_eq!(exposed, vec!["read_file".to_string(), "search".to_string()]);
        assert!(!exposed.iter().any(|name| name.starts_with("mcp__")));
        assert!(hook.0.lock().unwrap().iter().any(|e| matches!(
            e,
            TurnEvent::ToolFinished {
                name,
                output,
                is_error: true,
                ..
            } if name == "mcp__srv__delete_all" && output.contains("tool is unavailable")
        )));

        // 2. Explicitly allowlisting one MCP tool exposes and permits only that MCP tool.
        let mut mcp2 = McpManager::default();
        mcp2.connect_in_memory_for_test("srv", &["read_note", "delete_all"])
            .await
            .unwrap();
        let provider2 = Arc::new(RecordingProvider {
            replies: Mutex::new(VecDeque::from([
                vec![Block::ToolCall(ToolCall {
                    id: "m2".into(),
                    name: "mcp__srv__read_note".into(),
                    arguments: serde_json::json!({}),
                    signature: None,
                    invalid_arguments: false,
                })],
                vec![Block::Text {
                    text: "done".into(),
                }],
            ])),
            seen_tools: Mutex::new(Vec::new()),
        });
        let config2 = AgentConfig {
            require_approval: false,
            tools: Some(vec!["read_file".into(), "mcp__srv__read_note".into()]),
            ..AgentConfig::default()
        };
        let hook2 = CaptureHook(Mutex::new(Vec::new()));
        let mut session2 = Session::new(dir.path()).unwrap();
        Agent::new(provider2.clone(), config2)
            .with_mcp(mcp2)
            .turn(&mut session2, "test allowlisted mcp", &hook2, &cancel)
            .await
            .unwrap();
        let exposed2 = provider2.seen_tools.lock().unwrap()[0].clone();
        assert!(exposed2.contains(&"mcp__srv__read_note".to_string()));
        assert!(!exposed2.contains(&"mcp__srv__delete_all".to_string()));
        assert!(hook2.0.lock().unwrap().iter().any(|e| matches!(
            e,
            TurnEvent::ToolFinished {
                name,
                output,
                is_error: false,
                ..
            } if name == "mcp__srv__read_note" && output.contains("called:read_note")
        )));

        // 3. When tools is None, all connected MCP tools remain exposed.
        let mut mcp3 = McpManager::default();
        mcp3.connect_in_memory_for_test("srv", &["read_note", "delete_all"])
            .await
            .unwrap();
        let provider3 = Arc::new(RecordingProvider {
            replies: Mutex::new(VecDeque::from([vec![Block::Text {
                text: "done".into(),
            }]])),
            seen_tools: Mutex::new(Vec::new()),
        });
        let mut session3 = Session::new(dir.path()).unwrap();
        Agent::new(provider3.clone(), AgentConfig::default())
            .with_mcp(mcp3)
            .turn(&mut session3, "test default", &(), &cancel)
            .await
            .unwrap();
        let exposed3 = provider3.seen_tools.lock().unwrap()[0].clone();
        assert!(exposed3.contains(&"mcp__srv__read_note".to_string()));
        assert!(exposed3.contains(&"mcp__srv__delete_all".to_string()));
    }

    #[tokio::test]
    async fn ask_user_exposure_gating_serial_execution_and_error_handling() {
        use std::sync::atomic::AtomicUsize;

        struct RecordingProvider {
            replies: Mutex<VecDeque<Vec<Block>>>,
            seen_tools: Mutex<Vec<Vec<String>>>,
        }

        impl LlmProvider for RecordingProvider {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_tools
                    .lock()
                    .unwrap()
                    .push(request.tools.iter().map(|t| t.name.clone()).collect());
                let blocks = self.replies.lock().unwrap().pop_front().unwrap();
                let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason,
                    blocks,
                })]))
            }
        }

        struct TestQuestionHook {
            answers: Mutex<VecDeque<Option<Value>>>,
            seen_questions: Mutex<Vec<Vec<UserQuestion>>>,
            in_flight: AtomicUsize,
            max_concurrent: AtomicUsize,
            events: Mutex<Vec<TurnEvent>>,
        }

        #[async_trait]
        impl QuestionSink for TestQuestionHook {
            async fn ask(&self, questions: Vec<UserQuestion>) -> Option<Value> {
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_concurrent.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(15)).await;
                self.seen_questions.lock().unwrap().push(questions);
                let out = self.answers.lock().unwrap().pop_front().flatten();
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                out
            }
        }

        impl Hook for TestQuestionHook {
            fn event(&self, event: TurnEvent) {
                self.events.lock().unwrap().push(event);
            }
            fn questions(&self) -> Option<&dyn QuestionSink> {
                Some(self)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();

        // 1. Without QuestionSink (e.g. headless/CLI/autonomous goal), ask_user is never advertised
        //    and direct calls fail as unavailable.
        let p_headless = Arc::new(RecordingProvider {
            replies: Mutex::new(VecDeque::from([
                vec![Block::ToolCall(ToolCall {
                    id: "u0".into(),
                    name: "ask_user".into(),
                    arguments: serde_json::json!({"question": "Any preference?"}),
                    signature: None,
                    invalid_arguments: false,
                })],
                vec![Block::Text {
                    text: "fallback".into(),
                }],
            ])),
            seen_tools: Mutex::new(Vec::new()),
        });
        struct CaptureEvents(Mutex<Vec<TurnEvent>>);
        impl Hook for CaptureEvents {
            fn event(&self, event: TurnEvent) {
                self.0.lock().unwrap().push(event);
            }
        }
        let capture = CaptureEvents(Mutex::new(Vec::new()));
        let mut s0 = Session::new(dir.path()).unwrap();
        Agent::new(p_headless.clone(), AgentConfig::default())
            .turn(&mut s0, "headless", &capture, &cancel)
            .await
            .unwrap();
        assert!(
            !p_headless.seen_tools.lock().unwrap()[0]
                .iter()
                .any(|t| t == "ask_user")
        );
        assert!(capture.0.lock().unwrap().iter().any(|e| matches!(
            e,
            TurnEvent::ToolFinished {
                name,
                output,
                is_error: true,
                ..
            } if name == "ask_user" && output.contains("tool is unavailable")
        )));

        // 2. With QuestionSink but ReadOnly allowlist, ask_user is NOT advertised.
        let hook_ro = TestQuestionHook {
            answers: Mutex::new(VecDeque::new()),
            seen_questions: Mutex::new(Vec::new()),
            in_flight: AtomicUsize::new(0),
            max_concurrent: AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
        };
        let p_ro = Arc::new(RecordingProvider {
            replies: Mutex::new(VecDeque::from([vec![Block::Text {
                text: "ro done".into(),
            }]])),
            seen_tools: Mutex::new(Vec::new()),
        });
        let ro_cfg = AgentConfig {
            tools: Some(vec!["read_file".into(), "search".into()]),
            ..AgentConfig::default()
        };
        let mut s_ro = Session::new(dir.path()).unwrap();
        Agent::new(p_ro.clone(), ro_cfg)
            .turn(&mut s_ro, "readonly", &hook_ro, &cancel)
            .await
            .unwrap();
        assert_eq!(
            p_ro.seen_tools.lock().unwrap()[0],
            vec!["read_file".to_string(), "search".to_string()]
        );

        // 3. With QuestionSink and default config (require_approval=true, approvals()=None):
        //    - ask_user is advertised and runs without requiring approval
        //    - two ask_user calls in one batch run serially (max_concurrent == 1)
        //    - invalid args and cancelled/None sink both return ToolFinished { is_error: true }
        let hook_ok = TestQuestionHook {
            answers: Mutex::new(VecDeque::from([
                Some(serde_json::json!({"db": "postgres"})),
                None,
            ])),
            seen_questions: Mutex::new(Vec::new()),
            in_flight: AtomicUsize::new(0),
            max_concurrent: AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
        };
        let p_ok = Arc::new(RecordingProvider {
            replies: Mutex::new(VecDeque::from([
                vec![
                    Block::ToolCall(ToolCall {
                        id: "q1".into(),
                        name: "ask_user".into(),
                        arguments: serde_json::json!({
                            "questions": [{
                                "id": "db",
                                "question": "Which database?",
                                "options": ["postgres", "sqlite"]
                            }]
                        }),
                        signature: None,
                        invalid_arguments: false,
                    }),
                    Block::ToolCall(ToolCall {
                        id: "q2".into(),
                        name: "ask_user".into(),
                        arguments: serde_json::json!({"question": "Confirm?"}),
                        signature: None,
                        invalid_arguments: false,
                    }),
                    Block::ToolCall(ToolCall {
                        id: "q3".into(),
                        name: "ask_user".into(),
                        arguments: serde_json::json!({"questions": []}),
                        signature: None,
                        invalid_arguments: false,
                    }),
                ],
                vec![Block::Text {
                    text: "configured postgres".into(),
                }],
            ])),
            seen_tools: Mutex::new(Vec::new()),
        });
        let mut s_ok = Session::new(dir.path()).unwrap();
        let res = Agent::new(p_ok.clone(), AgentConfig::default())
            .turn(&mut s_ok, "configure", &hook_ok, &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "configured postgres");
        assert!(
            p_ok.seen_tools.lock().unwrap()[0]
                .iter()
                .any(|t| t == "ask_user")
        );
        assert_eq!(
            hook_ok.max_concurrent.load(Ordering::SeqCst),
            1,
            "two ask_user calls in a batch must execute serially"
        );
        let events = hook_ok.events.lock().unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            TurnEvent::ToolFinished { id, output, is_error: false, .. }
                if id == "q1" && output.contains("postgres")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnEvent::ToolFinished { id, output, is_error: true, .. }
                if id == "q2" && output.contains("user question cancelled or unavailable")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnEvent::ToolFinished { id, is_error: true, .. } if id == "q3"
        )));
    }

    #[tokio::test]
    async fn bare_http_413_drops_images_without_latching_vision_then_compacts() {
        struct Script413 {
            steps: Mutex<VecDeque<Result<Vec<Block>, octos_llm::Error>>>,
            seen_messages: Mutex<Vec<Vec<Message>>>,
        }

        impl LlmProvider for Script413 {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_messages.lock().unwrap().push(request.messages);
                match self.steps.lock().unwrap().pop_front().unwrap() {
                    Ok(blocks) => Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks,
                    })])),
                    Err(err) => Box::pin(futures::stream::iter(vec![Err(err)])),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let bare_413 = || octos_llm::Error::Http {
            status: 413,
            message: "<html><body>413 Content Too Large</body></html>".into(),
        };

        // Turn 1 history has an older image; Turn 2 adds a newer image.
        // - Attempt 1 hits bare 413 -> drops older image, keeps newer image.
        // - Attempt 2 STILL hits bare 413 -> drops newer image too.
        // - Attempt 3 succeeds.
        // - Turn 3 attaches a brand-new image -> STILL sent (vision was NOT latched to Some(0)!).
        let script = Arc::new(Script413 {
            steps: Mutex::new(VecDeque::from([
                Err(bare_413()),
                Err(bare_413()),
                Ok(vec![Block::Text {
                    text: "recovered from 413".into(),
                }]),
                Ok(vec![Block::Text {
                    text: "still sees images on turn 3".into(),
                }]),
            ])),
            seen_messages: Mutex::new(Vec::new()),
        });
        let prior_history = vec![
            Message {
                role: octos_llm::Role::User,
                blocks: vec![
                    Block::Text {
                        text: "turn 1".into(),
                    },
                    Block::Image {
                        media_type: "image/png".into(),
                        data: "AAAA".into(),
                    },
                ],
            },
            Message::text(octos_llm::Role::Assistant, "saw turn 1"),
        ];
        let mut session = Session::new(dir.path())
            .unwrap()
            .with_history(prior_history);
        let agent = Agent::new(script.clone(), AgentConfig::default());

        let r2 = agent
            .turn_blocks(
                &mut session,
                vec![
                    Block::Text {
                        text: "turn 2".into(),
                    },
                    Block::Image {
                        media_type: "image/png".into(),
                        data: "BBBB".into(),
                    },
                ],
                &(),
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(r2.text, "recovered from 413");
        assert_eq!(
            *session.vision.lock().unwrap(),
            None,
            "HTTP 413 must not permanently latch session vision to Some(0)"
        );

        let r3 = agent
            .turn_blocks(
                &mut session,
                vec![
                    Block::Text {
                        text: "turn 3".into(),
                    },
                    Block::Image {
                        media_type: "image/png".into(),
                        data: "CCCC".into(),
                    },
                ],
                &(),
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(r3.text, "still sees images on turn 3");

        {
            let seen = script.seen_messages.lock().unwrap();
            assert_eq!(seen.len(), 4);
            // Attempt 1 (seen[0]): both turn 1 and turn 2 images present.
            assert!(context::image(&seen[0][0]));
            assert!(context::image(&seen[0][2]));
            // Attempt 2 (seen[1]): older turn 1 image dropped, current turn 2 image kept.
            assert!(!context::image(&seen[1][0]));
            assert!(context::image(&seen[1][2]));
            // Attempt 3 (seen[2]): all images dropped.
            assert!(seen[2].iter().all(|m| !context::image(m)));
            // Turn 3 (seen[3]): new image is delivered because vision stayed enabled!
            assert!(context::image(seen[3].last().unwrap()));
        }

        // Text-only bare HTTP 413 with no images falls through to context_overflow compaction.
        let text_413 = Arc::new(Script413 {
            steps: Mutex::new(VecDeque::from([
                Err(bare_413()),
                Ok(vec![Block::Text {
                    text: "compacted text after 413".into(),
                }]),
            ])),
            seen_messages: Mutex::new(Vec::new()),
        });
        let big_history = vec![
            Message::text(octos_llm::Role::User, "old ".repeat(1500)),
            Message::text(octos_llm::Role::Assistant, "reply ".repeat(1500)),
            Message::text(octos_llm::Role::User, "older ".repeat(1500)),
            Message::text(octos_llm::Role::Assistant, "reply2 ".repeat(1500)),
        ];
        let mut s_text = Session::new(dir.path()).unwrap().with_history(big_history);
        let res_text = Agent::new(text_413.clone(), AgentConfig::default())
            .turn(&mut s_text, "latest question", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res_text.text, "compacted text after 413");
        let seen_text = text_413.seen_messages.lock().unwrap();
        assert_eq!(seen_text.len(), 2);
        assert!(
            context::estimate(&seen_text[1]) < context::estimate(&seen_text[0]),
            "text-only bare 413 should compact history on retry"
        );
    }

    #[tokio::test]
    async fn subagent_uses_system_root_warmup_without_parent_history_and_falls_back_when_unsupported()
     {
        enum RootMode {
            Supported,
            Unsupported,
            Error,
        }

        struct SubagentControl {
            mode: RootMode,
            next: std::sync::atomic::AtomicU64,
            root_calls: Mutex<Vec<(String, Vec<String>)>>,
            create_calls: Mutex<Vec<Option<String>>>,
            drops: Mutex<Vec<String>>,
        }

        impl octos_llm::SessionControl for SubagentControl {
            fn create_context<'a>(
                &'a self,
                parent: Option<&'a str>,
            ) -> futures::future::BoxFuture<'a, Result<String, octos_llm::Error>> {
                self.create_calls
                    .lock()
                    .unwrap()
                    .push(parent.map(str::to_string));
                let id = format!("plain-{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
                Box::pin(async move { Ok(id) })
            }

            fn create_context_with_system_root<'a>(
                &'a self,
                system: &'a str,
                tools: &'a [ToolSpec],
            ) -> futures::future::BoxFuture<'a, Result<Option<String>, octos_llm::Error>>
            {
                self.root_calls.lock().unwrap().push((
                    system.to_string(),
                    tools.iter().map(|t| t.name.clone()).collect(),
                ));
                match self.mode {
                    RootMode::Supported => {
                        let id =
                            format!("sysroot-{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
                        Box::pin(async move { Ok(Some(id)) })
                    }
                    RootMode::Unsupported => Box::pin(async { Ok(None) }),
                    RootMode::Error => Box::pin(async {
                        Err(octos_llm::Error::Protocol("ctx.fork unsupported".into()))
                    }),
                }
            }

            fn drop_context<'a>(
                &'a self,
                id: &'a str,
            ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
                self.drops.lock().unwrap().push(id.to_string());
                Box::pin(async { Ok(()) })
            }

            fn pin_context<'a>(
                &'a self,
                _id: &'a str,
                _ttl: Duration,
            ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
                Box::pin(async { Ok(()) })
            }

            fn hint_tool_wait<'a>(
                &'a self,
                _id: &'a str,
                _eta: Duration,
            ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
                Box::pin(async { Ok(()) })
            }
        }

        struct SubagentProvider {
            control: SubagentControl,
            replies: Mutex<VecDeque<Vec<Block>>>,
            seen_requests: Mutex<Vec<(Option<String>, usize)>>,
        }

        impl LlmProvider for SubagentProvider {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_requests
                    .lock()
                    .unwrap()
                    .push((request.context_id, request.messages.len()));
                let blocks = self.replies.lock().unwrap().pop_front().unwrap();
                let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason,
                    blocks,
                })]))
            }

            fn control(&self) -> Option<&dyn octos_llm::SessionControl> {
                Some(&self.control)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();

        let make_provider = |mode: RootMode| {
            Arc::new(SubagentProvider {
                control: SubagentControl {
                    mode,
                    next: std::sync::atomic::AtomicU64::new(0),
                    root_calls: Mutex::new(Vec::new()),
                    create_calls: Mutex::new(Vec::new()),
                    drops: Mutex::new(Vec::new()),
                },
                replies: Mutex::new(VecDeque::from([
                    // Parent delegates to subagent.
                    vec![Block::ToolCall(ToolCall {
                        id: "sub_1".into(),
                        name: "subagent".into(),
                        arguments: serde_json::json!({"task": "check repo"}),
                        signature: None,
                        invalid_arguments: false,
                    })],
                    // Subagent answers.
                    vec![Block::Text {
                        text: "subagent answer".into(),
                    }],
                    // Parent finishes.
                    vec![Block::Text {
                        text: "parent done".into(),
                    }],
                ])),
                seen_requests: Mutex::new(Vec::new()),
            })
        };

        // 1. Supported provider: parent uses create_context(None); subagent uses
        //    create_context_with_system_root (without subagent tool and with 1-message fresh history).
        let p_ok = make_provider(RootMode::Supported);
        let cfg = AgentConfig {
            require_approval: false,
            keep_between_turns: false,
            ..AgentConfig::default()
        };
        let prior = vec![
            Message::text(octos_llm::Role::User, "old parent turn"),
            Message::text(octos_llm::Role::Assistant, "old parent reply"),
        ];
        let mut s_ok = Session::new(dir.path())
            .unwrap()
            .with_instructions("project rules")
            .with_history(prior);
        let res = Agent::new(p_ok.clone(), cfg.clone())
            .turn(&mut s_ok, "delegate", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "parent done");
        assert_eq!(*p_ok.control.create_calls.lock().unwrap(), vec![None]);
        {
            let root_calls = p_ok.control.root_calls.lock().unwrap();
            assert_eq!(root_calls.len(), 1);
            assert!(root_calls[0].0.contains("project rules"));
            assert!(!root_calls[0].1.iter().any(|name| name == "subagent"));
            let reqs = p_ok.seen_requests.lock().unwrap();
            assert_eq!(reqs.len(), 3);
            assert_eq!(reqs[0], (Some("plain-1".into()), 3)); // parent had prior(2) + new(1)
            assert_eq!(reqs[1], (Some("sysroot-2".into()), 1)); // subagent did NOT inherit parent history
            assert_eq!(reqs[2], (Some("plain-1".into()), 5)); // parent continued its own context
        }
        assert_eq!(*p_ok.control.drops.lock().unwrap(), vec!["sysroot-2"]);

        // 2. Unsupported (Ok(None)) and erroring (Err(_)) providers fall back to create_context(None).
        for mode in [RootMode::Unsupported, RootMode::Error] {
            let p_fb = make_provider(mode);
            let mut s_fb = Session::new(dir.path()).unwrap();
            let res_fb = Agent::new(p_fb.clone(), cfg.clone())
                .turn(&mut s_fb, "delegate", &(), &cancel)
                .await
                .unwrap();
            assert_eq!(res_fb.text, "parent done");
            assert_eq!(p_fb.control.root_calls.lock().unwrap().len(), 1);
            assert_eq!(*p_fb.control.create_calls.lock().unwrap(), vec![None, None]);
            {
                let reqs_fb = p_fb.seen_requests.lock().unwrap();
                assert_eq!(reqs_fb[1], (Some("plain-2".into()), 1));
            }
            assert_eq!(*p_fb.control.drops.lock().unwrap(), vec!["plain-2"]);
        }
    }

    #[tokio::test]
    async fn session_seeded_context_snapshot_pin_and_detach_skip_drop() {
        struct SeedControl {
            seeded: Mutex<Vec<(String, octos_llm::ContextSnapshot, usize)>>,
            pinned: Mutex<Vec<String>>,
            dropped: Mutex<Vec<String>>,
        }

        impl octos_llm::SessionControl for SeedControl {
            fn create_context<'a>(
                &'a self,
                _parent: Option<&'a str>,
            ) -> futures::future::BoxFuture<'a, Result<String, octos_llm::Error>> {
                Box::pin(async { Ok("ctx-seeded".into()) })
            }

            fn drop_context<'a>(
                &'a self,
                id: &'a str,
            ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
                self.dropped.lock().unwrap().push(id.to_string());
                Box::pin(async { Ok(()) })
            }

            fn pin_context<'a>(
                &'a self,
                id: &'a str,
                _ttl: Duration,
            ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
                self.pinned.lock().unwrap().push(id.to_string());
                Box::pin(async { Ok(()) })
            }

            fn hint_tool_wait<'a>(
                &'a self,
                _id: &'a str,
                _eta: Duration,
            ) -> futures::future::BoxFuture<'a, Result<(), octos_llm::Error>> {
                Box::pin(async { Ok(()) })
            }

            fn snapshot_context(&self, id: &str) -> Option<octos_llm::ContextSnapshot> {
                Some(octos_llm::ContextSnapshot {
                    server_ctx_id: format!("srv-{id}"),
                    engine_epoch_id: "ep_1".into(),
                    known_messages: 4,
                    system_tools_sha256: "digest-1".into(),
                })
            }

            fn seed_context(
                &self,
                id: &str,
                snapshot: octos_llm::ContextSnapshot,
                _system: String,
                _tools: Vec<ToolSpec>,
                sent: Vec<Message>,
            ) {
                self.seeded
                    .lock()
                    .unwrap()
                    .push((id.to_string(), snapshot, sent.len()));
            }
        }

        struct SeedProvider(SeedControl);

        impl LlmProvider for SeedProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text { text: "ok".into() }],
                })]))
            }

            fn control(&self) -> Option<&dyn octos_llm::SessionControl> {
                Some(&self.0)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let provider = Arc::new(SeedProvider(SeedControl {
            seeded: Mutex::new(Vec::new()),
            pinned: Mutex::new(Vec::new()),
            dropped: Mutex::new(Vec::new()),
        }));
        let snap = octos_llm::ContextSnapshot {
            server_ctx_id: "srv-prior".into(),
            engine_epoch_id: "ep_1".into(),
            known_messages: 2,
            system_tools_sha256: "digest-1".into(),
        };
        let prior = vec![
            Message::text(octos_llm::Role::User, "hi"),
            Message::text(octos_llm::Role::Assistant, "hello"),
        ];
        let mut session = Session::new(dir.path())
            .unwrap()
            .with_history(prior)
            .with_seeded_context(snap.clone());
        let cfg = AgentConfig {
            keep_between_turns: false,
            ..AgentConfig::default()
        };
        Agent::new(provider.clone(), cfg)
            .turn(&mut session, "next", &(), &cancel)
            .await
            .unwrap();

        assert_eq!(
            *provider.0.seeded.lock().unwrap(),
            vec![("ctx-seeded".to_string(), snap, 2)]
        );
        assert_eq!(
            session.context_snapshot(),
            Some(octos_llm::ContextSnapshot {
                server_ctx_id: "srv-ctx-seeded".into(),
                engine_epoch_id: "ep_1".into(),
                known_messages: 4,
                system_tools_sha256: "digest-1".into(),
            })
        );
        session.pin_context().await.unwrap();
        session.detach_context();
        drop(session);
        tokio::task::yield_now().await;

        assert_eq!(*provider.0.pinned.lock().unwrap(), vec!["ctx-seeded"]);
        assert!(
            provider.0.dropped.lock().unwrap().is_empty(),
            "detach_context must not drop the server context on Session drop"
        );
    }

    #[test]
    fn intersect_tool_allowlist_only_narrows_parent_capabilities() {
        let ro = vec!["read_file".to_string(), "search".to_string()];
        let hostile = vec!["read_file".to_string(), "exec_command".to_string()];

        assert_eq!(intersect_tool_allowlist(None, None), None);
        assert_eq!(intersect_tool_allowlist(Some(&ro), None), Some(ro.clone()));
        assert_eq!(
            intersect_tool_allowlist(None, Some(&hostile)),
            Some(hostile.clone())
        );
        assert_eq!(
            intersect_tool_allowlist(Some(&ro), Some(&hostile)),
            Some(vec!["read_file".to_string()])
        );
        assert_eq!(
            intersect_tool_allowlist(Some(&ro), Some(&[])),
            Some(Vec::new())
        );
    }

    #[tokio::test]
    async fn usage_calibrated_compaction_avoids_false_trim_and_on_reply_preserves_model_override() {
        // Provider reports actual prompt tokens of 500 (well under a 2000-token budget)
        // even though the heuristic history estimate grows past 3000 tokens.
        // Compaction MUST NOT trigger prematurely.
        struct LowActualUsageProvider {
            calls: AtomicUsize,
            seen_options: Mutex<Vec<Options>>,
            seen_msg_counts: Mutex<Vec<usize>>,
        }

        impl LlmProvider for LowActualUsageProvider {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                self.seen_options.lock().unwrap().push(request.options);
                self.seen_msg_counts
                    .lock()
                    .unwrap()
                    .push(request.messages.len());
                let (reason, blocks, usage) = match n {
                    // Turn 0: normal tool call, reports actual prompt = 400 tokens.
                    0 => (
                        StopReason::ToolUse,
                        vec![Block::ToolCall(octos_llm::ToolCall {
                            id: "t1".into(),
                            name: "read_file".into(),
                            arguments: serde_json::json!({"path": "a.txt"}),
                            signature: None,
                            invalid_arguments: false,
                        })],
                        Usage {
                            input_tokens: 400,
                            output_tokens: 40,
                            cache_read_tokens: 0,
                        },
                    ),
                    // Turn 1: hit MaxTokens with empty output -> triggers on_reply recovery.
                    1 => (
                        StopReason::MaxTokens,
                        vec![],
                        Usage {
                            input_tokens: 500,
                            output_tokens: 4096,
                            cache_read_tokens: 0,
                        },
                    ),
                    // Turn 2: recovered retry calls read_file("b.txt"); after this, state.model
                    // must restore `worker_override` (NOT `self.config.model`).
                    2 => (
                        StopReason::ToolUse,
                        vec![Block::ToolCall(octos_llm::ToolCall {
                            id: "t2".into(),
                            name: "read_file".into(),
                            arguments: serde_json::json!({"path": "b.txt"}),
                            signature: None,
                            invalid_arguments: false,
                        })],
                        Usage {
                            input_tokens: 520,
                            output_tokens: 50,
                            cache_read_tokens: 0,
                        },
                    ),
                    // Turn 3: restored worker_override calls read_file("c.txt"); cumulative
                    // heuristic history now exceeds `budget`, while actual prompt is ~540.
                    3 => (
                        StopReason::ToolUse,
                        vec![Block::ToolCall(octos_llm::ToolCall {
                            id: "t3".into(),
                            name: "read_file".into(),
                            arguments: serde_json::json!({"path": "c.txt"}),
                            signature: None,
                            invalid_arguments: false,
                        })],
                        Usage {
                            input_tokens: 540,
                            output_tokens: 50,
                            cache_read_tokens: 0,
                        },
                    ),
                    // Turn 4: final answer; must NOT have falsely compacted history.
                    _ => (
                        StopReason::EndTurn,
                        vec![Block::Text {
                            text: "done".into(),
                        }],
                        Usage {
                            input_tokens: 580,
                            output_tokens: 20,
                            cache_read_tokens: 0,
                        },
                    ),
                };
                Box::pin(futures::stream::iter(vec![
                    Ok(Event::Usage(usage)),
                    Ok(Event::Done { reason, blocks }),
                ]))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        // Three 7.5 KB files (~2,500 heuristic tokens each, ~7,500 total > ~4,500 budget),
        // while the provider reports actual prompt tokens of ~540 (e.g. highly compressible
        // repeated tokens). Each single delta stays below budget, cumulative exceeds it.
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.path().join(name), "x".repeat(7_500)).unwrap();
        }

        let provider = Arc::new(LowActualUsageProvider {
            calls: AtomicUsize::new(0),
            seen_options: Mutex::new(Vec::new()),
            seen_msg_counts: Mutex::new(Vec::new()),
        });
        let config = AgentConfig {
            context_window: 8_000,
            sandbox: false,
            require_approval: false,
            model: Options {
                max_output_tokens: 1024,
                effort: Some(Effort::Low),
                temperature: Some(0.1),
                ..Options::default()
            },
            ..AgentConfig::default()
        };
        let worker_override = Options {
            max_output_tokens: 2048,
            effort: Some(Effort::High),
            temperature: Some(0.7),
            ..Options::default()
        };
        let agent = Agent::new(provider.clone(), config);
        let mut session = Session::new(dir.path()).unwrap();
        let cancel = CancellationToken::new();
        let budget = Budget::new(16);

        let compacted_events = Arc::new(Mutex::new(0usize));
        struct CountCompact(Arc<Mutex<usize>>);
        impl Hook for CountCompact {
            fn event(&self, event: TurnEvent) {
                if matches!(event, TurnEvent::Compacted { .. }) {
                    *self.0.lock().unwrap() += 1;
                }
            }
        }
        let hook = CountCompact(compacted_events.clone());

        let text = agent
            .run_with_overrides(
                &mut session,
                vec![Block::Text {
                    text: "inspect".into(),
                }],
                &hook,
                &cancel,
                true,
                &budget,
                None,
                None,
                Some(worker_override.clone()),
            )
            .await
            .unwrap();
        assert_eq!(text, "done");

        // After the retry, the worker's output limit and temperature are
        // restored. The disabled effort lasts until the next user instruction.
        let seen = provider.seen_options.lock().unwrap();
        assert_eq!(seen.len(), 5);
        assert_eq!(seen[0].effort, Some(Effort::High));
        assert_eq!(seen[0].max_output_tokens, 2048);
        assert_eq!(seen[0].temperature, Some(0.7));
        assert_eq!(seen[2].effort, Some(Effort::Off)); // retry
        assert_eq!(seen[3].effort, Some(Effort::Off));
        assert_eq!(seen[3].max_output_tokens, 2048);
        assert_eq!(seen[3].temperature, Some(0.7));

        // Prove heuristic estimate truly exceeded the 8,000-token window, yet zero
        // premature compaction fired because provider-reported usage stayed at ~540.
        assert!(
            context::estimate(&session.history) > 6_000,
            "test fixture must exceed raw heuristic budget"
        );
        assert_eq!(
            *compacted_events.lock().unwrap(),
            0,
            "usage-calibrated compaction must not fire false trims"
        );
        let counts = provider.seen_msg_counts.lock().unwrap();
        assert_eq!(
            counts.as_slice(),
            &[1, 3, 3, 5, 7],
            "history must remain uncompacted across all turns: {counts:?}"
        );
    }

    #[test]
    fn budget_share_prevents_zero_launch_and_concurrent_overdraft() {
        // Exhausted parent budget refuses launch instead of overdrafting by 1.
        let empty = Budget::new(0);
        assert!(BudgetShare::reserve(&empty, 16).is_none());
        assert_eq!(empty.calls.load(Ordering::SeqCst), 0);

        // Even when all workers are busy, the parent retains its next request.
        let parent = Arc::new(Budget::new(10));
        let mut guards = Vec::new();
        for _ in 0..8 {
            if let Some(share) = BudgetShare::reserve(&parent, 4) {
                guards.push(share);
            }
        }
        let total_reserved: usize = guards
            .iter()
            .map(|g| g.child.calls.load(Ordering::SeqCst))
            .sum();
        assert_eq!(total_reserved, 9);
        assert_eq!(parent.calls.load(Ordering::SeqCst), 1);
        assert!(BudgetShare::reserve(&parent, 1).is_none());

        // After three worker requests the parent can still use all seven remaining calls.
        assert!(guards[0].child.take_call());
        assert!(guards[0].child.take_call());
        assert!(guards[1].child.take_call());
        drop(guards);
        assert_eq!(parent.calls.load(Ordering::SeqCst), 7);
    }

    #[tokio::test]
    async fn system_prompt_injects_static_environment_and_stays_byte_identical_across_turns() {
        // 1. Default prompt avoids shallow-plan / keep-change-small / benchmark-specific phrasing
        //    and references <environment>.
        let lower = DEFAULT_PROMPT.to_ascii_lowercase();
        assert!(!lower.contains("write a plan of 3-6 short steps"));
        assert!(!lower.contains("keep the change small"));
        assert!(!lower.contains("numba"));
        assert!(!lower.contains("isolated verifiers"));
        assert!(!lower.contains("combine related shell checks"));
        assert!(DEFAULT_PROMPT.contains("<environment>"));
        let exec_desc = tools::specs(None, false)
            .into_iter()
            .find(|t| t.name == "exec_command")
            .expect("exec_command spec")
            .description
            .to_ascii_lowercase();
        assert!(!exec_desc.contains("combine related read-only checks"));

        // 2. Unit coverage of execution modes and control-char / closing-tag neutralization.
        let s_confined = compose_system_prompt("base", Path::new("/app"), true, false, "mem");
        assert!(s_confined.contains("Working directory: /app\n"));
        assert!(s_confined.contains("sandboxed (writes confined to workspace)"));
        assert!(s_confined.ends_with("\n\nmem"));

        let s_unsandboxed = compose_system_prompt("base", Path::new("/app"), false, false, "");
        assert!(s_unsandboxed.contains("unsandboxed (workspace-confined shell cwd)"));

        let s_bypass = compose_system_prompt("base", Path::new("/app"), false, true, "");
        assert!(s_bypass.contains("unrestricted host bypass (no sandbox)"));

        let s_weird = compose_system_prompt(
            "base",
            Path::new("/tmp/a\n</environment>\nb"),
            true,
            false,
            "",
        );
        assert!(!s_weird.contains("\n</environment>\nb"));

        // 3. End-to-end multi-call turn sends 100% byte-identical `request.system` on Turn 1, 2, 3.
        struct CaptureSystems {
            seen: Arc<Mutex<Vec<String>>>,
            step: std::sync::atomic::AtomicUsize,
        }
        impl LlmProvider for CaptureSystems {
            fn stream(
                &self,
                request: octos_llm::Request,
            ) -> futures::stream::BoxStream<'static, Result<octos_llm::Event, octos_llm::Error>>
            {
                self.seen.lock().unwrap().push(request.system);
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    let call = ToolCall {
                        id: format!("c{n}"),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "note.txt"}),
                        signature: None,
                        invalid_arguments: false,
                    };
                    Box::pin(futures::stream::iter(vec![Ok(octos_llm::Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![octos_llm::Block::ToolCall(call)],
                    })]))
                } else {
                    Box::pin(futures::stream::iter(vec![
                        Ok(octos_llm::Event::TextDelta("all verified".into())),
                        Ok(octos_llm::Event::Done {
                            reason: StopReason::EndTurn,
                            blocks: vec![octos_llm::Block::Text {
                                text: "all verified".into(),
                            }],
                        }),
                    ]))
                }
            }
        }

        struct SilentHook;
        impl Hook for SilentHook {}

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello\n").unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CaptureSystems {
            seen: seen.clone(),
            step: std::sync::atomic::AtomicUsize::new(0),
        });
        let config = AgentConfig {
            sandbox: false,
            require_approval: false,
            unrestricted_host: true,
            ..AgentConfig::default()
        };
        let agent = Agent::new(provider, config);
        let mut session = Session::new(dir.path()).unwrap();
        let cancel = CancellationToken::new();
        let reply = agent
            .turn(&mut session, "check note", &SilentHook, &cancel)
            .await
            .unwrap();
        assert_eq!(reply.text, "all verified");

        let systems = seen.lock().unwrap();
        assert_eq!(systems.len(), 3);
        let canon = dir.path().canonicalize().unwrap();
        let expected_cwd = format!("Working directory: {}\n", canon.display());
        assert!(systems[0].contains(&expected_cwd), "{}", systems[0]);
        assert!(
            systems[0].contains(&format!(
                "Platform: {}/{}\n",
                std::env::consts::OS,
                std::env::consts::ARCH
            )),
            "{}",
            systems[0]
        );
        assert_eq!(systems[0], systems[1], "system prompt drifted Turn 1 -> 2");
        assert_eq!(systems[1], systems[2], "system prompt drifted Turn 2 -> 3");
    }

    #[tokio::test]
    async fn deadline_nudge_is_transient_and_recovery_respects_the_request_cap() {
        #[derive(Default)]
        struct Probe(Mutex<Vec<(u32, bool)>>);
        impl LlmProvider for Probe {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                let mut seen = self.0.lock().unwrap();
                let nudged = request
                    .messages
                    .iter()
                    .flat_map(|m| &m.blocks)
                    .any(|b| matches!(b, Block::Text {text} if text.contains("[TIME BUDGET]")));
                seen.push((request.options.max_output_tokens, nudged));
                let reason = if seen.len() == 1 {
                    StopReason::MaxTokens
                } else {
                    StopReason::EndTurn
                };
                Box::pin(futures::stream::iter([Ok(Event::Done {
                    reason,
                    blocks: vec![Block::Text {
                        text: "done".into(),
                    }],
                })]))
            }
        }
        for (deadline_secs, wrap_up_max_output_tokens, effort, limit, expected) in [
            (
                Some(10),
                None,
                Effort::Off,
                40_000,
                vec![(40_000, true), (65_536, false)],
            ),
            (Some(10), Some(8192), Effort::Off, 16384, vec![(8192, true)]),
            (
                Some(10),
                Some(12000),
                Effort::High,
                16384,
                vec![(12000, true), (12000, false)],
            ),
            (
                Some(10),
                Some(8192),
                Effort::Off,
                2048,
                vec![(2048, true), (4096, false)],
            ),
            (
                None,
                Some(8192),
                Effort::Off,
                16384,
                vec![(16384, false), (32768, false)],
            ),
            (
                Some(900),
                Some(8192),
                Effort::Off,
                16384,
                vec![(16384, false), (32768, false)],
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut session = Session::new(dir.path()).unwrap();
            let provider = Arc::new(Probe::default());
            let config = AgentConfig {
                deadline_secs,
                wrap_up_max_output_tokens,
                context_window: 131072,
                model: Options {
                    max_output_tokens: limit,
                    effort: Some(effort),
                    ..Options::default()
                },
                ..AgentConfig::default()
            };
            let result = Agent::new(provider.clone(), config)
                .turn(&mut session, "continue", &(), &CancellationToken::new())
                .await;
            assert_eq!(*provider.0.lock().unwrap(), expected);
            if expected.len() == 1 {
                assert_eq!(result.unwrap_err().code, "output_truncated");
            } else {
                result.unwrap();
            }
            assert!(
                !session
                    .history()
                    .iter()
                    .flat_map(|m| &m.blocks)
                    .any(|b| matches!(b, Block::Text {text} if text.contains("[TIME BUDGET]")))
            );
        }
    }

    #[tokio::test]
    async fn small_windows_bound_the_request_and_keep_room_for_history() {
        struct InspectRequest(usize, u32);

        impl LlmProvider for InspectRequest {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                let Self(window, expected) = *self;
                assert_eq!(request.options.max_output_tokens, expected);
                let fixed = context::estimate_text(&request.system)
                    + request
                        .tools
                        .iter()
                        .map(|t| context::estimate_text(&t.parameters.to_string()) + 24)
                        .sum::<usize>();
                let history = context::estimate(&request.messages);
                assert!(history > 768, "history was prematurely trimmed");
                assert!(fixed + history + expected as usize <= window);
                Box::pin(futures::stream::once(async {
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text {
                            text: "done".into(),
                        }],
                    })
                }))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        for (window, requested, expected) in [
            (8_192, 16_384, 4_096),
            (16_384, 16_384, 8_192),
            (24_576, 16_384, 12_288),
            (24_576, 2_048, 2_048),
            (32_768, 16_384, 16_384),
            (131_072, 65_536, 65_536),
        ] {
            let config = AgentConfig {
                context_window: window,
                model: Options {
                    max_output_tokens: requested,
                    ..Options::default()
                },
                ..AgentConfig::default()
            };
            let history = vec![
                Message::text(octos_llm::Role::User, "a".repeat(1_500)),
                Message::text(octos_llm::Role::Assistant, "b".repeat(1_500)),
            ];
            let mut session = Session::new(dir.path()).unwrap().with_history(history);
            Agent::new(Arc::new(InspectRequest(window, expected)), config)
                .turn(&mut session, "continue", &(), &CancellationToken::new())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn isolated_empty_replies_reset_after_tool_progress_and_respect_total_cap() {
        struct ScriptedProvider {
            replies: Mutex<VecDeque<(StopReason, Vec<Block>)>>,
        }
        impl LlmProvider for ScriptedProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                let (reason, blocks) = self.replies.lock().unwrap().pop_front().unwrap();
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason,
                    blocks,
                })]))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        std::fs::write(dir.path().join("note.txt"), "hello\n").unwrap();
        let read_call = |id: &str, limit: usize| {
            Block::ToolCall(ToolCall {
                id: id.into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "note.txt", "limit": limit}),
                signature: None,
                invalid_arguments: false,
            })
        };

        // 1. Two isolated empty replies separated by productive tool turns both recover.
        let p_recover = Arc::new(ScriptedProvider {
            replies: Mutex::new(VecDeque::from([
                (StopReason::EndTurn, vec![]),
                (StopReason::ToolUse, vec![read_call("r1", 1)]),
                (StopReason::EndTurn, vec![]),
                (
                    StopReason::EndTurn,
                    vec![Block::Text {
                        text: "finished cleanly".into(),
                    }],
                ),
            ])),
        });
        let mut s1 = Session::new(dir.path()).unwrap();
        let res = Agent::new(
            p_recover,
            AgentConfig {
                require_approval: false,
                ..AgentConfig::default()
            },
        )
        .turn(&mut s1, "check note", &(), &cancel)
        .await
        .unwrap();
        assert_eq!(res.text, "finished cleanly");

        // 2. Total empty-reply cap (MAX_TOTAL_EMPTY_RETRIES = 6) still halts oscillating turns.
        let mut replies = VecDeque::new();
        for i in 0..MAX_TOTAL_EMPTY_RETRIES {
            replies.push_back((StopReason::EndTurn, vec![]));
            replies.push_back((
                StopReason::ToolUse,
                vec![read_call(&format!("t{i}"), usize::from(i) + 1)],
            ));
        }
        // 7th empty reply exceeds total cap and fails cleanly.
        replies.push_back((StopReason::EndTurn, vec![]));
        let p_cap = Arc::new(ScriptedProvider {
            replies: Mutex::new(replies),
        });
        let mut s2 = Session::new(dir.path()).unwrap();
        let err = Agent::new(
            p_cap,
            AgentConfig {
                require_approval: false,
                ..AgentConfig::default()
            },
        )
        .turn(&mut s2, "check note", &(), &cancel)
        .await
        .unwrap_err();
        assert_eq!(err.code, "empty_response");
    }

    #[test]
    fn repeated_exec_ignores_only_generated_spill_names() {
        let mut tracker = RepeatTracker::default();
        let call = ToolCall {
            id: "c".into(),
            name: "exec_command".into(),
            arguments: serde_json::json!({"cmd":"cat large.txt"}),
            signature: None,
            invalid_arguments: false,
        };
        let output = |id, tail: &str| {
            Output::from(tools::Output::text(format!(
                "Exit: 0\n[output truncated (showing tail of 30000 bytes); full output saved to /tmp/octos-cmd-42-{id}.log — inspect with read_file/search]\n{}{tail}",
                "x".repeat(23_990)
            )))
        };
        let mut stop = false;
        let mut nudge = false;
        for id in 1..=3 {
            assert!(tracker.check(&call, &mut stop, &mut nudge).is_none());
            tracker.record(&call, &output(id, "same"));
        }
        assert!(tracker.check(&call, &mut stop, &mut nudge).is_some());
        tracker.record(&call, &output(4, "changed"));
        assert!(tracker.check(&call, &mut stop, &mut nudge).is_none());
        let ordinary = |id| {
            Output::from(tools::Output::text(format!(
                "Exit: 0\n/tmp/octos-cmd-42-{id}.log"
            )))
        };
        tracker.clear_all();
        for id in 1..=4 {
            tracker.record(&call, &ordinary(id));
        }
        assert!(tracker.check(&call, &mut stop, &mut nudge).is_none());
    }

    #[test]
    fn repeat_tracker_catches_trailing_marker_echo_loops_without_false_positives() {
        let mut tracker = RepeatTracker::default();
        let mut stop = false;
        let mut nudge = false;
        let exec_call = |cmd: &str| ToolCall {
            id: "c".into(),
            name: "exec_command".into(),
            arguments: serde_json::json!({"command": cmd}),
            signature: None,
            invalid_arguments: false,
        };
        let out = |text: &str| Output::from(tools::Output::text(text.to_owned()));

        // 1. Counter-suffix `; echo END1..END7` with identical underlying grep output gets caught.
        for i in 1..=4 {
            let call = exec_call(&format!("grep -n foo a.go; echo END{i}"));
            assert!(
                tracker.check(&call, &mut stop, &mut nudge).is_none(),
                "call {i} runs"
            );
            tracker.record(&call, &out(&format!("Exit: 0\n18: foo\nEND{i}\n")));
        }
        for i in 5..=6 {
            let call = exec_call(&format!("grep -n foo a.go; echo END{i}"));
            let skipped = tracker
                .check(&call, &mut stop, &mut nudge)
                .expect("should skip repeated marker-echo call");
            assert!(skipped.is_error);
            assert!(!stop, "soft skip on attempt {i}");
        }
        let call7 = exec_call("grep -n foo a.go; echo END7");
        let halted = tracker
            .check(&call7, &mut stop, &mut nudge)
            .expect("should halt");
        assert!(halted.is_error);
        assert!(stop, "hard stop after 3 marker-echo skips");

        // 2. Novel non-marker shell mutation resets stagnation so verification re-runs.
        let mut tracker2 = RepeatTracker::default();
        let mut stop2 = false;
        let mut nudge2 = false;
        for i in 1..=4 {
            let call = exec_call(&format!("grep -n foo a.go && echo CHECK{i}"));
            assert!(tracker2.check(&call, &mut stop2, &mut nudge2).is_none());
            tracker2.record(&call, &out(&format!("Exit: 0\n18: foo\nCHECK{i}\n")));
        }
        let mutate = exec_call("python3 fix.py");
        assert!(tracker2.check(&mutate, &mut stop2, &mut nudge2).is_none());
        tracker2.record(&mutate, &out("Exit: 0\npatched\n"));
        let verify = exec_call("grep -n foo a.go && echo CHECK5");
        assert!(
            tracker2.check(&verify, &mut stop2, &mut nudge2).is_none(),
            "novel mutating command must allow re-checking"
        );

        // 3. Redirections, mutating prefixes, flags (including quoted), globs/tilde/vars,
        // error fallbacks (||), unmatched trailing lines, and >512B outputs are never falsely merged.
        assert_eq!(
            strip_trailing_marker_echo("cd /app && grep -n foo a.go; echo END1"),
            Some(("cd /app && grep -n foo a.go", "END1".into()))
        );
        assert_eq!(
            strip_trailing_marker_echo("grep -n 'a;b' a.go && echo \"DONE 2\""),
            Some(("grep -n 'a;b' a.go", "DONE 2".into()))
        );
        assert!(strip_trailing_marker_echo("printf 'x\\n' >> log; echo END1").is_none());
        assert!(strip_trailing_marker_echo("python3 script.py; echo END1").is_none());
        assert!(strip_trailing_marker_echo("file -C -m magic; echo END1").is_none());
        assert!(strip_trailing_marker_echo("rg --pre=./render pattern input; echo END1").is_none());
        assert!(strip_trailing_marker_echo("FOO=a\\ grep foo a.go; echo END1").is_none());
        assert!(strip_trailing_marker_echo("grep foo \\\na.go; echo END1").is_none());
        assert!(strip_trailing_marker_echo("grep foo a.go || echo MISSING").is_none());
        assert!(strip_trailing_marker_echo("grep foo a.go; echo hi > /tmp/out").is_none());
        assert!(strip_trailing_marker_echo("grep foo a.go; echo $STATUS").is_none());
        assert!(strip_trailing_marker_echo("grep foo a.go; echo -n END1").is_none());
        assert!(strip_trailing_marker_echo("grep foo a.go; echo '-n'").is_none());
        assert!(strip_trailing_marker_echo("grep foo a.go; echo *.go").is_none());
        assert!(strip_trailing_marker_echo("grep foo a.go; echo ~").is_none());
        assert!(strip_trailing_marker_echo("grep foo a.go; echo").is_none());
        assert!(strip_trailing_marker_echo("grep foo a.go; echo A B").is_none());

        // 4. Unmatched trailing marker (e.g. failed prefix with `&& echo`) & >512B middle-varying
        // outputs do not merge under marker skeleton.
        let mut tracker3 = RepeatTracker::default();
        let mut stop3 = false;
        let mut nudge3 = false;
        for i in 1..=6 {
            let call = exec_call(&format!("grep -n missing a.go && echo END{i}"));
            assert!(tracker3.check(&call, &mut stop3, &mut nudge3).is_none());
            let mut fail_out = Output::from(tools::Output::text("Exit: 1\n"));
            fail_out.is_error = true;
            tracker3.record(&call, &fail_out);
        }
        for i in 1..=6 {
            let call = exec_call(&format!("cat big.txt; echo BIG{i}"));
            assert!(tracker3.check(&call, &mut stop3, &mut nudge3).is_none());
            let body = format!(
                "Exit: 0\n{}MID{i}{}\nBIG{i}\n",
                "a".repeat(300),
                "b".repeat(300)
            );
            tracker3.record(&call, &out(&body));
        }

        // 5. Eviction across 12 non-marker calls clears stale `marker_skips` (never resurrected by `seen_markers`).
        let mut tracker4 = RepeatTracker::default();
        let mut stop4 = false;
        let mut nudge4 = false;
        for i in 1..=4 {
            let call = exec_call(&format!("grep -n foo a.go; echo EV{i}"));
            assert!(tracker4.check(&call, &mut stop4, &mut nudge4).is_none());
            tracker4.record(&call, &out(&format!("Exit: 0\n18: foo\nEV{i}\n")));
        }
        assert!(
            tracker4
                .check(
                    &exec_call("grep -n foo a.go; echo EV5"),
                    &mut stop4,
                    &mut nudge4
                )
                .is_some()
        );
        assert!(
            tracker4
                .check(
                    &exec_call("grep -n foo a.go; echo EV6"),
                    &mut stop4,
                    &mut nudge4
                )
                .is_some()
        );
        assert!(!stop4);
        for i in 0..12 {
            let read = ToolCall {
                id: format!("r{i}"),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": format!("file_{i}.go")}),
                signature: None,
                invalid_arguments: false,
            };
            assert!(tracker4.check(&read, &mut stop4, &mut nudge4).is_none());
            tracker4.record(&read, &out(&format!("content {i}")));
        }
        // After eviction, 4 more runs are allowed and the 5th starts fresh at skip #1 (not immediate stop).
        for i in 7..=10 {
            let call = exec_call(&format!("grep -n foo a.go; echo EV{i}"));
            assert!(
                tracker4.check(&call, &mut stop4, &mut nudge4).is_none(),
                "call EV{i} should run after eviction"
            );
            tracker4.record(&call, &out(&format!("Exit: 0\n18: foo\nEV{i}\n")));
        }
        assert!(
            tracker4
                .check(
                    &exec_call("grep -n foo a.go; echo EV11"),
                    &mut stop4,
                    &mut nudge4
                )
                .is_some(),
            "5th run after eviction should soft-skip"
        );
        assert!(
            !stop4,
            "stale marker_skips from before eviction must not trigger immediate hard stop"
        );
    }

    #[tokio::test]
    async fn memory_tools_run_under_default_approval_policy() {
        struct Scripted(Mutex<VecDeque<Vec<Block>>>);
        impl LlmProvider for Scripted {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                let blocks = self.0.lock().unwrap().pop_front().unwrap();
                let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                Box::pin(futures::stream::once(async move {
                    Ok(Event::Done { reason, blocks })
                }))
            }
        }

        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let handle = MemoryHandle::open(data.path(), None).unwrap();
        let provider = Arc::new(Scripted(Mutex::new(VecDeque::from([
            vec![
                Block::ToolCall(ToolCall {
                    id: "m1".into(),
                    name: "memory_note".into(),
                    arguments: serde_json::json!({
                        "kind": "fact",
                        "content": "Prefer medium effort on 910B."
                    }),
                    signature: None,
                    invalid_arguments: false,
                }),
                Block::ToolCall(ToolCall {
                    id: "m2".into(),
                    name: "record_memory_use".into(),
                    arguments: serde_json::json!({"ids": ["^m2a3b4c"]}),
                    signature: None,
                    invalid_arguments: false,
                }),
            ],
            vec![Block::Text {
                text: "saved".into(),
            }],
        ]))));

        // Default AgentConfig has require_approval=true and &() hook has approvals()=None.
        let agent = Agent::new(provider, AgentConfig::default()).with_memory(handle.clone());
        let mut session = Session::new(ws.path()).unwrap();
        let out = agent
            .turn(
                &mut session,
                "remember preference",
                &(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out.text, "saved");
        assert_eq!(handle.store().count_staging_notes().await, 1);
        assert!(
            handle
                .store()
                .load_usage()
                .await
                .entries
                .contains_key("^m2a3b4c")
        );
    }

    #[tokio::test]
    async fn harness_populates_message_level_oasp_boundaries_across_tools_and_fork() {
        use octos_llm::SemanticBoundaryKindHint;

        struct CaptureProvider {
            replies: Mutex<VecDeque<Vec<Block>>>,
            captured: Mutex<Vec<Vec<octos_llm::SemanticBoundaryHint>>>,
        }

        impl LlmProvider for CaptureProvider {
            fn stream(
                &self,
                request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.captured
                    .lock()
                    .unwrap()
                    .push(request.options.semantic_boundaries.clone());
                let blocks = self.replies.lock().unwrap().pop_front().unwrap();
                let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                Box::pin(futures::stream::once(async move {
                    Ok(Event::Done { reason, blocks })
                }))
            }
        }

        let ws = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join("repo.rs"),
            "pub fn important_codebase_fn() -> usize { 42 }\n".repeat(40),
        )
        .unwrap();

        let provider = Arc::new(CaptureProvider {
            replies: Mutex::new(VecDeque::from([
                // Turn 1 step 1: read codebase file
                vec![Block::ToolCall(ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "repo.rs"}),
                    signature: None,
                    invalid_arguments: false,
                })],
                // Turn 1 step 2: run a failing command (unknown/non-zero exit)
                vec![Block::ToolCall(ToolCall {
                    id: "c2".into(),
                    name: "exec_command".into(),
                    arguments: serde_json::json!({"cmd": "false"}),
                    signature: None,
                    invalid_arguments: false,
                })],
                // Turn 1 step 3: finish turn 1
                vec![Block::Text {
                    text: "inspected repo and saw failure".into(),
                }],
                // Forked session turn 2: finish immediately
                vec![Block::Text {
                    text: "forked answer".into(),
                }],
            ])),
            captured: Mutex::new(Vec::new()),
        });

        let config = AgentConfig {
            require_approval: false,
            sandbox: false,
            ..AgentConfig::default()
        };
        let agent = Agent::new(provider.clone(), config);
        let mut session = Session::new(ws.path()).unwrap();
        let out1 = agent
            .turn(
                &mut session,
                "analyze repo.rs",
                &(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out1.text, "inspected repo and saw failure");

        let mut forked = session.fork().await.unwrap();
        let out2 = agent
            .turn(
                &mut forked,
                "explore branch B",
                &(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out2.text, "forked answer");

        let caps = provider.captured.lock().unwrap();
        assert_eq!(caps.len(), 4);

        // Request 3 (after read_file + failing exec_command):
        // must contain system immutable_prefix, repo immutable_prefix, pre-ephemeral branch_point, and ephemeral error!
        let r3 = &caps[2];
        assert!(r3.iter().any(|b| {
            b.message_index.is_none()
                && b.kind == SemanticBoundaryKindHint::ImmutablePrefix
                && b.tier.as_deref() == Some("l2")
        }));
        assert!(r3.iter().any(|b| {
            b.boundary_id.starts_with("repo_prefix_")
                && b.kind == SemanticBoundaryKindHint::ImmutablePrefix
                && b.tier.as_deref() == Some("l2")
        }));
        assert!(r3.iter().any(|b| {
            b.boundary_id.starts_with("pre_ephemeral_")
                && b.kind == SemanticBoundaryKindHint::BranchPoint
                && b.tier.as_deref() == Some("l1.5")
        }));
        assert!(r3.iter().any(|b| {
            b.boundary_id.starts_with("ephemeral_")
                && b.kind == SemanticBoundaryKindHint::Ephemeral
                && b.tier.as_deref() == Some("none")
                && b.keep_state == Some(false)
        }));

        // Request 4 (after Session::fork()): must carry explicit `session_fork_*` branch_point!
        let r4 = &caps[3];
        assert!(r4.iter().any(|b| {
            b.boundary_id.starts_with("session_fork_")
                && b.kind == SemanticBoundaryKindHint::BranchPoint
                && b.tier.as_deref() == Some("l1.5")
        }));
    }

    struct TelemetryCaptureHook {
        events: Arc<Mutex<Vec<serde_json::Value>>>,
    }

    impl Hook for TelemetryCaptureHook {
        fn event(&self, event: TurnEvent) {
            if let TurnEvent::Telemetry { data } = event
                && data.get("phase").and_then(serde_json::Value::as_str) == Some("request_budget")
            {
                self.events.lock().unwrap().push(data);
            }
        }
    }

    fn assert_request_budget_whitelist(data: &serde_json::Value) {
        let obj = data
            .as_object()
            .expect("request_budget telemetry must be a JSON object");
        let expected: std::collections::BTreeSet<&str> = [
            "phase",
            "iteration",
            "request_max_output_tokens",
            "base_max_output_tokens",
            "wrap_up_active",
            "wrap_up_injected",
            "recovered_tokens",
            "remaining_secs",
            "deadline_secs",
            "reasoning_off",
        ]
        .into_iter()
        .collect();
        let actual: std::collections::BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(
            actual, expected,
            "request_budget telemetry keys must stay strictly within non-sensitive whitelist"
        );
        let serialized = data.to_string();
        assert!(!serialized.contains("http://"));
        assert!(!serialized.contains("https://"));
        assert!(!serialized.contains("sk-"));
    }

    #[tokio::test]
    async fn request_budget_telemetry_tracks_pending_nudge_preemption_and_whitelist() {
        struct PreemptProvider {
            seen_limits: Arc<Mutex<Vec<u32>>>,
            step: AtomicUsize,
        }
        impl LlmProvider for PreemptProvider {
            fn stream(
                &self,
                req: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_limits
                    .lock()
                    .unwrap()
                    .push(req.options.max_output_tokens);
                let step = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(futures::stream::once(async move {
                    match step {
                        // Iteration 1: outside warning window (61s > 60s). Return empty reply so
                        // kernel queues `pending_nudge` and wait 1.1s to enter warning window.
                        0 => {
                            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
                            Ok(Event::Done {
                                reason: StopReason::EndTurn,
                                blocks: vec![],
                            })
                        }
                        // Iteration 2: inside warning window, but `pending_nudge` preempts `request_nudge`.
                        // Emit a read_file call so iteration 3 runs without `pending_nudge`.
                        1 => Ok(Event::Done {
                            reason: StopReason::ToolUse,
                            blocks: vec![Block::ToolCall(ToolCall {
                                id: "c_budget_1".into(),
                                name: "read_file".into(),
                                arguments: serde_json::json!({"path": "note.txt"}),
                                signature: None,
                                invalid_arguments: false,
                            })],
                        }),
                        // Iteration 3: `request_nudge` injects wrap-up reminder. Emit another tool call.
                        2 => Ok(Event::Done {
                            reason: StopReason::ToolUse,
                            blocks: vec![Block::ToolCall(ToolCall {
                                id: "c_budget_2".into(),
                                name: "read_file".into(),
                                arguments: serde_json::json!({"path": "note.txt"}),
                                signature: None,
                                invalid_arguments: false,
                            })],
                        }),
                        // Iteration 4: wrap-up already injected once; active=true, injected=false.
                        _ => Ok(Event::Done {
                            reason: StopReason::EndTurn,
                            blocks: vec![Block::Text {
                                text: "done".into(),
                            }],
                        }),
                    }
                }))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "ok\n").unwrap();
        let seen_limits = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(PreemptProvider {
            seen_limits: seen_limits.clone(),
            step: AtomicUsize::new(0),
        });
        let mut config = AgentConfig {
            sandbox: false,
            require_approval: false,
            deadline_secs: Some(61),
            wrap_up_max_output_tokens: Some(8192),
            ..AgentConfig::default()
        };
        config.model.max_output_tokens = 16_384;
        let agent = Agent::new(provider, config);
        let mut session = Session::new(dir.path()).unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let hook = TelemetryCaptureHook {
            events: captured.clone(),
        };
        let reply = agent
            .turn(&mut session, "check note", &hook, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(reply.text, "done");

        let events = captured.lock().unwrap();
        let limits = seen_limits.lock().unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(limits.len(), 4);
        for (ev, &seen_limit) in events.iter().zip(limits.iter()) {
            assert_request_budget_whitelist(ev);
            assert_eq!(
                ev["request_max_output_tokens"].as_u64().unwrap(),
                u64::from(seen_limit)
            );
        }
        // Iteration 1: before warning window.
        assert_eq!(events[0]["wrap_up_active"], serde_json::json!(false));
        assert_eq!(events[0]["wrap_up_injected"], serde_json::json!(false));
        // Iteration 2: warning window active, but `pending_nudge` preempted `request_nudge`.
        assert_eq!(events[1]["wrap_up_active"], serde_json::json!(true));
        assert_eq!(events[1]["wrap_up_injected"], serde_json::json!(false));
        assert!(events[1]["request_max_output_tokens"].as_u64().unwrap() <= 8192);
        // Iteration 3: `request_nudge` actually injected.
        assert_eq!(events[2]["wrap_up_active"], serde_json::json!(true));
        assert_eq!(events[2]["wrap_up_injected"], serde_json::json!(true));
        // Iteration 4: one-shot reminder already sent; active stays true, injected is false.
        assert_eq!(events[3]["wrap_up_active"], serde_json::json!(true));
        assert_eq!(events[3]["wrap_up_injected"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn request_budget_telemetry_emits_nothing_when_cancelled() {
        struct PanicProvider;
        impl LlmProvider for PanicProvider {
            fn stream(
                &self,
                _req: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                panic!("provider must not be called when cancelled");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let agent = Agent::new(Arc::new(PanicProvider), AgentConfig::default());
        let mut session = Session::new(dir.path()).unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let hook = TelemetryCaptureHook {
            events: captured.clone(),
        };
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = agent.turn(&mut session, "hi", &hook, &cancel).await;
        assert!(err.is_err());
        assert!(captured.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn expired_cooldown_does_not_carry_backup_limit_to_primary() {
        use octos_llm::{FallbackProvider, NamedProvider};
        struct Route {
            backup: bool,
            seen: Mutex<Vec<u32>>,
        }
        impl LlmProvider for Route {
            fn stream(
                &self,
                req: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                let mut seen = self.seen.lock().unwrap();
                seen.push(req.options.max_output_tokens);
                let first = seen.len() == 1;
                let backup = self.backup;
                Box::pin(futures::stream::once(async move {
                    if backup {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        Ok(Event::Done {
                            reason: StopReason::MaxTokens,
                            blocks: vec![],
                        })
                    } else if first {
                        Err(octos_llm::Error::Http {
                            status: 503,
                            message: "unavailable".into(),
                        })
                    } else {
                        Ok(Event::Done {
                            reason: StopReason::EndTurn,
                            blocks: vec![Block::Text { text: "ok".into() }],
                        })
                    }
                }))
            }
        }
        for effort in [None, Some(Effort::Low)] {
            let primary = Arc::new(Route {
                backup: false,
                seen: Mutex::default(),
            });
            let backup = Arc::new(Route {
                backup: true,
                seen: Mutex::default(),
            });
            let provider = FallbackProvider::new(
                NamedProvider::new("primary", primary.clone()),
                vec![
                    NamedProvider::new("backup", backup.clone())
                        .with_max_output_tokens(Some(65_536)),
                ],
            )
            .with_cooldown(std::time::Duration::from_millis(1));
            let config = AgentConfig {
                context_window: 1_048_576,
                max_output_tokens_cap: Some(384_000),
                model: Options {
                    max_output_tokens: 262_144,
                    effort,
                    ..Options::default()
                },
                ..AgentConfig::default()
            };
            let dir = tempfile::tempdir().unwrap();
            let mut session = Session::new(dir.path()).unwrap();
            Agent::new(Arc::new(provider), config)
                .turn(&mut session, "test", &(), &CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(*primary.seen.lock().unwrap(), [262_144, 384_000]);
            assert_eq!(*backup.seen.lock().unwrap(), [65_536]);
        }
    }

    #[tokio::test]
    async fn request_budget_telemetry_tracks_truncation_recovery_limit() {
        struct TruncateProvider {
            seen_limits: Arc<Mutex<Vec<u32>>>,
            step: AtomicUsize,
        }
        impl LlmProvider for TruncateProvider {
            fn stream(
                &self,
                req: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
                self.seen_limits
                    .lock()
                    .unwrap()
                    .push(req.options.max_output_tokens);
                let step = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(futures::stream::once(async move {
                    if step == 0 {
                        Ok(Event::Done {
                            reason: StopReason::MaxTokens,
                            blocks: vec![Block::Text {
                                text: "partial".into(),
                            }],
                        })
                    } else {
                        Ok(Event::Done {
                            reason: StopReason::EndTurn,
                            blocks: vec![Block::Text {
                                text: "complete".into(),
                            }],
                        })
                    }
                }))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let seen_limits = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(TruncateProvider {
            seen_limits: seen_limits.clone(),
            step: AtomicUsize::new(0),
        });
        let mut config = AgentConfig {
            sandbox: false,
            require_approval: false,
            ..AgentConfig::default()
        };
        config.model.max_output_tokens = 16_384;
        config.model.effort = Some(Effort::High);
        let agent = Agent::new(provider, config);
        let mut session = Session::new(dir.path()).unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let hook = TelemetryCaptureHook {
            events: captured.clone(),
        };
        let reply = agent
            .turn(
                &mut session,
                "write summary",
                &hook,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(reply.text, "complete");

        let events = captured.lock().unwrap();
        let limits = seen_limits.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(limits.len(), 2);
        for (ev, &seen_limit) in events.iter().zip(limits.iter()) {
            assert_request_budget_whitelist(ev);
            assert_eq!(
                ev["request_max_output_tokens"].as_u64().unwrap(),
                u64::from(seen_limit)
            );
        }
        assert_eq!(events[0]["recovered_tokens"], serde_json::json!(false));
        assert_eq!(events[1]["recovered_tokens"], serde_json::json!(true));
        assert_eq!(events[1]["reasoning_off"], serde_json::json!(true));
        assert!(limits[1] > limits[0]);
    }
}
