//! Role-based sub-agents (`subagent` and `subagent_batch`) with OASP `ctx.fork`,
//! `fork_from_anchor`, and correlated work groups (`all | race | quorum`).

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use async_trait::async_trait;
use futures::stream::{FuturesUnordered, StreamExt};
use octos_kernel::{Budget, Output, Tools};
use octos_llm::{
    Block, Effort, LlmProvider, Message, ToolCall, ToolSpec, WorkGroupPolicy, WorkGroupSpec,
};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::{Agent, ApprovalSink, Context, Hook, Session, TurnEvent};
use crate::{board::BoardHandle, context_aging::FileTracker, tools, workflow};

/// Maximum parallel sub-agents allowed per turn / batch.
pub(crate) const MAX_SUBAGENT_CONCURRENCY: usize = 6;
const MAX_BATCH_TASKS: usize = 16;
const DEFAULT_CHILD_CALL_CAP: usize = 32;
const MAX_CHILD_CALL_CAP: usize = 96;

/// Read-only tool allowlist enforced for `Explorer` and `Reviewer` roles.
const READ_ONLY_SUBAGENT_TOOLS: &[&str] = &[
    "read_file",
    "search",
    "web_fetch",
    "web_search",
    "run_code",
    "board_post",
    "board_read",
    "board_task_list",
    "memory_search",
    "memory_load",
];

const EXPLORER_ROLE_PROMPT: &str = "\
<subagent_role name=\"explorer\">\n\
You are a read-only Explorer sub-agent. Inspect only the files and symbols needed to answer your assigned question, batching independent read_file/search calls in parallel. \
Do not attempt to edit files or run shell commands. Return a concise, factual summary with exact `path:line` citations and clearly state any gaps.\n\
</subagent_role>";

const REVIEWER_ROLE_PROMPT: &str = "\
<subagent_role name=\"reviewer\">\n\
You are a read-only Reviewer sub-agent. Audit the target code thoroughly for correctness bugs, security/permission flaws, race conditions, and edge-case regressions. \
Report only verified findings grounded in exact `path:line` evidence, ranked by severity (Critical / High / Medium / Low), with concrete impact and minimal fix guidance. Do not fabricate issues.\n\
</subagent_role>";

const WORKER_ROLE_PROMPT: &str = "\
<subagent_role name=\"worker\">\n\
You are a Worker sub-agent executing a scoped task in the workspace. Make targeted, verified changes only within your assigned scope, run focused checks when applicable, and report exact changed files, verification outcomes, and any remaining limitations.\n\
</subagent_role>";

/// Structured subagent role with host-enforced tool confinement and prompt guidance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubagentRole {
    Explorer,
    Reviewer,
    Worker,
    Custom(String),
}

impl SubagentRole {
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::Worker;
        };
        match trimmed.to_ascii_lowercase().as_str() {
            "explorer" | "explore" => Self::Explorer,
            "reviewer" | "review" => Self::Reviewer,
            "worker" => Self::Worker,
            _ => Self::Custom(trimmed.to_string()),
        }
    }

    pub(crate) fn is_read_only(&self) -> bool {
        matches!(self, Self::Explorer | Self::Reviewer)
    }

    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Explorer => "explorer",
            Self::Reviewer => "reviewer",
            Self::Worker => "worker",
            Self::Custom(name) => name.as_str(),
        }
    }

    fn role_instructions(&self) -> Option<&'static str> {
        match self {
            Self::Explorer => Some(EXPLORER_ROLE_PROMPT),
            Self::Reviewer => Some(REVIEWER_ROLE_PROMPT),
            Self::Worker => Some(WORKER_ROLE_PROMPT),
            Self::Custom(_) => None,
        }
    }

    fn default_effort(&self) -> Option<Effort> {
        match self {
            Self::Explorer => Some(Effort::Low),
            Self::Reviewer => Some(Effort::High),
            Self::Worker | Self::Custom(_) => None,
        }
    }

    fn default_tools(&self) -> Option<Vec<String>> {
        if self.is_read_only() {
            Some(
                READ_ONLY_SUBAGENT_TOOLS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
            )
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextMode {
    Fresh,
    Fork,
}

impl ContextMode {
    fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("fresh") => Ok(Self::Fresh),
            Some("fork") => Ok(Self::Fork),
            Some(other) => Err(format!(
                "invalid subagent context `{other}`; expected `fresh` or `fork`"
            )),
        }
    }
}

/// Snapshot of the parent session's tool-call-paired history and OASP context ID
/// captured right before each model request so `subagent(context="fork")` can
/// branch cleanly without unpaired tool calls or borrow conflicts.
#[derive(Clone, Default)]
pub(crate) struct ParentForkSnapshot {
    pub(crate) history: Vec<Message>,
    pub(crate) context_id: Option<String>,
    pub(crate) system: String,
    pub(crate) declared: Vec<ToolSpec>,
    pub(crate) file_tracker: FileTracker,
}

