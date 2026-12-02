//! `Fleet` — the ergonomic plan-management API over [`FleetKernelStore`].
//!
//! PR 1 shipped the store: individual, revision-/generation-/lease-fenced
//! CAS ops (`create_fleet`, `create_plan`, `add_child`, `launch_child`,
//! `complete_child`, `replan`, …). This module composes those primitives
//! into whole-plan operations a keeper reasons over — **without changing
//! the store's CAS semantics**. It is still standalone: no LLM, no
//! `octos-agent`, unit-testable against a tempdir redb.
//!
//! ## One source of truth per fact (the PR-2 reconciliation)
//!
//! [`PlanTask`] is the **spec** (`task_id`, `title`, `detail`, `deps`,
//! `acceptance`); a task's **live state** is its child's
//! ([`FleetChildRecord::status`] + `current_attempt_id`) and its
//! **outcome + evidence** live with the child's
//! [`FleetChildRecord::outcome`] (the [`AcceptanceVerdict`]). [`Fleet::view`]
//! *joins* the two back together for rendering; it never persists a second
//! copy of the live state.
//!
//! ## What `Fleet` deliberately does NOT wrap
//!
//! `launch_child` / `mark_running` (the executor's job in PR 3) are left on
//! the store and reached via [`Fleet::store`]. `Fleet` owns *plan
//! management* — create, view, readiness, edits, outcome recording — not
//! attempt execution.

use std::collections::HashMap;
use std::sync::Arc;

use eyre::Result;
use octos_core::SessionKey;
use octos_core::task_inputs::DeclaredInput;

use crate::grant::WorkerGrant;
use crate::records::{
    AcceptanceCriterion, AcceptanceVerdict, ChildResultSnapshot, ChildStatus, DecisionKind,
    DurablePlan, EscalationRequest, EvidenceRef, FailingTest, FleetBudget, FleetChildRecord,
    FleetStatus, PlanTask, SCHEMA_VERSION, Verifier,
};
use crate::store::{CompleteOutcome, FleetKernelStore, PlanMutateOutcome};

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// The spec for one task handed to [`Fleet::create`] or
/// [`PlanEdit::AddTask`] / [`PlanEdit::SplitTask`]. Structurally the
/// author-facing form of a [`PlanTask`] (an input DTO): it carries *only*
/// spec fields, never execution state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpec {
    pub task_id: String,
    pub title: String,
    pub detail: String,
    /// task_ids that must be `Succeeded` before this task is launchable.
    pub deps: Vec<String>,
    pub acceptance: Vec<AcceptanceCriterion>,
    /// PR A — the operator grant the master provisions this task's worker with
    /// (network / tools / filesystem). Defaults to [`WorkerGrant::minimal`]
    /// (today's closed worker) when the master specifies nothing.
    pub grant: WorkerGrant,
    /// Files the worker needs to begin, delivered in its first model request
    /// (see [`octos_core::task_inputs`]). Empty for a task that declares none.
    pub inputs: Vec<DeclaredInput>,
    /// The failing test the task is admitted on — see
    /// [`PlanTask::failing_test`]. A `Some` is validated before any write: the
    /// named criterion must be a `CommandExit { code: 0 }` with a command, and
    /// the grant must be the full-trust grant a worktree requires.
    pub failing_test: Option<FailingTest>,
}

impl From<TaskSpec> for PlanTask {
    fn from(s: TaskSpec) -> Self {
        PlanTask {
            task_id: s.task_id,
            title: s.title,
            detail: s.detail,
            deps: s.deps,
            acceptance: s.acceptance,
            grant: s.grant,
            inputs: s.inputs,
            failing_test: s.failing_test,
        }
    }
}

/// A high-level plan edit (see [`Fleet::apply_edit`]). The **structural**
/// variants (`AddTask` / `RemoveTask` / `RetargetDeps` / `SplitTask`) map
/// onto the store's revision-fenced `replan` after the resulting graph is
/// validated; **`Retitle`** is spec-only and does not interrupt children or
/// bump the generation (P2-c).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanEdit {
    /// Append a brand-new task.
    AddTask(TaskSpec),
    /// Drop a task (its child is `Cancelled` + any reservation released).
    RemoveTask(String),
    /// Rewrite a task's `title` + `detail` (spec-only; no state change).
    Retitle {
        task_id: String,
        title: String,
        detail: String,
    },
    /// Replace a task's dependency set (readiness is recomputed).
    RetargetDeps { task_id: String, deps: Vec<String> },
    /// Replace one task with several: the original is removed (child
    /// `Cancelled`) and the `into` sub-tasks are inserted in its place.
    SplitTask {
        task_id: String,
        into: Vec<TaskSpec>,
    },
    /// PR B — WIDEN a task's operator [`WorkerGrant`] and resume its blocked
    /// child (`Blocked → Ready`), clearing its `pending_escalation`. This is the
    /// keeper's `goal_grant` after a worker escalated mid-task. Like `Retitle`
    /// it is TARGETED — it bumps only the plan `revision` (never `generation`)
    /// and touches only this task's row, NOT a `replan` blast: the yielded
    /// attempt is already settled, so there is no live attempt to interrupt.
    SetGrant { task_id: String, grant: WorkerGrant },
}

