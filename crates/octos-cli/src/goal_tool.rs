//! Structured goal tools for the model (#1696) — replaces the fragile
//! `<goal:complete>` text sentinel with first-class, executor-enforced tool
//! calls, mirroring codex's `get_goal`/`update_goal` ownership matrix.
//!
//! - `goal_get` — read the CURRENT session's goal: objective, status, token
//!   spend vs budget (so the model can see remaining budget), continuation
//!   count. Read-only.
//! - `goal_update` — transition the goal. The executor accepts ONLY
//!   `complete` (success criteria demonstrably met) and `blocked` (the same
//!   blocker persists and the model cannot advance). `pause`, `resume`,
//!   `active`, and budget changes are user/system-owned and are REJECTED here
//!   regardless of what the model asks for.
//!
//! Both tools resolve the session from [`ToolContext::parent_session_key`],
//! which every session-actor and AppUI turn threads into tool execution. The
//! goal record itself lives in the process-wide
//! [`default_agent_orchestrator`], so the tools carry no state of their own
//! beyond the owning profile id (enforced against `goal.profile_id` exactly
//! like the accountants).

use async_trait::async_trait;
use eyre::Result;
use octos_agent::tools::{ConcurrencyClass, Tool, ToolContext, ToolResult};
use octos_core::SessionKey;
use octos_fleet::{
    AcceptanceCriterion, BASE_TOOLS, FailingTest, FsGrant, NetworkGrant, TaskSpec, Verifier,
    WorkerGrant,
};
use serde_json::{Value, json};

use crate::autonomy::agent_orchestrator::{
    AgentOrchestrator, MonitorControlKind, MonitorControlRequest, MonitorCreateRequest,
    MonitorListRequest, default_agent_orchestrator,
};
use crate::autonomy::monitor_runtime::{
    MONITOR_DEFAULT_BATCH_MS, MONITOR_DEFAULT_MAX_EVENTS_PER_HOUR, MONITOR_MIN_POLL_INTERVAL_SECS,
    MonitorMode, MonitorSpec,
};

/// PR 5a — wall-clock milliseconds for a fleet op (create / dispatch). Matches
/// the pool's own clock (`chrono::Utc::now().timestamp_millis()`), clamped
/// non-negative for the store's `u64` time fields.
fn fleet_now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

/// Returns `true` when this tool call is running inside a peer session
/// (topic starts with `peer-`). Used to fence keeper-only operations
/// (`goal_create` / `goal_plan` / `goal_dispatch` / `goal_grant` /
/// `goal_deny`) so NEITHER a goal-scoped peer NOR a goal-less peer can
/// invoke them — both are peers, both must defer to the master. This is
/// the broader check codex flagged: `ctx.goal_id.is_some()` only catches
/// peers the master staged with a goal; a goal-less peer (peer/prepare
/// path, or a missing/malformed `goal` file) would slip through.
fn is_peer_session(session_id: &SessionKey) -> bool {
    session_id
        .topic()
        .map(|t| t.starts_with("peer-"))
        .unwrap_or(false)
}

/// PR 5a — parse the `goal_plan` `tasks` array into fleet [`TaskSpec`]s. Each
/// task needs a `task_id` + `title`; `detail`/`deps` are optional. `acceptance`
/// is an optional array of shell command strings, each mapped to a
/// `CommandExit(0)` criterion (run as split argv, NO shell, by the worker's
/// acceptance gate) — a task with no acceptance is vacuously accepted once its
/// attempt ends. An optional `failing_test` command makes the task a coding
/// goal (see [`parse_failing_test`]).
fn parse_task_specs(args: &Value) -> Result<Vec<TaskSpec>, String> {
    let tasks = args
        .get("tasks")
        .and_then(Value::as_array)
        .ok_or_else(|| "`tasks` must be an array".to_owned())?;
    if tasks.is_empty() {
        return Err("`tasks` must contain at least one task".to_owned());
    }
    let mut out = Vec::with_capacity(tasks.len());
    for (i, task) in tasks.iter().enumerate() {
        let task_id = task
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("task[{i}]: `task_id` is required"))?
            .to_owned();
        let title = task
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if title.is_empty() {
            return Err(format!("task `{task_id}`: `title` is required"));
        }
        let detail = task
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let deps = task
            .get("deps")
            .and_then(Value::as_array)
            .map(|deps| {
                deps.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mut acceptance: Vec<AcceptanceCriterion> = task
            .get("acceptance")
            .and_then(Value::as_array)
            .map(|criteria| {
                criteria
                    .iter()
                    .enumerate()
                    .filter_map(|(j, criterion)| {
                        let cmd = criterion.as_str()?.trim();
                        (!cmd.is_empty()).then(|| AcceptanceCriterion {
                            id: format!("acc_{j}"),
                            description: format!("`{cmd}` exits 0"),
                            verifier: Verifier::CommandExit {
                                cmd: cmd.to_owned(),
                                code: 0,
                            },
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let failing_test = parse_failing_test(task.get("failing_test"), &task_id, &mut acceptance)?;
        let grant = parse_grant(task.get("grant"), &task_id)?;
        let inputs = octos_core::task_inputs::parse_declared_inputs(task.get("inputs"))
            .map_err(|err| format!("task `{task_id}`: {err}"))?;
        out.push(TaskSpec {
            task_id,
            title,
            detail,
            deps,
            acceptance,
            grant,
            inputs,
            failing_test,
        });
    }
    Ok(out)
}

/// The acceptance-criterion id given to a `failing_test` that the task's
/// `acceptance` list does not already contain.
const FAILING_TEST_CRITERION: &str = "failing_test";

/// Parse a task's `failing_test` command — the test the task exists to fix —
/// into the fleet's [`FailingTest`]. The named test IS an acceptance criterion:
/// if the same command is already listed under `acceptance` that criterion is
/// named, otherwise one is appended. A task with no `failing_test` (absent or
/// null) names none.
///
/// Only the SHAPE is checked here. Whether the task can be admitted on the
/// test (it needs the full-trust grant, for the isolated worktree) is decided
/// by the fleet when the plan is created, and whether the test really fails on
/// the base revision by the worker before anything is edited.
fn parse_failing_test(
    value: Option<&Value>,
    task_id: &str,
    acceptance: &mut Vec<AcceptanceCriterion>,
) -> Result<Option<FailingTest>, String> {
    let value = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let cmd = value
        .as_str()
        .map(str::trim)
        .filter(|cmd| !cmd.is_empty())
        .ok_or_else(|| {
            format!("task `{task_id}`: `failing_test` must be a non-empty command string")
        })?;
    let listed = acceptance.iter().find(|criterion| {
        matches!(
            &criterion.verifier,
            Verifier::CommandExit { cmd: listed, code: 0 } if listed == cmd
        )
    });
    let criterion = match listed {
        Some(criterion) => criterion.id.clone(),
        None => {
            acceptance.push(AcceptanceCriterion {
                id: FAILING_TEST_CRITERION.to_owned(),
                description: format!("`{cmd}` fails on the base revision and exits 0 on the fix"),
                verifier: Verifier::CommandExit {
                    cmd: cmd.to_owned(),
                    code: 0,
                },
            });
            FAILING_TEST_CRITERION.to_owned()
        }
    };
    Ok(Some(FailingTest { criterion }))
}

/// PR A — parse a task's optional operator `grant` object into a
/// [`WorkerGrant`]. The master PROVISIONS each worker like an operator: it
/// grants exactly the network hosts / tools / paths a task needs, default-deny.
/// An absent (or null) grant is [`WorkerGrant::minimal`] — today's closed
/// worker (least privilege). Validated against the grantable catalog before it
/// can reach the store, so an unknown tool (or a web tool with no network) is
/// rejected at plan time.
///
/// Wire shape:
/// `{ "network": { "mode": "none"|"hosts"|"full", "hosts": ["example.com"] },
///    "tools": ["read_file", ..., "web_fetch"],
///    "fs": "workspace"|"host"
///        | { "write": ["exemplar.card", "cards/*.card"], "create_only": true } }`
///
/// `fs` is the coarse binary scope as a STRING, or (#1976) the per-path WRITE
/// fence as an OBJECT: a workspace-relative allowlist of writable paths
/// (`*`/`?` globs) with optional `create_only` (allowlisted paths may be
/// created but never overwritten/edited). The object form always implies the
/// workspace scope — reads stay workspace-wide, writes narrow to the list.
/// See [`parse_fs`].
fn parse_grant(value: Option<&Value>, task_id: &str) -> Result<WorkerGrant, String> {
    let value = match value {
        None | Some(Value::Null) => return Ok(WorkerGrant::minimal()),
        Some(value) => value,
    };
    let obj = value
        .as_object()
        .ok_or_else(|| format!("task `{task_id}`: `grant` must be an object"))?;

    let network = match obj.get("network") {
        None | Some(Value::Null) => NetworkGrant::None,
        Some(network) => parse_network(network, task_id)?,
    };

    let tools = match obj.get("tools") {
        None | Some(Value::Null) => BASE_TOOLS.iter().map(|s| (*s).to_string()).collect(),
        Some(Value::Array(items)) => {
            let mut tools = Vec::with_capacity(items.len());
            for item in items {
                let name = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!("task `{task_id}`: each `grant.tools` entry must be a tool name")
                    })?;
                tools.push(name.to_owned());
            }
            tools
        }
        Some(_) => return Err(format!("task `{task_id}`: `grant.tools` must be an array")),
    };

    let fs = match obj.get("fs") {
        None | Some(Value::Null) => ParsedFs::default(),
        Some(fs) => parse_fs(fs, task_id)?,
    };

    let cargo_registry_credentials = match obj.get("cargo_registry_credentials") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(format!(
                "task `{task_id}`: `grant.cargo_registry_credentials` must be a boolean"
            ));
        }
    };
    let grant = WorkerGrant {
        network,
        tools,
        fs: fs.scope,
        write_paths: fs.write_paths,
        create_only: fs.create_only,
        cargo_registry_credentials,
    };
    grant
        .validate()
        .map_err(|e| format!("task `{task_id}`: {e}"))?;
    Ok(grant)
}

/// Parse `{ "mode": "none"|"hosts"|"full", "hosts": [...] }` into a
/// [`NetworkGrant`]. `hosts` mode requires a non-empty allowlist.
fn parse_network(value: &Value, task_id: &str) -> Result<NetworkGrant, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| format!("task `{task_id}`: `grant.network` must be an object"))?;
    let mode = obj
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("none");
    match mode {
        "none" => Ok(NetworkGrant::None),
        "full" => Ok(NetworkGrant::Full),
        "hosts" => {
            let hosts: Vec<String> = obj
                .get("hosts")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if hosts.is_empty() {
                return Err(format!(
                    "task `{task_id}`: network mode `hosts` requires a non-empty `hosts` allowlist"
                ));
            }
            Ok(NetworkGrant::Hosts(hosts))
        }
        other => Err(format!(
            "task `{task_id}`: unknown network mode `{other}` (use `none`, `hosts`, or `full`)"
        )),
    }
}

/// The parsed `fs` lane of a grant: the coarse scope plus (#1976) the
/// optional per-path write fence. Default = workspace scope, no fence —
/// exactly the pre-#1976 behaviour for an absent `fs`.
#[derive(Default)]
struct ParsedFs {
    scope: FsGrant,
    write_paths: Option<Vec<String>>,
    create_only: bool,
}

/// Parse the `fs` lane — either the coarse binary scope as a STRING
/// (`"workspace"` cwd-only, the default; `"host"` full daemon-user
/// read+write) or (#1976) the per-path WRITE fence as an OBJECT:
/// `{ "write": ["exemplar.card", "cards/*.card"], "create_only": true }`.
/// The object form always implies the workspace scope (a fence under `host`
/// is incoherent — `WorkerGrant::validate` also rejects the programmatic
/// combination); pattern syntax is validated there too (`*`/`?` globs,
/// relative, no `..`). `write` is REQUIRED in the object form so `fs: {}`
/// cannot silently mean "no fence".
fn parse_fs(value: &Value, task_id: &str) -> Result<ParsedFs, String> {
    if let Some(obj) = value.as_object() {
        for key in obj.keys() {
            if key != "write" && key != "create_only" {
                return Err(format!(
                    "task `{task_id}`: unknown `grant.fs` key `{key}` (use `write` and \
                     `create_only`)"
                ));
            }
        }
        let write_paths = match obj.get("write") {
            Some(Value::Array(items)) => {
                let mut paths = Vec::with_capacity(items.len());
                for item in items {
                    let pattern = item.as_str().map(str::trim).ok_or_else(|| {
                        format!(
                            "task `{task_id}`: each `grant.fs.write` entry must be a \
                             workspace-relative path pattern"
                        )
                    })?;
                    paths.push(pattern.to_owned());
                }
                paths
            }
            _ => {
                return Err(format!(
                    "task `{task_id}`: `grant.fs.write` (array of workspace-relative path \
                     patterns) is required in the object form of `grant.fs`"
                ));
            }
        };
        let create_only = match obj.get("create_only") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(format!(
                    "task `{task_id}`: `grant.fs.create_only` must be a boolean"
                ));
            }
        };
        return Ok(ParsedFs {
            scope: FsGrant::Workspace,
            write_paths: Some(write_paths),
            create_only,
        });
    }
    let mode = value.as_str().map(str::trim).ok_or_else(|| {
        format!(
            "task `{task_id}`: `grant.fs` must be the string \"workspace\" or \"host\", or \
             the per-path object {{\"write\": [...], \"create_only\": bool}}"
        )
    })?;
    match mode.to_ascii_lowercase().as_str() {
        "workspace" => Ok(ParsedFs::default()),
        "host" => Ok(ParsedFs {
            scope: FsGrant::Host,
            ..ParsedFs::default()
        }),
        other => Err(format!(
            "task `{task_id}`: unknown fs scope `{other}` (use \"workspace\" or \"host\")"
        )),
    }
}