pub(crate) struct ChildHook<'a> {
    pub(crate) parent: &'a dyn Hook,
    pub(crate) allow_approvals: bool,
}

impl<'a> ChildHook<'a> {
    pub(crate) fn new(parent: &'a dyn Hook, allow_approvals: bool) -> Self {
        Self {
            parent,
            allow_approvals,
        }
    }
}

impl Hook for ChildHook<'_> {
    fn event(&self, event: TurnEvent) {
        if matches!(event, TurnEvent::ModelResponse { .. }) {
            self.parent.event(event);
        }
    }

    fn approvals(&self) -> Option<&dyn ApprovalSink> {
        if self.allow_approvals {
            self.parent.approvals()
        } else {
            None
        }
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
        // Inherit ALL remaining parent budget dimensions (deadline, output tokens,
        // read-only exploration cap, and compaction cap); refund calls if exhausted.
        let Some(child) = parent.derive_child(reserved) else {
            parent.calls.fetch_add(reserved, Ordering::AcqRel);
            return None;
        };
        Some(Self {
            parent,
            child,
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
        self.parent.add_compactions(self.child.compactions_used());
        self.parent.add_read_only_steps(self.child.read_only_used());
    }
}

struct TaskRequest {
    task: String,
    role: SubagentRole,
    context_mode: ContextMode,
    anchor_id: Option<String>,
    effort: Option<Effort>,
    model: Option<String>,
    explicit_tools: Option<Vec<String>>,
    max_calls: usize,
}

/// Runs single (`subagent`) or parallel OASP work-group (`subagent_batch`) child
/// tasks on the parent's budget with `max_depth = 1` and closing-text-only return.
pub(super) struct Subagent<'a> {
    pub(super) specs: Vec<ToolSpec>,
    pub(super) agent: &'a Agent,
    pub(super) workspace: &'a Path,
    pub(super) read_roots: Vec<PathBuf>,
    pub(super) instructions: &'a str,
    pub(super) host: &'a dyn Hook,
    pub(super) budget: &'a Budget,
    pub(super) parent_snapshot: Arc<Mutex<ParentForkSnapshot>>,
    pub(super) semaphore: Arc<Semaphore>,
}