// ---------------------------------------------------------------------------
// Views
// ---------------------------------------------------------------------------

/// The joined task graph a keeper renders: the durable plan (spec) joined
/// with each task's live child (execution state), plus fleet-level status,
/// budget, generation, and plan revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetView {
    pub fleet_id: String,
    pub status: FleetStatus,
    pub budget: FleetBudget,
    pub generation: u64,
    pub revision: u64,
    pub objective: String,
    pub tasks: Vec<TaskView>,
}

/// One row of a [`FleetView`]: the task's spec fields joined with the live
/// state read off its child. `verdict` is the child's terminal
/// [`AcceptanceVerdict`]; `evidence` is projected out of an `Accepted`
/// verdict (evidence's one home is the outcome).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskView {
    // ---- spec (from the plan) ----
    pub task_id: String,
    pub title: String,
    pub detail: String,
    pub deps: Vec<String>,
    pub acceptance: Vec<AcceptanceCriterion>,
    /// PR A — the operator grant the worker for this task is built from,
    /// projected from the plan's [`PlanTask::grant`]. The executor
    /// (`octos-fleet-worker`) reads it to build the worker's registry, sandbox
    /// network, and filesystem scope. Defaults to [`WorkerGrant::minimal`].
    pub grant: WorkerGrant,
    /// The inputs the task declared, projected from [`PlanTask::inputs`]. The
    /// executor delivers them in the worker's first model request.
    pub inputs: Vec<DeclaredInput>,
    /// The failing test the task is admitted on, projected from
    /// [`PlanTask::failing_test`]. The executor runs it on the base revision
    /// before any edit.
    pub failing_test: Option<FailingTest>,
    // ---- state (from the child) ----
    pub status: ChildStatus,
    pub verdict: Option<AcceptanceVerdict>,
    pub evidence: Vec<EvidenceRef>,
    pub current_attempt_id: Option<String>,
    /// PR B — the pending mid-task escalation, projected from the child's
    /// [`FleetChildRecord::pending_escalation`]. `Some` while `status ==
    /// Blocked`: how the keeper NOTICES a worker's grant-widen request on its
    /// next `goal_get` turn (the request's advisory grant + reason). Cleared
    /// once the keeper's `goal_grant`/`goal_deny` resolves it.
    pub pending_escalation: Option<EscalationRequest>,
}

/// Counts of the current plan's tasks by child state, for synthesis /
/// progress rendering. Counts are over the **current plan's** tasks (a
/// removed task's orphaned `Cancelled` child is not in the plan, so it does
/// not inflate `cancelled`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetSummary {
    pub fleet_id: String,
    pub status: FleetStatus,
    pub generation: u64,
    pub revision: u64,
    pub budget: FleetBudget,
    pub total: usize,
    pub planned: usize,
    pub ready: usize,
    pub launching: usize,
    pub running: usize,
    /// PR B — children yielded on a pending escalation (non-terminal), awaiting
    /// an operator `goal_grant`/`goal_deny`. Counted separately so a synthesis /
    /// progress render distinguishes "waiting on the operator" from in-flight.
    pub blocked: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub cancelled: usize,
}

// ---------------------------------------------------------------------------
// Fleet handle
// ---------------------------------------------------------------------------

/// An ergonomic handle to one fleet's durable plan, over a shared
/// [`FleetKernelStore`]. Cheaply cloneable (`Arc` store + id).
#[derive(Clone)]
pub struct Fleet {
    store: Arc<FleetKernelStore>,
    fleet_id: String,
}

impl Fleet {
    /// Create a fleet + its durable plan + one child per task. The whole
    /// task graph is **validated before any write** (P2-a: unique ids, no
    /// self / dangling / cyclic deps) — a bad graph creates *nothing* — and
    /// the fleet + plan + children are then written in **one** store
    /// transaction ([`FleetKernelStore::create_fleet_with_plan`]), so there
    /// is no half-created fleet on a mid-sequence failure. A task with no
    /// `deps` starts `Ready`; one with `deps` starts `Planned` (promoted
    /// once its deps `Succeed`).
    ///
    /// Only `budget.token_budget` + `budget.hard` are read here — a fresh
    /// fleet always starts with `tokens_reserved == tokens_committed == 0`.
    /// A duplicate `fleet_id` is rejected. The follow-on decision-log append
    /// is advisory (a missing entry is benign).
    #[allow(clippy::too_many_arguments)] // fleet identity + budget + plan inputs are irreducible here
    pub async fn create(
        store: Arc<FleetKernelStore>,
        fleet_id: impl Into<String>,
        controller_session_key: SessionKey,
        controller_workspace_root: Option<String>,
        profile_id: impl Into<String>,
        budget: FleetBudget,
        objective: impl Into<String>,
        tasks: Vec<TaskSpec>,
        now_ms: u64,
    ) -> Result<Fleet> {
        Self::create_with_workspace_provenance(
            store,
            fleet_id,
            controller_session_key,
            controller_workspace_root,
            None,
            profile_id,
            budget,
            objective,
            tasks,
            now_ms,
        )
        .await
    }