/// Statuses the MODEL may set via `goal_update`. Everything else is
/// user/system-owned (see the module docs). Keep in sync with the
/// `input_schema` enum below.
const MODEL_ALLOWED_TRANSITIONS: [&str; 2] = ["complete", "blocked"];

fn may_delegate_registry_credentials(ctx: &ToolContext) -> bool {
    ctx.effective_permissions
        .as_ref()
        .is_some_and(|permissions| permissions.is_dangerous())
}

fn session_from_ctx(ctx: &ToolContext) -> Option<SessionKey> {
    ctx.parent_session_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .map(|key| SessionKey(key.to_owned()))
}

/// `goal_get` — read-only goal snapshot for the current session.
pub struct GoalGetTool {
    profile_id: String,
    /// Peer-agent-based goal: the profile's persistent `data_dir`. When set,
    /// `goal_get` aggregates the latest `result.md` from every staged peer
    /// whose `goal` file points at the queried goal (under
    /// `<data_dir>/peers/<slug>/goal`), AND the durable findings + open
    /// escalations from the goal's sqlite ledger (under
    /// `<data_dir>/goal-ledgers/<goal_id>.db`), surfacing them as
    /// `peer_findings`, `ledger_findings` and `open_escalations` (#1967) in
    /// the snapshot. `None` preserves pre-peer-goal behaviour (no
    /// aggregation).
    data_dir: Option<std::path::PathBuf>,
}

impl GoalGetTool {
    pub fn new(profile_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
            data_dir: None,
        }
    }

    /// Builder: set the profile's persistent data dir so the tool can
    /// aggregate peer findings (live + ledger) into the goal snapshot.
    pub fn with_data_dir(mut self, data_dir: std::path::PathBuf) -> Self {
        self.data_dir = Some(data_dir);
        self
    }

    /// Back-compat alias for callers that already computed the peers root.
    /// Strips the trailing `peers` component ONLY when it is the final
    /// component; otherwise treats the input as the data dir directly. This
    /// avoids the bug where `with_peers_root("/x/data")` would silently
    /// re-root to `/x`.
    pub fn with_peers_root(mut self, peers_root: std::path::PathBuf) -> Self {
        let data_dir = if peers_root
            .file_name()
            .map(|n| n == "peers")
            .unwrap_or(false)
        {
            peers_root
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or(peers_root.clone())
        } else {
            peers_root
        };
        self.data_dir = Some(data_dir);
        self
    }
}

#[async_trait]
impl Tool for GoalGetTool {
    fn name(&self) -> &str {
        "goal_get"
    }

