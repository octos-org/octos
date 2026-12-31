//! Domain-agnostic multi-role workflow runner (`workflow_run`).
//!
//! Speaks a generic 3-verb protocol (`op: prepare | next | finalize`) with any connected MCP
//! server that exposes a `workflow_driver` tool. `octos-harness` owns ONLY execution, concurrency,
//! role-identity env injection (`OCTOS_AGENT_IDENTITY` / `OCTOS_CONTINUATION_OWNER`), and tool
//! confinement; the MCP extension owns all domain semantics and acceptance checks.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
#[cfg(test)]
use base64::{Engine as _, engine::general_purpose::STANDARD};
use eyre::{Result, bail, eyre};
use futures::stream::{FuturesUnordered, StreamExt};
use octos_kernel::{Budget, Output, Tools, TurnEvent};
use octos_llm::{Block, ToolCall, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{Agent, ApprovalSink, Hook, McpManager, Session, agent::parse_effort, tools};

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);

const DEFAULT_MAX_ROUNDS: usize = 16;
const DEFAULT_CONCURRENCY: usize = 4;
const MAX_AUTO_CONCURRENCY: usize = 24;
const MAX_CONCURRENCY: usize = 32;
const DEFAULT_WORKER_CALLS: usize = 80;
const MAX_STALL_RETRIES: u32 = 3;
const MAX_ATTACHMENT_BYTES: u64 = 5 * 1024 * 1024;
const MAX_ATTACHMENTS_PER_JOB: usize = 8;

#[derive(Debug, Deserialize)]
struct DriverJob {
    item: String,
    phase: String,
    role: String,
    identity: String,
    #[serde(default)]
    serial_group: Option<String>,
    prompt: String,
    /// Optional workspace-relative image paths attached inline before `prompt`,
    /// allowing multimodal workers to see target/rendered visuals on turn 1
    /// without extra file-read round trips.
    #[serde(default)]
    attachments: Vec<String>,
    /// Optional system-instructions override for this worker role (shared
    /// across same-role workers so OASP system-root prefix caching applies).
    #[serde(default)]
    system_instructions: Option<String>,
    /// Tool allowlist (`Some([])` = single-turn structured output with no tools;
    /// `None` = default tool set).
    #[serde(default)]
    allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    max_model_calls: Option<usize>,
    /// When true, run in a clean per-job Session (closed immediately on exit)
    /// rather than reusing the persistent per-identity Session.
    #[serde(default)]
    fresh_session: bool,
    /// Optional workspace-relative path where the runner saves the worker's
    /// final assistant text response atomically on success.
    #[serde(default)]
    output_path: Option<String>,
    /// Optional reasoning effort override (`off | low | medium | high | max`).
    #[serde(default)]
    effort: Option<String>,
    /// Optional sampling temperature override (`0.0..=2.0`).
    #[serde(default)]
    temperature: Option<f64>,
    /// Optional per-job max output tokens override.
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    state_key: Option<String>,
}

pub(crate) struct WorkflowRunner<'a> {
    pub(crate) spec: ToolSpec,
    pub(crate) drivers: Vec<tools::WorkflowDriverInfo>,
    pub(crate) reply_only: AtomicBool,
    pub(crate) agent: &'a Agent,
    pub(crate) workspace: &'a Path,
    pub(crate) read_roots: Vec<PathBuf>,
    pub(crate) instructions: &'a str,
    pub(crate) host: &'a dyn Hook,
    pub(crate) budget: &'a Budget,
    pub(crate) reasoning_off: &'a AtomicBool,
}

impl octos_kernel::Hook for WorkflowRunner<'_> {
    fn reply_instructions(&self) -> Option<&str> {
        self.reply_only.load(Ordering::Relaxed).then_some(
            "Finish with a text response in the user's language using the workflow result. \
             If blocked, explain the reason, what remains unfinished and what is needed. \
             Only report deliverables confirmed by successful finalization. Include relevant findings \
             and limitations. Do not call tools."
        )
    }

    fn on_input(&self, _text: &str) {
        self.reply_only.store(false, Ordering::Relaxed);
    }

    fn on_follow_up(&self, text: &str) {
        self.on_input(text);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Next {
    Reply,
    Continue,
}

pub(crate) fn role_env(identity: &str) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("OCTOS_AGENT_IDENTITY".into(), identity.to_string());
    env.insert("OCTOS_CONTINUATION_OWNER".into(), identity.to_string());
    env
}

struct WorkflowWorkerHook<'a> {
    parent: &'a dyn Hook,
    call_id: String,
    phase: String,
    item: String,
    chars: AtomicUsize,
    last_emit: Mutex<Option<Instant>>,
}