    /// Create a fleet while preserving the provenance of its controller
    /// workspace across durable wake/restart boundaries. `None` provenance is
    /// the legacy/unknown case and must never be treated as a cwd hint.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_with_workspace_provenance(
        store: Arc<FleetKernelStore>,
        fleet_id: impl Into<String>,
        controller_session_key: SessionKey,
        controller_workspace_root: Option<String>,
        controller_workspace_has_runtime_hint: Option<bool>,
        profile_id: impl Into<String>,
        budget: FleetBudget,
        objective: impl Into<String>,
        tasks: Vec<TaskSpec>,
        now_ms: u64,
    ) -> Result<Fleet> {
        let fleet_id = fleet_id.into();
        let profile_id = profile_id.into();
        let tasks: Vec<PlanTask> = tasks.into_iter().map(PlanTask::from).collect();
        let task_count = tasks.len();

        // P2-a: validate the WHOLE graph before any write, so a bad graph
        // (duplicate id, self / dangling / cyclic dep) creates NOTHING.
        validate_graph(&tasks)?;

        let plan = DurablePlan {
            schema_version: SCHEMA_VERSION,
            fleet_id: fleet_id.clone(),
            revision: 0,
            objective: objective.into(),
            tasks,
        };

        // P2-a: fleet + plan + children in ONE transaction (all-or-nothing).
        store
            .create_fleet_with_plan_and_workspace_provenance(
                controller_session_key,
                controller_workspace_root,
                controller_workspace_has_runtime_hint,
                &profile_id,
                budget.token_budget,
                budget.hard,
                plan,
                now_ms,
            )
            .await?;

        // The fleet+plan+children are durable; the decision log is advisory,
        // so append it best-effort (a log failure must NOT turn a committed
        // create into an Err — see `note`).
        let fleet = Fleet { store, fleet_id };
        fleet
            .note(
                DecisionKind::Plan,
                &format!("created fleet with {task_count} task(s)"),
                now_ms,
            )
            .await;
        Ok(fleet)
    }

    /// Attach a handle to an already-created fleet (e.g. after a reboot, or
    /// from an outbox event's `fleet_id`). No I/O; the fleet is read lazily
    /// by the ops.
    pub fn bind(store: Arc<FleetKernelStore>, fleet_id: impl Into<String>) -> Self {
        Fleet {
            store,
            fleet_id: fleet_id.into(),
        }
    }

    /// This fleet's id.
    pub fn fleet_id(&self) -> &str {
        &self.fleet_id
    }

    /// The underlying store — for ops `Fleet` intentionally does not wrap
    /// (attempt launch/run, outbox, recovery), which belong to the executor
    /// and keeper PRs.
    pub fn store(&self) -> &Arc<FleetKernelStore> {
        &self.store
    }

    /// The joined task graph: each task's spec joined with its child's live
    /// state, plus fleet status / budget / generation / revision. Reads an
    /// internally-consistent [`crate::FleetSnapshot`] (P1-c) — plan, fleet,
    /// and children from one instant — so a concurrent `replan` cannot tear
    /// the join into an old-plan + new-children mix.
    pub async fn view(&self) -> Result<FleetView> {
        let loaded = self.load().await?;
        let tasks = loaded
            .plan
            .tasks
            .iter()
            .map(|t| {
                let child = loaded.children.get(&t.task_id);
                let verdict = child.and_then(|c| c.outcome.clone());
                TaskView {
                    task_id: t.task_id.clone(),
                    title: t.title.clone(),
                    detail: t.detail.clone(),
                    deps: t.deps.clone(),
                    acceptance: t.acceptance.clone(),
                    grant: t.grant.clone(),
                    inputs: t.inputs.clone(),
                    failing_test: t.failing_test.clone(),
                    status: child.map(|c| c.status).unwrap_or(ChildStatus::Planned),
                    evidence: verdict_evidence(verdict.as_ref()),
                    verdict,
                    current_attempt_id: child.and_then(|c| c.current_attempt_id.clone()),
                    pending_escalation: child.and_then(|c| c.pending_escalation.clone()),
                }
            })
            .collect();

        Ok(FleetView {
            fleet_id: self.fleet_id.clone(),
            status: loaded.fleet.status,
            budget: loaded.fleet.budget.clone(),
            generation: loaded.fleet.generation,
            revision: loaded.plan.revision,
            objective: loaded.plan.objective.clone(),
            tasks,
        })
    }

    /// The launchable set (sorted by task id): tasks whose child is `Ready`
    /// and has no live attempt.
    ///
    /// **Self-healing, atomically (round-2 P1).** Readiness promotion
    /// (`Planned → Ready`) is normally driven eagerly by
    /// [`Fleet::record_outcome`], but that promotion is a *separate* commit
    /// from the completion, so a crash / wake-ordering between them could
    /// leave a dependent `Planned` even though its final dep already
    /// `Succeeded`. This call delegates to
    /// [`FleetKernelStore::resolve_and_collect_ready`], which promotes every
    /// eligible `Planned` child AND collects the `Ready` set in **one** write
    /// transaction — so the promote-decision and the collect can never tear
    /// across a concurrent completion, and every id returned is genuinely
    /// `Ready` (i.e. `launch_child` will accept it). `now_ms` timestamps any
    /// healed promotion. The `Fleet` facade signature is unchanged.
    pub async fn ready_tasks(&self, now_ms: u64) -> Result<Vec<String>> {
        self.store
            .resolve_and_collect_ready(&self.fleet_id, now_ms)
            .await
    }

    /// Apply a high-level [`PlanEdit`].
    ///
    /// **Structural edits** (`AddTask` / `RemoveTask` / `RetargetDeps` /
    /// `SplitTask`) build a new plan from the *current* one + the edit
    /// (existing task specs preserved verbatim), **validate the resulting
    /// task graph** (P1-a: unique ids, no self / dangling / cyclic deps —
    /// so an edit can never leave a dependent wedged on a removed id), then
    /// map onto the store's revision-fenced `replan` (interrupt live
    /// attempts, bump `generation`, cancel removed tasks + release their
    /// reservations, add new ones, recompute readiness).
    ///
    /// **`Retitle`** is *spec-only* and routes through
    /// [`FleetKernelStore::retitle_task`]: it bumps the plan `revision` but
    /// does **not** bump `generation` or interrupt any child (P2-c).
    ///
    /// Rejections: a stale `expected_revision` → typed
    /// [`PlanMutateOutcome::RevisionMismatch`] (nothing changes). A
    /// structurally-invalid edit → a typed [`PlanGraphError`] (`Err`, no
    /// mutation): unknown / duplicate / cyclic / dangling / self-dep,
    /// `SplitTask` reusing an existing id (P1-a), an empty split, or
    /// retargeting a **terminal** task whose spec is frozen (P2-d).
    pub async fn apply_edit(
        &self,
        edit: PlanEdit,
        expected_revision: u64,
        now_ms: u64,
    ) -> Result<PlanMutateOutcome> {
        let snap = self
            .store
            .load_snapshot(&self.fleet_id)
            .await?
            .ok_or_else(|| eyre::eyre!("apply_edit: fleet {} not found", self.fleet_id))?;
        let plan = snap
            .plan
            .ok_or_else(|| eyre::eyre!("apply_edit: no plan for fleet {}", self.fleet_id))?;

        // Fence a stale edit up front (the store op re-fences too).
        if plan.revision != expected_revision {
            return Ok(PlanMutateOutcome::RevisionMismatch {
                actual: plan.revision,
            });
        }

        // Retitle: spec-only, must not interrupt children / bump generation.
        if let PlanEdit::Retitle {
            task_id,
            title,
            detail,
        } = &edit
        {
            if !plan.tasks.iter().any(|t| &t.task_id == task_id) {
                return Err(PlanGraphError::UnknownTask(task_id.clone()).into());
            }
            let outcome = self
                .store
                .retitle_task(
                    &self.fleet_id,
                    expected_revision,
                    task_id,
                    title,
                    detail,
                    now_ms,
                )
                .await?;
            if matches!(outcome, PlanMutateOutcome::Mutated { .. }) {
                self.note(
                    DecisionKind::Note,
                    &format!("retitle task {task_id}"),
                    now_ms,
                )
                .await;
            }
            return Ok(outcome);
        }

        // PR B — SetGrant: targeted grant-widen + Blocked→Ready resume. Like
        // Retitle it must NOT interrupt other children or bump generation, so it
        // routes to the dedicated `set_task_grant` store op, never `replan`.
        if let PlanEdit::SetGrant { task_id, grant } = &edit {
            if !plan.tasks.iter().any(|t| &t.task_id == task_id) {
                return Err(PlanGraphError::UnknownTask(task_id.clone()).into());
            }
            let outcome = self
                .store
                .set_task_grant(
                    &self.fleet_id,
                    expected_revision,
                    task_id,
                    grant.clone(),
                    now_ms,
                )
                .await?;
            if matches!(outcome, PlanMutateOutcome::Mutated { .. }) {
                self.note(
                    DecisionKind::Note,
                    &format!("grant widen + resume task {task_id}"),
                    now_ms,
                )
                .await;
            }
            return Ok(outcome);
        }

        // P2-d: a terminal task's spec is frozen — reject retargeting its
        // deps (it would keep its terminal outcome while dependents run
        // against a changed prerequisite set).
        if let PlanEdit::RetargetDeps { task_id, .. } = &edit {
            if plan.tasks.iter().any(|t| &t.task_id == task_id) {
                if let Some(c) = snap.children.iter().find(|c| &c.child_id == task_id) {
                    if c.status.is_terminal() {
                        return Err(PlanGraphError::RetargetTerminalTask(task_id.clone()).into());
                    }
                }
            }
        }

        // Structural edit → build + validate the graph (P1-a) → replan.
        let mut tasks = plan.tasks.clone();
        let note = apply_edit_to_tasks(&mut tasks, edit)?;
        validate_graph(&tasks)?;

        let new_plan = DurablePlan {
            schema_version: SCHEMA_VERSION,
            fleet_id: self.fleet_id.clone(),
            // `replan` overwrites this to `expected_revision + 1`.
            revision: expected_revision,
            objective: plan.objective.clone(),
            tasks,
        };

        let outcome = self
            .store
            .replan(&self.fleet_id, expected_revision, new_plan, now_ms)
            .await?;

        // The in-txn terminal freeze (round-2 P1) surfaces as the SAME typed
        // error the out-of-txn pre-check uses, so a caller sees one contract
        // whether the task was terminal at the snapshot or completed in the
        // window before `replan`'s CAS.
        if let PlanMutateOutcome::RejectedTerminalDepChange { task_id } = outcome {
            return Err(PlanGraphError::RetargetTerminalTask(task_id).into());
        }
        if matches!(outcome, PlanMutateOutcome::Mutated { .. }) {
            self.note(DecisionKind::Replan, &note, now_ms).await;
        }
        Ok(outcome)
    }

    /// Record an executor result for one attempt: persist the
    /// [`AcceptanceVerdict`] (which carries evidence) via the store's
    /// four-part `complete_child` CAS, append a `Complete`
    /// [`DecisionEntry`], and re-resolve dependents' readiness so a
    /// newly-`Succeeded` task unblocks the tasks that depend on it.
    ///
    /// Returns the typed [`CompleteOutcome`]: `Superseded` (a stale / late
    /// attempt failing the CAS predicate) changes nothing and appends no
    /// decision.
    ///
    /// PR-2 has no executor, so the store's `result_snapshot` is synthesized
    /// from the verdict + `actual_tokens`; PR 3's executor threads the real
    /// `TaskResult` snapshot.
    pub async fn record_outcome(
        &self,
        task_id: &str,
        attempt_id: &str,
        verdict: AcceptanceVerdict,
        actual_tokens: u64,
        owner_epoch: u64,
        now_ms: u64,
    ) -> Result<CompleteOutcome> {
        let snapshot = snapshot_from_verdict(&verdict, actual_tokens);
        let note = describe_verdict(task_id, &verdict);

        let outcome = self
            .store
            .complete_child(
                &self.fleet_id,
                task_id,
                attempt_id,
                verdict,
                snapshot,
                actual_tokens,
                owner_epoch,
                now_ms,
            )
            .await?;

        // The completion is durable. Both follow-ons are best-effort — the
        // decision log is advisory, and the eager readiness promotion is only
        // an optimization (ready_tasks self-heals a miss). Neither may turn a
        // committed completion into an Err (round-2 P2).
        if outcome == CompleteOutcome::Completed {
            self.note(DecisionKind::Complete, &note, now_ms).await;
            self.resolve_ready(now_ms).await;
        }
        Ok(outcome)
    }

    /// True iff every task in the current plan has an `Accepted` child
    /// (`ChildStatus::Succeeded`). A `Failed` / `Cancelled` task is terminal
    /// but *not* accepted, so it holds completion open. An empty plan is
    /// vacuously complete.
    pub async fn is_complete(&self) -> Result<bool> {
        let loaded = self.load().await?;
        Ok(loaded.plan.tasks.iter().all(|t| {
            loaded
                .children
                .get(&t.task_id)
                .map(|c| c.status == ChildStatus::Succeeded)
                .unwrap_or(false)
        }))
    }

    /// Counts of the current plan's tasks by child state (for synthesis).
    pub async fn summary(&self) -> Result<FleetSummary> {
        let loaded = self.load().await?;
        let mut s = FleetSummary {
            fleet_id: self.fleet_id.clone(),
            status: loaded.fleet.status,
            generation: loaded.fleet.generation,
            revision: loaded.plan.revision,
            budget: loaded.fleet.budget.clone(),
            total: loaded.plan.tasks.len(),
            planned: 0,
            ready: 0,
            launching: 0,
            running: 0,
            blocked: 0,
            succeeded: 0,
            failed: 0,
            cancelled: 0,
        };
        for t in &loaded.plan.tasks {
            let status = loaded
                .children
                .get(&t.task_id)
                .map(|c| c.status)
                .unwrap_or(ChildStatus::Planned);
            match status {
                ChildStatus::Planned => s.planned += 1,
                ChildStatus::Ready => s.ready += 1,
                ChildStatus::Launching => s.launching += 1,
                ChildStatus::Running => s.running += 1,
                ChildStatus::Blocked => s.blocked += 1,
                ChildStatus::Succeeded => s.succeeded += 1,
                ChildStatus::Failed => s.failed += 1,
                ChildStatus::Cancelled => s.cancelled += 1,
            }
        }
        Ok(s)
    }

    // ---- internals --------------------------------------------------------

    /// Best-effort advisory decision-log append (round-2 P2). The durable
    /// state machine — not the audit log — is load-bearing, so a log-write
    /// failure must never turn an already-committed state transition into an
    /// `Err`. On failure it warns and continues; it returns nothing.
    async fn note(&self, kind: DecisionKind, note: &str, now_ms: u64) {
        if let Err(e) = self
            .store
            .append_decision(&self.fleet_id, "keeper", kind, note, now_ms)
            .await
        {
            eprintln!(
                "octos-fleet: decision-log append failed for fleet {} (non-fatal): {e}",
                self.fleet_id
            );
        }
    }

    /// Eagerly re-resolve readiness after a completion: promote every
    /// `Planned` child whose deps are now all `Succeeded` (via the store's
    /// `mark_ready`, a no-op otherwise). Best-effort — a missed promotion is
    /// self-healed by [`Fleet::ready_tasks`] (round-2 P1), so this is only an
    /// optimization to show `Ready` promptly in `view`/`summary`; a failure
    /// must not fail the committed completion (round-2 P2).
    async fn resolve_ready(&self, now_ms: u64) {
        let children = match self.store.list_children(&self.fleet_id).await {
            Ok(children) => children,
            Err(e) => {
                eprintln!(
                    "octos-fleet: eager readiness resolve skipped for fleet {} (non-fatal): {e}",
                    self.fleet_id
                );
                return;
            }
        };
        for c in &children {
            if c.status == ChildStatus::Planned {
                if let Err(e) = self
                    .store
                    .mark_ready(&self.fleet_id, &c.child_id, now_ms)
                    .await
                {
                    eprintln!(
                        "octos-fleet: eager mark_ready({}) failed (non-fatal): {e}",
                        c.child_id
                    );
                }
            }
        }
    }

    /// Load an internally-consistent snapshot (P1-c) — fleet + plan +
    /// children from ONE read transaction — keyed by child_id for the joins.
    async fn load(&self) -> Result<Loaded> {
        let snap = self
            .store
            .load_snapshot(&self.fleet_id)
            .await?
            .ok_or_else(|| eyre::eyre!("fleet {} not found", self.fleet_id))?;
        let plan = snap
            .plan
            .ok_or_else(|| eyre::eyre!("plan for fleet {} not found", self.fleet_id))?;
        let children = snap
            .children
            .into_iter()
            .map(|c| (c.child_id.clone(), c))
            .collect();
        Ok(Loaded {
            fleet: snap.fleet,
            plan,
            children,
        })
    }
}