    fn description(&self) -> &str {
        "Read this session's goal, status, token spend/budget and continuation count; \
         status=none if unset. For fleets, includes task titles/status/verdicts, ready tasks \
         and counts. Call after worker completion wakes; all tasks accepted auto-completes \
         the goal. For Blocked tasks with pending_escalation, review reason/requested_grant \
         and call goal_grant to resume or goal_deny to fail."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: &Value) -> Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(&self, ctx: &ToolContext, _args: &Value) -> Result<ToolResult> {
        let Some(session_id) = session_from_ctx(ctx) else {
            return Ok(ToolResult {
                output: "goal_get: no session context for this turn".into(),
                success: false,
                ..Default::default()
            });
        };
        let orchestrator = default_agent_orchestrator();
        // Peer-agent-based goal: when the Agent was populated with a goal_id
        // (peer session whose staged dir carried a `goal` file), resolve by
        // goal_id DIRECTLY — the peer's session key does not own the goal.
        // The originator session is read from `ctx.originator_session`,
        // which was captured ONCE at peer boot from `peers/<slug>/originator`
        // (codex v9 High #2 fix: no per-call disk re-read, no symlink
        // vulnerability, no mid-turn rebinding).
        let mut snapshot = if let Some(goal_id) = ctx.goal_id.as_deref() {
            let Some(originator) = ctx.originator_session.as_deref() else {
                return Ok(ToolResult {
                    output: "goal_get: peer has goal context but no originator in tool \
                             context — the peer boot should have injected it; refusing \
                             to fall back to a per-call disk read (codex v9 High #2)"
                        .into(),
                    success: false,
                    ..Default::default()
                });
            };
            orchestrator.model_goal_snapshot_by_id(goal_id, &self.profile_id, originator)
        } else {
            // PR 5a — resolve the fleet plan view FIRST: it self-detects completion
            // (`Fleet::is_complete` → mark the goal `complete`), which the budget
            // snapshot below then reflects. `Ok(None)` when this goal drives no
            // fleet, so a non-fleet goal_get is byte-for-byte the pre-5a shape.
            // `Err` (H3) when `goal.fleet_id` doesn't belong to this goal — surface
            // it instead of reading/completing a foreign fleet.
            let fleet = match orchestrator
                // #1964 — pass the profile data dir so a fleet terminal the
                // snapshot backstop detects syncs the per-goal ledger (#1957).
                .model_fleet_snapshot(&session_id, &self.profile_id, self.data_dir.as_deref())
                .await
            {
                Ok(fleet) => fleet,
                Err(message) => {
                    return Ok(ToolResult {
                        output: format!("goal_get: {message}"),
                        success: false,
                        ..Default::default()
                    });
                }
            };
            let mut snapshot = orchestrator.model_goal_snapshot(&session_id, &self.profile_id);
            if let (Some(fleet), Value::Object(map)) = (fleet, &mut snapshot) {
                map.insert("fleet".to_owned(), fleet);
            }
            snapshot
        };
        // Peer-agent-based goal (ledger association): when the snapshot
        // carries a goal_id AND this tool was constructed with a data_dir,
        // fold in BOTH the live `result.md` findings (under `<data_dir>/peers`)
        // AND the durable ledger findings (under `<data_dir>/goal-ledgers`).
        // This is what makes peer results visible to the keeper on `goal_get`.
        //
        // The `goal_id` is extracted BEFORE the mutable borrow so we never
        // hold `&snapshot` and `&mut snapshot` simultaneously.
        let goal_id_for_findings = snapshot
            .get("goal_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        if let (Some(data_dir), Some(goal_id)) = (self.data_dir.as_ref(), goal_id_for_findings) {
            let peers_root = data_dir.join("peers");
            let live_findings =
                orchestrator.model_goal_peer_findings(&peers_root, &goal_id, &self.profile_id);
            if !live_findings.is_empty() {
                if let Value::Object(map) = &mut snapshot {
                    map.insert("peer_findings".to_owned(), Value::Array(live_findings));
                }
            }
            // Also fold in the DURABLE ledger findings (persisted when each
            // goal-scoped peer completed a turn). These survive restarts and
            // result.md overwrites — the authoritative history.
            let ledger_findings = orchestrator.model_goal_ledger_findings(data_dir, &goal_id);
            if !ledger_findings.is_empty() {
                if let Value::Object(map) = &mut snapshot {
                    map.insert("ledger_findings".to_owned(), Value::Array(ledger_findings));
                }
            }
            // #1967 — fold in the goal's OPEN escalations (rows written when a
            // goal-scoped peer parks on an approval/question). Until this read
            // the escalations table was write-only: a master that missed the
            // park-time wake could never rediscover a blocked peer from
            // goal_get. Open rows only, compact shape (question ≤300 chars),
            // omitted entirely when none are open.
            let open_escalations =
                orchestrator.model_goal_ledger_open_escalations(data_dir, &goal_id);
            if !open_escalations.is_empty() {
                if let Value::Object(map) = &mut snapshot {
                    map.insert(
                        "open_escalations".to_owned(),
                        Value::Array(open_escalations),
                    );
                }
            }
            // #1945 — and the bounded ledger DIGEST, what a master
            // re-orienting after a restart reads: fixed-size however large
            // the goal grew, absent when the goal has no ledger file. Keys:
            // `tasks` = counts by status over the ledger's FK stub rows —
            // production only ever writes `running` stubs today and nothing
            // updates them, so real counts read {"running": N} until a task-
            // status writer lands; `findings.total`/`by_lifecycle`/`by_kind`
            // = SQL aggregates over ALL findings, task-less rows included;
            // `cost_tokens` sums the real per-finding charges (#1965) —
            // Completed peer turns carry real usage; errored/interrupted
            // turns under-charge 0 until #1969 lands.
            if let Some(ledger_digest) = orchestrator.model_goal_ledger_digest(data_dir, &goal_id) {
                if let Value::Object(map) = &mut snapshot {
                    map.insert("ledger_digest".to_owned(), ledger_digest);
                }
            }
        }
        Ok(ToolResult {
            output: serde_json::to_string_pretty(&snapshot)
                .unwrap_or_else(|_| snapshot.to_string()),
            success: true,
            ..Default::default()
        })
    }
}

/// PR 5a — `goal_plan`: decompose the goal's objective onto a durable fleet.
pub struct GoalPlanTool {
    profile_id: String,
}

impl GoalPlanTool {
    pub fn new(profile_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
        }
    }
}

#[async_trait]
impl Tool for GoalPlanTool {
    fn name(&self) -> &str {
        "goal_plan"
    }

    /// #1935 codex round 6 — goal_plan mutates the goal's fleet/binding state
    /// through snapshot→await→commit sequences; two calls in one parallel
    /// batch would interleave those windows (the goal_plan double-bind was
    /// the observed instance). Serialize the whole family; each call is a
    /// short control-plane operation, so exclusivity costs nothing.
    fn concurrency_class(&self) -> ConcurrencyClass {
        ConcurrencyClass::Exclusive
    }

    fn description(&self) -> &str {
        "Plan this session's goal as a durable fleet of background tasks. Call once early \
         with task IDs, titles, self-contained briefs, dependencies and acceptance checks; \
         then call goal_dispatch. Requires a live session; an existing fleet is returned \
         unchanged. Workers never edit your checkout. By default a worker runs in an \
         isolated scratch directory (self-contained local work). With fs=host and \
         network.mode=full in a git workspace it works in its own git worktree on branch \
         fleet/<fleet>/<task>: its commit there is the deliverable, interrupted work is \
         recovered instead of redone, and acceptance is recorded against the delivered \
         tree. Remote-mutating goals are not supported. \
         Grant only required capabilities. Defaults: base file tools, own scratch dir, \
         no network. network.mode=hosts allows web_fetch to listed hosts, not shell egress; \
         full allows raw egress. web_fetch/web_search require a network grant. fs=host \
         grants broad host filesystem access; use only when necessary. See grant fields."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "tasks": {
                    "type": "array",
                    "minItems": 1,
                    "description": "The task graph to execute. Dependency-free tasks start ready.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "task_id": {
                                "type": "string",
                                "description": "Stable unique id (referenced by other tasks' deps)."
                            },
                            "title": {
                                "type": "string",
                                "description": "One-line summary of the task."
                            },
                            "detail": {
                                "type": "string",
                                "description": "The brief the worker acts on."
                            },
                            "deps": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "task_ids that must succeed before this task is launchable."
                            },
                            "acceptance": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Shell commands (split argv, no shell) that must each exit 0 for the task to be accepted. Omit for a task with no mechanical check."
                            },
                            "inputs": octos_core::task_inputs::declared_inputs_schema(),
                            "failing_test": {
                                "type": "string",
                                "description": "For a task that fixes a failing test: ONE test command (split argv, no shell) that FAILS now and must exit 0 once the task is done. Before any edit it is run on the base revision and the task is refused if it already passes. If an attempt is interrupted after the fix was written, the recovered work is verified and delivered without redoing it. Only for a git-worktree task: requires grant fs=host and network.mode=full, and a git workspace."
                            },
                            "grant": {
                                "type": "object",
                                "description": "Optional operator capability grant for THIS task's worker. Omit for least privilege (today's closed worker: no network, base file tools, own scratch dir). Grant more only where needed.",
                                "properties": {
                                    "network": {
                                        "type": "object",
                                        "description": "Network egress for the worker. Omit = none.",
                                        "properties": {
                                            "mode": {
                                                "type": "string",
                                                "enum": ["none", "hosts", "full"],
                                                "description": "none = no network; hosts = only the listed hosts, via web_fetch only (the shell still has no raw network); full = raw egress (git/npm)."
                                            },
                                            "hosts": {
                                                "type": "array",
                                                "items": { "type": "string" },
                                                "description": "Allowlisted hosts (required, non-empty, when mode=hosts). web_fetch may reach only these hosts and their subdomains."
                                            }
                                        },
                                        "additionalProperties": false
                                    },
                                    "tools": {
                                        "type": "array",
                                        "items": { "type": "string" },
                                        "description": "The tools the worker may hold. Omit = the base file tools (read_file/write_file/edit_file/glob/grep/list_dir/shell). cargo_fetch/web_fetch/web_search each REQUIRE a network grant; cargo_fetch also honors the fs write fence."
                                    },
                                    "cargo_registry_credentials": {
                                        "type": "boolean",
                                        "description": "Explicitly allow cargo_fetch to read origin-bound CARGO_REGISTRIES_* host credentials. Omit = denied; network alone never grants them. Keeper must have DangerFullAccess."
                                    },
                                    "fs": {
                                        "description": "Omit/workspace: read+write in own scratch dir. host: full daemon-user filesystem access; grant only if needed. Object: only listed workspace-relative paths are writable (* and ? per segment; no **); all others read-only. Enforced for file tools and shell. create_only permits creation, never edits, overwrites or deletion.",
                                        "oneOf": [
                                            { "type": "string", "enum": ["workspace", "host"] },
                                            {
                                                "type": "object",
                                                "properties": {
                                                    "write": {
                                                        "type": "array",
                                                        "items": { "type": "string" },
                                                        "description": "Workspace-relative writable path patterns (* and ? globs). Everything else is read-only."
                                                    },
                                                    "create_only": {
                                                        "type": "boolean",
                                                        "description": "Listed paths may be created but never overwritten, edited, or deleted."
                                                    }
                                                },
                                                "required": ["write"],
                                                "additionalProperties": false
                                            }
                                        ]
                                    }
                                },
                                "additionalProperties": false
                            }
                        },
                        "required": ["task_id", "title"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["tasks"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: &Value) -> Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(&self, ctx: &ToolContext, args: &Value) -> Result<ToolResult> {
        let Some(session_id) = session_from_ctx(ctx) else {
            return Ok(ToolResult {
                output: "goal_plan: no session context for this turn".into(),
                success: false,
                ..Default::default()
            });
        };
        // Peer-agent-based goal: a peer MUST NOT decompose its assigned goal
        // into a fleet — that is the keeper's job. A peer that wants to fan
        // out sub-work should either do it directly in its own session, or
        // escalate to the master asking for a sub-fleet. Refuse explicitly
        // so the model knows why.
        if is_peer_session(&session_id) {
            return Ok(ToolResult {
                output: "goal_plan: peers cannot create fleet plans — only the master \
                         (keeper) can decompose a goal onto a fleet. Do the work \
                         directly in this peer session, or escalate to the master \
                         if you need a sub-fleet."
                    .into(),
                success: false,
                ..Default::default()
            });
        }
        let tasks = match parse_task_specs(args) {
            Ok(tasks) => tasks,
            Err(message) => {
                return Ok(ToolResult {
                    output: format!("goal_plan: {message}"),
                    success: false,
                    ..Default::default()
                });
            }
        };
        match default_agent_orchestrator()
            .model_create_fleet_plan(
                &session_id,
                &self.profile_id,
                tasks,
                may_delegate_registry_credentials(ctx),
                fleet_now_ms(),
            )
            .await
        {
            Ok(outcome) => Ok(ToolResult {
                output: format!(
                    "goal_plan:\n{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_else(|_| outcome.to_string())
                ),
                success: true,
                ..Default::default()
            }),
            Err(message) => Ok(ToolResult {
                output: format!("goal_plan: {message}"),
                success: false,
                ..Default::default()
            }),
        }
    }
}

