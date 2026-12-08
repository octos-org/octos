//! `FleetKernelStore` — the durable transactional core of the fleet
//! kernel.
//!
//! One redb database (`fleet-kernel.redb`) holds every fleet's records.
//! **Every** state transition is a single `begin_write` transaction that
//! reads the current row(s), checks a CAS predicate (status / generation
//! / lease / revision), and writes the next state together with the
//! budget settlement and the outbox append — atomically, with no
//! cross-store window (spec §1, §6).
//!
//! ## Cancellation-safety (`io_gate`)
//!
//! redb is synchronous, so all work runs inside `spawn_blocking`. A
//! caller future cancelled mid-`await` (e.g. a dropped keeper turn)
//! cannot abort the already-scheduled blocking closure — so its write
//! could land *after* the next caller's read. To order that, **every**
//! op — reads *and* writes (spec §1 v1.1: reads must gate too) — takes
//! `io_gate.lock_owned().await` and **moves the owned guard into the
//! blocking closure**. The gate is acquired exactly once per public call
//! and released when that call's single `spawn_blocking` returns; no op
//! calls another gated op while holding it, so the design is
//! deadlock-free.
//!
//! ## Key safety
//!
//! Composite keys are `\0`-delimited. Every persisted key component
//! (`fleet_id` / `child_id` / `attempt_id` / `task_id` / dep) is checked
//! by [`key_component_is_safe`] at the entry point — non-empty and free
//! of control/NUL characters — so two different `(fleet, child)` pairs
//! can never encode to the same key (P1-4). Lookups additionally verify
//! the decoded record's own ids against the requested ones (defense in
//! depth).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::{Result, WrapErr, bail};
use octos_core::SessionKey;
use uuid::Uuid;

use crate::grant::WorkerGrant;
use crate::records::*;

mod sqlite_kv;
mod worktree;

use sqlite_kv::{KvTableDef, SqliteKvDatabase, SqliteTable, SqliteWriteTxn};
pub use worktree::{BeginVerification, BindWorktreeOutcome};

const FLEETS: KvTableDef = KvTableDef("fleets");
const FLEET_CHILDREN: KvTableDef = KvTableDef("fleet_children");
const ATTEMPTS: KvTableDef = KvTableDef("attempts");
const PLANS: KvTableDef = KvTableDef("plans");
const OUTBOX: KvTableDef = KvTableDef("outbox");

const DB_FILENAME: &str = "fleet-kernel.db";

// ---------------------------------------------------------------------------
// Outcome / report types
// ---------------------------------------------------------------------------

/// Result of a launch CAS. The rejections are *values*, not
/// errors: they are ordinary control flow the keeper reasons over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOutcome {
    Launched {
        attempt_id: String,
    },
    RejectedNotReady,
    RejectedDoubleLaunch,
    RejectedBudgetExceeded,
    /// #1973 fix-round — the parent fleet is terminal
    /// (`Complete`/`Failed`/`Cancelled`): `goal_clear` cancels the fleet, and
    /// a keeper/pool racing that cancel must not launch new work onto it.
    RejectedFleetTerminal,
}

/// Result of a complete CAS. `Superseded` means the four-part predicate
/// failed (a stale/late attempt); its result is dropped and no state
/// changes — deliberately not an error (spec §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompleteOutcome {
    Completed,
    Superseded,
}

/// Result of [`FleetKernelStore::deny_escalation`]. Carries the settle outcome
/// AND — computed IN THE SAME write-txn, over the durable post-deny child states
/// — whether the fleet can no longer auto-complete. PR B (codex round-4, defect
/// 2): the keeper drives the goal terminal from `fleet_un_completable` DIRECTLY,
/// so the resolution can never be skipped by a separate fallible read after the
/// durable deny.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DenyEscalationOutcome {
    /// `Completed` when the `Blocked → Failed` transition committed; `Superseded`
    /// when the child was not `Blocked` (an inert no-op deny).
    pub settled: CompleteOutcome,
    /// Whether the fleet is now un-completable — no task can drive it to
    /// all-`Succeeded` because a `Failed` task strands it (mirrors the goal
    /// snapshot's `!complete && any-failed` rule, computed on the durable state).
    /// `false` on a `Superseded` no-op (nothing changed).
    pub fleet_un_completable: bool,
}

/// Result of a `mark_running` CAS. `Superseded` means the identity/predicate
/// fence failed — a genuine lost race (the attempt is stale/superseded or not
/// the child's current attempt), so nothing changes; deliberately **not** an
/// error, exactly like [`CompleteOutcome::Superseded`]. `Err` is reserved for a
/// real infra failure (redb read/commit/join or a corrupt-row parse), which
/// leaves it ambiguous whether the still-`Launching` attempt is ours — the
/// caller must NOT treat that as "not ours".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkRunningOutcome {
    Running,
    Superseded,
}

/// Result of a revision-fenced plan operation (`replan` / `retitle_task`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanMutateOutcome {
    Mutated {
        revision: u64,
    },
    RevisionMismatch {
        actual: u64,
    },
    /// #1973 fix-round — the parent FLEET is terminal
    /// (`Complete`/`Failed`/`Cancelled`, e.g. `goal_clear` cancelled it):
    /// plan/grant mutations are refused with zero mutation, same in-txn fence
    /// as the child CAS ops.
    RejectedFleetTerminal,
    /// A `RetargetDeps`-style edit tried to change the dependency set of a
    /// task that is terminal (`Succeeded`/`Failed`) — detected **inside**
    /// the `replan` write-txn, so a task that completes between a caller's
    /// out-of-txn pre-check and the CAS cannot slip a dep-change past the
    /// freeze (round-2 P1). No mutation.
    RejectedTerminalDepChange {
        task_id: String,
    },
    /// PR B — a `SetGrant` (grant-widen + resume) targeted a child that is NOT
    /// `Blocked` — detected **inside** the `set_task_grant` write-txn, so a
    /// child that a concurrent `deny_escalation` moved `Blocked → Failed` (or
    /// that a prior grant already resumed) between the caller's out-of-txn read
    /// and the CAS cannot have the denied/stale grant applied. No mutation: the
    /// grant is REFUSED (grant and deny are mutually exclusive).
    RejectedNotBlocked {
        task_id: String,
    },
}

/// Result of an outbox `ack`. `StaleClaim` means the presented
/// `(consumer, claim_token)` did not match the row's current claim — the
/// event was reclaimed by another consumer, so this ack is ignored
/// (P1-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckOutcome {
    Acked,
    StaleClaim,
}

/// What a boot reconciliation reclaimed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub interrupted: Vec<InterruptedAttempt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedAttempt {
    pub fleet_id: String,
    pub child_id: String,
    pub attempt_id: String,
}

/// A point-in-time, internally-consistent read of one fleet: its
/// [`FleetRecord`], its [`DurablePlan`] (if any), and all its children —
/// captured under a **single** read transaction (one `io_gate`
/// acquisition), so a concurrent `replan` interleaving between the
/// component reads can never produce an old-plan + new-children mix (P1-c).
/// `children` is sorted by `child_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetSnapshot {
    pub fleet: FleetRecord,
    pub plan: Option<DurablePlan>,
    pub children: Vec<FleetChildRecord>,
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// Redb-backed fleet kernel store. Cheaply cloneable (`Arc` internals);
/// the `io_gate` serialises all DB access for cancellation-safety.
///
/// `Debug` is derived so the store can be embedded in `Debug`-deriving
/// runtime-state structs (e.g. the server's `AutonomyRuntimeState`); redb's
/// `Database` prints an opaque summary, exposing no row contents.
#[derive(Clone, Debug)]
pub struct FleetKernelStore {
    db: Arc<SqliteKvDatabase>,
    path: Arc<PathBuf>,
    io_gate: Arc<tokio::sync::Mutex<()>>,
}

fn read_row<T: serde::de::DeserializeOwned>(
    table: &SqliteTable<'_>,
    key: &str,
) -> Result<Option<T>> {
    match table.get(key)? {
        Some(row) => decode_row(row.value()),
        None => Ok(None),
    }
}

fn write_row<T: serde::Serialize>(table: &mut SqliteTable<'_>, key: &str, value: &T) -> Result<()> {
    table.insert(key, serde_json::to_string(value)?.as_str())
}

fn read_fleet_checked(fleets: &SqliteTable<'_>, fleet_id: &str) -> Result<Option<FleetRecord>> {
    // Own-id check (P1-4): the decoded fleet must be the one we addressed
    // before we mutate its budget. A newer-schema row decodes to `None`:
    // leave it for the newer binary.
    Ok(read_row::<FleetRecord>(fleets, fleet_id)?.filter(|f| f.fleet_id == fleet_id))
}

// #1973 fix-round — terminal-fleet fence. Missing/newer-schema/mismatched
// fleet rows count as not-live; a real decode error still propagates.
fn is_fleet_live(fleets: &SqliteTable<'_>, fleet_id: &str) -> Result<bool> {
    Ok(read_fleet_checked(fleets, fleet_id)?.is_some_and(|f| fleet_is_live(&f)))
}

fn read_child_checked(
    children: &SqliteTable<'_>,
    fleet_id: &str,
    child_id: &str,
) -> Result<Option<FleetChildRecord>> {
    // Defense in depth: the decoded row must own the ids we
    // addressed it by (P1-4).
    Ok(
        read_row::<FleetChildRecord>(children, &child_key(fleet_id, child_id))?
            .filter(|c| c.fleet_id == fleet_id && c.child_id == child_id),
    )
}

fn read_plan_for_mutation(
    plans: &SqliteTable<'_>,
    fleet_id: &str,
    expected_revision: u64,
    op: &str,
) -> Result<std::result::Result<DurablePlan, PlanMutateOutcome>> {
    let Some(pj) = plans.get(fleet_id)?.map(|g| g.value().to_string()) else {
        bail!("{op}: no plan for fleet {fleet_id}");
    };
    let Some(plan) = decode_row::<DurablePlan>(&pj)? else {
        bail!("{op}: plan for {fleet_id} is a newer schema");
    };
    if plan.fleet_id != fleet_id {
        bail!("{op}: plan identity mismatch for {fleet_id}");
    }
    if plan.revision != expected_revision {
        return Ok(Err(PlanMutateOutcome::RevisionMismatch {
            actual: plan.revision,
        }));
    }
    Ok(Ok(plan))
}