/// One joined read: fleet + plan + children-by-id.
struct Loaded {
    fleet: crate::records::FleetRecord,
    plan: DurablePlan,
    children: HashMap<String, FleetChildRecord>,
}

// ---------------------------------------------------------------------------
// Edit application + graph validation (pure, over the task list)
// ---------------------------------------------------------------------------

/// A typed rejection of a structurally-invalid plan edit / graph (P1-a,
/// P2-a, P2-d). Distinct from the store's *concurrency* rejections (which
/// are `PlanMutateOutcome::RevisionMismatch` / `CompleteOutcome::Superseded`
/// **values**): these are caller mistakes surfaced as an `Err`, and remain
/// downcastable from the returned `eyre::Report` via
/// `downcast_ref::<PlanGraphError>()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanGraphError {
    /// Two tasks share a `task_id`.
    DuplicateTask(String),
    /// `AddTask` for an id already in the plan.
    DuplicateAdd(String),
    /// An edit targets a task that is not in the plan.
    UnknownTask(String),
    /// A task lists itself as a dependency.
    SelfDependency(String),
    /// A dependency references a task that is not in the plan.
    DanglingDependency { task: String, dep: String },
    /// The dependency graph contains a cycle (the involved task_ids).
    Cycle(Vec<String>),
    /// `SplitTask` with an empty `into` list.
    EmptySplit(String),
    /// A `SplitTask` sub-task reuses the split id (or another existing id);
    /// sub-task ids must be brand new, else `replan` would treat an
    /// already-terminal child as a survivor of the new spec (false
    /// completion).
    SplitIdReuse(String),
    /// `RetargetDeps` on a terminal (frozen-spec) task.
    RetargetTerminalTask(String),
    /// A task names a failing test the executor could not admit it on (see
    /// [`PlanTask::failing_test`]).
    InvalidFailingTest { task: String, reason: String },
}