/// PR 5a — `goal_dispatch`: launch every ready task of the goal's fleet.
pub struct GoalDispatchTool {
    profile_id: String,
}

impl GoalDispatchTool {
    pub fn new(profile_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
        }
    }
}

#[async_trait]
impl Tool for GoalDispatchTool {
    fn name(&self) -> &str {
        "goal_dispatch"
    }

    /// #1935 codex round 6 — goal_dispatch mutates the goal's fleet/binding state
    /// through snapshot→await→commit sequences; two calls in one parallel
    /// batch would interleave those windows (the goal_plan double-bind was
    /// the observed instance). Serialize the whole family; each call is a
    /// short control-plane operation, so exclusivity costs nothing.
    fn concurrency_class(&self) -> ConcurrencyClass {
        ConcurrencyClass::Exclusive
    }

    fn description(&self) -> &str {
        "Launch ready fleet tasks after goal_plan: no dependencies or all dependencies \
         succeeded. Running tasks are not relaunched. Workers wake the goal on completion; \
         call goal_get, then dispatch newly ready tasks until all are accepted. Resolve \
         Blocked tasks with pending_escalation via goal_grant or goal_deny before retrying."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: &Value) -> Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(&self, ctx: &ToolContext, _args: &Value) -> Result<ToolResult> {
        let Some(session_id) = session_from_ctx(ctx) else {
            return Ok(ToolResult {
                output: "goal_dispatch: no session context for this turn".into(),
                success: false,
                ..Default::default()
            });
        };
        // Peer-agent-based goal: a peer MUST NOT dispatch its goal's fleet —
        // dispatching launches workers that drive the keeper's plan, and a
        // peer doing so would race with (or double-launch) the keeper's own
        // dispatch loop. Escalate to the master instead.
        if is_peer_session(&session_id) {
            return Ok(ToolResult {
                output: "goal_dispatch: peers cannot dispatch fleets — only the master \
                         (keeper) can launch a goal's tasks. Escalate to the master \
                         if you believe work is stalled."
                    .into(),
                success: false,
                ..Default::default()
            });
        }
        match default_agent_orchestrator()
            .model_dispatch_fleet(&session_id, &self.profile_id, fleet_now_ms())
            .await
        {
            Ok(outcome) => Ok(ToolResult {
                output: format!(
                    "goal_dispatch:\n{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_else(|_| outcome.to_string())
                ),
                success: true,
                ..Default::default()
            }),
            Err(message) => Ok(ToolResult {
                output: format!("goal_dispatch: {message}"),
                success: false,
                ..Default::default()
            }),
        }
    }
}

/// PR B — `goal_grant`: APPROVE a worker's mid-task escalation, widen the task's
/// grant, and resume it.
pub struct GoalGrantTool {
    profile_id: String,
}

impl GoalGrantTool {
    pub fn new(profile_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
        }
    }
}

#[async_trait]
impl Tool for GoalGrantTool {
    fn name(&self) -> &str {
        "goal_grant"
    }

    /// #1935 codex round 6 — goal_grant mutates the goal's fleet/binding state
    /// through snapshot→await→commit sequences; two calls in one parallel
    /// batch would interleave those windows (the goal_plan double-bind was
    /// the observed instance). Serialize the whole family; each call is a
    /// short control-plane operation, so exclusivity costs nothing.
    fn concurrency_class(&self) -> ConcurrencyClass {
        ConcurrencyClass::Exclusive
    }

    fn description(&self) -> &str {
        "Approve a Blocked fleet task's pending_escalation after reviewing reason and \
         requested_grant in goal_get. Pass task_id; omit grant to accept the request, or \
         supply a narrower grant using goal_plan's schema and validation. Restarts the task \
         with added capabilities; its scratch directory persists. To refuse, use goal_deny."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "The Blocked task whose escalation you are approving."
                },
                "grant": {
                    "type": "object",
                    "description": "Optional operator grant to apply (same shape as goal_plan's task grant: network/tools/fs). Omit to approve the worker's requested grant as-is; provide to grant LESS.",
                    "properties": {
                        "network": {
                            "type": "object",
                            "properties": {
                                "mode": { "type": "string", "enum": ["none", "hosts", "full"] },
                                "hosts": { "type": "array", "items": { "type": "string" } }
                            },
                            "additionalProperties": false
                        },
                        "tools": { "type": "array", "items": { "type": "string" } },
                        "cargo_registry_credentials": {
                            "type": "boolean",
                            "description": "Explicitly allow cargo_fetch to use origin-bound CARGO_REGISTRIES_* host credentials; omit = denied. Keeper must have DangerFullAccess."
                        },
                        "fs": {
                            "description": "\"workspace\" | \"host\", or the #1976 per-path write fence object {\"write\": [globs], \"create_only\": bool} (same shape as goal_plan's task grant).",
                            "oneOf": [
                                { "type": "string", "enum": ["workspace", "host"] },
                                {
                                    "type": "object",
                                    "properties": {
                                        "write": { "type": "array", "items": { "type": "string" } },
                                        "create_only": { "type": "boolean" }
                                    },
                                    "required": ["write"],
                                    "additionalProperties": false
                                }
                            ]
                        }
                    },
                    "additionalProperties": false
                }
            },
            "required": ["task_id"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: &Value) -> Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(&self, ctx: &ToolContext, args: &Value) -> Result<ToolResult> {
        let Some(session_id) = session_from_ctx(ctx) else {
            return Ok(ToolResult {
                output: "goal_grant: no session context for this turn".into(),
                success: false,
                ..Default::default()
            });
        };
        // Peer-agent-based goal: only the master (keeper) can approve a
        // worker's escalation — a peer approving its own escalation would
        // defeat the point of the gate.
        if is_peer_session(&session_id) {
            return Ok(ToolResult {
                output: "goal_grant: peers cannot approve escalations — only the master \
                         (keeper) can widen a task's grant. Your escalation is already \
                         visible to the master; wait for its decision."
                    .into(),
                success: false,
                ..Default::default()
            });
        }
        let Some(task_id) = args
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(ToolResult {
                output: "goal_grant: `task_id` is required".into(),
                success: false,
                ..Default::default()
            });
        };
        // Absent/null grant → approve as-requested (None); a supplied grant is
        // parsed + validated exactly like a plan-time grant.
        let grant = match args.get("grant") {
            None | Some(Value::Null) => None,
            Some(value) => match parse_grant(Some(value), task_id) {
                Ok(grant) => Some(grant),
                Err(message) => {
                    return Ok(ToolResult {
                        output: format!("goal_grant: {message}"),
                        success: false,
                        ..Default::default()
                    });
                }
            },
        };
        match default_agent_orchestrator()
            .model_grant_escalation(
                &session_id,
                &self.profile_id,
                task_id,
                grant,
                may_delegate_registry_credentials(ctx),
                fleet_now_ms(),
            )
            .await
        {
            Ok(outcome) => Ok(ToolResult {
                output: format!(
                    "goal_grant:\n{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_else(|_| outcome.to_string())
                ),
                success: true,
                ..Default::default()
            }),
            Err(message) => Ok(ToolResult {
                output: format!("goal_grant: {message}"),
                success: false,
                ..Default::default()
            }),
        }
    }
}