fn ensure_plan_keys_safe(fleet_id: &str, plan: &DurablePlan) -> Result<()> {
    ensure_key_safe(&[fleet_id])?;
    for t in &plan.tasks {
        ensure_key_safe(&[t.task_id.as_str()])?;
        for d in &t.deps {
            ensure_key_safe(&[d.as_str()])?;
        }
    }
    Ok(())
}

fn child_status_for_deps(deps: &[String], succeeded: &HashSet<String>) -> ChildStatus {
    if deps.iter().all(|d| succeeded.contains(d)) {
        ChildStatus::Ready
    } else {
        ChildStatus::Planned
    }
}

fn interrupt_attempt_and_release_budget(
    attempts: &mut SqliteTable<'_>,
    fleet: &mut FleetRecord,
    child_id: &str,
    attempt_id: &str,
    now_ms: u64,
    context: &str,
    lease_guard: Option<(u64, u64)>,
) -> Result<bool> {
    let akey = attempt_key(child_id, attempt_id);
    // Defense in depth / own-id check (P1-4): only interrupt an attempt
    // whose stored ids match the key it was addressed by.
    let Some(mut attempt) = read_row::<Attempt>(attempts, akey.as_str())?.filter(|a| {
        a.fleet_id == fleet.fleet_id
            && a.child_id == child_id
            && a.attempt_id == attempt_id
            && matches!(a.status, AttemptStatus::Leased | AttemptStatus::Running)
    }) else {
        return Ok(false);
    };
    if let Some((owner_epoch, now)) = lease_guard {
        if attempt.lease.owner_epoch == owner_epoch && attempt.lease.expires_at_ms >= now {
            return Ok(false);
        }
    }
    let reserved = attempt.reserved_tokens;
    attempt.status = AttemptStatus::Interrupted;
    attempt.ended_at_ms = Some(now_ms);
    write_row(attempts, akey.as_str(), &attempt)?;
    // Release the stranded reservation (P1-1). An
    // underflow is an accounting invariant break.
    fleet.budget.tokens_reserved = fleet
        .budget
        .tokens_reserved
        .checked_sub(reserved)
        .ok_or_else(|| {
            eyre::eyre!(
                "{context} reservation underflow for {child_id}: reserved {reserved} > {}",
                fleet.budget.tokens_reserved
            )
        })?;
    Ok(true)
}

fn collect_fleet_children(
    children: &SqliteTable<'_>,
    fleet_id: &str,
) -> Result<Vec<FleetChildRecord>> {
    // Collect this fleet's children (owned, identity-checked) so
    // the iterator's borrow is released before we mutate.
    let mut out = Vec::new();
    for item in children.iter()? {
        let (k, v) = item?;
        if let Some(rec) = decode_row::<FleetChildRecord>(v.value())? {
            if rec.fleet_id == fleet_id && child_key(&rec.fleet_id, &rec.child_id) == k.value() {
                out.push(rec);
            }
        }
    }
    Ok(out)
}

fn new_child_record(
    fleet_id: &str,
    task: &PlanTask,
    status: ChildStatus,
    generation: u64,
    now_ms: u64,
) -> FleetChildRecord {
    FleetChildRecord {
        schema_version: SCHEMA_VERSION,
        fleet_id: fleet_id.to_string(),
        child_id: task.task_id.clone(),
        status,
        current_attempt_id: None,
        attempts_used: 0,
        outcome: None,
        tokens_committed: 0,
        deps: task.deps.clone(),
        pending_escalation: None,
        worktree: None,
        verifications: Vec::new(),
        generation,
        updated_at_ms: now_ms,
    }
}

/// Load the rows for a live worker under the caller's write transaction.
fn current_attempt(
    children: &SqliteTable<'_>,
    attempts: &SqliteTable<'_>,
    fleets: &SqliteTable<'_>,
    fleet_id: &str,
    child_id: &str,
    attempt_id: &str,
    owner_epoch: u64,
) -> Result<Option<(FleetChildRecord, Attempt, FleetRecord)>> {
    let Some(child) = read_child_checked(children, fleet_id, child_id)? else {
        return Ok(None);
    };
    let Some(attempt) = read_row::<Attempt>(attempts, &attempt_key(child_id, attempt_id))? else {
        return Ok(None);
    };
    let Some(fleet) = read_fleet_checked(fleets, fleet_id)? else {
        return Ok(None);
    };
    if attempt.fleet_id != fleet_id
        || attempt.child_id != child_id
        || attempt.attempt_id != attempt_id
        || !fleet_is_live(&fleet)
        || child.current_attempt_id.as_deref() != Some(attempt_id)
        || attempt.status != AttemptStatus::Running
        || attempt.generation != fleet.generation
        || attempt.lease.owner_epoch != owner_epoch
    {
        return Ok(None);
    }
    Ok(Some((child, attempt, fleet)))
}