impl std::fmt::Display for PlanGraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanGraphError::DuplicateTask(id) => write!(f, "duplicate task id {id:?} in the plan"),
            PlanGraphError::DuplicateAdd(id) => write!(f, "AddTask: task {id:?} already exists"),
            PlanGraphError::UnknownTask(id) => write!(f, "edit targets unknown task {id:?}"),
            PlanGraphError::SelfDependency(id) => write!(f, "task {id:?} depends on itself"),
            PlanGraphError::DanglingDependency { task, dep } => {
                write!(f, "task {task:?} depends on nonexistent task {dep:?}")
            }
            PlanGraphError::Cycle(ids) => write!(f, "dependency cycle among {ids:?}"),
            PlanGraphError::EmptySplit(id) => {
                write!(f, "SplitTask: {id:?} must split into at least one sub-task")
            }
            PlanGraphError::SplitIdReuse(id) => write!(
                f,
                "SplitTask: sub-task id {id:?} must be new (it reuses an existing id)"
            ),
            PlanGraphError::RetargetTerminalTask(id) => {
                write!(
                    f,
                    "RetargetDeps: task {id:?} is terminal; its spec is frozen"
                )
            }
            PlanGraphError::InvalidFailingTest { task, reason } => {
                write!(
                    f,
                    "task {task:?} names a failing test it cannot be admitted on: {reason}"
                )
            }
        }
    }
}