impl<'a> WorkflowWorkerHook<'a> {
    fn new(parent: &'a dyn Hook, call_id: &str, phase: &str, item: &str) -> Self {
        Self {
            parent,
            call_id: call_id.to_string(),
            phase: phase.to_string(),
            item: item.to_string(),
            chars: AtomicUsize::new(0),
            last_emit: Mutex::new(None),
        }
    }

    fn maybe_emit(&self, label: &str, min_interval: Duration) {
        let now = Instant::now();
        let should_emit = match self.last_emit.lock() {
            Ok(mut guard) => {
                let due = guard.is_none_or(|prev| now.duration_since(prev) >= min_interval);
                if due {
                    *guard = Some(now);
                }
                due
            }
            Err(_) => false,
        };
        if !should_emit {
            return;
        }
        let chars = self.chars.load(Ordering::Relaxed);
        let msg = if chars > 0 {
            format!("[{}/{}] {label} ({chars} chars)\n", self.phase, self.item)
        } else {
            format!("[{}/{}] {label}\n", self.phase, self.item)
        };
        self.parent.event(TurnEvent::ToolProgress {
            id: self.call_id.clone(),
            output: msg,
        });
    }
}

impl Hook for WorkflowWorkerHook<'_> {
    fn event(&self, event: TurnEvent) {
        match event {
            TurnEvent::ModelResponse { .. } => self.parent.event(event),
            TurnEvent::Reasoning { ref text } => {
                self.chars
                    .fetch_add(text.chars().count(), Ordering::Relaxed);
                self.maybe_emit("Reasoning…", Duration::from_secs(4));
            }
            TurnEvent::Text { ref text } => {
                self.chars
                    .fetch_add(text.chars().count(), Ordering::Relaxed);
                self.maybe_emit("Writing…", Duration::from_secs(4));
            }
            TurnEvent::ToolStarted { ref call } => {
                self.maybe_emit(&format!("Running {}…", call.name), Duration::from_secs(2));
            }
            _ => {}
        }
    }

    fn approvals(&self) -> Option<&dyn ApprovalSink> {
        self.parent.approvals()
    }
}

#[async_trait]
impl Tools for WorkflowRunner<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![self.spec.clone()]
    }

    async fn run(&self, call: &ToolCall, cancel: &CancellationToken) -> Output {
        tools::output(self.execute(&call.id, &call.arguments, cancel).await)
    }
}

fn select_driver<'a>(
    drivers: &'a [tools::WorkflowDriverInfo],
    workflow: &str,
    requested: Option<&str>,
) -> Result<&'a tools::WorkflowDriverInfo> {
    if let Some(wanted) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return drivers
            .iter()
            .find(|d| d.server == wanted)
            .ok_or_else(|| eyre!("unknown workflow driver `{wanted}`"));
    }
    match drivers {
        [] => bail!("no connected MCP server exposes `workflow_driver`"),
        [driver] => Ok(driver),
        _ => {
            let mut matching = drivers
                .iter()
                .filter(|d| d.workflows.iter().any(|w| w == workflow));
            if let (Some(driver), None) = (matching.next(), matching.next()) {
                return Ok(driver);
            }
            let names: Vec<_> = drivers.iter().map(|d| d.server.as_str()).collect();
            bail!(
                "no unique driver for `{workflow}` among ({}); specify `driver`",
                names.join(", ")
            )
        }
    }
}

fn workflow_status(next: &Value, budget_deferred: bool, max_rounds_hit: bool) -> &'static str {
    if next["done"] == true {
        "completed"
    } else if next["blocked"] == true {
        "driver_blocked"
    } else if budget_deferred {
        "budget_exhausted"
    } else if max_rounds_hit {
        "max_rounds_reached"
    } else {
        "driver_blocked"
    }
}