impl FleetKernelStore {
    /// Run `op` on the blocking pool with the database, holding `io_gate`
    /// for its whole duration (the guard moves into the blocking task, so a
    /// cancelled caller cannot release it early — see the module docs).
    async fn with_db<T: Send + 'static>(
        &self,
        name: &'static str,
        op: impl FnOnce(&SqliteKvDatabase) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.db.clone();
        let held = self.io_gate.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _held = held;
            op(&db)
        })
        .await
        .wrap_err_with(|| format!("join {name}"))?
    }

    async fn with_write_txn<T: Send + 'static>(
        &self,
        name: &'static str,
        op: impl FnOnce(&SqliteWriteTxn<'_>) -> Result<(T, bool)> + Send + 'static,
    ) -> Result<T> {
        self.with_db(name, move |db| {
            let wtx = db.begin_write()?;
            let (out, commit) = op(&wtx)?;
            // Only a real state change commits; a no-op/`Superseded` outcome
            // returns `commit = false` and drops `wtx` unwritten.
            if commit {
                wtx.commit()?;
            }
            Ok(out)
        })
        .await
    }

    /// Open (or create) the store under `dir`, creating every table.
    pub async fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        tokio::fs::create_dir_all(&dir)
            .await
            .wrap_err("create fleet kernel dir")?;
        let db_path = dir.join(DB_FILENAME);
        let path_for_spawn = db_path.clone();
        let db = tokio::task::spawn_blocking(move || -> Result<SqliteKvDatabase> {
            SqliteKvDatabase::open(&path_for_spawn)
        })
        .await
        .wrap_err("join fleet-kernel open")??;

        Ok(Self {
            db: Arc::new(db),
            path: Arc::new(db_path),
            io_gate: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Path to the underlying redb file.
    pub fn path(&self) -> &Path {
        self.path.as_ref()
    }

    // ---- creation helpers -------------------------------------------------

    /// Like [`Self::create_fleet_with_plan`], while also persisting whether the
    /// controller root is a genuine runtime cwd hint. New callers should pass
    /// `Some(true|false)`; `None` is reserved for legacy/unknown provenance.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_fleet_with_plan_and_workspace_provenance(
        &self,
        controller_session_key: SessionKey,
        controller_workspace_root: Option<String>,
        controller_workspace_has_runtime_hint: Option<bool>,
        profile_id: &str,
        token_budget: u64,
        hard: bool,
        plan: DurablePlan,
        now_ms: u64,
    ) -> Result<()> {
        let fleet_id = plan.fleet_id.clone();
        ensure_plan_keys_safe(&fleet_id, &plan)?;
        let profile_id = profile_id.to_string();
        self.with_write_txn("create_fleet_with_plan", move |wtx| {
            let mut plan = plan;
            plan.schema_version = SCHEMA_VERSION;
            let mut fleets = wtx.open_table(FLEETS)?;
            let mut plans = wtx.open_table(PLANS)?;
            let mut children = wtx.open_table(FLEET_CHILDREN)?;

            if fleets.get(fleet_id.as_str())?.is_some() {
                bail!("fleet {fleet_id} already exists");
            }
            if plans.get(fleet_id.as_str())?.is_some() {
                bail!("plan for fleet {fleet_id} already exists");
            }

            let fleet = FleetRecord {
                schema_version: SCHEMA_VERSION,
                fleet_id: fleet_id.clone(),
                controller_session_key,
                controller_workspace_root,
                controller_workspace_has_runtime_hint,
                profile_id,
                budget: FleetBudget {
                    token_budget,
                    tokens_reserved: 0,
                    tokens_committed: 0,
                    hard,
                },
                status: FleetStatus::Active,
                generation: 0,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            };
            write_row(&mut fleets, fleet_id.as_str(), &fleet)?;

            for t in &plan.tasks {
                let ckey = child_key(&fleet_id, &t.task_id);
                if children.get(ckey.as_str())?.is_some() {
                    bail!("duplicate child {} in fleet {fleet_id}", t.task_id);
                }
                let status = if t.deps.is_empty() {
                    ChildStatus::Ready
                } else {
                    ChildStatus::Planned
                };
                let record = new_child_record(&fleet_id, t, status, 0, now_ms);
                write_row(&mut children, ckey.as_str(), &record)?;
            }

            write_row(&mut plans, fleet_id.as_str(), &plan)?;
            Ok(((), true))
        })
        .await
    }

    /// Atomically resolve readiness and collect the launchable set, in
    /// **one** write-txn (round-2 P1). Inside a single `begin_write`: read
    /// every child of the fleet, promote each `Planned` child whose deps are
    /// **all** `Succeeded` to `Ready`, then collect every `Ready` child with
    /// no live attempt; commit; return the collected ids (sorted).
    ///
    /// Doing the promote-decision and the collect in the same transaction is
    /// what makes readiness self-healing without a TOCTOU: a `snapshot →
    /// mark_ready → re-snapshot` sequence could tear (a completion landing
    /// between the two reads leaves a successor neither promoted nor
    /// collected). Here they cannot. Only all-`Succeeded` deps promote; a
    /// `Failed`/`Cancelled` dep keeps a child `Planned`.
    pub async fn resolve_and_collect_ready(
        &self,
        fleet_id: &str,
        now_ms: u64,
    ) -> Result<Vec<String>> {
        ensure_key_safe(&[fleet_id])?;
        let fleet_id = fleet_id.to_string();
        self.with_write_txn("resolve_and_collect_ready", move |wtx| {
            let fleets = wtx.open_table(FLEETS)?;
            let mut children = wtx.open_table(FLEET_CHILDREN)?;

            // #1973 fix-round — terminal-fleet fence: a cancelled fleet has
            // no launchable set — no promotions, empty result. Missing/
            // newer-schema/mismatched fleet rows count as not-live; a real
            // decode error still propagates.
            if !is_fleet_live(&fleets, &fleet_id)? {
                return Ok((Vec::new(), false));
            }

            let recs = collect_fleet_children(&children, &fleet_id)?;
            // Succeeded set from this single consistent read (promotion
            // to `Ready` never adds to it, so one pass suffices).
            let succeeded: HashSet<String> = recs
                .iter()
                .filter(|c| c.status == ChildStatus::Succeeded)
                .map(|c| c.child_id.clone())
                .collect();

            let mut ready = Vec::new();
            for mut c in recs {
                if c.status == ChildStatus::Planned
                    && c.current_attempt_id.is_none()
                    && c.deps.iter().all(|d| succeeded.contains(d))
                {
                    c.status = ChildStatus::Ready;
                    c.updated_at_ms = now_ms;
                    write_row(
                        &mut children,
                        child_key(&fleet_id, &c.child_id).as_str(),
                        &c,
                    )?;
                }
                if c.status == ChildStatus::Ready && c.current_attempt_id.is_none() {
                    ready.push(c.child_id);
                }
            }
            ready.sort();
            Ok((ready, true))
        })
        .await
    }

    /// Every **live** fleet (`Active`/`Draining`) that currently has at least
    /// one launchable child. This is the boot-resume driver: a fleet
    /// interrupted by a restart has its in-flight children reset to `Ready` by
    /// [`Self::reconcile`], but reconcile emits NO outbox event, so the outbox
    /// consumer never wakes the keeper and nothing re-dispatches. This query
    /// finds exactly the fleets whose keeper must be re-woken at boot.
    ///
    /// Two-phase to respect the non-reentrant `io_gate`: phase 1 takes the gate
    /// ONCE to snapshot the live fleet records from the `FLEETS` table
    /// (mirroring [`Self::list_children`]'s iterator) and then RELEASES it;
    /// phase 2 calls [`Self::resolve_and_collect_ready`] per candidate — each
    /// re-acquires the gate for its own one-write-txn, so it MUST run outside
    /// phase 1's guard. Reusing `resolve_and_collect_ready` rather than a naive
    /// `status == Ready` scan is deliberate: it heals a missed `Planned → Ready`
    /// promotion in-txn (a dep that `Succeeded` pre-crash whose dependent never
    /// promoted), so a fleet stranded in exactly that state is still detected.
    /// A candidate whose ready set comes back empty (all children terminal or
    /// in-flight) is dropped; terminal fleets (`Complete`/`Failed`/`Cancelled`)
    /// are excluded up front by the status filter.
    pub async fn fleets_with_ready_children(&self, now_ms: u64) -> Result<Vec<FleetRecord>> {
        // Phase 1 (one io_gate acquisition): snapshot the live fleet records.
        let candidates: Vec<FleetRecord> = {
            self.with_db(
                "fleets_with_ready_children",
                move |db| -> Result<Vec<FleetRecord>> {
                    let rtx = db.begin_read()?;
                    let table = rtx.open_table(FLEETS)?;
                    let mut out = Vec::new();
                    for item in table.iter()? {
                        let (k, v) = item?;
                        if let Some(rec) = decode_row::<FleetRecord>(v.value())? {
                            // Identity check (defense in depth, mirrors get_fleet):
                            // the row must own the key it lives under. Filter to the
                            // two live states — terminal fleets never re-dispatch.
                            if rec.fleet_id == k.value() && fleet_is_live(&rec) {
                                out.push(rec);
                            }
                        }
                    }
                    Ok(out)
                },
            )
            .await?
        };

        // Phase 2 (gate released): resolve+collect each candidate's ready set.
        // Each call re-acquires the io_gate for its own write-txn, so it runs
        // OUTSIDE phase 1's guard (the Mutex is non-reentrant). Non-empty ⇒ the
        // fleet has launchable work and its keeper needs a wake.
        let mut out = Vec::new();
        for rec in candidates {
            let ready = self
                .resolve_and_collect_ready(&rec.fleet_id, now_ms)
                .await?;
            if !ready.is_empty() {
                out.push(rec);
            }
        }
        Ok(out)
    }

    /// Terminalize a fleet as `Cancelled` (#1973 fix B — the `goal_clear`
    /// half of goal↔fleet lifecycle symmetry). `goal_clear` used to remove
    /// the goal WITHOUT terminalizing its bound fleet, so the orphan stayed
    /// `Active` in this store forever: every boot-resume pass re-scanned it
    /// (and only the orchestrator-side orphan guard kept it from being woken).
    ///
    /// One write-txn: a **live** (`Active`/`Draining`) fleet becomes
    /// `Cancelled` with `updated_at_ms = now_ms` and the call returns `true`.
    /// A missing fleet, a newer-schema row, or an already-terminal fleet
    /// (`Complete`/`Failed`/`Cancelled`) is a `false` no-op — cancellation
    /// never resurrects or rewrites terminal history. Children and attempts
    /// are deliberately left as-is HERE: the terminal status is itself the
    /// fence (`launch_child`/`mark_running`/`complete_child`/
    /// `record_escalation` all refuse under a terminal fleet, and
    /// [`Self::fleets_with_ready_children`] filters on live status), and
    /// [`Self::reconcile`] settles any still-live attempt + its reservation
    /// on the next boot. No outbox event is appended — the goal that owned
    /// the keeper is gone, so there is nobody to wake (and the outbox
    /// consumer drops `ChildDone` wakes for `Cancelled` fleets anyway).
    pub async fn cancel_fleet(&self, fleet_id: &str, now_ms: u64) -> Result<bool> {
        ensure_key_safe(&[fleet_id])?;
        let fleet_id = fleet_id.to_string();
        self.with_write_txn("cancel_fleet", move |wtx| {
            let mut fleets = wtx.open_table(FLEETS)?;
            // Missing or newer-schema row (decodes to `None`): leave it for
            // the newer binary.
            let Some(mut fleet) = read_row::<FleetRecord>(&fleets, fleet_id.as_str())? else {
                return Ok((false, false));
            };
            // Identity check (defense in depth, mirrors get_fleet).
            if fleet.fleet_id != fleet_id {
                bail!("cancel_fleet: fleet identity mismatch");
            }
            if !fleet_is_live(&fleet) {
                return Ok((false, false));
            }
            fleet.status = FleetStatus::Cancelled;
            fleet.updated_at_ms = now_ms;
            write_row(&mut fleets, fleet_id.as_str(), &fleet)?;
            Ok((true, true))
        })
        .await
    }

    // ---- CAS state transitions -------------------------------------------

    /// Launch a `Ready` child: one write-txn that checks the predicate
    /// (`Ready` && no live attempt && budget admits) then writes the
    /// child `Launching`, a fresh `Leased` [`Attempt`] (generation
    /// stamped from the fleet), the budget reservation, and a
    /// `ChildLaunching` outbox event — atomically. On any rejection the
    /// child is left untouched (a budget reject does **not** leave it
    /// `Launching`).
    pub async fn launch_child(
        &self,
        fleet_id: &str,
        child_id: &str,
        projected_tokens: u64,
        now_ms: u64,
        owner_epoch: u64,
        lease_ttl_ms: u64,
    ) -> Result<LaunchOutcome> {
        ensure_key_safe(&[fleet_id, child_id])?;
        let fleet_id = fleet_id.to_string();
        let child_id = child_id.to_string();
        let attempt_id = Uuid::new_v4().to_string();
        self.with_write_txn("launch_child", move |wtx| {
            let mut fleets = wtx.open_table(FLEETS)?;
            let mut children = wtx.open_table(FLEET_CHILDREN)?;
            let mut attempts = wtx.open_table(ATTEMPTS)?;
            let mut outbox = wtx.open_table(OUTBOX)?;

            let ckey = child_key(&fleet_id, &child_id);
            let Some(mut child) = read_child_checked(&children, &fleet_id, &child_id)? else {
                return Ok((LaunchOutcome::RejectedNotReady, false));
            };

            // A child already in flight (Launching/Running with a live
            // attempt) is a double-launch; anything not Ready is
            // not-ready.
            if child.status != ChildStatus::Ready {
                let outcome =
                    if matches!(child.status, ChildStatus::Launching | ChildStatus::Running)
                        && child.current_attempt_id.is_some()
                    {
                        LaunchOutcome::RejectedDoubleLaunch
                    } else {
                        LaunchOutcome::RejectedNotReady
                    };
                return Ok((outcome, false));
            }
            if child.current_attempt_id.is_some() {
                return Ok((LaunchOutcome::RejectedDoubleLaunch, false));
            }

            let Some(mut fleet) = read_fleet_checked(&fleets, &fleet_id)? else {
                return Ok((LaunchOutcome::RejectedNotReady, false));
            };
            // #1973 fix-round — terminal-fleet fence, checked in the SAME
            // txn as every other predicate: a fleet `goal_clear` cancelled
            // must not accept new launches from a racing keeper/pool.
            if !fleet_is_live(&fleet) {
                return Ok((LaunchOutcome::RejectedFleetTerminal, false));
            }
            // Budget predicate — checked *before* any write, so a
            // reject cannot leave a `Launching` child with no worker.
            if !fleet.budget.admits(projected_tokens) {
                return Ok((LaunchOutcome::RejectedBudgetExceeded, false));
            }

            // ---- all predicates pass: mutate every table in this txn ----
            // All checked (P2-5): `admits` guaranteed the reserve fits,
            // but compute defensively; the lease expiry and attempt
            // counter must not silently saturate either. Computed before
            // any write so an overflow aborts cleanly.
            let new_reserved = fleet
                .budget
                .tokens_reserved
                .checked_add(projected_tokens)
                .ok_or_else(|| eyre::eyre!("reservation overflow launching {child_id}"))?;
            let lease_expires = now_ms
                .checked_add(lease_ttl_ms)
                .ok_or_else(|| eyre::eyre!("lease-expiry overflow launching {child_id}"))?;
            let attempts_used = child
                .attempts_used
                .checked_add(1)
                .ok_or_else(|| eyre::eyre!("attempts_used overflow for {child_id}"))?;

            child.status = ChildStatus::Launching;
            child.current_attempt_id = Some(attempt_id.clone());
            child.attempts_used = attempts_used;
            child.updated_at_ms = now_ms;
            write_row(&mut children, ckey.as_str(), &child)?;

            let attempt = Attempt {
                schema_version: SCHEMA_VERSION,
                fleet_id: fleet_id.clone(),
                child_id: child_id.clone(),
                attempt_id: attempt_id.clone(),
                generation: fleet.generation,
                status: AttemptStatus::Leased,
                lease: Lease {
                    owner_epoch,
                    expires_at_ms: lease_expires,
                },
                reserved_tokens: projected_tokens,
                result_snapshot: None,
                started_at_ms: now_ms,
                ended_at_ms: None,
            };
            write_row(
                &mut attempts,
                attempt_key(&child_id, &attempt_id).as_str(),
                &attempt,
            )?;

            fleet.budget.tokens_reserved = new_reserved;
            fleet.updated_at_ms = now_ms;
            write_row(&mut fleets, fleet_id.as_str(), &fleet)?;

            append_outbox(
                &mut outbox,
                outbox_event(
                    FleetEventKind::ChildLaunching,
                    &fleet_id,
                    Some(&child_id),
                    Some(&attempt_id),
                ),
            )?;

            Ok((LaunchOutcome::Launched { attempt_id }, true))
        })
        .await
    }

    /// CAS a leased attempt to `Running` (`Leased → Running`) **and** its
    /// child `Launching → Running`, in one write-txn (P2-6). It validates
    /// the whole identity + fence — the attempt belongs to `child_id`, the
    /// child's `current_attempt_id` is this attempt, the child is
    /// `Launching`, the attempt is `Leased`, and `attempt.generation ==
    /// fleet.generation` — **before writing either row**, so any mismatch
    /// (including a pre-replan attempt whose generation is now stale) is
    /// rejected with zero mutation.
    ///
    /// Returns the typed [`MarkRunningOutcome`] (mirrors [`CompleteOutcome`]):
    /// an identity/existence/predicate miss (a genuine lost race — the attempt
    /// is superseded or not the child's current one) is
    /// [`MarkRunningOutcome::Superseded`], **not** an `Err`. `Err` is reserved
    /// for a real infra failure (redb read/commit/join, or a corrupt-row parse
    /// surfaced by `?`) — which leaves the still-`Launching` attempt possibly
    /// ours, so the caller must not disarm its cleanup on that path.
    pub async fn mark_running(
        &self,
        child_id: &str,
        attempt_id: &str,
    ) -> Result<MarkRunningOutcome> {
        ensure_key_safe(&[child_id, attempt_id])?;
        let child_id = child_id.to_string();
        let attempt_id = attempt_id.to_string();
        self.with_write_txn("mark_running", move |wtx| {
            let mut attempts = wtx.open_table(ATTEMPTS)?;
            let mut children = wtx.open_table(FLEET_CHILDREN)?;
            let fleets = wtx.open_table(FLEETS)?;

            // Read the attempt (owned). A missing row / newer-schema row /
            // identity mismatch is a superseded-or-foreign attempt, never an
            // infra error — mirror `complete_child` (only `?` yields `Err`).
            let akey = attempt_key(&child_id, &attempt_id);
            let Some(mut attempt) = read_row::<Attempt>(&attempts, akey.as_str())?
                .filter(|a| a.child_id == child_id && a.attempt_id == attempt_id)
            else {
                return Ok((MarkRunningOutcome::Superseded, false));
            };
            // Read the child derived from the attempt's fleet (P1-4).
            let ckey = child_key(&attempt.fleet_id, &child_id);
            let Some(mut child) = read_child_checked(&children, &attempt.fleet_id, &child_id)?
            else {
                return Ok((MarkRunningOutcome::Superseded, false));
            };
            let Some(fleet) = read_fleet_checked(&fleets, &attempt.fleet_id)? else {
                return Ok((MarkRunningOutcome::Superseded, false));
            };
            // Validate EVERYTHING before writing either row (P2-6). Each is
            // a CAS-predicate fence — a miss is a lost race (`Superseded`).
            // #1973 fix-round — terminal-fleet fence (see `launch_child`):
            // a child of a cancelled fleet must not advance to Running.
            if !fleet_is_live(&fleet)
                || child.current_attempt_id.as_deref() != Some(attempt_id.as_str())
                || child.status != ChildStatus::Launching
                || attempt.status != AttemptStatus::Leased
                || attempt.generation != fleet.generation
            {
                return Ok((MarkRunningOutcome::Superseded, false));
            }

            // All checks passed — write both rows.
            attempt.status = AttemptStatus::Running;
            write_row(&mut attempts, akey.as_str(), &attempt)?;
            child.status = ChildStatus::Running;
            write_row(&mut children, ckey.as_str(), &child)?;
            Ok((MarkRunningOutcome::Running, true))
        })
        .await
    }

    /// Complete a running attempt. The predicate requires **all four**
    /// (spec §3 v1.1): the child's `current_attempt_id` is this attempt,
    /// the attempt is `Running`, its `generation` equals the fleet's,
    /// and its lease `owner_epoch` matches. On success it writes the
    /// child terminal (`outcome = verdict`), the attempt `Done` with its
    /// `result_snapshot`, settles the budget (`committed += actual`,
    /// `reserved -= reserved_tokens`), and appends `ChildDone`. A
    /// stale/superseded attempt fails the predicate and returns
    /// [`CompleteOutcome::Superseded`] — its result is dropped, nothing
    /// changes.
    #[allow(clippy::too_many_arguments)] // 4-part predicate + settlement inputs are irreducible here
    pub async fn complete_child(
        &self,
        fleet_id: &str,
        child_id: &str,
        attempt_id: &str,
        verdict: AcceptanceVerdict,
        snapshot: ChildResultSnapshot,
        actual_tokens: u64,
        owner_epoch: u64,
        now_ms: u64,
    ) -> Result<CompleteOutcome> {
        self.settle_running_attempt(
            AttemptSettleParams {
                op_name: "complete_child",
                budget_verb: "completing",
                fleet_id,
                child_id,
                attempt_id,
                actual_tokens,
                owner_epoch,
                now_ms,
                check_drained: true,
            },
            move |child, attempt| {
                let accepted = matches!(verdict, AcceptanceVerdict::Accepted { .. });
                child.status = if accepted {
                    ChildStatus::Succeeded
                } else {
                    ChildStatus::Failed
                };
                child.outcome = Some(verdict);
                attempt.status = AttemptStatus::Done;
                attempt.result_snapshot = Some(snapshot);
            },
        )
        .await
    }

    /// PR B — record a mid-task ESCALATION: settle a running attempt into a
    /// NON-terminal [`ChildStatus::Blocked`] with a [`EscalationRequest`], so
    /// the keeper can widen the grant (`goal_grant` → `Ready`) or deny it
    /// (`goal_deny` → `Failed`).
    ///
    /// It reuses `complete_child`'s EXACT four-part fence (the child's
    /// `current_attempt_id` is this attempt, the attempt is `Running`, its
    /// `generation` equals the fleet's, and its lease `owner_epoch` matches) —
    /// so a stale / superseded / cross-fleet attempt is a no-op
    /// ([`CompleteOutcome::Superseded`]). It differs from `complete_child` only
    /// in the effect: on success it
    ///
    /// - settles the **REAL** tokens the yielded attempt used (`committed +=
    ///   actual_tokens`, `reserved -= reserved_tokens`) — NOT `0`. Budget
    ///   honesty matters here precisely because the child is NON-terminal: a
    ///   FRESH attempt runs after the grant widen, so the budget it is admitted
    ///   against must already reflect the tokens the yielded attempt spent (a
    ///   `0`-commit would let a worker spend the whole budget, escalate, and
    ///   spend it again);
    /// - marks the attempt `Interrupted` (it yielded, it did not complete) and
    ///   **clears** `current_attempt_id`, so the Blocked→Ready transition can
    ///   launch a clean fresh attempt;
    /// - sets the child `Blocked` + `pending_escalation` (its `outcome` stays
    ///   `None` — Blocked is not terminal, so there is no verdict yet);
    /// - appends the SAME [`FleetEventKind::ChildDone`] the completion path
    ///   does, so the EXISTING keeper wake fires with no new machinery.
    #[allow(clippy::too_many_arguments)] // 4-part predicate + escalation payload + settlement inputs are irreducible here
    pub async fn record_escalation(
        &self,
        fleet_id: &str,
        child_id: &str,
        attempt_id: &str,
        request: EscalationRequest,
        actual_tokens: u64,
        owner_epoch: u64,
        now_ms: u64,
    ) -> Result<CompleteOutcome> {
        self.settle_running_attempt(
            AttemptSettleParams {
                op_name: "record_escalation",
                budget_verb: "escalating",
                fleet_id,
                child_id,
                attempt_id,
                actual_tokens,
                owner_epoch,
                now_ms,
                check_drained: false,
            },
            move |child, attempt| {
                // Blocked is NON-terminal: no verdict, but the yielded attempt's
                // real token spend IS committed so the fresh attempt's budget is
                // honest. Clear `current_attempt_id` so Blocked→Ready launches
                // clean.
                child.status = ChildStatus::Blocked;
                // PR B (codex round-3, defect 3) — RE-STAMP the row to the current
                // schema. `Blocked` is a v3-only enum variant, so a row carrying it
                // MUST say v3: a legacy v2 child (written before the upgrade, still
                // stamped `schema_version: 2`) that escalates would otherwise persist
                // `{schema_version: 2, status: "Blocked"}` — and a rolled-back v2
                // binary, seeing `2 <= 2`, attempts a full decode and ERRORS on the
                // unknown `Blocked` variant instead of dropping the row as newer.
                // Stamping v3 makes `decode_row` on the old binary drop it (`3 > 2`).
                // This is THE write that introduces `Blocked`, so it is the one that
                // must guarantee the invariant "any persisted `Blocked` row is v3".
                child.schema_version = SCHEMA_VERSION;
                child.pending_escalation = Some(request);
                child.current_attempt_id = None;
                // The attempt yielded — Interrupted, not Done (no result).
                attempt.status = AttemptStatus::Interrupted;
            },
        )
        .await
    }

    async fn settle_running_attempt(
        &self,
        p: AttemptSettleParams<'_>,
        apply: impl FnOnce(&mut FleetChildRecord, &mut Attempt) + Send + 'static,
    ) -> Result<CompleteOutcome> {
        ensure_key_safe(&[p.fleet_id, p.child_id, p.attempt_id])?;
        let fleet_id = p.fleet_id.to_string();
        let child_id = p.child_id.to_string();
        let attempt_id = p.attempt_id.to_string();
        let (actual_tokens, owner_epoch, now_ms, budget_verb, check_drained) = (
            p.actual_tokens,
            p.owner_epoch,
            p.now_ms,
            p.budget_verb,
            p.check_drained,
        );
        self.with_write_txn(p.op_name, move |wtx| {
            let mut fleets = wtx.open_table(FLEETS)?;
            let mut children = wtx.open_table(FLEET_CHILDREN)?;
            let mut attempts = wtx.open_table(ATTEMPTS)?;
            let mut outbox = wtx.open_table(OUTBOX)?;

            let Some((mut child, mut attempt, mut fleet)) = current_attempt(
                &children,
                &attempts,
                &fleets,
                &fleet_id,
                &child_id,
                &attempt_id,
                owner_epoch,
            )?
            else {
                return Ok((CompleteOutcome::Superseded, false));
            };

            // ---- passes: settle terminal state + budget + outbox ----
            // (escalation: settle REAL tokens + Blocked, non-terminal)
            let (new_committed, new_reserved) = settle_budget(
                &fleet.budget,
                actual_tokens,
                attempt.reserved_tokens,
                budget_verb,
                &child_id,
            )?;

            apply(&mut child, &mut attempt);
            child.tokens_committed = child
                .tokens_committed
                .checked_add(actual_tokens)
                .ok_or_else(|| eyre::eyre!("child committed-token overflow for {child_id}"))?;
            child.updated_at_ms = now_ms;
            write_row(
                &mut children,
                child_key(&fleet_id, &child_id).as_str(),
                &child,
            )?;

            attempt.ended_at_ms = Some(now_ms);
            write_row(
                &mut attempts,
                attempt_key(&child_id, &attempt_id).as_str(),
                &attempt,
            )?;

            fleet.budget.tokens_committed = new_committed;
            fleet.budget.tokens_reserved = new_reserved;
            fleet.updated_at_ms = now_ms;
            write_row(&mut fleets, fleet_id.as_str(), &fleet)?;

            // T-22: detect whether completing this child leaves zero
            // non-terminal children in the fleet so we can stamp the
            // companion `ChildDone` payload (letting `fleet_wake` schedule
            // a single terminal keeper turn instead of two) and emit
            // durable `FleetDrained` atomically in the same transaction.
            let emit_fleet_drained = check_drained && {
                let all_children = collect_fleet_children(&children, &fleet_id)?;
                !all_children.is_empty() && all_children.iter().all(|rec| rec.status.is_terminal())
            };

            let mut child_done = outbox_event(
                FleetEventKind::ChildDone,
                &fleet_id,
                Some(&child_id),
                Some(&attempt_id),
            );
            // Escalation appends the SAME wake the completion path fires —
            // the keeper reads the pending escalation off the fleet view on
            // its next turn.
            if emit_fleet_drained {
                child_done.payload = serde_json::json!({ "fleet_drained": true });
            }
            append_outbox(&mut outbox, child_done)?;
            if emit_fleet_drained {
                append_outbox(
                    &mut outbox,
                    outbox_event(FleetEventKind::FleetDrained, &fleet_id, None, None),
                )?;
            }

            Ok((CompleteOutcome::Completed, true))
        })
        .await
    }
}