impl std::error::Error for PlanGraphError {}

/// Apply `edit` to `tasks` in place, returning a decision-log note. Only
/// structural checks that need the edit's own shape live here (dup add,
/// unknown target, empty split, `SplitTask` id reuse); the whole-graph
/// invariants are then re-checked by [`validate_graph`].
fn apply_edit_to_tasks(
    tasks: &mut Vec<PlanTask>,
    edit: PlanEdit,
) -> std::result::Result<String, PlanGraphError> {
    match edit {
        PlanEdit::AddTask(spec) => {
            if tasks.iter().any(|t| t.task_id == spec.task_id) {
                return Err(PlanGraphError::DuplicateAdd(spec.task_id));
            }
            let id = spec.task_id.clone();
            tasks.push(spec.into());
            Ok(format!("add task {id}"))
        }
        PlanEdit::RemoveTask(id) => {
            let before = tasks.len();
            tasks.retain(|t| t.task_id != id);
            if tasks.len() == before {
                return Err(PlanGraphError::UnknownTask(id));
            }
            Ok(format!("remove task {id}"))
        }
        PlanEdit::Retitle {
            task_id,
            title,
            detail,
        } => {
            let t = tasks
                .iter_mut()
                .find(|t| t.task_id == task_id)
                .ok_or_else(|| PlanGraphError::UnknownTask(task_id.clone()))?;
            t.title = title;
            t.detail = detail;
            Ok(format!("retitle task {task_id}"))
        }
        PlanEdit::RetargetDeps { task_id, deps } => {
            let t = tasks
                .iter_mut()
                .find(|t| t.task_id == task_id)
                .ok_or_else(|| PlanGraphError::UnknownTask(task_id.clone()))?;
            t.deps = deps;
            Ok(format!("retarget deps of task {task_id}"))
        }
        // PR B: SetGrant is spec-only (like Retitle) and is early-returned by
        // `apply_edit` to `set_task_grant`, so it never reaches this structural
        // path. The arm exists for exhaustiveness and does the pure spec change.
        PlanEdit::SetGrant { task_id, grant } => {
            let t = tasks
                .iter_mut()
                .find(|t| t.task_id == task_id)
                .ok_or_else(|| PlanGraphError::UnknownTask(task_id.clone()))?;
            t.grant = grant;
            Ok(format!("set grant of task {task_id}"))
        }
        PlanEdit::SplitTask { task_id, into } => {
            if into.is_empty() {
                return Err(PlanGraphError::EmptySplit(task_id));
            }
            let pos = tasks
                .iter()
                .position(|t| t.task_id == task_id)
                .ok_or_else(|| PlanGraphError::UnknownTask(task_id.clone()))?;
            // P1-a: sub-task ids MUST be brand new. Reusing the split id (or
            // any other existing id) would make `replan` treat an
            // already-terminal child as a survivor of the new spec.
            let existing: std::collections::HashSet<String> =
                tasks.iter().map(|t| t.task_id.clone()).collect();
            for sub in &into {
                if existing.contains(&sub.task_id) {
                    return Err(PlanGraphError::SplitIdReuse(sub.task_id.clone()));
                }
            }
            tasks.remove(pos);
            for (i, spec) in into.into_iter().enumerate() {
                tasks.insert(pos + i, spec.into());
            }
            Ok(format!("split task {task_id}"))
        }
    }
}