impl WorkflowRunner<'_> {
    fn emit_progress(&self, call_id: &str, line: impl AsRef<str>) {
        self.host.event(TurnEvent::ToolProgress {
            id: call_id.to_string(),
            output: format!("{}\n", line.as_ref()),
        });
    }

    async fn execute(
        &self,
        call_id: &str,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<tools::Output> {
        let workflow = args["workflow"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| eyre!("workflow_run requires non-empty `workflow`"))?;
        let input = args
            .get("input")
            .filter(|v| v.is_object())
            .cloned()
            .ok_or_else(|| eyre!("workflow_run requires object `input`"))?;

        // The parent plans this before the driver sees any external material.
        // Calls from older clients without a plan keep their original tools.
        let next = args
            .get("next")
            .map(|v| serde_json::from_value::<Next>(v.clone()))
            .transpose()?;
        let driver = select_driver(&self.drivers, workflow, args["driver"].as_str())?;

        let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
        let coordinator = format!("session:wf-{}-{seq}-coordinator", std::process::id());
        self.emit_progress(
            call_id,
            format!("[prepare] Preparing workflow `{workflow}`…"),
        );
        let coord_mcp = self
            .agent
            .mcp
            .clone_server_with_env(&driver.server, role_env(&coordinator))
            .await?;

        let prepared = coord_mcp
            .call_json(
                &driver.tool,
                json!({
                    "op": "prepare",
                    "workflow": workflow,
                    "coordinator": coordinator,
                    "tool_prefix": driver.prefix,
                    "input": input
                }),
            )
            .await?;

        let workflow_id = prepared["workflow_id"]
            .as_str()
            .unwrap_or("default")
            .to_string();
        self.emit_progress(
            call_id,
            format!("[prepare] Starting workflow `{workflow}` ({workflow_id})"),
        );
        let item_count = prepared["items"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0)
            .max(1);
        let max_rounds = args["max_rounds"]
            .as_u64()
            .or_else(|| prepared["max_rounds"].as_u64())
            .unwrap_or(DEFAULT_MAX_ROUNDS as u64)
            .clamp(1, 48) as usize;
        let concurrency = args["concurrency"]
            .as_u64()
            .map(|c| c.clamp(1, MAX_CONCURRENCY as u64) as usize)
            .unwrap_or_else(|| item_count.clamp(DEFAULT_CONCURRENCY, MAX_AUTO_CONCURRENCY));
        let default_calls = prepared["max_calls_per_turn"]
            .as_u64()
            .unwrap_or(DEFAULT_WORKER_CALLS as u64)
            .clamp(1, 256) as usize;

        // When backed by an OASP-capable provider, create an open correlated `policy=all`
        // work group with `straggler_boost=true` (leaving `expected_members` unset so
        // multi-turn worker iterations stay accepted until `seal_work_group` at exit).
        let (oasp_group_id, finish_group) = self
            .agent
            .start_work_group(octos_llm::WorkGroupSpec::all(0, true))
            .await;

        // Warm role-scoped MCP & Session pools: each role identity gets one persistent
        // stdio MCP server (with unforgeable OS env identity) and one persistent Session
        // (preserving history + OASP KV prefix cache across repair/retry rounds) while
        // keeping distinct roles (e.g. maker vs reviewer) strictly isolated.
        let mut role_mcps: HashMap<String, Arc<McpManager>> = HashMap::new();
        let mut role_sessions: HashMap<String, Arc<tokio::sync::Mutex<Session>>> = HashMap::new();
        let mut last_state: HashMap<String, (String, u32)> = HashMap::new();
        let mut item_dispatches: HashMap<String, usize> = HashMap::new();
        let mut stalled_set: HashSet<String> = HashSet::new();
        let mut stalled_items: Vec<Value> = Vec::new();
        let mut worker_log: Vec<Value> = Vec::new();
        let mut in_flight_items: HashSet<String> = HashSet::new();
        let mut in_flight_groups: HashSet<String> = HashSet::new();
        let mut in_flight = FuturesUnordered::new();
        let mut schedule_ticks = 0usize;
        let mut last_next = Value::Null;
        let mut max_rounds_hit = false;

        // Continuous per-item pipeline scheduling: whenever any worker completes,
        // immediately query `op=next` and dispatch newly unblocked phases for that
        // item without waiting for slower sibling items in a round barrier.
        let outcome: Result<&str> = async {
            loop {
                if cancel.is_cancelled() {
                    bail!("workflow_run cancelled");
                }

                let mut budget_deferred = false;
                while in_flight.len() < concurrency {
                    schedule_ticks += 1;
                    let available_slots = concurrency.saturating_sub(in_flight.len());
                    let mut exclude: Vec<&str> = in_flight_items
                        .iter()
                        .chain(stalled_set.iter())
                        .map(String::as_str)
                        .collect();
                    exclude.sort_unstable();
                    let next = coord_mcp
                        .call_json(
                            &driver.tool,
                            json!({
                                "op": "next",
                                "workflow": workflow,
                                "workflow_id": workflow_id,
                                "coordinator": coordinator,
                                "tool_prefix": driver.prefix,
                                "limit": available_slots,
                                "exclude_items": exclude
                            }),
                        )
                        .await?;
                    last_next = next.clone();

                    if next["done"] == true || next["blocked"] == true {
                        break;
                    }

                    let raw_jobs = next["jobs"].as_array().cloned().unwrap_or_default();
                    let mut dispatched = 0usize;
                    for raw in raw_jobs {
                        if in_flight.len() >= concurrency {
                            break;
                        }
                        let job: DriverJob = serde_json::from_value(raw)
                            .map_err(|e| eyre!("invalid job from workflow_driver: {e}"))?;
                        if in_flight_items.contains(&job.item) || stalled_set.contains(&job.item) {
                            continue;
                        }
                        let group = job
                            .serial_group
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        if let Some(g) = &group
                            && in_flight_groups.contains(g)
                        {
                            continue;
                        }
                        let dispatches = item_dispatches.get(&job.item).copied().unwrap_or(0);
                        if dispatches >= max_rounds {
                            max_rounds_hit = true;
                            if stalled_set.insert(job.item.clone()) {
                                stalled_items.push(json!({
                                    "item": job.item,
                                    "phase": job.phase,
                                    "role": job.role,
                                    "reason": format!("reached max_rounds ({max_rounds}) for item")
                                }));
                            }
                            continue;
                        }

                        // Reserve worker call + output budget at schedule time BEFORE advancing
                        // retry/dispatch counters. If budget is temporarily held by in-flight
                        // workers, defer this job and wait for an in-flight worker to finish and
                        // refund unused capacity rather than burning retries or stalling the item.
                        let cap = job.max_model_calls.unwrap_or(default_calls).clamp(1, 256);
                        let worker_output_cap = job
                            .max_output_tokens
                            .filter(|&n| n > 0)
                            .unwrap_or_else(|| {
                                self.agent
                                    .config
                                    .worker_model(
                                        parse_effort(job.effort.as_deref()),
                                        self.reasoning_off.load(Ordering::Relaxed),
                                    )
                                    .max_output_tokens
                            })
                            .max(1);
                        let desired_output =
                            u64::from(worker_output_cap).saturating_mul(cap as u64);
                        let remaining_slots = concurrency.saturating_sub(in_flight.len()).max(1);
                        let Some(budget_share) = crate::agent::BudgetShare::reserve_with_output(
                            self.budget,
                            cap,
                            desired_output,
                            remaining_slots,
                        ) else {
                            budget_deferred = true;
                            break;
                        };

                        let key = job
                            .state_key
                            .clone()
                            .unwrap_or_else(|| format!("{}:{}", job.phase, job.role));
                        let entry = last_state
                            .entry(job.item.clone())
                            .or_insert((String::new(), 0));
                        if entry.0 == key {
                            entry.1 += 1;
                        } else {
                            *entry = (key, 0);
                        }
                        let retry = entry.1;
                        if retry >= MAX_STALL_RETRIES {
                            if stalled_set.insert(job.item.clone()) {
                                stalled_items.push(json!({
                                    "item": job.item,
                                    "phase": job.phase,
                                    "role": job.role,
                                    "reason": "no state progress across retries"
                                }));
                            }
                            continue;
                        }

                        const MAX_ROLE_POOLS: usize = 32;
                        let needs_mcp = !matches!(job.allowed_tools.as_deref(), Some([]));
                        let mcp = if needs_mcp {
                            if !role_mcps.contains_key(&job.identity) {
                                if role_mcps.len() >= MAX_ROLE_POOLS {
                                    bail!(
                                        "workflow_run exceeded maximum distinct role MCP pool limit ({MAX_ROLE_POOLS})"
                                    );
                                }
                                let cloned = self
                                    .agent
                                    .mcp
                                    .clone_server_with_env(&driver.server, role_env(&job.identity))
                                    .await?;
                                role_mcps.insert(job.identity.clone(), Arc::new(cloned));
                            }
                            Some(Arc::clone(&role_mcps[&job.identity]))
                        } else {
                            None
                        };

                        let shared_session = if job.fresh_session {
                            None
                        } else {
                            if !role_sessions.contains_key(&job.identity) {
                                if role_sessions.len() >= MAX_ROLE_POOLS {
                                    bail!(
                                        "workflow_run exceeded maximum distinct role session pool limit ({MAX_ROLE_POOLS})"
                                    );
                                }
                                let instr = job
                                    .system_instructions
                                    .as_deref()
                                    .unwrap_or(self.instructions);
                                let session = Session::new(self.workspace)?
                                    .with_read_roots(self.read_roots.clone())
                                    .with_instructions(instr)
                                    .with_group_id(oasp_group_id.clone());
                                role_sessions.insert(
                                    job.identity.clone(),
                                    Arc::new(tokio::sync::Mutex::new(session)),
                                );
                            }
                            Some(Arc::clone(&role_sessions[&job.identity]))
                        };

                        *item_dispatches.entry(job.item.clone()).or_insert(0) += 1;
                        let item_id = job.item.clone();
                        let job_phase = job.phase.clone();
                        in_flight_items.insert(item_id.clone());
                        if let Some(g) = &group {
                            in_flight_groups.insert(g.clone());
                        }
                        dispatched += 1;
                        self.emit_progress(
                            call_id,
                            if retry > 0 {
                                format!(
                                    "[{job_phase}] Retrying `{item_id}` (attempt {})…",
                                    retry + 1
                                )
                            } else {
                                format!("[{job_phase}] Running `{item_id}`…")
                            },
                        );
                        let group_id = oasp_group_id.clone();
                        let progress_call_id = call_id.to_string();
                        in_flight.push(async move {
                            if let Some(rel) = job.output_path.as_deref()
                                && let Err(error) = self.approve_output(&job, rel, cancel).await
                            {
                                let denied = json!({
                                    "item": job.item, "phase": job.phase, "role": job.role,
                                    "ok": false, "model_calls": 0, "code": "write_denied",
                                    "error": error.to_string(),
                                });
                                return (item_id, group, Err(denied));
                            }
                            let log = self
                                .run_worker(
                                    &progress_call_id,
                                    job,
                                    retry,
                                    budget_share,
                                    mcp,
                                    shared_session,
                                    group_id,
                                    cancel,
                                )
                                .await;
                            (item_id, group, Ok(log))
                        });
                    }

                    if budget_deferred || dispatched == 0 || next["has_more"] != true {
                        break;
                    }
                }

                if in_flight.is_empty() {
                    // A failed reservation is final only once no worker can refund
                    // more calls. Record that reason before async session cleanup.
                    break Ok(workflow_status(&last_next, budget_deferred, max_rounds_hit));
                }

                if let Some((done_item, done_group, log_entry)) = in_flight.next().await {
                    in_flight_items.remove(&done_item);
                    if let Some(g) = done_group {
                        in_flight_groups.remove(&g);
                    }
                    let log_entry = match log_entry {
                        Ok(entry) => entry,
                        Err(denied) => {
                            if cancel.is_cancelled() {
                                bail!("workflow_run cancelled");
                            }
                            self.emit_progress(call_id, format!("[blocked] {}", denied["error"]));
                            stalled_items.push(json!({
                                "item": done_item, "phase": denied["phase"],
                                "code": denied["code"], "reason": denied["error"],
                            }));
                            worker_log.push(denied);
                            break Ok("driver_blocked");
                        }
                    };
                    let phase = log_entry["phase"].as_str().unwrap_or("step");
                    let ok = log_entry["ok"].as_bool().unwrap_or(false);
                    self.emit_progress(
                        call_id,
                        format!(
                            "[{phase}] Finished `{done_item}` ({})",
                            if ok { "ok" } else { "retry" }
                        ),
                    );
                    worker_log.push(log_entry);
                }
            }
        }.await;

        let rounds_run = item_dispatches
            .values()
            .copied()
            .max()
            .unwrap_or(schedule_ticks.min(1));

        // Release all role-scoped server contexts and seal any OASP work group cleanly.
        drop(in_flight);
        for (_, session) in role_sessions {
            if let Ok(mutex) = Arc::try_unwrap(session) {
                let _ =
                    tokio::time::timeout(Duration::from_secs(5), mutex.into_inner().close()).await;
            }
        }
        let stopped = cancel.is_cancelled() || !matches!(outcome, Ok("completed"));
        finish_group(stopped.then_some("workflow stopped")).await;

        // Once the driver has accepted the work, a driver or finalization
        // error must reach the parent as a terminal result for this instruction.
        self.reply_only.store(true, Ordering::Relaxed);
        let status = outcome?;
        let finalized = if status == "completed" {
            self.emit_progress(call_id, "[finalize] Assembling final deliverable…");
            let fin = coord_mcp
                .call_json(
                    &driver.tool,
                    json!({
                        "op": "finalize",
                        "workflow": workflow,
                        "workflow_id": workflow_id,
                        "coordinator": coordinator,
                        "tool_prefix": driver.prefix
                    }),
                )
                .await?;
            if let Some(deliverable) = fin
                .get("deliverable")
                .or_else(|| prepared.get("deliverable"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.host.event(TurnEvent::Deliverable {
                    path: deliverable.to_string(),
                });
            }
            Some(fin)
        } else {
            None
        };

        let summary = json!({
            "status": status,
            "workflow": workflow,
            "workflow_id": workflow_id,
            "deliverable": prepared["deliverable"],
            "concurrency": concurrency,
            "oasp_group_id": oasp_group_id,
            "rounds": rounds_run,
            "stalled_items": stalled_items,
            "finalize": finalized,
            "last_state": last_next["summary"],
            "worker_turns": worker_log
        });
        let completed = finalized.is_some();
        if completed && next != Some(Next::Reply) {
            self.reply_only.store(false, Ordering::Relaxed);
        }
        let result = serde_json::to_string(&summary)?;
        Ok(if completed {
            tools::Output::text(result)
        } else {
            tools::Output::error(result)
        })
    }

    // An output path commits the runner to a write. Decide before spending a
    // worker request, and never retry a declined approval as a stalled job.
    async fn approve_output(
        &self,
        job: &DriverJob,
        rel: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if self
            .agent
            .config
            .tools
            .as_deref()
            .is_some_and(|allowed| !allowed.iter().any(|t| t == "write_file"))
        {
            bail!("worker output write `{rel}` denied: parent agent does not allow write_file");
        }
        if self.agent.config.require_approval {
            let call = ToolCall {
                id: format!("wf-out-{}-{}", job.item, job.phase),
                name: "write_file".into(),
                arguments: json!({ "path": rel }),
                signature: None,
                invalid_arguments: false,
            };
            let approved = match self.host.approvals() {
                Some(sink) => tokio::select! {
                    _ = cancel.cancelled() => false,
                    ok = sink.approve(&call, self.workspace) => ok,
                },
                None => false,
            };
            if !approved {
                bail!("worker output write `{rel}` denied by approval policy");
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_worker(
        &self,
        call_id: &str,
        job: DriverJob,
        retry: u32,
        share: crate::agent::BudgetShare,
        mcp: Option<Arc<McpManager>>,
        shared_session: Option<Arc<tokio::sync::Mutex<Session>>>,
        group_id: Option<String>,
        cancel: &CancellationToken,
    ) -> Value {
        let mut blocks = Vec::with_capacity(job.attachments.len() + 1);
        for rel in job.attachments.iter().take(MAX_ATTACHMENTS_PER_JOB) {
            match load_image_attachment(self.workspace, rel) {
                Ok(img_blocks) => blocks.extend(img_blocks),
                Err(err) => {
                    return json!({
                        "item": job.item,
                        "phase": job.phase,
                        "role": job.role,
                        "ok": false,
                        "model_calls": 0,
                        "error": format!("failed to load attachment `{rel}`: {err:#}")
                    });
                }
            }
        }

        let prompt = if retry > 0 {
            format!(
                "{}\n\n[Retry notice: your previous turn finished without advancing `{}` out of phase `{}`. Complete and submit the required output before ending this turn.]",
                job.prompt, job.item, job.phase
            )
        } else {
            job.prompt
        };
        blocks.push(Block::Text { text: prompt });

        let host = WorkflowWorkerHook::new(self.host, call_id, &job.phase, &job.item);

        let mut model = self.agent.config.worker_model(
            parse_effort(job.effort.as_deref()),
            self.reasoning_off.load(Ordering::Relaxed),
        );
        if let Some(tok) = job.max_output_tokens.filter(|&n| n > 0) {
            model.max_output_tokens = tok;
        }
        if let Some(temp) = job
            .temperature
            .filter(|t| t.is_finite() && (0.0..=2.0).contains(t))
        {
            model.temperature = Some(temp);
        }

        let result = if let Some(shared) = shared_session {
            let mut session = shared.lock().await;
            let result = self
                .agent
                .run_with_overrides(
                    &mut session,
                    blocks,
                    &host,
                    cancel,
                    true,
                    &share.child,
                    mcp.as_deref(),
                    job.allowed_tools.as_deref(),
                    Some(model),
                    None,
                    None,
                )
                .await;
            // The next worker for this identity reuses the session. Finish this
            // turn's foreground jobs before releasing its lock, even on errors.
            session.commands.stop_foreground_and_wait().await;
            result
        } else {
            let instr = job
                .system_instructions
                .as_deref()
                .unwrap_or(self.instructions);
            let mut fresh = match Session::new(self.workspace) {
                Ok(s) => s
                    .with_read_roots(self.read_roots.clone())
                    .with_instructions(instr)
                    .with_group_id(group_id),
                Err(err) => {
                    return json!({
                        "item": job.item,
                        "phase": job.phase,
                        "role": job.role,
                        "ok": false,
                        "model_calls": 0,
                        "error": format!("failed to open worker session: {err:#}")
                    });
                }
            };
            let res = self
                .agent
                .run_with_overrides(
                    &mut fresh,
                    blocks,
                    &host,
                    cancel,
                    true,
                    &share.child,
                    mcp.as_deref(),
                    job.allowed_tools.as_deref(),
                    Some(model),
                    None,
                    None,
                )
                .await;
            let _ = tokio::time::timeout(Duration::from_secs(5), fresh.close()).await;
            res
        };

        let spent = share.spent();
        drop(share);

        match result {
            Ok(text) => {
                if let Some(rel) = job.output_path.as_deref() {
                    if text.trim().is_empty() {
                        return json!({
                            "item": job.item,
                            "phase": job.phase,
                            "role": job.role,
                            "ok": false,
                            "model_calls": spent,
                            "error": "worker returned empty text for output_path"
                        });
                    }
                    if let Err(err) = write_worker_output(self.workspace, rel, &text) {
                        return json!({
                            "item": job.item,
                            "phase": job.phase,
                            "role": job.role,
                            "ok": false,
                            "model_calls": spent,
                            "error": format!("failed to write worker output `{rel}`: {err:#}")
                        });
                    }
                }
                let mut entry = json!({
                    "item": job.item,
                    "phase": job.phase,
                    "role": job.role,
                    "ok": true,
                    "model_calls": spent,
                    "output_path": job.output_path
                });
                // Packed jobs have already handed their text to the driver.
                // Keep their paths, without mixing draft excerpts into the result.
                if job.output_path.is_none() {
                    entry["summary"] = json!(crate::context::shorten(&text, 600));
                }
                entry
            }
            Err((code, msg)) => json!({
                "item": job.item,
                "phase": job.phase,
                "role": job.role,
                "ok": false,
                "model_calls": spent,
                "code": code,
                "error": msg
            }),
        }
    }
}

fn is_safe_relative(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.contains(['\\', ':'])
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

fn load_image_attachment(workspace: &Path, rel: &str) -> Result<Vec<Block>> {
    if !is_safe_relative(rel) {
        bail!("attachment path must be a clean workspace-relative path");
    }
    let canon_root = workspace.canonicalize()?;
    let canon = canon_root.join(rel).canonicalize()?;
    if !canon.starts_with(&canon_root) || !canon.is_file() {
        bail!("attachment must be a regular file inside the workspace");
    }
    let meta = std::fs::metadata(&canon)?;
    if meta.len() == 0 || meta.len() > MAX_ATTACHMENT_BYTES {
        bail!(
            "attachment size {} outside allowed 1..={} bytes",
            meta.len(),
            MAX_ATTACHMENT_BYTES
        );
    }
    let bytes = std::fs::read(&canon)?;
    let media_type = detect_image_mime(&bytes).ok_or_else(|| eyre!("unsupported image format"))?;
    Ok(crate::image_norm::prepare_image_blocks(
        &bytes,
        media_type,
        Some(rel),
        crate::image_norm::DEFAULT_MAX_IMAGE_TILES,
    ))
}

fn write_worker_output(workspace: &Path, rel: &str, text: &str) -> Result<()> {
    if !is_safe_relative(rel) {
        bail!("output_path must be a clean workspace-relative path");
    }
    let canon_root = workspace.canonicalize()?;
    let rel_path = Path::new(rel);
    let file_name = rel_path
        .file_name()
        .ok_or_else(|| eyre!("output_path missing file name"))?;

    // Walk and create each parent directory component strictly inside canon_root,
    // rejecting any symlink component BEFORE creating subdirectories.
    let mut cur = canon_root.clone();
    if let Some(parent) = rel_path.parent() {
        for comp in parent.components() {
            let Component::Normal(seg) = comp else {
                bail!("output_path must contain only normal path components");
            };
            cur.push(seg);
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        bail!("output_path parent component is a symlink or non-directory");
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&cur)?;
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
    let canon_parent = cur.canonicalize()?;
    if !canon_parent.starts_with(&canon_root) {
        bail!("output_path escapes workspace");
    }
    let dest = canon_parent.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&dest)
        && meta.file_type().is_symlink()
    {
        bail!("refusing to overwrite symlink at output_path");
    }
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = canon_parent.join(format!(".wf-out-{}-{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, text.as_bytes())?;
    std::fs::rename(&tmp, dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_next_choices_match_the_advertised_tool() {
        let schema = tools::workflow_run_spec(&[]).parameters;
        let choices: Vec<Next> =
            serde_json::from_value(schema["properties"]["next"]["enum"].clone()).unwrap();
        assert_eq!(choices, [Next::Reply, Next::Continue]);
        assert!(serde_json::from_value::<Next>(json!("stop")).is_err());
    }

    #[test]
    fn completion_and_driver_blocking_are_distinct_from_exhaustion() {
        let next = json!({"jobs":[]});
        assert_eq!(workflow_status(&next, false, false), "driver_blocked");
        assert_eq!(workflow_status(&next, false, true), "max_rounds_reached");
        assert_eq!(workflow_status(&next, true, false), "budget_exhausted");
        assert_eq!(
            workflow_status(&json!({"blocked":true}), false, true),
            "driver_blocked"
        );
        assert_eq!(
            workflow_status(&json!({"done":true}), false, true),
            "completed"
        );
    }

    #[test]
    fn role_env_sets_both_generic_and_continuation_owner() {
        let env = role_env("session:wf-1-maker");
        assert_eq!(
            env.get("OCTOS_AGENT_IDENTITY").map(String::as_str),
            Some("session:wf-1-maker")
        );
        assert_eq!(
            env.get("OCTOS_CONTINUATION_OWNER").map(String::as_str),
            Some("session:wf-1-maker")
        );
    }

    fn driver(name: &str, workflows: &[&str]) -> tools::WorkflowDriverInfo {
        tools::WorkflowDriverInfo {
            server: name.into(),
            tool: format!("mcp__{name}__workflow_driver"),
            prefix: format!("mcp__{name}__"),
            workflows: workflows.iter().map(|w| w.to_string()).collect(),
            description: "Generic test workflow driver.".into(),
            input_description: Some("Specify the destination in destination_path.".into()),
        }
    }

    #[test]
    fn omitted_driver_requires_an_unambiguous_workflow() {
        let drivers = [driver("a", &["one", "both"]), driver("b", &["two", "both"])];
        assert_eq!(select_driver(&drivers, "two", None).unwrap().server, "b");
        assert!(select_driver(&drivers, "both", None).is_err());
        assert!(select_driver(&drivers, "other", None).is_err());
        assert!(select_driver(&drivers, "two", Some("unknown")).is_err());
        assert_eq!(
            select_driver(&drivers, "both", Some("a")).unwrap().server,
            "a"
        );
        assert_eq!(
            select_driver(&[driver("custom", &[])], "other", None)
                .unwrap()
                .server,
            "custom"
        );
    }

    #[test]
    fn workflow_run_spec_declares_generic_parameters_without_domain_coupling() {
        let spec = tools::workflow_run_spec(&[driver("office", &["demo_flow"])]);
        assert!(spec.description.contains("demo_flow"));
        assert!(
            spec.parameters["properties"]["input"]["description"]
                .as_str()
                .unwrap()
                .contains("destination_path")
        );
        assert!(
            spec.parameters["properties"]["workflow"]["description"]
                .as_str()
                .unwrap_or("")
                .contains("demo_flow")
        );
        assert_eq!(spec.name, "workflow_run");
        assert_eq!(
            spec.parameters["required"],
            json!(["workflow", "input", "next"])
        );
        assert!(spec.parameters["properties"]["driver"].is_object());
        assert!(spec.parameters["properties"].get("intermediate").is_none());
        assert!(spec.parameters["properties"]["max_rounds"].is_object());
        assert!(spec.parameters["properties"]["concurrency"].is_object());
    }

    #[test]
    fn driver_job_supports_packed_single_turn_fields_and_defaults() {
        let legacy: DriverJob = serde_json::from_value(json!({
            "item": "P01",
            "phase": "make",
            "role": "maker",
            "identity": "session:m1",
            "prompt": "do work"
        }))
        .unwrap();
        assert!(legacy.attachments.is_empty());
        assert!(!legacy.fresh_session);
        assert!(legacy.output_path.is_none());
        assert!(legacy.system_instructions.is_none());
        assert!(legacy.temperature.is_none());

        let packed: DriverJob = serde_json::from_value(json!({
            "item": "P01",
            "phase": "make",
            "role": "maker",
            "identity": "session:m1",
            "prompt": "return JSON",
            "attachments": ["a.jpg", "b.jpg"],
            "system_instructions": "Return strict JSON only.",
            "allowed_tools": [],
            "max_model_calls": 1,
            "fresh_session": true,
            "temperature": 0.6,
            "output_path": ".octos/out.txt"
        }))
        .unwrap();
        assert_eq!(packed.attachments, vec!["a.jpg", "b.jpg"]);
        assert!(packed.fresh_session);
        assert_eq!(packed.allowed_tools, Some(vec![]));
        assert_eq!(packed.max_model_calls, Some(1));
        assert_eq!(packed.temperature, Some(0.6));
        assert_eq!(packed.output_path.as_deref(), Some(".octos/out.txt"));
        assert_eq!(
            packed.system_instructions.as_deref(),
            Some("Return strict JSON only.")
        );
    }

    #[test]
    fn worker_output_and_attachments_enforce_workspace_confinement() {
        let dir = std::env::temp_dir().join(format!("octos-wf-io-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(write_worker_output(&dir, "../escape.txt", "bad").is_err());
        write_worker_output(&dir, "sub/reply.json", "{\"ok\":true}").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("sub/reply.json")).unwrap(),
            "{\"ok\":true}"
        );

        // Minimal valid PNG header for MIME detection check.
        let png = b"\x89PNG\r\n\x1a\nfake";
        std::fs::write(dir.join("img.png"), png).unwrap();
        let blocks = load_image_attachment(&dir, "img.png").unwrap();
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            Block::Image { media_type, data } => {
                assert_eq!(media_type, "image/png");
                assert_eq!(data, &STANDARD.encode(png));
            }
            other => panic!("expected image block, got {other:?}"),
        }
        assert!(load_image_attachment(&dir, "../escape.png").is_err());

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), dir.join("linkdir")).unwrap();
            assert!(
                write_worker_output(&dir, "linkdir/nested/pwn.txt", "bad").is_err(),
                "must reject symlinked parent directory before creating subdirs"
            );
            assert!(
                !outside.path().join("nested").exists(),
                "must not create directories outside workspace through symlink"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