/// PR B — `goal_deny`: REFUSE a worker's mid-task escalation, failing the task.
pub struct GoalDenyTool {
    profile_id: String,
    /// #1964 — profile's persistent data dir, so a deny that renders the fleet
    /// un-completable syncs the goal-row status + a `decisions` row into
    /// `<data_dir>/goal-ledgers/` (#1957). `None` on paths that never wired it
    /// (the sync is then skipped).
    data_dir: Option<std::path::PathBuf>,
}

impl GoalDenyTool {
    pub fn new(profile_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
            data_dir: None,
        }
    }

    /// #1964 — mirrors `GoalGetTool::with_data_dir` / `GoalUpdateTool::with_data_dir`.
    pub fn with_data_dir(mut self, data_dir: std::path::PathBuf) -> Self {
        self.data_dir = Some(data_dir);
        self
    }
}

#[async_trait]
impl Tool for GoalDenyTool {
    fn name(&self) -> &str {
        "goal_deny"
    }

    /// #1935 codex round 6 — goal_deny mutates the goal's fleet/binding state
    /// through snapshot→await→commit sequences; two calls in one parallel
    /// batch would interleave those windows (the goal_plan double-bind was
    /// the observed instance). Serialize the whole family; each call is a
    /// short control-plane operation, so exclusivity costs nothing.
    fn concurrency_class(&self) -> ConcurrencyClass {
        ConcurrencyClass::Exclusive
    }

    fn description(&self) -> &str {
        "Refuse a Blocked fleet task's pending_escalation from goal_get. Pass task_id and \
         a short reason. Permanently fails the task; it will not rerun. Resolve every \
         escalation with goal_grant (approve) or goal_deny so the fleet can finish."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "The Blocked task whose escalation you are refusing."
                },
                "reason": {
                    "type": "string",
                    "description": "One-line reason for refusing (recorded on the failed task)."
                }
            },
            "required": ["task_id"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: &Value) -> Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(&self, ctx: &ToolContext, args: &Value) -> Result<ToolResult> {
        let Some(session_id) = session_from_ctx(ctx) else {
            return Ok(ToolResult {
                output: "goal_deny: no session context for this turn".into(),
                success: false,
                ..Default::default()
            });
        };
        // Peer-agent-based goal: only the master (keeper) can refuse a
        // worker's escalation — a peer denying its own escalation would
        // silently kill its own task without the keeper's knowledge.
        if is_peer_session(&session_id) {
            return Ok(ToolResult {
                output: "goal_deny: peers cannot refuse escalations — only the master \
                         (keeper) can terminate a blocked task. Your escalation is \
                         already visible to the master; wait for its decision."
                    .into(),
                success: false,
                ..Default::default()
            });
        }
        let Some(task_id) = args
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(ToolResult {
                output: "goal_deny: `task_id` is required".into(),
                success: false,
                ..Default::default()
            });
        };
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("escalation refused by the operator");
        match default_agent_orchestrator()
            .model_deny_escalation(
                &session_id,
                &self.profile_id,
                task_id,
                reason,
                fleet_now_ms(),
                // #1964 — deny-driven goal terminals sync the per-goal ledger.
                self.data_dir.as_deref(),
            )
            .await
        {
            Ok(outcome) => Ok(ToolResult {
                output: format!(
                    "goal_deny:\n{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_else(|_| outcome.to_string())
                ),
                success: true,
                ..Default::default()
            }),
            Err(message) => Ok(ToolResult {
                output: format!("goal_deny: {message}"),
                success: false,
                ..Default::default()
            }),
        }
    }
}

/// `goal_update` — model-owned terminal transitions ONLY.
pub struct GoalUpdateTool {
    profile_id: String,
    /// #1957 — profile's persistent data dir, so a transition can sync the
    /// goal-row status + a `decisions` row into `<data_dir>/goal-ledgers/`.
    /// `None` on paths that never wired it (the sync is then skipped).
    data_dir: Option<std::path::PathBuf>,
    /// #1935 — the INDEPENDENT verifier lane (profile `sub_providers` key
    /// `goal_verifier`, resolved at profile build). When set, completion
    /// claims are graded on THIS provider instead of the grading turn's own
    /// `ctx.llm_provider`; `None` falls back to the turn provider — the
    /// pre-#1935 behavior, kept as the back-compat default.
    verifier_llm: Option<std::sync::Arc<dyn octos_llm::LlmProvider>>,
}

impl GoalUpdateTool {
    pub fn new(profile_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
            data_dir: None,
            verifier_llm: None,
        }
    }

    /// #1957 — set the profile data dir used to sync a transition to the ledger.
    pub fn with_data_dir(mut self, data_dir: std::path::PathBuf) -> Self {
        self.data_dir = Some(data_dir);
        self
    }

    /// #1935 — route completion verification through the profile's dedicated
    /// `goal_verifier` sub-provider lane instead of the turn's own provider.
    pub fn with_verifier_provider(
        mut self,
        provider: std::sync::Arc<dyn octos_llm::LlmProvider>,
    ) -> Self {
        self.verifier_llm = Some(provider);
        self
    }
}

/// Max ledger findings folded into the completion evidence, and the per-finding
/// assertion budget, so a large ledger cannot blow the verifier's input context.
const MAX_LEDGER_EVIDENCE_FINDINGS: usize = 24;
/// #2036 — raised from 600. A peer-recorded finding is a whole report, not one
/// sentence, and at 600 the verifier was shown a fragment of every multi-defect
/// audit and rejected completion on exactly that basis. Worst case is still
/// bounded: 24 × 2000 ≈ 48K chars of evidence, and abridgement stays explicitly
/// marked so the verifier can tell "abridged" from "corrupt".
const MAX_LEDGER_EVIDENCE_ASSERTION_CHARS: usize = 2_000;

/// Assemble the completion evidence the INDEPENDENT verifier judges.
///
/// The verifier grades whether the objective is met by "concrete evidence in
/// the reply" ([`crate::autonomy::agent_orchestrator::run_goal_completion_verifier_with_usage`]).
/// For a single-agent goal that reply IS the evidence. But in the PEER-GOAL
/// model the concrete evidence is recorded by goal-scoped peers into the durable
/// ledger, NOT re-typed into the master's completion reply — so a
/// genuinely-complete goal (findings recorded, coverage proven) was rejected as
/// "merely asserted" and the master looped retrying (observed live: 8 retries /
/// 527K goal tokens before a human interrupt, with the verifier itself naming
/// "no ledger content" as the gap). Folding the durable ledger findings into the
/// evidence lets the verifier judge against what was actually recorded.
///
/// `ledger_findings` are the `{created_by, kind, assertion, ...}` objects from
/// [`crate::autonomy::agent_orchestrator::AgentOrchestrator::model_goal_ledger_findings`].
/// Empty (single-agent goals, or no ledger) returns the reason unchanged —
/// exact pre-existing behavior.
fn completion_evidence_with_ledger(reason: &str, ledger_findings: &[Value]) -> String {
    if ledger_findings.is_empty() {
        return reason.to_string();
    }
    let mut rendered = String::new();
    for (i, f) in ledger_findings
        .iter()
        .take(MAX_LEDGER_EVIDENCE_FINDINGS)
        .enumerate()
    {
        let by = f.get("created_by").and_then(Value::as_str).unwrap_or("?");
        let kind = f.get("kind").and_then(Value::as_str).unwrap_or("finding");
        let assertion = f.get("assertion").and_then(Value::as_str).unwrap_or("");
        let assertion = octos_core::truncated_utf8(
            assertion,
            MAX_LEDGER_EVIDENCE_ASSERTION_CHARS,
            " …[truncated]",
        );
        rendered.push_str(&format!("{}. [{by}] ({kind}) {assertion}\n", i + 1));
    }
    let extra = ledger_findings
        .len()
        .saturating_sub(MAX_LEDGER_EVIDENCE_FINDINGS);
    if extra > 0 {
        rendered.push_str(&format!(
            "… (+{extra} more finding(s) recorded in the ledger)\n"
        ));
    }
    format!(
        "{reason}\n\n--- Durable goal-ledger findings (recorded by goal-scoped \
peers/tasks; the authoritative evidence of the work performed) ---\n{rendered}"
    )
}

#[async_trait]
impl Tool for GoalUpdateTool {
    fn name(&self) -> &str {
        "goal_update"
    }