struct AttemptSettleParams<'a> {
    op_name: &'static str,
    budget_verb: &'static str,
    fleet_id: &'a str,
    child_id: &'a str,
    attempt_id: &'a str,
    actual_tokens: u64,
    owner_epoch: u64,
    now_ms: u64,
    check_drained: bool,
}

impl FleetKernelStore {
    /// Re-plan a fleet (P1-2): revision-fenced full replacement of the
    /// durable plan with clean **interrupt-and-restart** semantics, all in
    /// one write-txn. It CAS-checks `expected_revision`, increments
    /// `fleet.generation`, and then, for every existing child:
    ///
    /// 1. **interrupts any live attempt** (`Leased`/`Running` → `Interrupted`)
    ///    and releases its reservation, clearing `current_attempt_id` — so
    ///    no attempt is left current-and-reserved yet superseded;
    /// 2. **surviving** task → re-stamps the child to the new generation and
    ///    recomputes its state from the NEW deps (`Ready` iff all deps are
    ///    `Succeeded`, else `Planned`); an already-`Succeeded` survivor is
    ///    preserved (completed work is not re-run);
    /// 3. **removed** task → child `Cancelled`;
    /// 4. **new / re-added** task id → a fresh `Ready`/`Planned` child (a
    ///    re-added previously-`Cancelled` task is resurrected).
    ///
    /// Undecodable (higher-schema) child rows are skipped, never
    /// blind-written over. Any attempt stamped with the old generation now
    /// fails both [`FleetKernelStore::complete_child`] and
    /// [`FleetKernelStore::mark_running`]'s generation checks.
    pub async fn replan(
        &self,
        fleet_id: &str,
        expected_revision: u64,
        new_plan: DurablePlan,
        now_ms: u64,
    ) -> Result<PlanMutateOutcome> {
        ensure_plan_keys_safe(fleet_id, &new_plan)?;
        let fleet_id = fleet_id.to_string();
        self.with_write_txn("replan", move |wtx| {
            let mut new_plan = new_plan;
            let mut fleets = wtx.open_table(FLEETS)?;
            let mut children = wtx.open_table(FLEET_CHILDREN)?;
            let mut attempts = wtx.open_table(ATTEMPTS)?;
            let mut plans = wtx.open_table(PLANS)?;

            // --- plan + fleet, revision-fenced, identity-checked -----
            if let Err(early) =
                read_plan_for_mutation(&plans, &fleet_id, expected_revision, "replan")?
            {
                return Ok((early, false));
            }

            // Read the fleet for the generation fence.
            let Some(fj) = fleets
                .get(fleet_id.as_str())?
                .map(|g| g.value().to_string())
            else {
                bail!("replan: no fleet {fleet_id}");
            };
            let Some(mut fleet) = decode_row::<FleetRecord>(&fj)? else {
                bail!("replan: fleet {fleet_id} is a newer schema");
            };
            if fleet.fleet_id != fleet_id {
                bail!("replan: fleet identity mismatch for {fleet_id}");
            }
            // #1973 fix-round — terminal-fleet fence: a replan interrupts
            // attempts, releases budget, and RESURRECTS children — none of
            // which may happen on a fleet `goal_clear` cancelled. Zero
            // mutation. (`PlanEdit::RetargetDeps` routes through here, so
            // it is fenced too.)
            if !fleet_is_live(&fleet) {
                return Ok((PlanMutateOutcome::RejectedFleetTerminal, false));
            }
            let new_gen = fleet
                .generation
                .checked_add(1)
                .ok_or_else(|| eyre::eyre!("generation overflow re-planning {fleet_id}"))?;
            let new_rev = expected_revision
                .checked_add(1)
                .ok_or_else(|| eyre::eyre!("revision overflow re-planning {fleet_id}"))?;

            let new_ids: HashSet<String> =
                new_plan.tasks.iter().map(|t| t.task_id.clone()).collect();

            // --- snapshot this fleet's children, keyed by the *stored*
            // key so we never blind-write over an undecodable
            // (higher-schema / identity-mismatched) row we cannot
            // understand. --------------------------------------------
            let fleet_prefix = format!("{fleet_id}\0");
            let mut existing: Vec<FleetChildRecord> = Vec::new();
            let mut undecodable_ids: HashSet<String> = HashSet::new();
            for item in children.iter()? {
                let (k, v) = item?;
                let Some(cid) = k.value().strip_prefix(fleet_prefix.as_str()) else {
                    continue;
                };
                match decode_row::<FleetChildRecord>(v.value())? {
                    Some(rec) if rec.fleet_id == fleet_id && rec.child_id == cid => {
                        existing.push(rec)
                    }
                    // Higher-schema or identity-mismatched: opaque —
                    // record the id so the new-task loop never recreates
                    // (overwrites) it.
                    _ => {
                        undecodable_ids.insert(cid.to_string());
                    }
                }
            }
            let existing_ids: HashSet<String> =
                existing.iter().map(|c| c.child_id.clone()).collect();
            // Post-replan Succeeded set = children that Succeeded AND
            // survive (removed ones become Cancelled). Drives consistent,
            // order-independent readiness recomputation.
            let succeeded_ids: HashSet<String> = existing
                .iter()
                .filter(|c| c.status == ChildStatus::Succeeded && new_ids.contains(&c.child_id))
                .map(|c| c.child_id.clone())
                .collect();

            // --- terminal-dep-change guard (round-2 P1), IN-TXN --------
            // A surviving task whose new deps differ from its durable
            // child deps is a `RetargetDeps`-style change. If that child
            // is terminal (`Succeeded`/`Failed`) its spec is frozen —
            // reject with ZERO mutation. Checking this INSIDE the same
            // txn as the revision-CAS closes the race where the caller's
            // out-of-txn pre-check saw the task non-terminal and it then
            // completed before this write. (`Cancelled` is excluded: a
            // removed→re-added task is intentionally resurrected with a
            // fresh spec, so its deps may legitimately change.)
            for task in &new_plan.tasks {
                if let Some(child) = existing.iter().find(|c| c.child_id == task.task_id) {
                    if child.deps != task.deps
                        && matches!(child.status, ChildStatus::Succeeded | ChildStatus::Failed)
                    {
                        return Ok((
                            PlanMutateOutcome::RejectedTerminalDepChange {
                                task_id: task.task_id.clone(),
                            },
                            false,
                        ));
                    }
                }
            }

            // --- interrupt-and-restart every existing child ----------
            for mut child in existing {
                let ckey = child_key(&fleet_id, &child.child_id);
                // 1. Interrupt any LIVE attempt (survivor OR removed)
                //    and release its reservation — so no attempt is left
                //    current+reserved yet superseded (P1-2).
                if let Some(aid) = child.current_attempt_id.as_deref() {
                    if interrupt_attempt_and_release_budget(
                        &mut attempts,
                        &mut fleet,
                        &child.child_id,
                        aid,
                        now_ms,
                        "replan",
                        None,
                    )? {
                        child.current_attempt_id = None;
                    }
                }

                // 2. Bucket: survivor vs removed.
                child.generation = new_gen;
                child.updated_at_ms = now_ms;
                if new_ids.contains(&child.child_id) {
                    child.deps = new_plan
                        .tasks
                        .iter()
                        .find(|t| t.task_id == child.child_id)
                        .map(|t| t.deps.clone())
                        .unwrap_or_default();
                    // Preserve completed work — a Succeeded survivor keeps
                    // its outcome and the pointer to its Done attempt.
                    if child.status != ChildStatus::Succeeded {
                        // Recompute a fresh runnable state from the NEW
                        // deps: fixes a survivor kept Ready with newly
                        // unmet deps, resurrects a re-added Cancelled
                        // child, and retries a Failed one. The stale
                        // pointer MUST be cleared for EVERY non-Succeeded
                        // survivor (not only live-interrupted ones) — a
                        // Failed child's Done attempt-id would otherwise
                        // survive and make launch_child reject the retry
                        // as a double-launch (P1).
                        child.current_attempt_id = None;
                        child.outcome = None;
                        // PR B — a replan that resets a `Blocked` survivor must
                        // CLEAR its `pending_escalation`: the child is being
                        // freshly re-readied against the new plan, so a stale
                        // request (whose advisory grant may name capabilities
                        // the operator never approved) must not linger onto the
                        // fresh attempt or a later grant/deny decision.
                        child.pending_escalation = None;
                        child.status = child_status_for_deps(&child.deps, &succeeded_ids);
                    }
                } else {
                    child.status = ChildStatus::Cancelled;
                    child.outcome = Some(AcceptanceVerdict::Terminated {
                        reason: "removed by replan".into(),
                    });
                    child.current_attempt_id = None;
                    child.pending_escalation = None;
                }
                write_row(&mut children, ckey.as_str(), &child)?;
            }

            // --- add children for brand-new task ids (never over an
            //     existing or undecodable row) --------------------------
            for task in &new_plan.tasks {
                if existing_ids.contains(&task.task_id) || undecodable_ids.contains(&task.task_id) {
                    continue;
                }
                let status = child_status_for_deps(&task.deps, &succeeded_ids);
                let rec = new_child_record(&fleet_id, task, status, new_gen, now_ms);
                write_row(
                    &mut children,
                    child_key(&fleet_id, &task.task_id).as_str(),
                    &rec,
                )?;
            }

            new_plan.schema_version = SCHEMA_VERSION;
            new_plan.fleet_id = fleet_id.clone();
            new_plan.revision = new_rev;
            write_row(&mut plans, fleet_id.as_str(), &new_plan)?;

            fleet.generation = new_gen;
            fleet.updated_at_ms = now_ms;
            write_row(&mut fleets, fleet_id.as_str(), &fleet)?;

            Ok((PlanMutateOutcome::Mutated { revision: new_rev }, true))
        })
        .await
    }