impl Subagent<'_> {
    fn parse_task_request(obj: &Value) -> Result<TaskRequest, String> {
        let task = obj["task"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "subagent requires a non-empty `task`".to_string())?
            .to_string();
        let role = SubagentRole::parse(obj["role"].as_str());
        let context_mode = ContextMode::parse(obj["context"].as_str())?;
        let anchor_id = obj["anchor_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let effort = match obj["effort"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => None,
            Some(raw) => match super::parse_effort(Some(raw)) {
                Some(parsed) => Some(parsed),
                None => {
                    return Err(format!(
                        "invalid subagent effort `{raw}`; expected off, low, medium, high, or max"
                    ));
                }
            },
        };
        let model = obj["model"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let explicit_tools = obj.get("tools").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
        let max_calls = obj["max_calls"]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .map(|v| v.clamp(1, MAX_CHILD_CALL_CAP))
            .unwrap_or(DEFAULT_CHILD_CALL_CAP);
        Ok(TaskRequest {
            task,
            role,
            context_mode,
            anchor_id,
            effort,
            model,
            explicit_tools,
            max_calls,
        })
    }

    fn effective_child_tools(&self, req: &TaskRequest) -> Option<Vec<String>> {
        let role_base = req.role.default_tools();
        let narrowed_by_role = super::intersect_tool_allowlist(
            self.agent.config.tools.as_deref(),
            role_base.as_deref(),
        );
        super::intersect_tool_allowlist(narrowed_by_role.as_deref(), req.explicit_tools.as_deref())
    }

    fn anchor_is_authorized(&self, anchor_id: &str, parent_ctx_id: Option<&str>) -> bool {
        if let Some(board) = &self.agent.board
            && board.has_anchor(anchor_id)
        {
            return true;
        }
        if let Some(ctx_id) = parent_ctx_id
            && let Some(control) = self.agent.provider.control()
            && control
                .context_anchors(ctx_id)
                .iter()
                .any(|a| a.boundary_id == anchor_id)
        {
            return true;
        }
        false
    }

    async fn build_child_session(
        &self,
        req: &TaskRequest,
        group_id: Option<String>,
        cross_provider: bool,
    ) -> Result<Session, String> {
        let mut combined_instructions = self.instructions.to_string();
        if let Some(role_prompt) = req.role.role_instructions() {
            if !combined_instructions.is_empty() {
                combined_instructions.push_str("\n\n");
            }
            combined_instructions.push_str(role_prompt);
        }

        let mut session = Session::new(self.workspace)
            .map_err(|e| e.to_string())?
            .with_read_roots(self.read_roots.clone())
            .with_instructions(combined_instructions)
            .with_group_id(if cross_provider {
                None
            } else {
                group_id.clone()
            });

        let snapshot = self
            .parent_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if let Some(anchor_id) = req.anchor_id.as_deref() {
            if !self.anchor_is_authorized(anchor_id, snapshot.context_id.as_deref()) {
                return Err(format!(
                    "oasp anchor `{anchor_id}` is not registered on this session or blackboard"
                ));
            }
            if !snapshot.history.is_empty() {
                session = session.with_history(snapshot.history.clone());
            }
            if !cross_provider
                && let Some(control) = self
                    .agent
                    .provider
                    .control()
                    .filter(|_| self.agent.config.contexts)
                && let Ok(Some(ctx_id)) = control
                    .fork_from_anchor(
                        anchor_id,
                        snapshot.system.clone(),
                        snapshot.declared.clone(),
                        snapshot.history.clone(),
                    )
                    .await
            {
                if let Some(gid) = group_id.as_deref() {
                    control.bind_context_group(&ctx_id, gid);
                }
                session.context = Some(Context {
                    provider: self.agent.provider.clone(),
                    id: ctx_id,
                    over: false,
                });
                if !snapshot.system.is_empty() || !snapshot.declared.is_empty() {
                    session.fork_kv_prefix =
                        Some((snapshot.system.clone(), snapshot.declared.clone()));
                }
            }
        } else if req.context_mode == ContextMode::Fork {
            if !snapshot.history.is_empty() {
                session = session.with_history(snapshot.history.clone());
            }
            if let Ok(mut tracker) = session.file_tracker.lock() {
                *tracker = snapshot.file_tracker.clone();
            }
            if !cross_provider
                && let Some(parent_ctx) = snapshot.context_id.as_deref()
                && let Some(control) = self
                    .agent
                    .provider
                    .control()
                    .filter(|_| self.agent.config.contexts)
                && let Ok(ctx_id) = control.create_context(Some(parent_ctx)).await
            {
                if let Some(gid) = group_id.as_deref() {
                    control.bind_context_group(&ctx_id, gid);
                }
                session.context = Some(Context {
                    provider: self.agent.provider.clone(),
                    id: ctx_id,
                    over: false,
                });
                if !snapshot.system.is_empty() || !snapshot.declared.is_empty() {
                    session.fork_kv_prefix = Some((snapshot.system, snapshot.declared));
                }
            }
        }
        Ok(session)
    }

    async fn execute_one(
        &self,
        req: &TaskRequest,
        group_id: Option<String>,
        call_cap_override: Option<usize>,
        cancel: &CancellationToken,
    ) -> Result<String, String> {
        let _permit = tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled".into()),
            permit = self.semaphore.clone().acquire_owned() => {
                permit.map_err(|_| "subagent semaphore closed".to_string())?
            }
        };
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let provider_override: Option<Arc<dyn LlmProvider>> =
            if let Some(model_name) = req.model.as_deref() {
                match self
                    .agent
                    .subagent_model_resolver
                    .as_ref()
                    .and_then(|resolver| resolver(model_name))
                {
                    Some(provider) => Some(provider),
                    None => {
                        return Err(format!(
                            "requested subagent model `{model_name}` is not configured"
                        ));
                    }
                }
            } else {
                None
            };
        let cross_provider = provider_override
            .as_ref()
            .is_some_and(|p| !Arc::ptr_eq(p, &self.agent.provider));
        let cap = call_cap_override
            .map(|c| c.min(req.max_calls))
            .unwrap_or(req.max_calls);
        let Some(share) = BudgetShare::reserve(self.budget, cap) else {
            return Err("model call budget exhausted".into());
        };
        let child_tools = self.effective_child_tools(req);
        let effective_effort = req.effort.or_else(|| req.role.default_effort());
        let child_model_override = effective_effort.map(|effort| {
            let mut opts = self.agent.config.model.clone();
            opts.effort = Some(effort);
            opts
        });
        let role_mcp = match &req.role {
            SubagentRole::Custom(role_name) => {
                let identity = format!("session:subagent-{}-{role_name}", std::process::id());
                match self
                    .agent
                    .mcp
                    .clone_with_env(workflow::role_env(&identity))
                    .await
                {
                    Ok(mcp) => Some(mcp),
                    Err(error) => return Err(error.to_string()),
                }
            }
            _ => None,
        };
        let child_board: Option<BoardHandle> = self
            .agent
            .board
            .as_ref()
            .map(|b| b.for_actor(format!("subagent:{}", req.role.label())));
        let mut session = self
            .build_child_session(req, group_id, cross_provider)
            .await?;
        // When inheriting the parent's OASP KV prefix (system + tools), deliver role
        // instructions and permitted-tool boundaries inside the child's delta user prompt
        // so the KV prefix stays byte-identical while execution stays strictly confined.
        let child_prompt = if session.fork_kv_prefix.is_some() {
            let mut prefix = String::new();
            if let Some(role_prompt) = req.role.role_instructions() {
                prefix.push_str(role_prompt);
                prefix.push('\n');
            }
            if let Some(allowed) = child_tools.as_deref() {
                prefix.push_str(&format!(
                    "<subagent_allowed_tools>{}</subagent_allowed_tools>\n",
                    allowed.join(", ")
                ));
            }
            if prefix.is_empty() {
                req.task.clone()
            } else {
                format!("{prefix}\n{}", req.task)
            }
        } else {
            req.task.clone()
        };
        let host = ChildHook::new(self.host, !req.role.is_read_only());
        let result = self
            .agent
            .run_with_overrides(
                &mut session,
                vec![Block::Text { text: child_prompt }],
                &host,
                cancel,
                true,
                &share.child,
                role_mcp.as_ref(),
                child_tools.as_deref(),
                child_model_override,
                child_board.as_ref(),
                provider_override,
            )
            .await;
        let _ = tokio::time::timeout(Duration::from_secs(5), session.close()).await;
        match result {
            Ok(text) => Ok(text),
            Err((_, message)) => Err(message),
        }
    }

    async fn run_batch(&self, call: &ToolCall, cancel: &CancellationToken) -> Output {
        let Some(raw_tasks) = call.arguments.get("tasks").and_then(Value::as_array) else {
            return Output::error("subagent_batch requires a `tasks` array");
        };
        if raw_tasks.is_empty() || raw_tasks.len() > MAX_BATCH_TASKS {
            return Output::error(format!(
                "subagent_batch `tasks` must contain 1..={MAX_BATCH_TASKS} items"
            ));
        }
        let mut requests = Vec::with_capacity(raw_tasks.len());
        for (idx, item) in raw_tasks.iter().enumerate() {
            match Self::parse_task_request(item) {
                Ok(req) => requests.push(req),
                Err(err) => return Output::error(format!("tasks[{idx}]: {err}")),
            }
        }
        let policy_raw = call.arguments["policy"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("all");
        let policy = match policy_raw {
            "all" => WorkGroupPolicy::All,
            "race" => WorkGroupPolicy::Race,
            "quorum" => {
                let k = call.arguments["quorum"]
                    .as_u64()
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or(0);
                if k == 0 || k > requests.len() {
                    return Output::error(format!(
                        "policy `quorum` requires `quorum` in 1..={}",
                        requests.len()
                    ));
                }
                WorkGroupPolicy::Quorum(k)
            }
            other => {
                return Output::error(format!(
                    "invalid batch policy `{other}`; expected `all`, `race`, or `quorum`"
                ));
            }
        };
        let concurrency = call.arguments["max_concurrency"]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(MAX_SUBAGENT_CONCURRENCY)
            .clamp(1, MAX_SUBAGENT_CONCURRENCY);

        let shared_ctx_id = self
            .parent_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .context_id
            .clone();
        let group_id = if let Some(control) = self
            .agent
            .provider
            .control()
            .filter(|_| self.agent.config.contexts)
        {
            // Multi-turn subagents submit multiple OASP tasks per child; keep
            // `expected_members = 0` so the engine does not auto-seal the group
            // after turn 1, and explicitly close it with `seal_work_group` or
            // `cancel_work_group` when the batch finishes.
            let deadline_ms = self
                .budget
                .snapshot()
                .remaining_time
                .and_then(|d| u64::try_from(d.as_millis()).ok())
                .filter(|&ms| ms > 0);
            let spec = WorkGroupSpec {
                policy,
                expected_members: 0,
                straggler_boost: true,
                shared_ctx_id,
                max_concurrency: Some(concurrency),
                cancel_on_fail: false,
                deadline_ms,
            };
            control
                .create_work_group_with_spec(spec)
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        // Fairly divide available parent model-call budget across concurrent batch
        // children so child #0 cannot starve sibling children when parent budget is tight.
        let avail_calls = self.budget.calls.load(Ordering::Acquire).saturating_sub(1);
        let fair_per_child = (avail_calls / requests.len().max(1)).max(1);

        let batch_cancel = cancel.child_token();
        let batch_sem = Arc::new(Semaphore::new(concurrency));
        let mut futures = FuturesUnordered::new();
        for (idx, req) in requests.iter().enumerate() {
            let gid = group_id.clone();
            let b_cancel = batch_cancel.clone();
            let b_sem = batch_sem.clone();
            futures.push(async move {
                let _local_permit = tokio::select! {
                    _ = b_cancel.cancelled() => return (idx, Err("cancelled".to_string())),
                    permit = b_sem.acquire_owned() => match permit {
                        Ok(p) => p,
                        Err(_) => return (idx, Err("batch closed".to_string())),
                    }
                };
                let outcome = self
                    .execute_one(req, gid, Some(fair_per_child), &b_cancel)
                    .await;
                (idx, outcome)
            });
        }

        let mut results: Vec<Option<Result<String, String>>> = vec![None; requests.len()];
        let mut ok_count = 0usize;
        let mut early_reason: Option<&'static str> = None;

        while let Some((idx, outcome)) = futures.next().await {
            let succeeded = outcome.is_ok();
            if succeeded {
                ok_count += 1;
            }
            self.host.event(TurnEvent::ToolProgress {
                id: call.id.clone(),
                output: format!(
                    "[subagent_batch #{idx} ({})] {}\n",
                    requests[idx].role.label(),
                    if succeeded {
                        "completed"
                    } else {
                        "failed/cancelled"
                    }
                ),
            });
            results[idx] = Some(outcome);

            if early_reason.is_none() {
                match policy {
                    WorkGroupPolicy::Race if ok_count >= 1 => {
                        early_reason = Some("race_won");
                        batch_cancel.cancel();
                        if let (Some(gid), Some(control)) =
                            (group_id.as_deref(), self.agent.provider.control())
                        {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(3),
                                control.cancel_work_group(gid, early_reason),
                            )
                            .await;
                        }
                    }
                    WorkGroupPolicy::Quorum(k) if ok_count >= k => {
                        early_reason = Some("quorum_met");
                        batch_cancel.cancel();
                        if let (Some(gid), Some(control)) =
                            (group_id.as_deref(), self.agent.provider.control())
                        {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(3),
                                control.cancel_work_group(gid, early_reason),
                            )
                            .await;
                        }
                    }
                    _ => {}
                }
            }
        }

        if let (Some(gid), Some(control)) = (group_id.as_deref(), self.agent.provider.control())
            && early_reason.is_none()
        {
            let _ =
                tokio::time::timeout(Duration::from_secs(5), control.seal_work_group(gid)).await;
        }

        let items: Vec<Value> = results
            .into_iter()
            .enumerate()
            .map(|(idx, slot)| match slot {
                Some(Ok(text)) => json!({
                    "index": idx,
                    "role": requests[idx].role.label(),
                    "status": "completed",
                    "result": text,
                }),
                Some(Err(err)) => json!({
                    "index": idx,
                    "role": requests[idx].role.label(),
                    "status": if err == "cancelled" { "cancelled" } else { "failed" },
                    "error": err,
                }),
                None => json!({
                    "index": idx,
                    "role": requests[idx].role.label(),
                    "status": "cancelled",
                }),
            })
            .collect();

        let payload = json!({
            "policy": policy_raw,
            "completed": ok_count,
            "total": requests.len(),
            "early_stop": early_reason,
            "results": items,
        });
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        tools::Output::text(text).into()
    }
}