    fn description(&self) -> &str {
        "Transition this session's goal — use ONLY to mark it genuinely achieved or blocked. \
         Set status=\"complete\" ONLY when the objective has actually been achieved and no \
         required work remains (verify against evidence, not intent). Do NOT mark complete \
         merely because the token budget is nearly exhausted or because you are stopping work. \
         Set status=\"blocked\" ONLY when the same blocking condition has persisted across \
         multiple consecutive goal turns and you cannot make meaningful progress without user \
         input or an external state change — not because the work is merely hard, slow, \
         uncertain, or incomplete. Include a short evidence-based reason. Pause/resume/budget \
         changes are user-owned and will be rejected."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "status": {
                    "type": "string",
                    "enum": MODEL_ALLOWED_TRANSITIONS,
                    "description": "complete = success criteria met; blocked = cannot advance"
                },
                "reason": {
                    "type": "string",
                    "description": "One-line evidence-based justification for the transition"
                }
            },
            "required": ["status"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: &Value) -> Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(&self, ctx: &ToolContext, args: &Value) -> Result<ToolResult> {
        let Some(session_id) = session_from_ctx(ctx) else {
            return Ok(ToolResult {
                output: "goal_update: no session context for this turn".into(),
                success: false,
                ..Default::default()
            });
        };
        let status = args.get("status").and_then(Value::as_str).unwrap_or("");

        // Peer-agent-based goal: when the Agent carries a `goal_id` (peer
        // session boot populated it from `peers/<slug>/goal`), the peer is
        // NOT allowed to transition the goal itself — a peer declaring its
        // sub-task done is not the same as the goal being done, and a peer
        // calling `goal_update(status="complete")` would prematurely close
        // the goal out from under the keeper. Refuse the by-id dispatch
        // outright and instruct the peer to record its contribution as a
        // finding instead (the completion half of `goal_get` aggregation).
        // NOTE: this checks ctx.goal_id (peer has goal context), NOT
        // is_peer_session — a goal-less peer calling goal_update falls
        // through to the session-key path and fails there with "no goal is
        // set", which is the correct error for that case.
        if ctx.goal_id.is_some() {
            return Ok(ToolResult {
                output: "goal_update: peers cannot transition the goal directly — \
                         a peer's job is to advance its assigned sub-task and let \
                         the master (keeper) judge overall completion. Record your \
                         contribution by writing your result (your `result.md` is \
                         automatically folded into the goal's ledger on turn \
                         completion), or escalate to the master if the goal itself \
                         needs a status change."
                    .into(),
                success: false,
                ..Default::default()
            });
        }

        // Executor-enforced ownership: reject anything outside the model's
        // allowed matrix EVEN IF the schema was bypassed.
        if !MODEL_ALLOWED_TRANSITIONS.contains(&status) {
            return Ok(ToolResult {
                output: format!(
                    "goal_update: status `{status}` is not a model-allowed transition — only \
                     `complete` and `blocked` are. Pause/resume/budget changes belong to the user."
                ),
                success: false,
                ..Default::default()
            });
        }
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default();

        // CRITICAL: Gate `complete` transitions on the INDEPENDENT verifier.
        // The goal_update tool is the FIRST-CLASS path (replacing the <goal:complete>
        // sentinel), so it must NOT bypass the verifier. When the model claims
        // completion, we call run_goal_completion_verifier to independently check
        // the objective against the model's evidence. Blocked transitions skip
        // verification (they're failure declarations, not success claims).
        //
        // #1935 codex round 4 (A1) — this used to be the FOURTH verifier path
        // still reading the objective and the goal id in SEPARATE lock
        // acquisitions, re-reading the id after the await, and then
        // transitioning unconditionally. It now takes the same one-lock
        // `goal_verification_snapshot` as the three sentinel paths, grades
        // `snapshot.objective`, and threads the snapshot INTO the guarded
        // transition, which re-checks (id, objective, revision) under the
        // mutation lock itself.
        //
        // #1935 codex round 5 — the verifier's spend is charged DIRECTLY to
        // the goal here (the `allow_budget_limited` verifier-charge path),
        // immediately after the verifier returns and BEFORE the transition,
        // exactly once for BOTH verdicts. The former #1958 route — stamping
        // `ToolResult.tokens_used` so the agent loop folds it into turn
        // totals and the post-turn accountant charges the goal — was lost
        // precisely when it succeeded: the tool completes the goal, and the
        // post-turn charge is active-only, so it refused the now-complete
        // goal and the stamped usage never landed. The stamp is REMOVED so
        // no path double-charges (consumer trace: ToolResult.tokens_used →
        // execute_tools aggregation → loop_runner `turn.record_usage` → turn
        // totals → the post-turn goal charge; the sentinel paths' verifier
        // calls never rode turn totals either, so goal accounting is now
        // uniform across all four verifier sites — the only trade-off is the
        // TURN cost display no longer counts this one out-of-band call).
        let mut verified_snapshot: Option<
            crate::autonomy::agent_orchestrator::GoalVerificationSnapshot,
        > = None;
        if status == "complete" {
            let orchestrator = default_agent_orchestrator();
            let Some(snapshot) =
                orchestrator.goal_verification_snapshot(&session_id, &self.profile_id)
            else {
                return Ok(ToolResult {
                    output: "goal_update: no goal objective found for verification".into(),
                    success: false,
                    ..Default::default()
                });
            };
            // #1935 — grade on the INDEPENDENT verifier lane when the profile
            // configures one; otherwise the turn's own provider (unchanged
            // pre-#1935 behavior). Configured construction failures are
            // persistent fail-closed providers, never an unconfigured `None`.
            // The evidence is the model's reason for claiming completion.
            let verifier_provider = crate::runtime::profile::select_goal_verifier_provider(
                &self.verifier_llm,
                ctx.llm_provider.clone(),
            );
            // In the peer-goal model the concrete completion evidence lives in
            // the durable ledger (goal-scoped peers record findings there), not
            // in the master's reply. Fold those findings into the evidence so the
            // reply-only verifier can confirm a genuinely-complete goal instead
            // of looping on "no ledger content". Empty ledger (single-agent goal,
            // or no data_dir wired) → reason unchanged.
            let ledger_findings = self
                .data_dir
                .as_ref()
                .map(|dd| orchestrator.model_goal_ledger_findings(dd, &snapshot.goal_id))
                .unwrap_or_default();
            let evidence = completion_evidence_with_ledger(reason, &ledger_findings);
            // evo-goal-verifier — the SINGLE shared recovery entry: digest
            // gate → single call → per-attempt charge → budget gate →
            // bounded retry (≤2 calls) → ledger append. The wrapper owns
            // the charge; this call site no longer charges directly.
            let outcome = orchestrator
                .verify_goal_completion_bounded(
                    &session_id,
                    &self.profile_id,
                    &snapshot,
                    verifier_provider,
                    &evidence,
                    self.data_dir.as_deref(),
                )
                .await;
            if !outcome.is_done() {
                // M5: single canonical formatting source — the Display impl
                // on GoalVerifierOutcome. All four call sites render the
                // same `verifier {kind} (attempt n/2): reason` line.
                return Ok(ToolResult {
                    output: format!("goal_update: completion NOT verified — {outcome}"),
                    success: false,
                    ..Default::default()
                });
            }
            // The stale-verdict recheck happens INSIDE the guarded transition
            // below, under the same lock that mutates — no racy re-read here.
            verified_snapshot = Some(snapshot);
        }

        // #1957 — pass the profile data dir so the transition syncs into the
        // ledger (goals-row status + a decision) using the snapshot it just
        // transitioned. Done INSIDE the transition (not here) so it uses the
        // correct goal without a racy re-fetch (codex #3).
        match default_agent_orchestrator()
            .model_transition_goal_guarded(
                &session_id,
                &self.profile_id,
                status,
                reason,
                verified_snapshot.as_ref(),
                self.data_dir.as_deref(),
            )
            .await
        {
            Ok(goal) => Ok(ToolResult {
                output: format!(
                    "goal transitioned to `{status}`:\n{}",
                    serde_json::to_string_pretty(&goal).unwrap_or_else(|_| goal.to_string())
                ),
                success: true,
                ..Default::default()
            }),
            Err(message) => Ok(ToolResult {
                output: format!("goal_update: {message}"),
                success: false,
                ..Default::default()
            }),
        }
    }
}

/// `goal_create` — model-owned goal creation (codex parity). Gated by its
/// description to "only when explicitly requested"; the orchestrator rejects the
/// call if this session already has an unfinished goal.
pub struct GoalCreateTool {
    profile_id: String,
}

impl GoalCreateTool {
    pub fn new(profile_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
        }
    }
}

#[async_trait]
impl Tool for GoalCreateTool {
    fn name(&self) -> &str {
        "goal_create"
    }

    /// #1935 codex round 7 — goal_create's admission ("no unfinished goal
    /// exists") spans a check in `model_create_goal` and the create inside
    /// `set_goal`, re-locking between them; two creates in one parallel batch
    /// both passed the check and the loser overwrote the winner's objective.
    /// The admission is now ALSO enforced atomically inside `set_goal`
    /// (actor == "model" refuses the update branch for an unfinished goal),
    /// and this override is the batch-level defense-in-depth, matching the
    /// fleet-mutating family below.
    fn concurrency_class(&self) -> ConcurrencyClass {
        ConcurrencyClass::Exclusive
    }