    async fn mutate_plan_task(
        &self,
        op: &'static str,
        fleet_id: &str,
        expected_revision: u64,
        task_id: &str,
        mutate: impl FnOnce(&mut PlanTask, &mut SqliteTable<'_>) -> Result<Option<PlanMutateOutcome>>
        + Send
        + 'static,
    ) -> Result<PlanMutateOutcome> {
        ensure_key_safe(&[fleet_id, task_id])?;
        let fleet_id = fleet_id.to_string();
        let task_id = task_id.to_string();
        self.with_write_txn(op, move |wtx| {
            let fleets = wtx.open_table(FLEETS)?;
            let mut plans = wtx.open_table(PLANS)?;
            let mut children = wtx.open_table(FLEET_CHILDREN)?;
            // #1973 fix-round — terminal-fleet fence. Beyond the six ops
            // the review listed, this keeps the invariant total: NO plan
            // mutator (even a title-only edit) touches a terminal fleet.
            // (For `set_task_grant`: a grant must not resurrect a cancelled
            // fleet's Blocked child to Ready.)
            if !is_fleet_live(&fleets, &fleet_id)? {
                return Ok((PlanMutateOutcome::RejectedFleetTerminal, false));
            }
            let mut plan = match read_plan_for_mutation(&plans, &fleet_id, expected_revision, op)? {
                Ok(p) => p,
                Err(early) => return Ok((early, false)),
            };
            let Some(task) = plan.tasks.iter_mut().find(|t| t.task_id == task_id) else {
                bail!("{op}: task {task_id} not in fleet {fleet_id}'s plan");
            };
            if let Some(early) = mutate(task, &mut children)? {
                return Ok((early, false));
            }
            let new_rev = expected_revision
                .checked_add(1)
                .ok_or_else(|| eyre::eyre!("revision overflow in {op} for {fleet_id}"))?;
            plan.revision = new_rev;
            plan.schema_version = SCHEMA_VERSION;
            write_row(&mut plans, fleet_id.as_str(), &plan)?;
            Ok((PlanMutateOutcome::Mutated { revision: new_rev }, true))
        })
        .await
    }

    /// Spec-only plan edit: revision-fenced update of one task's `title` +
    /// `detail`, in one write-txn, that **does not** bump `fleet.generation`
    /// or touch any child (P2-c). Title/detail have no execution impact, so
    /// unlike [`FleetKernelStore::replan`] this must **not** interrupt live
    /// attempts or reset children. CAS on `expected_revision` (bumps the
    /// plan's `revision` only); a stale revision yields
    /// [`PlanMutateOutcome::RevisionMismatch`]. Errors if the task is not in
    /// the plan.
    pub(crate) async fn retitle_task(
        &self,
        fleet_id: &str,
        expected_revision: u64,
        task_id: &str,
        title: &str,
        detail: &str,
        _now_ms: u64,
    ) -> Result<PlanMutateOutcome> {
        let title = title.to_string();
        let detail = detail.to_string();
        self.mutate_plan_task(
            "retitle_task",
            fleet_id,
            expected_revision,
            task_id,
            move |task, _children| {
                task.title = title;
                task.detail = detail;
                Ok(None)
            },
        )
        .await
    }

    /// PR B — apply an operator grant WIDEN to one task and resume its blocked
    /// child, in one revision-fenced write-txn. This is the `goal_grant` store
    /// op: the keeper approved a worker's mid-task escalation, so the task's
    /// [`PlanTask::grant`] is replaced with the keeper-chosen grant and the
    /// yielded child is transitioned `Blocked → Ready` (its
    /// `pending_escalation` cleared) — a fresh attempt then rebuilds its
    /// registry + sandbox from the NEW, wider grant.
    ///
    /// It is DELIBERATELY targeted, NOT a [`FleetKernelStore::replan`]: it bumps
    /// only the plan `revision` (never `fleet.generation`) and touches only THIS
    /// task's row — no blast radius across other children, no re-ready of every
    /// non-`Succeeded` child. A generation bump is unnecessary because the
    /// yielded attempt is ALREADY settled (`record_escalation` interrupted it
    /// and cleared `current_attempt_id` before this edit): there is no live
    /// attempt to fence off.
    ///
    /// CAS on `expected_revision` (stale → [`PlanMutateOutcome::RevisionMismatch`],
    /// nothing changes). Errors if the task is absent from the plan. The child
    /// transition is applied only when the child is `Blocked` (the escalation
    /// case); a non-`Blocked` child keeps its status (the grant still updates),
    /// so a grant edit is inert on execution state outside the escalation flow.
    pub async fn set_task_grant(
        &self,
        fleet_id: &str,
        expected_revision: u64,
        task_id: &str,
        grant: WorkerGrant,
        now_ms: u64,
    ) -> Result<PlanMutateOutcome> {
        let fid = fleet_id.to_string();
        let tid = task_id.to_string();
        self.mutate_plan_task(
            "set_task_grant",
            fleet_id,
            expected_revision,
            task_id,
            move |task, children| {
                // PR B (codex round-2) — CAS on the child being `Blocked` INSIDE
                // the txn, BEFORE mutating the plan. The grant+resume applies ONLY
                // to a child still awaiting the operator: if a concurrent
                // `deny_escalation` moved it `Blocked → Failed` (and bumped the
                // revision), or a prior grant already resumed it, this child is no
                // longer `Blocked` and the (possibly stale/denied) grant is
                // REFUSED with ZERO mutation. Grant and deny are mutually
                // exclusive.
                let Some(mut child) = read_child_checked(children, &fid, &tid)?
                    .filter(|c| c.status == ChildStatus::Blocked)
                else {
                    return Ok(Some(PlanMutateOutcome::RejectedNotBlocked { task_id: tid }));
                };
                // Blocked confirmed — apply the grant to the plan, bump the
                // revision (in `mutate_plan_task`), and resume the child
                // (Blocked → Ready, request cleared). A Ready child MUST have no
                // live attempt or launch_child rejects the relaunch as a
                // double-launch.
                task.grant = grant;
                child.status = ChildStatus::Ready;
                child.pending_escalation = None;
                child.current_attempt_id = None;
                child.updated_at_ms = now_ms;
                write_row(children, child_key(&fid, &tid).as_str(), &child)?;
                Ok(None)
            },
        )
        .await
    }

    /// PR B — deny a worker's mid-task escalation, moving its blocked child
    /// `Blocked → Failed` (TERMINAL), in one write-txn. This is the `goal_deny`
    /// store op: the keeper refused the requested grant widen, so the task
    /// cannot proceed. Terminality is load-bearing — a `Blocked` child is
    /// non-terminal and holds `is_complete` open forever, so a denial that left
    /// it `Blocked` would WEDGE the fleet. The child is stamped a
    /// [`AcceptanceVerdict::Rejected`] with the keeper's reason and its
    /// `pending_escalation` cleared.
    ///
    /// A no-op ([`CompleteOutcome::Superseded`]) if the child is not `Blocked`
    /// (nothing to deny) — so a double-deny, or a deny racing a grant, cannot
    /// clobber a child that already resumed.
    ///
    /// PR B (codex round-4, defect 2) — it also computes, IN THE SAME write-txn,
    /// whether the fleet is now un-completable (a `Failed` task strands it) and
    /// returns it on the [`DenyEscalationOutcome`]. The keeper drives the goal
    /// terminal DIRECTLY from that returned value, so the goal-terminal resolution
    /// can never be skipped by a separate fallible read after the durable deny.
    pub async fn deny_escalation(
        &self,
        fleet_id: &str,
        child_id: &str,
        reason: &str,
        now_ms: u64,
    ) -> Result<DenyEscalationOutcome> {
        ensure_key_safe(&[fleet_id, child_id])?;
        let fleet_id = fleet_id.to_string();
        let child_id = child_id.to_string();
        let reason = reason.to_string();
        self.with_write_txn("deny_escalation", move |wtx| {
            // A no-op deny changed nothing, so the fleet's completability is
            // untouched (`false`).
            let superseded = DenyEscalationOutcome {
                settled: CompleteOutcome::Superseded,
                fleet_un_completable: false,
            };
            let fleets = wtx.open_table(FLEETS)?;
            let mut children = wtx.open_table(FLEET_CHILDREN)?;
            let mut plans = wtx.open_table(PLANS)?;
            let mut outbox = wtx.open_table(OUTBOX)?;

            // #1973 fix-round — terminal-fleet fence: a deny on a fleet
            // `goal_clear` cancelled must not flip its Blocked child to
            // Failed, bump the plan, or append a ChildDone wake. Same
            // no-op shape as a not-Blocked deny.
            if !is_fleet_live(&fleets, &fleet_id)? {
                return Ok((superseded, false));
            }

            // Only a Blocked child can be denied (identity-checked, P1-4).
            let ckey = child_key(&fleet_id, &child_id);
            let Some(mut child) = read_child_checked(&children, &fleet_id, &child_id)?
                .filter(|c| c.status == ChildStatus::Blocked)
            else {
                return Ok((superseded, false));
            };
            child.status = ChildStatus::Failed;
            child.outcome = Some(AcceptanceVerdict::Rejected {
                reason: format!("escalation denied: {reason}"),
            });
            child.pending_escalation = None;
            child.current_attempt_id = None;
            child.updated_at_ms = now_ms;
            write_row(&mut children, ckey.as_str(), &child)?;

            // PR B (codex round-2) — BUMP the plan revision so a concurrent
            // `set_task_grant` that read this child `Blocked` at revision N
            // fails its revision CAS: the grant and the deny cannot both
            // commit, so a denied capability can never be applied. (The
            // grant's in-txn `Blocked` CAS is the belt; this bump is the
            // suspenders — whichever commits first, the other is refused.)
            // A missing plan row is a corruption we do not silently create.
            //
            // PR B (codex round-4, defect 2) — the SAME plan drives the
            // completability computation below (its task list is the ground
            // truth for "can this fleet still reach all-Succeeded?").
            let mut fleet_un_completable = false;
            if let Some(mut plan) = read_row::<DurablePlan>(&plans, fleet_id.as_str())?
                .filter(|p| p.fleet_id == fleet_id)
            {
                plan.revision = plan.revision.checked_add(1).ok_or_else(|| {
                    eyre::eyre!("revision overflow denying escalation for {fleet_id}")
                })?;
                plan.schema_version = SCHEMA_VERSION;
                write_row(&mut plans, fleet_id.as_str(), &plan)?;

                // Completability, computed on the durable POST-deny
                // child states — mirrors the goal snapshot's rule
                // (`!all-Succeeded && any-Failed`). The just-denied
                // child is `Failed` (already written), so this is
                // always `true` here; computing it over the real plan
                // (rather than assuming) keeps it faithful if the plan
                // shape changes. The denied child is read from the
                // local `child` (avoids a redundant re-decode); the
                // rest are read back (owned String first, so no access
                // guard borrows `children` across iterations).
                let mut all_succeeded = true;
                let mut any_failed = false;
                for task in &plan.tasks {
                    let status = if task.task_id == child_id {
                        child.status
                    } else {
                        read_row::<FleetChildRecord>(
                            &children,
                            &child_key(&fleet_id, &task.task_id),
                        )?
                        .map(|c| c.status)
                        .unwrap_or(ChildStatus::Planned)
                    };
                    if status != ChildStatus::Succeeded {
                        all_succeeded = false;
                    }
                    if status == ChildStatus::Failed {
                        any_failed = true;
                    }
                }
                fleet_un_completable = !all_succeeded && any_failed;
            }

            // PR B (codex round-2) — EMIT the same ChildDone wake the
            // completion/escalation paths do, so the keeper is woken to
            // re-evaluate a denied task (its goal reaches a terminal state
            // instead of staying perpetually active on the now-Failed child).
            append_outbox(
                &mut outbox,
                outbox_event(FleetEventKind::ChildDone, &fleet_id, Some(&child_id), None),
            )?;
            Ok((
                DenyEscalationOutcome {
                    settled: CompleteOutcome::Completed,
                    fleet_un_completable,
                },
                true,
            ))
        })
        .await
    }

    /// Boot recovery: scan children, and for each `Launching`/`Running`
    /// child whose live attempt's lease is stale (foreign `owner_epoch`
    /// **or** expired at `now_ms`), atomically mark the attempt
    /// `Interrupted`, **release its reservation** from the fleet budget
    /// (P1-1), clear `current_attempt_id`, and return the child to
    /// `Ready`. A **terminal** fleet's live attempts are settled the same
    /// way but UNCONDITIONALLY (#1973 fix-round — before, `Cancelled`
    /// fleets were skipped wholesale, pinning the attempt + reservation
    /// forever), and their children are retired `Cancelled` instead of
    /// `Ready` — never resurrected (P2-7). The old attempt is never
    /// resurrected; all reclamations commit together.
    pub async fn reconcile(&self, now_ms: u64, owner_epoch: u64) -> Result<ReconcileReport> {
        self.with_write_txn("reconcile", move |wtx| {
            let mut report = ReconcileReport::default();
            let mut fleets = wtx.open_table(FLEETS)?;
            let mut children = wtx.open_table(FLEET_CHILDREN)?;
            let mut attempts = wtx.open_table(ATTEMPTS)?;

            // Collect owned candidate rows first so the iterator's
            // borrow is released before we mutate the same table.
            let mut candidates = Vec::new();
            for item in children.iter()? {
                let (k, v) = item?;
                if let Some(rec) = decode_row::<FleetChildRecord>(v.value())? {
                    // Defense in depth (P1-4): the decoded record
                    // must own the key it is stored under.
                    if child_key(&rec.fleet_id, &rec.child_id) == k.value() {
                        candidates.push(rec);
                    }
                }
            }

            for mut child in candidates {
                if !matches!(child.status, ChildStatus::Launching | ChildStatus::Running) {
                    continue;
                }
                let Some(aid) = child.current_attempt_id.clone() else {
                    continue;
                };
                // Load the owning fleet: needed to tell terminal fleets
                // (P2-7) and to release the reservation (P1-1).
                let Some(mut fleet) = read_fleet_checked(&fleets, &child.fleet_id)? else {
                    continue;
                };
                // A LIVE fleet's attempt is only reclaimed when its lease is
                // stale (foreign epoch or expired). A TERMINAL fleet's live
                // attempt is settled UNCONDITIONALLY (#1973 fix-round):
                // before, `Cancelled` fleets were skipped wholesale (P2-7),
                // permanently pinning the attempt + its reservation — and
                // the completion path can no longer settle it either, since
                // `complete_child` is now fenced on terminal fleets.
                let fleet_live = fleet_is_live(&fleet);
                if !interrupt_attempt_and_release_budget(
                    &mut attempts,
                    &mut fleet,
                    &child.child_id,
                    &aid,
                    now_ms,
                    "reconcile",
                    fleet_live.then_some((owner_epoch, now_ms)),
                )? {
                    continue;
                }
                fleet.updated_at_ms = now_ms;
                write_row(&mut fleets, child.fleet_id.as_str(), &fleet)?;

                // P2-7 still holds: a terminal fleet's child is NEVER
                // resurrected to `Ready` — it is retired terminal
                // (`Cancelled`) alongside its settled attempt. Only a live
                // fleet's child returns to `Ready` for this boot to relaunch.
                child.status = if fleet_live {
                    ChildStatus::Ready
                } else {
                    ChildStatus::Cancelled
                };
                child.current_attempt_id = None;
                child.updated_at_ms = now_ms;
                write_row(
                    &mut children,
                    child_key(&child.fleet_id, &child.child_id).as_str(),
                    &child,
                )?;

                report.interrupted.push(InterruptedAttempt {
                    fleet_id: child.fleet_id,
                    child_id: child.child_id,
                    attempt_id: aid,
                });
            }
            Ok((report, true))
        })
        .await
    }

    // ---- gated reads ------------------------------------------------------

    /// Read a fleet + its plan + all its children as one internally
    /// consistent [`FleetSnapshot`], under a **single** `begin_read`
    /// transaction (one `io_gate` acquisition) — so the plan, fleet, and
    /// children are all from the same instant and a concurrent `replan`
    /// cannot tear the read into an old-plan + new-children mix (P1-c).
    /// Returns `None` if the fleet does not exist (or is a higher schema).
    pub async fn load_snapshot(&self, fleet_id: &str) -> Result<Option<FleetSnapshot>> {
        ensure_key_safe(&[fleet_id])?;
        let fleet_id = fleet_id.to_string();
        self.with_db(
            "load_snapshot",
            move |db| -> Result<Option<FleetSnapshot>> {
                let rtx = db.begin_read()?;

                // Fleet — the anchor. Absent → no snapshot.
                let fleets = rtx.open_table(FLEETS)?;
                let Some(fleet) = read_fleet_checked(&fleets, &fleet_id)? else {
                    return Ok(None);
                };
                // Plan (optional) — same read txn.
                let plans = rtx.open_table(PLANS)?;
                let plan = read_row::<DurablePlan>(&plans, fleet_id.as_str())?
                    .filter(|p| p.fleet_id == fleet_id);
                // Children — same read txn. Filters on `rec.fleet_id` only
                // (no stored-key identity check), exactly as before the
                // dedup: the snapshot is a read view and must not silently
                // drop an identity-mismatched row the way the write paths'
                // `collect_fleet_children` does.
                let mut children = Vec::new();
                {
                    let table = rtx.open_table(FLEET_CHILDREN)?;
                    for item in table.iter()? {
                        let (_, v) = item?;
                        if let Some(rec) = decode_row::<FleetChildRecord>(v.value())? {
                            if rec.fleet_id == fleet_id {
                                children.push(rec);
                            }
                        }
                    }
                }
                children.sort_by(|a, b| a.child_id.cmp(&b.child_id));

                Ok(Some(FleetSnapshot {
                    fleet,
                    plan,
                    children,
                }))
            },
        )
        .await
    }

    /// Fetch a fleet (dropping a higher-schema row as `Ok(None)`).
    pub async fn get_fleet(&self, fleet_id: &str) -> Result<Option<FleetRecord>> {
        ensure_key_safe(&[fleet_id])?;
        let key = fleet_id.to_string();
        self.with_db("get_fleet", move |db| -> Result<Option<FleetRecord>> {
            let rtx = db.begin_read()?;
            let table = rtx.open_table(FLEETS)?;
            read_fleet_checked(&table, &key)
        })
        .await
    }

    /// Fetch a child.
    pub async fn get_child(
        &self,
        fleet_id: &str,
        child_id: &str,
    ) -> Result<Option<FleetChildRecord>> {
        ensure_key_safe(&[fleet_id, child_id])?;
        let fleet_id = fleet_id.to_string();
        let child_id = child_id.to_string();
        self.with_db("get_child", move |db| -> Result<Option<FleetChildRecord>> {
            let rtx = db.begin_read()?;
            let table = rtx.open_table(FLEET_CHILDREN)?;
            read_child_checked(&table, &fleet_id, &child_id)
        })
        .await
    }

    // ---- outbox -----------------------------------------------------------

    /// Claim the lowest-sequence unacked event whose claim is free or
    /// expired, stamping `claimed_by` + a fresh unique `claim_token` +
    /// `claim_expires_at`. Returns the claimed event (carrying its
    /// `claim_token`, which the consumer must present to
    /// [`FleetKernelStore::ack`]). `None` when nothing is claimable.
    pub async fn claim_next(
        &self,
        consumer: &str,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<Option<OutboxEvent>> {
        let consumer = consumer.to_string();
        self.with_write_txn("claim_next", move |wtx| {
            let mut outbox = wtx.open_table(OUTBOX)?;
            for item in outbox.iter()? {
                let (k, v) = item?;
                let Some(mut ev) = decode_row::<OutboxEvent>(v.value())? else {
                    continue;
                };
                let claim_free = ev.claimed_by.is_none()
                    || ev.claim_expires_at.map(|e| e < now_ms).unwrap_or(true);
                if !ev.acked && claim_free {
                    let expires = now_ms
                        .checked_add(ttl_ms)
                        .ok_or_else(|| eyre::eyre!("claim-expiry overflow"))?;
                    ev.claimed_by = Some(consumer);
                    ev.claim_token = Some(Uuid::new_v4().to_string());
                    ev.claim_expires_at = Some(expires);
                    write_row(&mut outbox, k.value(), &ev)?;
                    return Ok((Some(ev), true));
                }
            }
            Ok((None, false))
        })
        .await
    }

    /// Acknowledge (consume) an outbox event, **claim-fenced** (P1-3):
    /// the presented `(consumer, claim_token)` must match the row's
    /// current claim, else it returns [`AckOutcome::StaleClaim`] and
    /// changes nothing — so a stale consumer whose lease already expired
    /// and was reclaimed cannot ack an event out from under the new
    /// owner. Errors if the sequence does not exist.
    pub async fn ack(
        &self,
        sequence: u64,
        consumer: &str,
        claim_token: &str,
    ) -> Result<AckOutcome> {
        let consumer = consumer.to_string();
        let claim_token = claim_token.to_string();
        self.with_write_txn("ack", move |wtx| {
            let mut outbox = wtx.open_table(OUTBOX)?;
            let key = outbox_key(sequence);
            let Some(vj) = outbox.get(key.as_str())?.map(|g| g.value().to_string()) else {
                bail!("ack: outbox sequence {sequence} not found");
            };
            let Some(mut ev) = decode_row::<OutboxEvent>(&vj)? else {
                bail!("outbox event {sequence} is a newer schema");
            };
            let claim_matches = ev.claimed_by.as_deref() == Some(consumer.as_str())
                && ev.claim_token.as_deref() == Some(claim_token.as_str());
            if claim_matches {
                ev.acked = true;
                write_row(&mut outbox, key.as_str(), &ev)?;
                Ok((AckOutcome::Acked, true))
            } else {
                Ok((AckOutcome::StaleClaim, false))
            }
        })
        .await
    }

    // ---- decision log -----------------------------------------------------
}

// ---------------------------------------------------------------------------
// Key helpers + validation + in-txn outbox append
// ---------------------------------------------------------------------------

/// A persisted key component is safe iff it is non-empty and carries no
/// control/NUL characters — so `\0`-delimited composite keys are
/// unambiguous and cannot be cross-addressed (P1-4). Mirrors the peer
/// code's `peer_slug_is_safe`.
fn key_component_is_safe(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(|c| c.is_control())
}

/// Reject any unsafe key component up front with a typed error.
fn ensure_key_safe(components: &[&str]) -> Result<()> {
    for c in components {
        if !key_component_is_safe(c) {
            bail!(
                "invalid key component {c:?}: must be non-empty and free of control/NUL characters"
            );
        }
    }
    Ok(())
}

/// #1973 fix-round — the ONE liveness predicate behind every terminal-fleet
/// fence: only an `Active`/`Draining` fleet accepts mutations of its plan,
/// children, attempts, or budget. `goal_clear` cancels the fleet, and every
/// racing keeper/pool/worker op must refuse against the terminal record
/// inside its own write txn.
/// Settle an attempt's real spend against the fleet budget: returns
/// `(committed + actual, reserved_total - reserved)`. Checked math — an
/// overflow, or an underflow meaning a reservation was double-released, is
/// an invariant break, so fail loudly rather than mask it (P2-5). `verb`
/// names the operation in the error ("completing", "escalating").
fn settle_budget(
    budget: &FleetBudget,
    actual_tokens: u64,
    reserved: u64,
    verb: &str,
    child_id: &str,
) -> Result<(u64, u64)> {
    let committed = budget
        .tokens_committed
        .checked_add(actual_tokens)
        .ok_or_else(|| eyre::eyre!("committed-token overflow {verb} {child_id}"))?;
    let remaining = budget
        .tokens_reserved
        .checked_sub(reserved)
        .ok_or_else(|| {
            eyre::eyre!(
                "reservation underflow {verb} {child_id}: reserved {reserved} > \
             fleet.tokens_reserved {}",
                budget.tokens_reserved
            )
        })?;
    Ok((committed, remaining))
}

fn fleet_is_live(fleet: &FleetRecord) -> bool {
    matches!(fleet.status, FleetStatus::Active | FleetStatus::Draining)
}

fn child_key(fleet_id: &str, child_id: &str) -> String {
    format!("{fleet_id}\0{child_id}")
}

fn attempt_key(child_id: &str, attempt_id: &str) -> String {
    format!("{child_id}\0{attempt_id}")
}

fn outbox_key(seq: u64) -> String {
    format!("{seq:020}")
}

/// Build a fresh, unclaimed outbox event (sequence assigned on append).
fn outbox_event(
    kind: FleetEventKind,
    fleet_id: &str,
    child_id: Option<&str>,
    attempt_id: Option<&str>,
) -> OutboxEvent {
    OutboxEvent {
        schema_version: SCHEMA_VERSION,
        sequence: 0,
        event_id: Uuid::new_v4().to_string(),
        fleet_id: fleet_id.to_string(),
        child_id: child_id.map(str::to_string),
        attempt_id: attempt_id.map(str::to_string),
        kind,
        payload: serde_json::Value::Null,
        claimed_by: None,
        claim_token: None,
        claim_expires_at: None,
        acked: false,
    }
}

/// Append `event` to an already-open outbox table, assigning the next
/// monotonic sequence (max existing key + 1) with **checked** math — a
/// corrupt last key or a sequence overflow is an error, never a silent
/// overwrite of the last row (P2-5). Kept as a free function so the
/// launch/complete CAS ops append **inside their own write-txn** — never
/// by re-entering the gated `append_event` (which would deadlock on the
/// `io_gate`).
fn append_outbox(outbox: &mut SqliteTable<'_>, mut event: OutboxEvent) -> Result<u64> {
    let next = match outbox.last()? {
        Some((k, _)) => {
            let last: u64 = k
                .value()
                .parse()
                .map_err(|e| eyre::eyre!("corrupt outbox key {:?}: {e}", k.value()))?;
            last.checked_add(1)
                .ok_or_else(|| eyre::eyre!("outbox sequence overflow"))?
        }
        None => 1,
    };
    event.sequence = next;
    event.schema_version = SCHEMA_VERSION;
    write_row(outbox, outbox_key(next).as_str(), &event)?;
    Ok(next)
}