/// Validate the whole task graph (P1-a): unique ids, no self-dependency, no
/// dangling dependency (a dep that references a task not in the plan), and no
/// cycle. Rejecting these is what stops an edit from leaving a durable wedge
/// (a child `Planned` forever because a dep can never `Succeed`).
fn validate_graph(tasks: &[PlanTask]) -> std::result::Result<(), PlanGraphError> {
    let mut ids = std::collections::HashSet::new();
    for t in tasks {
        if !ids.insert(t.task_id.as_str()) {
            return Err(PlanGraphError::DuplicateTask(t.task_id.clone()));
        }
    }
    for t in tasks {
        for d in &t.deps {
            if d == &t.task_id {
                return Err(PlanGraphError::SelfDependency(t.task_id.clone()));
            }
            if !ids.contains(d.as_str()) {
                return Err(PlanGraphError::DanglingDependency {
                    task: t.task_id.clone(),
                    dep: d.clone(),
                });
            }
        }
    }
    if let Some(cycle) = find_cycle(tasks) {
        return Err(PlanGraphError::Cycle(cycle));
    }
    for t in tasks {
        validate_failing_test(t)?;
    }
    Ok(())
}

/// Check a task's named failing test against what the executor can actually
/// honor, so an inadmissible task is refused before anything is written
/// instead of failing at its first attempt:
///
/// - the named criterion exists and is a `CommandExit { code: 0 }` with a
///   non-empty command (the only exit expectation the executor verifies);
/// - the grant is the coherent full-trust grant (`FsGrant::Host` +
///   `NetworkGrant::Full`) without which the pool allocates no git worktree —
///   and without a worktree there is no base revision for the test to fail on.
///
/// A task that names no failing test has nothing to check here.
fn validate_failing_test(task: &PlanTask) -> std::result::Result<(), PlanGraphError> {
    let Some(goal) = &task.failing_test else {
        return Ok(());
    };
    let invalid = |reason: String| PlanGraphError::InvalidFailingTest {
        task: task.task_id.clone(),
        reason,
    };
    let Some(criterion) = task.acceptance.iter().find(|c| c.id == goal.criterion) else {
        return Err(invalid(format!(
            "it names test criterion {:?}, which the task does not have",
            goal.criterion
        )));
    };
    match &criterion.verifier {
        Verifier::CommandExit { cmd, code: 0 } if !cmd.trim().is_empty() => {}
        Verifier::CommandExit { code: 0, .. } => {
            return Err(invalid(format!(
                "test criterion {:?} has an empty command",
                goal.criterion
            )));
        }
        Verifier::CommandExit { code, .. } => {
            return Err(invalid(format!(
                "test criterion {:?} expects exit code {code}; only 0 can be verified",
                goal.criterion
            )));
        }
        other => {
            return Err(invalid(format!(
                "test criterion {:?} must be a CommandExit, not {other:?}",
                goal.criterion
            )));
        }
    }
    if !(task.grant.fs.is_host() && task.grant.network.allows_raw_egress()) {
        return Err(invalid(
            "it needs an isolated git worktree, which requires the full-trust grant \
             (fs: host, network: full)"
                .to_string(),
        ));
    }
    Ok(())
}