    fn description(&self) -> &str {
        "Create a persistent goal for this session — ONLY when the user or system/developer \
         instructions explicitly ask for a goal; do NOT infer one from an ordinary task. Starts \
         a new active goal when none exists, or replaces the current goal only when it is \
         terminal (already complete or archived). Fails if an unfinished goal exists (complete \
         or clear it first). Set token_budget only when an explicit token budget is requested."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "objective": {
                    "type": "string",
                    "description": "The concrete objective to start pursuing."
                },
                "token_budget": {
                    "type": "integer",
                    "description": "Optional positive token budget. Omit unless explicitly requested."
                }
            },
            "required": ["objective"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: &Value) -> Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(&self, ctx: &ToolContext, args: &Value) -> Result<ToolResult> {
        let Some(session_id) = session_from_ctx(ctx) else {
            return Ok(ToolResult {
                output: "goal_create: no session context for this turn".into(),
                success: false,
                ..Default::default()
            });
        };
        // Peer-agent-based goal: a peer (with `ctx.goal_id` set from its
        // staged `goal` file) MUST NOT create new goals. A peer's job is to
        // advance ITS assigned goal, not fork new ones — that would silently
        // orphan the master's fleet plan. Refuse explicitly with a clear
        // message so the model knows why (and what to do instead).
        if is_peer_session(&session_id) {
            return Ok(ToolResult {
                output: "goal_create: peers cannot create new goals — only the master \
                         session can. To contribute to your assigned goal, advance your \
                         sub-task and let the master judge overall completion; to fork \
                         work, escalate to the master instead."
                    .into(),
                success: false,
                ..Default::default()
            });
        }
        let objective = args
            .get("objective")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if objective.is_empty() {
            return Ok(ToolResult {
                output: "goal_create: `objective` is required".into(),
                success: false,
                ..Default::default()
            });
        }
        let token_budget = match args.get("token_budget") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(budget) if budget > 0 => Some(budget),
                _ => {
                    return Ok(ToolResult {
                        output: "goal_create: token_budget must be a positive integer".into(),
                        success: false,
                        ..Default::default()
                    });
                }
            },
        };
        match default_agent_orchestrator().model_create_goal(
            &session_id,
            &self.profile_id,
            objective,
            token_budget,
        ) {
            Ok(goal) => Ok(ToolResult {
                output: format!(
                    "goal created:\n{}",
                    serde_json::to_string_pretty(&goal).unwrap_or_else(|_| goal.to_string())
                ),
                success: true,
                ..Default::default()
            }),
            Err(message) => Ok(ToolResult {
                output: format!("goal_create: {message}"),
                success: false,
                ..Default::default()
            }),
        }
    }
}

/// #1977 — `monitor_create`: arm a zero-token background event watcher. A
/// monitor is a cheap probe subprocess (sanitized env, host-user authority,
/// NOT confined by a sandbox backend — a tracked follow-up) whose FILTERED
/// output lines wake this session's master turn — the model runs ONLY when an
/// event appears, unlike `/loop` which burns a full turn every tick.
/// Keeper-gated (peers cannot arm monitors) exactly like the `goal_plan`
/// family.
pub struct MonitorCreateTool {
    profile_id: String,
    data_dir: Option<std::path::PathBuf>,
}

impl MonitorCreateTool {
    pub fn new(profile_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
            data_dir: None,
        }
    }

    pub fn with_data_dir(mut self, data_dir: std::path::PathBuf) -> Self {
        self.data_dir = Some(data_dir);
        self
    }
}

#[async_trait]
impl Tool for MonitorCreateTool {
    fn name(&self) -> &str {
        "monitor_create"
    }

    /// Monitor creation mutates the process-global monitor registry and is
    /// admission-checked against a per-session quota; serialize the family
    /// like the goal-mutating tools so a parallel batch can't race the quota.
    fn concurrency_class(&self) -> ConcurrencyClass {
        ConcurrencyClass::Exclusive
    }

    fn description(&self) -> &str {
        // Truthfulness (codex round blocker 5): the probe runs a keeper-provided
        // command with sanitized env (BLOCKED_ENV_VARS + credential-looking
        // names stripped) and HOST-USER authority in the profile data dir. It
        // is NOT confined by a sandbox backend (bwrap / sandbox-exec) — full
        // sandbox-backend confinement of the probe is a tracked follow-up
        // (#1977 residual). Do not describe it as "sandboxed".
        "Arm a ZERO-TOKEN background monitor: a cheap probe process whose FILTERED output lines \
         wake you ONLY when something changes — no model tokens are spent while it is quiet. \
         Use this instead of a /loop when you want \"wake me WHEN Y happens\" rather than \
         \"do X every N\" (e.g. watch a sqlite row, tail a log for an error line, poll a status \
         endpoint). `argv` is the probe command, run as a subprocess with sanitized environment \
         (secret and injection env vars stripped) and your host-user authority in the profile \
         data dir — it is NOT confined by a sandbox backend, so only run commands you would run \
         yourself. In poll mode (default) argv runs every `interval_seconds` and you are woken \
         when its FILTERED output CHANGES; in stream mode argv runs once and every filtered \
         stdout line is an event. `filter_regex` keeps only matching lines. A monitor that \
         floods (more than `max_events_per_hour`) auto-pauses with a durable note. \
         Non-persistent monitors expire after `timeout_secs`."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Short human-readable label." },
                "argv": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "The probe command as an argument vector (no shell). e.g. [\"sqlite3\", \"state.db\", \"select status from job\"]."
                },
                "filter_regex": {
                    "type": "string",
                    "description": "Optional regex; only stdout lines matching it count as events. Omit to match every non-empty line."
                },
                "mode": { "type": "string", "enum": ["poll", "stream"], "description": "poll (default): re-run argv on an interval, wake on CHANGE. stream: follow argv's stdout line-by-line." },
                "interval_seconds": { "type": "integer", "description": "Poll cadence in seconds (poll mode; default 1)." },
                "timeout_secs": { "type": "integer", "description": "Auto-expire after this many seconds unless persistent." },
                "persistent": { "type": "boolean", "description": "Never auto-expire (still never survives a server restart as a process; its spec re-arms)." },
                "max_events_per_hour": { "type": "integer", "description": "Flood cap; over this the monitor auto-pauses (default 60)." }
            },
            "required": ["name", "argv"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: &Value) -> Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(&self, ctx: &ToolContext, args: &Value) -> Result<ToolResult> {
        let Some(session_id) = session_from_ctx(ctx) else {
            return Ok(ToolResult {
                output: "monitor_create: no session context for this turn".into(),
                success: false,
                ..Default::default()
            });
        };
        // Keeper-gated: a peer must not arm monitors that would wake the
        // master on its behalf — the master owns its own event watchers.
        if is_peer_session(&session_id) {
            return Ok(ToolResult {
                output: "monitor_create: peers cannot arm monitors — only the master session \
                         can. Report what you would watch to the master instead."
                    .into(),
                success: false,
                ..Default::default()
            });
        }
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let argv: Vec<String> = match args.get("argv").and_then(Value::as_array) {
            Some(items) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            None => Vec::new(),
        };
        let filter_regex = args
            .get("filter_regex")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        // Unknown mode is rejected (blocker 6), not silently coerced to poll.
        // The schema enum already constrains the model; this is defense in
        // depth for a direct/unchecked call.
        let mode = match args.get("mode").and_then(Value::as_str).map(str::trim) {
            None | Some("") | Some("poll") => MonitorMode::Poll {
                interval_secs: args
                    .get("interval_seconds")
                    .and_then(Value::as_u64)
                    .unwrap_or(MONITOR_MIN_POLL_INTERVAL_SECS),
            },
            Some("stream") => MonitorMode::Stream,
            Some(other) => {
                return Ok(ToolResult {
                    output: format!(
                        "monitor_create: unknown mode `{other}` (use `poll` or `stream`)"
                    ),
                    success: false,
                    ..Default::default()
                });
            }
        };
        let spec = MonitorSpec {
            name,
            argv,
            filter_regex,
            batch_ms: MONITOR_DEFAULT_BATCH_MS,
            mode,
            timeout_secs: args.get("timeout_secs").and_then(Value::as_u64),
            persistent: args
                .get("persistent")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            max_events_per_hour: args
                .get("max_events_per_hour")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
                .unwrap_or(MONITOR_DEFAULT_MAX_EVENTS_PER_HOUR),
            goal_id: ctx.goal_id.clone(),
            // Default probe cwd: the profile data dir (ToolContext carries no
            // workspace root). NOT a sandbox boundary — the probe runs at
            // host-user authority; the model may pass absolute paths in argv
            // when it must reach a specific file.
            cwd: self.data_dir.clone(),
        };
        match default_agent_orchestrator().create_monitor(MonitorCreateRequest {
            session_id,
            profile_id: self.profile_id.clone(),
            spec,
            data_dir: self.data_dir.clone(),
        }) {
            Ok(value) => Ok(ToolResult {
                output: format!(
                    "monitor created:\n{}",
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
                ),
                success: true,
                ..Default::default()
            }),
            Err(err) => Ok(ToolResult {
                output: format!("monitor_create: {}", err.message),
                success: false,
                ..Default::default()
            }),
        }
    }
}