#[async_trait]
impl Tools for Subagent<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.clone()
    }

    fn read_only(&self, call: &ToolCall) -> bool {
        if call.name == "subagent" {
            return SubagentRole::parse(call.arguments["role"].as_str()).is_read_only();
        }
        false
    }

    fn mutates_state(&self, call: &ToolCall) -> bool {
        if call.name == "subagent" {
            return !SubagentRole::parse(call.arguments["role"].as_str()).is_read_only();
        }
        if call.name == "subagent_batch"
            && let Some(tasks) = call.arguments.get("tasks").and_then(Value::as_array)
            && !tasks.is_empty()
        {
            return tasks
                .iter()
                .any(|item| !SubagentRole::parse(item["role"].as_str()).is_read_only());
        }
        true
    }

    async fn run(&self, call: &ToolCall, cancel: &CancellationToken) -> Output {
        if call.name == "subagent_batch" {
            return self.run_batch(call, cancel).await;
        }
        let req = match Self::parse_task_request(&call.arguments) {
            Ok(req) => req,
            Err(err) => return Output::error(err),
        };
        match self.execute_one(&req, None, None, cancel).await {
            Ok(text) => tools::Output::text(text).into(),
            Err(message) => Output::error(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use futures::{StreamExt, future::BoxFuture, stream, stream::BoxStream};
    use octos_llm::{
        AnchorInfo, Error, Event, LlmProvider, Request, SessionControl, StopReason, Usage,
    };

    use super::*;
    use crate::AgentConfig;

    #[derive(Default)]
    struct MockControlState {
        next_ctx: AtomicUsize,
        forked_parents: Mutex<Vec<String>>,
        forked_anchors: Mutex<Vec<String>>,
        created_groups: Mutex<Vec<WorkGroupSpec>>,
        bound_groups: Mutex<Vec<(String, String)>>,
        sealed_groups: Mutex<Vec<String>>,
        cancelled_groups: Mutex<Vec<(String, Option<String>)>>,
        registered_anchors: Mutex<Vec<AnchorInfo>>,
        seen_tools_by_req: Mutex<Vec<Vec<String>>>,
    }

    type MockHandler = Arc<dyn Fn(&Request, usize) -> Vec<Block> + Send + Sync>;

    struct MockSubagentProvider {
        state: Arc<MockControlState>,
        handler: MockHandler,
        req_count: AtomicUsize,
    }

    impl SessionControl for MockSubagentProvider {
        fn create_context<'a>(
            &'a self,
            parent: Option<&'a str>,
        ) -> BoxFuture<'a, Result<String, Error>> {
            let idx = self.state.next_ctx.fetch_add(1, Ordering::Relaxed) + 1;
            if let Some(p) = parent {
                self.state
                    .forked_parents
                    .lock()
                    .unwrap()
                    .push(p.to_string());
            }
            Box::pin(async move { Ok(format!("ctx-{idx}")) })
        }

        fn drop_context<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async { Ok(()) })
        }

        fn pin_context<'a>(
            &'a self,
            _id: &'a str,
            _ttl: Duration,
        ) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async { Ok(()) })
        }

        fn hint_tool_wait<'a>(
            &'a self,
            _id: &'a str,
            _eta: Duration,
        ) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async { Ok(()) })
        }

        fn fork_from_anchor<'a>(
            &'a self,
            boundary_id: &'a str,
            _system: String,
            _tools: Vec<ToolSpec>,
            _sent: Vec<Message>,
        ) -> BoxFuture<'a, Result<Option<String>, Error>> {
            let idx = self.state.next_ctx.fetch_add(1, Ordering::Relaxed) + 1;
            self.state
                .forked_anchors
                .lock()
                .unwrap()
                .push(boundary_id.to_string());
            Box::pin(async move { Ok(Some(format!("ctx-anchor-{idx}"))) })
        }

        fn context_anchors(&self, _id: &str) -> Vec<AnchorInfo> {
            self.state.registered_anchors.lock().unwrap().clone()
        }

        fn create_work_group_with_spec<'a>(
            &'a self,
            spec: WorkGroupSpec,
        ) -> BoxFuture<'a, Result<Option<String>, Error>> {
            self.state.created_groups.lock().unwrap().push(spec);
            Box::pin(async { Ok(Some("grp-1".to_string())) })
        }

        fn bind_context_group(&self, id: &str, group_id: &str) {
            self.state
                .bound_groups
                .lock()
                .unwrap()
                .push((id.to_string(), group_id.to_string()));
        }

        fn seal_work_group<'a>(&'a self, group_id: &'a str) -> BoxFuture<'a, Result<(), Error>> {
            self.state
                .sealed_groups
                .lock()
                .unwrap()
                .push(group_id.to_string());
            Box::pin(async { Ok(()) })
        }

        fn cancel_work_group<'a>(
            &'a self,
            group_id: &'a str,
            reason: Option<&'a str>,
        ) -> BoxFuture<'a, Result<(), Error>> {
            self.state
                .cancelled_groups
                .lock()
                .unwrap()
                .push((group_id.to_string(), reason.map(str::to_owned)));
            Box::pin(async { Ok(()) })
        }
    }

    impl LlmProvider for MockSubagentProvider {
        fn control(&self) -> Option<&dyn SessionControl> {
            Some(self)
        }

        fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, Error>> {
            let n = self.req_count.fetch_add(1, Ordering::Relaxed);
            self.state
                .seen_tools_by_req
                .lock()
                .unwrap()
                .push(request.tools.iter().map(|t| t.name.clone()).collect());
            let blocks = (self.handler)(&request, n);
            let events = vec![
                Ok(Event::Usage(Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    ..Usage::default()
                })),
                Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks,
                }),
            ];
            stream::iter(events).boxed()
        }
    }

    #[tokio::test]
    async fn explorer_role_is_read_only_max_depth_1_and_supports_oasp_ctx_fork() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(MockControlState::default());
        let saw_write_blocked = Arc::new(Mutex::new(false));
        let saw_write_blocked_c = saw_write_blocked.clone();
        let provider = Arc::new(MockSubagentProvider {
            state: state.clone(),
            req_count: AtomicUsize::new(0),
            handler: Arc::new(move |req, n| {
                let last_user_text = req
                    .messages
                    .last()
                    .map(|m| {
                        m.blocks
                            .iter()
                            .filter_map(|b| match b {
                                Block::Text { text } => Some(text.as_str()),
                                Block::ToolResult { content, .. } => {
                                    content.iter().find_map(|c| match c {
                                        Block::Text { text } => Some(text.as_str()),
                                        _ => None,
                                    })
                                }
                                _ => None,
                            })
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                if n == 0 {
                    // Launch BOTH a forked explorer (preserving parent OASP KV tool prefix)
                    // AND a fresh explorer (narrowing declared tools directly).
                    vec![
                        Block::ToolCall(ToolCall {
                            id: "tc1".into(),
                            name: "subagent".into(),
                            arguments: json!({
                                "task": "Inspect workspace via fork",
                                "role": "explorer",
                                "context": "fork"
                            }),
                            invalid_arguments: false,
                            signature: None,
                        }),
                        Block::ToolCall(ToolCall {
                            id: "tc2".into(),
                            name: "subagent".into(),
                            arguments: json!({
                                "task": "Inspect workspace fresh",
                                "role": "explorer",
                                "context": "fresh"
                            }),
                            invalid_arguments: false,
                            signature: None,
                        }),
                    ]
                } else if last_user_text.contains("Inspect workspace via fork") {
                    // Attempt a disallowed write_file inside forked explorer; host must block it!
                    vec![Block::ToolCall(ToolCall {
                        id: "bad_w".into(),
                        name: "write_file".into(),
                        arguments: json!({ "path": "nope.txt", "content": "x" }),
                        invalid_arguments: false,
                        signature: None,
                    })]
                } else if last_user_text.contains("tool is unavailable") {
                    *saw_write_blocked_c.lock().unwrap() = true;
                    vec![Block::Text {
                        text: "verified forked explorer summary".into(),
                    }]
                } else if req.system.contains("subagent_role name=\"explorer\"") {
                    vec![Block::Text {
                        text: "verified fresh explorer summary".into(),
                    }]
                } else {
                    vec![Block::Text {
                        text: "parent finished".into(),
                    }]
                }
            }),
        });
        let board = BoardHandle::in_memory("board-fork", "main");
        let agent = Agent::new(provider, AgentConfig::default()).with_board(board);
        let mut session = Session::new(dir.path()).unwrap();
        let cancel = CancellationToken::new();

        let res = agent
            .turn(&mut session, "audit code", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "parent finished");
        assert!(
            *saw_write_blocked.lock().unwrap(),
            "forked read-only explorer must still reject write_file at execution time"
        );
        assert!(!dir.path().join("nope.txt").exists());

        // Parent context (`ctx-1`) was forked via OASP `create_context(Some("ctx-1"))`.
        let forks = state.forked_parents.lock().unwrap().clone();
        assert_eq!(forks, vec!["ctx-1".to_string()]);

        // Request #0 (parent) and Request #1 (forked explorer) share the EXACT same tool schema
        // list so OASP `reuse` hits the forked KV prefix with zero re-prefill!
        let tools_seen = state.seen_tools_by_req.lock().unwrap().clone();
        assert!(tools_seen.len() >= 4);
        assert_eq!(
            tools_seen[1], tools_seen[0],
            "OASP forked child must preserve parent tool schema prefix for KV cache reuse"
        );

        // Fresh explorer (request #3) still narrows declared tools directly (`max_depth = 1`).
        let fresh_tools = &tools_seen[3];
        assert!(fresh_tools.contains(&"read_file".to_string()));
        assert!(fresh_tools.contains(&"search".to_string()));
        assert!(fresh_tools.contains(&"board_read".to_string()));
        assert!(!fresh_tools.contains(&"write_file".to_string()));
        assert!(!fresh_tools.contains(&"edit_file".to_string()));
        assert!(!fresh_tools.contains(&"exec_command".to_string()));
        assert!(!fresh_tools.contains(&"subagent".to_string()));
        assert!(!fresh_tools.contains(&"subagent_batch".to_string()));
    }

    #[tokio::test]
    async fn anchor_relay_requires_board_or_session_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(MockControlState::default());
        let provider = Arc::new(MockSubagentProvider {
            state: state.clone(),
            req_count: AtomicUsize::new(0),
            handler: Arc::new(|req, n| {
                if n == 0 {
                    // First try unauthorized anchor, then authorized anchor.
                    vec![
                        Block::ToolCall(ToolCall {
                            id: "tc-bad".into(),
                            name: "subagent".into(),
                            arguments: json!({
                                "task": "Bad anchor",
                                "role": "explorer",
                                "anchor_id": "anc-foreign"
                            }),
                            invalid_arguments: false,
                            signature: None,
                        }),
                        Block::ToolCall(ToolCall {
                            id: "tc-good".into(),
                            name: "subagent".into(),
                            arguments: json!({
                                "task": "Good anchor",
                                "role": "explorer",
                                "anchor_id": "anc-tenant-ok"
                            }),
                            invalid_arguments: false,
                            signature: None,
                        }),
                    ]
                } else if req.system.contains("subagent_role name=\"explorer\"")
                    || serde_json::to_string(&req.messages)
                        .unwrap_or_default()
                        .contains("<subagent_role")
                {
                    vec![Block::Text {
                        text: "ok from anchor".into(),
                    }]
                } else {
                    // Verify parent saw error for bad anchor and success for good anchor.
                    let joined = serde_json::to_string(&req.messages).unwrap();
                    assert!(joined.contains("not registered on this session or blackboard"));
                    assert!(joined.contains("ok from anchor"));
                    vec![Block::Text {
                        text: "done".into(),
                    }]
                }
            }),
        });
        let board = BoardHandle::in_memory("board-anc", "main");
        board
            .post("handoff", "Ready for fork", &[], Some("anc-tenant-ok"))
            .unwrap();
        let agent = Agent::new(provider, AgentConfig::default()).with_board(board);
        let mut session = Session::new(dir.path()).unwrap();
        let cancel = CancellationToken::new();

        let res = agent
            .turn(&mut session, "fork anchor", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "done");
        assert_eq!(
            state.forked_anchors.lock().unwrap().as_slice(),
            &["anc-tenant-ok".to_string()]
        );
    }

    #[tokio::test]
    async fn subagent_batch_race_uses_oasp_work_group_and_cancels_stragglers() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(MockControlState::default());
        let provider = Arc::new(MockSubagentProvider {
            state: state.clone(),
            req_count: AtomicUsize::new(0),
            handler: Arc::new(|req, n| {
                if n == 0 {
                    vec![Block::ToolCall(ToolCall {
                        id: "tc-batch".into(),
                        name: "subagent_batch".into(),
                        arguments: json!({
                            "policy": "race",
                            "tasks": [
                                { "task": "fast path", "role": "explorer" },
                                { "task": "slow path", "role": "reviewer" }
                            ]
                        }),
                        invalid_arguments: false,
                        signature: None,
                    })]
                } else if req.system.contains("subagent_role") {
                    vec![Block::Text {
                        text: "branch answer".into(),
                    }]
                } else {
                    vec![Block::Text {
                        text: "batch complete".into(),
                    }]
                }
            }),
        });
        let agent = Agent::new(provider, AgentConfig::default());
        let mut session = Session::new(dir.path()).unwrap();
        let cancel = CancellationToken::new();

        let res = agent
            .turn(&mut session, "run race", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "batch complete");

        let groups = state.created_groups.lock().unwrap().clone();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].policy, WorkGroupPolicy::Race);
        assert_eq!(groups[0].expected_members, 0);
        assert!(groups[0].straggler_boost);
        assert_eq!(groups[0].shared_ctx_id.as_deref(), Some("ctx-1"));

        let cancelled = state.cancelled_groups.lock().unwrap().clone();
        assert_eq!(
            cancelled,
            vec![("grp-1".to_string(), Some("race_won".to_string()))]
        );
    }

    #[tokio::test]
    async fn subagent_role_default_effort_and_model_routing_work() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(MockControlState::default());
        let seen_efforts: Arc<Mutex<Vec<Option<Effort>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_efforts_child = seen_efforts.clone();
        let alt_called = Arc::new(AtomicUsize::new(0));
        let alt_called_inner = alt_called.clone();

        struct AltProvider(Arc<AtomicUsize>, Arc<Mutex<Vec<Option<Effort>>>>);
        impl LlmProvider for AltProvider {
            fn stream(&self, req: Request) -> BoxStream<'static, Result<Event, Error>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                self.1.lock().unwrap().push(req.options.effort);
                stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text {
                        text: "alt-model-answer".into(),
                    }],
                })])
                .boxed()
            }
        }

        let alt_provider: Arc<dyn LlmProvider> =
            Arc::new(AltProvider(alt_called_inner, seen_efforts_child));
        let parent_efforts = seen_efforts.clone();
        let provider = Arc::new(MockSubagentProvider {
            state,
            req_count: AtomicUsize::new(0),
            handler: Arc::new(move |req, n| {
                if n == 0 {
                    vec![
                        Block::ToolCall(ToolCall {
                            id: "e1".into(),
                            name: "subagent".into(),
                            arguments: json!({
                                "task": "explore",
                                "role": "explorer"
                            }),
                            invalid_arguments: false,
                            signature: None,
                        }),
                        Block::ToolCall(ToolCall {
                            id: "r1".into(),
                            name: "subagent".into(),
                            arguments: json!({
                                "task": "review on alt model",
                                "role": "reviewer",
                                "model": "fast-reviewer"
                            }),
                            invalid_arguments: false,
                            signature: None,
                        }),
                        Block::ToolCall(ToolCall {
                            id: "b1".into(),
                            name: "subagent".into(),
                            arguments: json!({
                                "task": "unknown model",
                                "role": "explorer",
                                "model": "nonexistent-model"
                            }),
                            invalid_arguments: false,
                            signature: None,
                        }),
                    ]
                } else if req.system.contains("subagent_role name=\"explorer\"") {
                    parent_efforts.lock().unwrap().push(req.options.effort);
                    vec![Block::Text {
                        text: "explorer-low-ok".into(),
                    }]
                } else {
                    let msg_json = serde_json::to_string(&req.messages).unwrap();
                    assert!(msg_json.contains("explorer-low-ok"));
                    assert!(msg_json.contains("alt-model-answer"));
                    assert!(msg_json.contains("not configured"));
                    vec![Block::Text {
                        text: "routed-done".into(),
                    }]
                }
            }),
        });

        let resolver: super::super::SubagentModelResolver =
            Arc::new(move |name| (name == "fast-reviewer").then(|| alt_provider.clone()));
        let agent =
            Agent::new(provider, AgentConfig::default()).with_subagent_model_resolver(resolver);
        let mut session = Session::new(dir.path()).unwrap();
        let cancel = CancellationToken::new();
        let res = agent
            .turn(&mut session, "route subagents", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "routed-done");
        assert_eq!(alt_called.load(Ordering::SeqCst), 1);
        let recorded = seen_efforts.lock().unwrap().clone();
        assert!(recorded.contains(&Some(Effort::Low)));
        assert!(recorded.contains(&Some(Effort::High)));
    }
}