/// Cycle detection via Kahn's algorithm (iterative topological sort). Deps
/// are assumed already dangling-checked. Returns the ids left unresolved
/// (i.e. participating in / downstream of a cycle), sorted, or `None`.
fn find_cycle(tasks: &[PlanTask]) -> Option<Vec<String>> {
    let ids: std::collections::HashSet<&str> = tasks.iter().map(|t| t.task_id.as_str()).collect();
    let mut indeg: std::collections::HashMap<&str, usize> =
        tasks.iter().map(|t| (t.task_id.as_str(), 0usize)).collect();
    let mut enables: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    for t in tasks {
        for d in &t.deps {
            if ids.contains(d.as_str()) {
                if let Some(v) = indeg.get_mut(t.task_id.as_str()) {
                    *v += 1;
                }
                enables
                    .entry(d.as_str())
                    .or_default()
                    .push(t.task_id.as_str());
            }
        }
    }
    let mut queue: std::collections::VecDeque<&str> = indeg
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut processed = 0usize;
    while let Some(n) = queue.pop_front() {
        processed += 1;
        if let Some(ts) = enables.get(n) {
            for &t in ts {
                if let Some(v) = indeg.get_mut(t) {
                    *v -= 1;
                    if *v == 0 {
                        queue.push_back(t);
                    }
                }
            }
        }
    }
    if processed == tasks.len() {
        None
    } else {
        let mut cyc: Vec<String> = indeg
            .iter()
            .filter(|(_, count)| **count > 0)
            .map(|(id, _)| id.to_string())
            .collect();
        cyc.sort();
        Some(cyc)
    }
}

// ---------------------------------------------------------------------------
// Verdict helpers
// ---------------------------------------------------------------------------

/// Evidence is projected out of an `Accepted` verdict — its one home is the
/// child's outcome, so the view derives it rather than storing a copy.
fn verdict_evidence(verdict: Option<&AcceptanceVerdict>) -> Vec<EvidenceRef> {
    match verdict {
        Some(AcceptanceVerdict::Accepted { evidence }) => evidence.clone(),
        _ => Vec::new(),
    }
}

/// Synthesize the store's `result_snapshot` from a verdict (PR-2 stand-in;
/// PR 3's executor supplies the real `TaskResult` snapshot).
fn snapshot_from_verdict(verdict: &AcceptanceVerdict, tokens: u64) -> ChildResultSnapshot {
    match verdict {
        AcceptanceVerdict::Accepted { .. } => ChildResultSnapshot {
            output: "accepted".into(),
            success: true,
            tokens_used: tokens,
            files: Vec::new(),
            error: None,
        },
        AcceptanceVerdict::Rejected { reason } | AcceptanceVerdict::Terminated { reason } => {
            ChildResultSnapshot {
                output: String::new(),
                success: false,
                tokens_used: tokens,
                files: Vec::new(),
                error: Some(reason.clone()),
            }
        }
    }
}

fn describe_verdict(task_id: &str, verdict: &AcceptanceVerdict) -> String {
    match verdict {
        AcceptanceVerdict::Accepted { evidence } => {
            format!("{task_id}: accepted ({} evidence)", evidence.len())
        }
        AcceptanceVerdict::Rejected { reason } => format!("{task_id}: rejected — {reason}"),
        AcceptanceVerdict::Terminated { reason } => format!("{task_id}: terminated — {reason}"),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