/// #1977 — `monitor_list`: read the current session's armed monitors.
pub struct MonitorListTool {
    profile_id: String,
}

impl MonitorListTool {
    pub fn new(profile_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
        }
    }
}

#[async_trait]
impl Tool for MonitorListTool {
    fn name(&self) -> &str {
        "monitor_list"
    }

    fn description(&self) -> &str {
        "List the monitors armed for this session, with their status (active / paused / \
         expired), mode, and why a paused monitor paused (e.g. flooded)."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    async fn execute(&self, args: &Value) -> Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(&self, ctx: &ToolContext, _args: &Value) -> Result<ToolResult> {
        let Some(session_id) = session_from_ctx(ctx) else {
            return Ok(ToolResult {
                output: "monitor_list: no session context for this turn".into(),
                success: false,
                ..Default::default()
            });
        };
        // Keeper-gated (codex round blocker 5): monitors belong to the master.
        // Fence a peer out of even enumerating them, matching monitor_create /
        // monitor_delete — so the whole family is peer-fenced, not just the
        // mutators.
        if is_peer_session(&session_id) {
            return Ok(ToolResult {
                output: "monitor_list: peers cannot manage the master's monitors.".into(),
                success: false,
                ..Default::default()
            });
        }
        match default_agent_orchestrator().list_monitors(MonitorListRequest {
            session_id: Some(session_id),
            profile_id: self.profile_id.clone(),
        }) {
            Ok(value) => Ok(ToolResult {
                output: serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
                success: true,
                ..Default::default()
            }),
            Err(err) => Ok(ToolResult {
                output: format!("monitor_list: {}", err.message),
                success: false,
                ..Default::default()
            }),
        }
    }
}

/// #1977 — `monitor_delete`: disarm a monitor by id. Keeper-gated.
pub struct MonitorDeleteTool {
    profile_id: String,
}

impl MonitorDeleteTool {
    pub fn new(profile_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
        }
    }
}

#[async_trait]
impl Tool for MonitorDeleteTool {
    fn name(&self) -> &str {
        "monitor_delete"
    }

    fn concurrency_class(&self) -> ConcurrencyClass {
        ConcurrencyClass::Exclusive
    }

    fn description(&self) -> &str {
        "Disarm a monitor by its `monitor_id` (from monitor_list). Its watcher process is \
         torn down. Use this when a watch is no longer needed."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "monitor_id": { "type": "string", "description": "The monitor to disarm (from monitor_list)." }
            },
            "required": ["monitor_id"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: &Value) -> Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(&self, ctx: &ToolContext, args: &Value) -> Result<ToolResult> {
        let Some(session_id) = session_from_ctx(ctx) else {
            return Ok(ToolResult {
                output: "monitor_delete: no session context for this turn".into(),
                success: false,
                ..Default::default()
            });
        };
        if is_peer_session(&session_id) {
            return Ok(ToolResult {
                output: "monitor_delete: peers cannot manage the master's monitors.".into(),
                success: false,
                ..Default::default()
            });
        }
        let Some(monitor_id) = args
            .get("monitor_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(ToolResult {
                output: "monitor_delete: `monitor_id` is required".into(),
                success: false,
                ..Default::default()
            });
        };
        match default_agent_orchestrator().control_monitor(MonitorControlRequest {
            monitor_id: monitor_id.to_owned(),
            session_id: Some(session_id),
            profile_id: self.profile_id.clone(),
            kind: MonitorControlKind::Delete,
        }) {
            Ok(value) => Ok(ToolResult {
                output: format!(
                    "monitor deleted:\n{}",
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
                ),
                success: true,
                ..Default::default()
            }),
            Err(err) => Ok(ToolResult {
                output: format!("monitor_delete: {}", err.message),
                success: false,
                ..Default::default()
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octos_core::task_inputs::{DeclaredInput, InputKind};
    fn plan(task: Value) -> Value {
        json!({ "tasks": [task] })
    }
    #[test]
    fn should_offer_task_inputs_to_the_planner_and_carry_them_onto_the_task() {
        let schema = GoalPlanTool::new("p").input_schema();
        let field = &schema["properties"]["tasks"]["items"]["properties"]["inputs"];
        assert!(
            field["description"]
                .as_str()
                .unwrap()
                .contains("FIRST model request"),
            "{field}"
        );
        let tasks = parse_task_specs(&plan(json!({
            "task_id": "fix",
            "title": "Fix the failing test",
            "inputs": [
                "src/lib.rs",
                { "path": "renders/page-03.png", "kind": "image", "required": false },
            ],
        })))
        .unwrap();
        assert_eq!(
            tasks[0].inputs,
            [
                DeclaredInput::required("src/lib.rs"),
                DeclaredInput {
                    kind: InputKind::Image,
                    ..DeclaredInput::optional("renders/page-03.png")
                },
            ]
        );
    }
    #[test]
    fn should_reject_plan_when_a_tasks_inputs_are_malformed() {
        for bad in [
            json!("src/lib.rs"),
            json!([{ "kind": "text" }]),
            json!([{ "path": "a", "optional": true }]),
        ] {
            let err = parse_task_specs(&plan(json!({
                "task_id": "fix",
                "title": "Fix the failing test",
                "inputs": bad,
            })))
            .unwrap_err();
            assert!(
                err.contains("`fix`") && err.contains("inputs"),
                "got: {err}"
            );
        }
    }
    fn full_trust() -> Value {
        json!({ "fs": "host", "network": { "mode": "full" } })
    }
    #[test]
    fn should_make_the_named_command_an_acceptance_criterion_when_task_names_a_failing_test() {
        let tasks = parse_task_specs(&plan(json!({
            "task_id": "fix",
            "title": "Fix the failing test",
            "failing_test": "  cargo test -p demo named_case  ",
            "grant": full_trust(),
        })))
        .unwrap();
        let task = &tasks[0];
        let goal = task
            .failing_test
            .as_ref()
            .expect("the task names its failing test");
        assert_eq!(task.acceptance.len(), 1, "the named test IS the acceptance");
        let admitted = &task.acceptance[0];
        assert_eq!(admitted.id, goal.criterion);
        assert_eq!(
            admitted.verifier,
            Verifier::CommandExit {
                cmd: "cargo test -p demo named_case".to_owned(),
                code: 0,
            },
        );
    }
    #[test]
    fn should_name_the_listed_criterion_when_failing_test_is_also_an_acceptance_command() {
        let tasks = parse_task_specs(&plan(json!({
            "task_id": "fix",
            "title": "Fix the failing test",
            "acceptance": ["cargo fmt --check", "cargo test -p demo named_case"],
            "failing_test": "cargo test -p demo named_case",
            "grant": full_trust(),
        })))
        .unwrap();
        let task = &tasks[0];
        assert_eq!(task.acceptance.len(), 2, "the command is not listed twice");
        assert_eq!(
            task.failing_test.as_ref().unwrap().criterion,
            task.acceptance[1].id,
        );
    }
    #[test]
    fn should_leave_task_ordinary_when_no_failing_test_is_named() {
        for task in [
            json!({ "task_id": "a", "title": "t", "acceptance": ["true"] }),
            json!({ "task_id": "a", "title": "t", "failing_test": null }),
        ] {
            let tasks = parse_task_specs(&plan(task)).unwrap();
            assert_eq!(tasks[0].failing_test, None);
        }
    }
    #[test]
    fn should_reject_plan_when_failing_test_is_not_a_command_string() {
        for bad in [json!(""), json!("   "), json!(42), json!(["cargo", "test"])] {
            let err = parse_task_specs(&plan(json!({
                "task_id": "fix",
                "title": "Fix the failing test",
                "failing_test": bad,
                "grant": full_trust(),
            })))
            .unwrap_err();
            assert!(
                err.contains("fix") && err.contains("failing_test"),
                "got: {err}",
            );
        }
    }
    #[test]
    fn should_describe_failing_test_in_the_plan_tool_schema() {
        let schema = GoalPlanTool::new("p").input_schema();
        let field = &schema["properties"]["tasks"]["items"]["properties"]["failing_test"];
        assert_eq!(field["type"], "string");
        let description = field["description"].as_str().unwrap();
        assert!(
            description.contains("fs=host") && description.contains("network.mode=full"),
            "the keeper must be told which grant a failing test needs: {description}",
        );
    }
    #[test]
    fn should_require_dangerous_keeper_for_registry_credential_delegation() {
        let mut ctx = ToolContext::zero();
        assert!(!may_delegate_registry_credentials(&ctx));
        ctx.effective_permissions = Some(std::sync::Arc::new(
            octos_agent::EffectivePermissions::workspace_write(),
        ));
        assert!(!may_delegate_registry_credentials(&ctx));
        ctx.effective_permissions = Some(std::sync::Arc::new(
            octos_agent::EffectivePermissions::danger_full_access(),
        ));
        assert!(may_delegate_registry_credentials(&ctx));
    }
}
