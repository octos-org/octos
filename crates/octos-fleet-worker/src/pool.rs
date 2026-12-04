//! Module 3 — [`FleetWorkerPool`]: the bounded launcher.
//!
//! `dispatch` is *preflight → launch → permit-bounded background run*:
//!
//! 1. **Preflight (before any durable state):** read the task's brief from the
//!    fleet view and create its working dir. Doing this BEFORE `launch_child`
//!    means a failure leaves NO durable attempt — a bad `workspace_root` or a
//!    missing task can never wedge a child in `Launching` (P1-4a).
//! 2. **Launch:** CAS a `Ready` child to launched (a typed [`LaunchOutcome`],
//!    never an error).
//! 3. On `Launched`, arm a **drop-guard** over the `[launch → complete]` region
//!    — SYNCHRONOUSLY, with no `.await` between `launch_child` and arming it,
//!    then MOVE it into the spawned future (P1-4a) so even a future dropped
//!    before its first poll (`dispatch().await` then `handle.abort()` on a
//!    current-thread runtime) still fires the guard's `Terminated` cleanup and
//!    can't leave the child `Launching`. The spawned run then acquires the
//!    PER-FLEET permit BEFORE the global permit (P2-1: a task blocked on its
//!    fleet's bound must not hold a global slot and head-of-line starve other
//!    fleets) and runs the attempt holding both; it disarms the guard only when
//!    the attempt is settled-or-not-ours, keeping it armed on a `RecordError`
//!    (P1-4b).
//!
//! Concurrency is clamped to ≥1 at construction (P2-1: a zero permit would
//! launch-then-wait-forever). Production drops the returned [`JoinHandle`]
//! (launch-and-return); tests await it.
//!
//! **Shutdown residual (P1-4c):** the guard's cleanup is spawned only if a
//! Tokio runtime is in scope ([`tokio::runtime::Handle::try_current`], so a
//! sync drop never panics); during runtime/process shutdown it may not run, and
//! recovery then falls to BOOT reconciliation of the stale lease (the owning
//! daemon's contract, a later PR).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use eyre::{Result, eyre};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinHandle;

use octos_agent::TokenTracker;
use octos_core::safe_filename;
use octos_fleet::{
    AcceptanceVerdict, ChildResultSnapshot, ChildStatus, Fleet, FleetKernelStore, LaunchOutcome,
};

use crate::escalate::EscalationSlot;
use crate::worker::{escalation_tokens_with_floor, tracked_tokens};
use crate::{AgentFactory, AttemptOutcome, WorktreeContext, run_attempt};

/// Static configuration for a [`FleetWorkerPool`].
///
/// The agent-loop knobs (`max_iterations` / `max_tokens`) live on the
/// [`AgentFactory`], the single source of truth for how an attempt's agent
/// is built — they are deliberately NOT duplicated here.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Max attempts running across ALL fleets at once.
    pub global_concurrency: usize,
    /// Max attempts running per single fleet at once.
    pub per_fleet_concurrency: usize,
    /// Hard wall-clock deadline for one attempt's agent run.
    pub deadline: Duration,
    /// This daemon boot's lease owner epoch (fences stale completions).
    pub owner_epoch: u64,
    /// Lease TTL stamped at launch (recovery reclaims an expired lease).
    pub lease_ttl_ms: u64,
    /// Tokens reserved on the fleet budget at launch (soft admission).
    pub projected_tokens: u64,
    /// Base directory under which each attempt gets its own working dir
    /// (`<workspace_root>/<fleet>/<task>`), used as the tool cwd + the
    /// acceptance-gate root.
    pub workspace_root: PathBuf,
    /// #1857 PR 5a — the profile this pool is bound to (its `llm` / `memory` /
    /// sandbox come from that profile's runtime). The goal keeper fences
    /// dispatch on it: a goal set on a DIFFERENT profile must not run its tasks
    /// on this profile's model/sandbox while its wake returns to the other
    /// profile. Read back via [`FleetWorkerPool::keeper_profile_id`].
    pub keeper_profile_id: String,
    /// Whether the resolved sandbox backend can run the worktree flow for a
    /// `FsGrant::Host` worker — the third gate condition for the worktree flow
    /// (§5). Computed at serve boot from the base sandbox's
    /// `supports_repo_git_write()` AND `runs_posix_sh()` (#2707): `true` for
    /// bwrap and macOS, `false` for docker, Landlock, AppContainer, and no
    /// sandbox. When `false`, EVERY task
    /// takes the SCRATCH fallback even on a git controller root with a Host
    /// grant (running the worktree flow on a backend that can't grant `.git`
    /// read+write would lose the deliverable — the worker couldn't commit, then
    /// the checkout is removed with no branch update; one that can't run the
    /// flow's POSIX sh strings would degrade every attempt into empty-branch
    /// rejections). This is the surviving kernel of the parked
    /// `honors_write_allow_paths` gate.
    pub repo_git_write_supported: bool,
}

/// The result of a [`FleetWorkerPool::dispatch`]: the typed launch decision
/// plus, on `Launched`, the background run's [`JoinHandle`]. A `Rejected*`
/// launch carries `handle: None` (no work was spawned).
#[derive(Debug)]
pub struct Dispatched {
    pub launch: LaunchOutcome,
    pub handle: Option<JoinHandle<AttemptOutcome>>,
}

/// Per-(fleet, task) preflight locks — a task's lock serializes concurrent
/// dispatches of it. Weak-referenced so completed tasks are pruned instead of
/// accumulating unboundedly over daemon lifetime.
type PreflightLocks = Arc<Mutex<HashMap<(String, String), Weak<Mutex<()>>>>>;

/// A bounded pool of closed task-workers over one [`FleetKernelStore`].
pub struct FleetWorkerPool {
    store: Arc<FleetKernelStore>,
    factory: Arc<AgentFactory>,
    cfg: PoolConfig,
    global_sem: Arc<Semaphore>,
    /// Per-fleet permit semaphores, shared into each spawned run so the
    /// (awaiting) lookup happens INSIDE the guarded future, not before it
    /// (P1-4a). Weak-referenced so completed fleets are reclaimed once their
    /// last running attempt drops its `OwnedSemaphorePermit`.
    per_fleet: Arc<Mutex<HashMap<String, Weak<Semaphore>>>>,
    /// Per-(fleet, task) preflight locks. Held across [live-check → worktree
    /// prep → launch → spawn] so two concurrent dispatches of the SAME Ready
    /// task cannot both pass the non-atomic live check and race on the task's
    /// directories (one sweeping what the other just created); the loser sees
    /// the winner's live attempt and `launch_child` double-launch rejects it.
    preflight_locks: PreflightLocks,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

// Manual `Debug` (the `factory` and `clock` fields are not `Debug`): render the
// static [`PoolConfig`] so an owning type — e.g. a keeper orchestrator holding
// an `Option<Arc<FleetWorkerPool>>` — can still `derive(Debug)`.
impl std::fmt::Debug for FleetWorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetWorkerPool")
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

impl FleetWorkerPool {
    /// Build a pool. `clock` supplies wall-clock milliseconds for launch and
    /// completion settlement.
    pub fn new(
        store: Arc<FleetKernelStore>,
        factory: Arc<AgentFactory>,
        cfg: PoolConfig,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        let global_sem = Arc::new(Semaphore::new(cfg.global_concurrency.max(1)));
        Self::with_shared_global_semaphore(store, factory, cfg, clock, global_sem)
    }

    /// Build a pool sharing a host-wide `global_sem` permit pool with sibling
    /// per-profile pools so multi-profile deployments preserve the single
    /// host-wide worker concurrency ceiling.
    pub fn with_shared_global_semaphore(
        store: Arc<FleetKernelStore>,
        factory: Arc<AgentFactory>,
        cfg: PoolConfig,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
        global_sem: Arc<Semaphore>,
    ) -> Self {
        // P2-1: a zero permit would launch the child then wait forever on a
        // permit that never frees. Clamp to ≥1 so the pool always makes
        // progress; a misconfigured `0` self-heals to serial execution.
        if cfg.global_concurrency == 0 || cfg.per_fleet_concurrency == 0 {
            tracing::warn!(
                global = cfg.global_concurrency,
                per_fleet = cfg.per_fleet_concurrency,
                "fleet worker pool: zero concurrency clamped to 1 (would otherwise hang)",
            );
        }
        Self {
            store,
            factory,
            cfg,
            global_sem,
            per_fleet: Arc::new(Mutex::new(HashMap::new())),
            preflight_locks: Arc::new(Mutex::new(HashMap::new())),
            clock,
        }
    }

    /// Expose the underlying host-wide semaphore (e.g. for inspection/tests).
    pub fn global_semaphore(&self) -> &Arc<Semaphore> {
        &self.global_sem
    }

    /// Get-or-create the per-(fleet, task) preflight lock, pruning dead entries.
    async fn preflight_lock(&self, fleet_id: &str, task_id: &str) -> Arc<Mutex<()>> {
        let mut guard = self.preflight_locks.lock().await;
        guard.retain(|_, weak| weak.strong_count() > 0);
        let key = (fleet_id.to_string(), task_id.to_string());
        if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(Mutex::new(()));
        guard.insert(key, Arc::downgrade(&lock));
        lock
    }

    /// Roll back a checkout prepared by THIS dispatch when the launch did NOT
    /// reach a durable attempt (a store error, or a NotReady/BudgetExceeded
    /// rejection after a successful prep), so no orphaned checkout is left. Keeps
    /// the branch (resumable / the deliverable).
    async fn rollback_prepared_checkout(cleanup: Option<WorktreeCleanup>) {
        if let Some(wt) = cleanup {
            let _ = tokio::task::spawn_blocking(move || {
                octos_runtime_support::remove_checkout_keep_branch(
                    &wt.repo_root,
                    &wt.work_root,
                    &wt.checkout,
                );
            })
            .await;
        }
    }

    /// #1857 PR 5a — the profile this pool is bound to (from [`PoolConfig`]).
    /// The goal keeper compares a goal's profile against this to fence
    /// cross-profile dispatch (a profile-B goal must not run on a profile-A
    /// pool). See [`PoolConfig::keeper_profile_id`].
    pub fn keeper_profile_id(&self) -> &str {
        &self.cfg.keeper_profile_id
    }

    /// #1857 PR 5a — tokens reserved on the fleet budget per launch (soft
    /// admission). The keeper reads it to warn when a goal's whole token budget
    /// can't fund even one task (every launch would be `RejectedBudgetExceeded`).
    pub fn projected_tokens(&self) -> u64 {
        self.cfg.projected_tokens
    }

    /// Get-or-create a fleet's permit semaphore in `map` (clamped ≥1, P2-1),
    /// pruning completed fleets whose last active attempt dropped its permit.
    async fn per_fleet_sem(
        map: &Mutex<HashMap<String, Weak<Semaphore>>>,
        fleet_id: &str,
        per_fleet_concurrency: usize,
    ) -> Arc<Semaphore> {
        let mut guard = map.lock().await;
        guard.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = guard.get(fleet_id).and_then(Weak::upgrade) {
            return existing;
        }
        let sem = Arc::new(Semaphore::new(per_fleet_concurrency.max(1)));
        guard.insert(fleet_id.to_string(), Arc::downgrade(&sem));
        sem
    }

    /// Launch a ready task and, on success, spawn its permit-bounded run.
    ///
    /// Returns immediately with the typed [`LaunchOutcome`]; on `Launched`
    /// the [`Dispatched::handle`] resolves to the attempt's [`AttemptOutcome`]
    /// once the background run finishes.
    ///
    /// Fallible PREFLIGHT (reading the task view + creating the working dir)
    /// runs BEFORE `launch_child`, so a failure returns an `Err` with NO
    /// durable attempt — the child stays `Ready` and is never wedged in
    /// `Launching` (P1-4a).
    pub async fn dispatch(&self, fleet_id: &str, task_id: &str) -> Result<Dispatched> {
        // Serialize preflight+launch per (fleet, task). Held across [live-check →
        // worktree prep → launch → spawn] (released when dispatch returns, after
        // the run is spawned), so two concurrent dispatches of the SAME Ready
        // task cannot both pass the non-atomic live check and race on the task's
        // directories; the loser sees the winner's live attempt and is
        // double-launch rejected below.
        let task_lock = self.preflight_lock(fleet_id, task_id).await;
        let _preflight = task_lock.lock().await;

        // ---- PREFLIGHT (before any durable state) ----
        let view = Fleet::bind(self.store.clone(), fleet_id.to_string())
            .view()
            .await?;
        let Some(task_view) = view.tasks.into_iter().find(|t| t.task_id == task_id) else {
            return Err(eyre!(
                "task {task_id} is absent from fleet {fleet_id}'s plan"
            ));
        };
        // `<workspace_root>/<fleet>/<task>`: a scratch task's working directory,
        // and the name every worktree directory of the task starts with
        // (`<stem>.work-…`, `<stem>.verify-…`).
        let stem = self
            .cfg
            .workspace_root
            .join(safe_filename(fleet_id))
            .join(safe_filename(task_id));
        let mut working_dir = stem.clone();

        // Snapshot the plan revision the worktree decision + launch are made
        // against, so a concurrent replan that narrows the grant during the (slow)
        // worktree prep is caught by a CAS at launch (codex fix #3, below).
        let snapshot_revision = view.revision;

        // Worktree preflight (before any durable attempt). Run this attempt
        // inside a REAL `git worktree` of the controller repo on the task-stable
        // branch `fleet/<fleet>/<task>` — so the fleet does durable, PARALLEL
        // repository work and a restarted attempt continues from what the dead
        // one left — ONLY when ALL gate conditions hold:
        //   1. a COHERENT FULL-TRUST grant (codex fix #1): the operator granted
        //      BOTH `FsGrant::Host` AND `NetworkGrant::Full`, read per-attempt.
        //      This removes the trust GRADIENT: a `Host-FS + restricted-network`
        //      worker is NOT truly isolated (full FS lets it bridge any network
        //      fence — host `AF_UNIX` sockets survive `--unshare-net`; a planted
        //      local `.git` filter runs controller-side on the next worktree add),
        //      so we require full network too, making both escapes MOOT (a
        //      full-network worker gains nothing by bridging). A network-ISOLATED
        //      worktree worker would need the parked `.git` deny-fence — a
        //      DEFERRED follow-up; for v1 a worktree = a full-permission worker.
        //   2. the fleet is on a git repo (`controller_workspace_root` Some AND
        //      `probe_git_repo` Ok(true));
        //   3. the backend can run the flow (`repo_git_write_supported`:
        //      repo `.git` write AND the POSIX sh the worker-side commands
        //      are written in — #2707).
        // Any false → the scratch cwd fallback (cwd-confined, no `repo_git_write`).
        let full_trust =
            task_view.grant.fs.is_host() && task_view.grant.network.allows_raw_egress();
        let repo_root: Option<PathBuf> = if full_trust && self.cfg.repo_git_write_supported {
            self.store
                .get_fleet(fleet_id)
                .await?
                .and_then(|rec| rec.controller_workspace_root)
                .map(PathBuf::from)
        } else {
            None
        };

        // Probe with ERROR PROPAGATION — a probe error (git missing / permission
        // / spawn failure) must NOT silently scratch a REAL repo; it returns Err
        // (no durable attempt, child stays Ready). Only a CONFIRMED non-repo (or
        // absent root) takes the scratch fallback.
        let is_repo = match &repo_root {
            Some(root) => {
                let root = root.clone();
                tokio::task::spawn_blocking(move || octos_runtime_support::probe_git_repo(&root))
                    .await
                    .map_err(|e| eyre!("preflight: repo probe join failed: {e}"))?
                    .map_err(|e| {
                        eyre!("preflight: repo probe for {fleet_id}/{task_id} failed: {e}")
                    })?
            }
            None => false,
        };

        // A task that names a failing test has no meaning outside an isolated
        // git worktree — there would be no base revision for the test to fail
        // on and no patch to deliver. If the worktree gate does not hold, REFUSE
        // the dispatch (no durable attempt) rather than run it in scratch.
        if task_view.failing_test.is_some() && !is_repo {
            return Err(eyre!(
                "{fleet_id}/{task_id} names a failing test and cannot be dispatched: it needs an \
                 isolated git worktree (a full-trust grant, a git controller workspace, and a \
                 sandbox backend that supports the worktree flow)"
            ));
        }

        // The worktree cleanup + run context, populated only in the
        // worktree case; None for the scratch fallback.
        // `worktree_cleanup` names the checkout THIS dispatch creates — always a
        // new, empty directory — so a launch that never reaches a running
        // attempt can roll it back. An interrupted attempt's directory is never
        // in it: that one holds work, and only the worker retires it, after
        // committing what it holds.
        let mut worktree_cleanup: Option<WorktreeCleanup> = None;
        let mut worktree_ctx: Option<WorktreeContext> = None;

        if is_repo {
            let root = repo_root
                .clone()
                .expect("repo_root is Some when is_repo is true");
            // A live attempt already owns this task's branch and directories
            // (this dispatch will be a double-launch): SKIP the worktree prep —
            // its sweep would remove the live attempt's directories — and let
            // `launch_child` reject below. The prep is otherwise safe because a
            // re-launch only happens AFTER the prior attempt was interrupted
            // (single-writer-per-task). The per-task preflight lock makes this
            // live check + the launch that follows atomic w.r.t. a concurrent
            // same-task dispatch.
            let child = self.store.get_child(fleet_id, task_id).await?;
            let live = matches!(
                child.as_ref().map(|c| c.status),
                Some(ChildStatus::Launching) | Some(ChildStatus::Running)
            );
            if !live {
                let branch = format!(
                    "fleet/{}/{}",
                    safe_filename(fleet_id),
                    safe_filename(task_id)
                );
                // If an earlier attempt of THIS generation bound this branch
                // and finished populating a directory, that directory may hold
                // work the dead attempt never committed. It is handed to the
                // worker as the place to recover FROM — the worker commits what
                // it holds and retires it. If git can no longer commit from it,
                // the dispatch is refused and the directory is left as it is.
                // Anything else (no binding, another generation, a directory
                // the worker never populated, a path that is not one of this
                // task's work checkouts) has nothing to recover.
                let recorded = child
                    .as_ref()
                    .and_then(|c| c.worktree.as_ref())
                    .filter(|bound| {
                        bound.generation == view.generation
                            && bound.populated
                            && bound.branch == branch
                    })
                    .map(|bound| PathBuf::from(&bound.checkout))
                    .filter(|dead| octos_runtime_support::is_work_checkout(&stem, dead));
                // The worktree helpers shell out to git several times; run them
                // on the blocking pool. A git failure returns Err with NO
                // durable attempt (nothing launched yet).
                let work_root = self.cfg.workspace_root.clone();
                let task_stem = stem.clone();
                let (prepared, recover_from) = tokio::task::spawn_blocking(move || {
                    // Can what the recorded directory holds still be committed?
                    // This is decided before anything of the task is removed.
                    let recover_from = match recorded {
                        Some(dead) => {
                            match octos_runtime_support::inspect_recorded_checkout(
                                &root, &work_root, &dead,
                            )? {
                                octos_runtime_support::RecordedCheckout::Recoverable => Some(dead),
                                octos_runtime_support::RecordedCheckout::Gone => None,
                                octos_runtime_support::RecordedCheckout::Unrecoverable(why) => {
                                    return Err(eyre!(
                                        "the directory recorded as holding this task's work, {}, \
                                         cannot be recovered from: {why}. Nothing was removed. \
                                         Save what you need from it, move or delete it, and \
                                         dispatch the task again: it then continues from what is \
                                         committed on branch {branch}",
                                        dead.display()
                                    ));
                                }
                            }
                        }
                        None => None,
                    };
                    // No attempt of this task is live, so every OTHER directory
                    // of the task belongs to a dead one and holds nothing to
                    // recover: an empty checkout a launch never ran in, a clean
                    // checkout a verification left behind, a retired directory
                    // something kept writing into.
                    octos_runtime_support::sweep_task_checkouts(
                        &root,
                        &work_root,
                        &task_stem,
                        recover_from.as_deref(),
                    );
                    // This attempt's own directory: one no attempt has used, so
                    // nothing an earlier attempt left running can write into it.
                    let checkout = octos_runtime_support::new_work_checkout(&task_stem)?;
                    let prepared = octos_runtime_support::prepare_fleet_worktree(
                        &root, &work_root, &branch, &checkout,
                    )?;
                    Ok((prepared, recover_from))
                })
                .await
                .map_err(|e| eyre!("preflight: worktree prep join failed: {e}"))?
                .map_err(|e: eyre::Report| {
                    eyre!("preflight: worktree prep for {fleet_id}/{task_id} failed: {e}")
                })?;
                working_dir = prepared.checkout.clone();
                worktree_ctx = Some(WorktreeContext {
                    repo_root: prepared.repo_root.clone(),
                    branch: prepared.branch.clone(),
                    git_dir: prepared.git_dir.clone(),
                    work_root: self.cfg.workspace_root.clone(),
                    stem: stem.clone(),
                    recover_from,
                });
                worktree_cleanup = Some(WorktreeCleanup {
                    repo_root: prepared.repo_root,
                    work_root: self.cfg.workspace_root.clone(),
                    checkout: prepared.checkout,
                    stem: stem.clone(),
                });
            }
        } else {
            // SCRATCH fallback (not Host-granted, no controller root, not a git
            // repo, or a backend that can't grant full-FS write): a fleet keeps
            // working, cwd-only writable.
            tokio::fs::create_dir_all(&working_dir).await.map_err(|e| {
                eyre!(
                    "preflight: create working dir {} failed: {e}",
                    working_dir.display()
                )
            })?;
        }

        // ---- LAUNCH (durable state) ----
        let now = (self.clock)();
        let launch = match self
            .store
            .launch_child(
                fleet_id,
                task_id,
                self.cfg.projected_tokens,
                now,
                self.cfg.owner_epoch,
                self.cfg.lease_ttl_ms,
            )
            .await
        {
            Ok(launch) => launch,
            Err(err) => {
                // A store error AFTER a successful prep would orphan the
                // just-created checkout — roll it back (keep the branch). An
                // interrupted attempt's directory is not touched.
                Self::rollback_prepared_checkout(worktree_cleanup.take()).await;
                return Err(err);
            }
        };

        let LaunchOutcome::Launched { attempt_id } = &launch else {
            // RejectedNotReady / RejectedDoubleLaunch / RejectedBudgetExceeded:
            // no work is spawned. If THIS dispatch prepared a checkout (a
            // non-double-launch rejection — a double-launch skipped prep, leaving
            // `worktree_cleanup` None), roll it back so no orphaned checkout is
            // left behind (keep the branch). An interrupted attempt's directory
            // is not touched.
            Self::rollback_prepared_checkout(worktree_cleanup.take()).await;
            return Ok(Dispatched {
                launch,
                handle: None,
            });
        };
        let attempt_id = attempt_id.clone();

        let store = self.store.clone();
        let factory = self.factory.clone();
        let clock = self.clock.clone();
        let global_sem = self.global_sem.clone();
        let per_fleet = self.per_fleet.clone();
        let per_fleet_concurrency = self.cfg.per_fleet_concurrency;
        let deadline = self.cfg.deadline;
        let owner_epoch = self.cfg.owner_epoch;
        // PR B (codex round-4, defect 1) — the exact reservation `launch_child`
        // just placed (== the attempt's `reserved_tokens`), threaded into both
        // `run_attempt` and the LaunchGuard as the RELIABLE never-zero escalation
        // floor (no fallible store re-fetch at settle time).
        let reserved_tokens = self.cfg.projected_tokens;
        let fleet_id = fleet_id.to_string();
        let task_id = task_id.to_string();

        // PR B — the escalation slot, created SYNCHRONOUSLY here (before the
        // guard, no await) and shared into BOTH `run_attempt` (→ the agent's
        // `escalate` valve) AND the LaunchGuard. So if this run is cancelled
        // AFTER the agent recorded an escalation but BEFORE `run_attempt` settled
        // it, the guard settles ESCALATED (child Blocked), not `Terminated` —
        // a cancel/timeout can never DROP a recorded escalation.
        let escalation_slot: EscalationSlot = Arc::new(std::sync::Mutex::new(None));

        // PR B (codex round-3, defect 1) — the shared token tracker, created here
        // (before the guard, no await) alongside the escalation slot and shared
        // into BOTH `run_attempt` (→ the agent's `run_task_with_tracker`, which
        // folds each response's cumulative spend into it) AND the LaunchGuard. So a
        // cancel that drops this run AFTER the agent recorded an escalation but
        // BEFORE `run_attempt` settled it lets the guard settle the REAL tokens the
        // agent spent (never 0) — a 0-commit would let the fresh post-grant attempt
        // double-spend the budget.
        let tracker: Arc<TokenTracker> = Arc::new(TokenTracker::new());

        // P1-4a: arm the drop-guard SYNCHRONOUSLY here — there is NO `.await`
        // between `launch_child` returning `Launched` and this line — then MOVE
        // it into the spawned future. So even a future that is dropped before
        // its first poll (e.g. current-thread runtime: `dispatch().await` then
        // `handle.abort()`) still drops its captured guard → `Drop` fires the
        // `Terminated` (or `Escalated`) cleanup. The whole `[launch → complete]`
        // window is guarded with no gap. The store's four-part CAS makes the
        // cleanup a no-op if the attempt was already settled/superseded.
        // The checkout to roll back if this launch is rejected below, before the
        // attempt ever runs: the one THIS dispatch created (still empty).
        let created_cleanup = worktree_cleanup.clone();
        let guard = LaunchGuard {
            store: store.clone(),
            fleet_id: fleet_id.clone(),
            task_id: task_id.clone(),
            attempt_id: attempt_id.clone(),
            owner_epoch,
            clock: clock.clone(),
            escalation: escalation_slot.clone(),
            tracker: tracker.clone(),
            reserved_tokens,
            worktree_cleanup,
            armed: true,
        };

        // codex fix #3 — grant/launch atomicity for a WORKTREE attempt. A
        // concurrent replan during the (slow) worktree prep can NARROW the grant
        // (Host→Workspace / Full→None) and re-ready the child, leaving this
        // dispatch about to run the STALE full-trust `task_view` (→ `repo_git_write`
        // on a now-narrowed grant). The preflight lock serialises same-task
        // DISPATCH but not a replan, so fence the plan revision: if it moved since
        // the snapshot, the grant may have changed under us — drop `guard` (which
        // terminates the just-launched attempt), roll back a checkout this
        // dispatch created (keeping the branch), and REJECT so the keeper
        // re-dispatches against the fresh plan. Only worktree attempts are fenced
        // (a scratch attempt is cwd-confined regardless of a grant change, so it
        // needs no fence).
        if worktree_ctx.is_some() {
            let current_revision = Fleet::bind(store.clone(), fleet_id.clone())
                .view()
                .await
                .map(|v| v.revision)
                .unwrap_or(u64::MAX); // an unreadable plan is treated as changed (fail safe)
            if current_revision != snapshot_revision {
                // Terminate the just-launched attempt. It never ran, so the
                // checkout this dispatch created is still empty and is rolled
                // back; an interrupted attempt's directory keeps its work.
                drop(guard);
                Self::rollback_prepared_checkout(created_cleanup).await;
                return Err(eyre!(
                    "plan revision changed during worktree launch ({snapshot_revision} -> \
                     {current_revision}) for {fleet_id}/{task_id}; re-dispatch against the \
                     fresh grant"
                ));
            }
        }

        let handle = tokio::spawn(async move {
            // `guard` is captured by-move into this future (referenced below),
            // so it is OWNED by the future and dropped with it — including if
            // the future is dropped before its first poll (P1-4a).

            // Per-fleet sem lookup happens INSIDE the guarded future (its await
            // no longer sits between launch and the guard). P2-1: acquire the
            // PER-FLEET permit BEFORE the global one — a task blocked on its
            // fleet's bound must not hold a global slot (head-of-line starving
            // other fleets). Hold BOTH for the whole run.
            let fleet_sem = Self::per_fleet_sem(&per_fleet, &fleet_id, per_fleet_concurrency).await;
            let Ok(_fleet) = fleet_sem.acquire_owned().await else {
                return AttemptOutcome::Aborted {
                    reason: "per-fleet semaphore closed".to_string(),
                };
            };
            let Ok(_global) = global_sem.acquire_owned().await else {
                return AttemptOutcome::Aborted {
                    reason: "global semaphore closed".to_string(),
                };
            };

            let run_clock = clock.clone();
            let outcome = run_attempt(
                store,
                &fleet_id,
                &task_id,
                &attempt_id,
                &task_view,
                &factory,
                &working_dir,
                worktree_ctx.as_ref(),
                deadline,
                owner_epoch,
                escalation_slot,
                tracker,
                reserved_tokens,
                move || (run_clock)(),
            )
            .await;

            // P1-4b: disarm ONLY when the attempt is settled-or-not-ours (see
            // `should_disarm`). A `RecordError` — our own store CAS
            // (`mark_running`/`complete_child`) hit an infra error, so the
            // attempt may still be live and ours — KEEPS the guard armed so
            // `Drop` un-wedges it (and, for a worktree attempt, frees its
            // checkout).
            if should_disarm(&outcome) {
                let worktree = guard.disarm();
                // COMPLETION cleanup: once the task is ACCEPTED, remove every
                // directory of the task but KEEP the `fleet/*` branch — the
                // branch is the deliverable, and it provably holds the verified
                // commit (`run_attempt` committed it before verifying it). In
                // EVERY other case the checkout stays: it may hold the only
                // copy of work that was never committed (see
                // `WorktreeCleanup`), and on `Superseded`/`Aborted` the attempt
                // is not even ours (a newer attempt owns the task).
                if matches!(
                    outcome,
                    AttemptOutcome::Completed {
                        verdict: AcceptanceVerdict::Accepted { .. }
                    }
                ) {
                    if let Some(wt) = worktree {
                        let _ = tokio::task::spawn_blocking(move || {
                            octos_runtime_support::sweep_task_checkouts(
                                &wt.repo_root,
                                &wt.work_root,
                                &wt.stem,
                                None,
                            );
                        })
                        .await;
                    }
                }
            }
            outcome
        });

        Ok(Dispatched {
            launch,
            handle: Some(handle),
        })
    }
}

/// Whether an [`AttemptOutcome`] means the [`LaunchGuard`] should be DISARMED
/// (the attempt is settled or provably not ours, so no drop-cleanup is owed):
///
/// - `Completed` / `Superseded` — the attempt reached a durable terminal state.
/// - `Aborted` — `mark_running` returned `Superseded`, a genuine lost race, so
///   the attempt belongs to someone else.
/// - `Escalated` (PR B) — `record_escalation` settled the attempt
///   NON-terminally (child `Blocked`); it is SETTLED (its lease released, its
///   tokens committed), so the guard must DISARM — a `Drop` `Terminated`
///   completion would double-settle (and would clobber the Blocked child).
///
/// A [`AttemptOutcome::RecordError`] — our own store CAS
/// (`mark_running`/`complete_child`/`record_escalation`) hit an infra error, so
/// the attempt may still be live AND ours — must KEEP the guard armed (returns
/// `false`) so its `Drop` best-effort completes it and can't wedge the child in
/// `Launching` (round-4 P1).
fn should_disarm(outcome: &AttemptOutcome) -> bool {
    matches!(
        outcome,
        AttemptOutcome::Completed { .. }
            | AttemptOutcome::Superseded
            | AttemptOutcome::Aborted { .. }
            | AttemptOutcome::Escalated { .. }
    )
}

/// Drop-guard over the `[launch → complete]` region (P1-4).
///
/// If the in-flight run exits WITHOUT disarming — a panic, a runtime cancel,
/// an early abort (even before the future's first poll, since the guard is
/// captured by the future — P1-4a), or a `RecordError` where our own
/// `complete_child` failed (P1-4b) — it best-effort completes the attempt
/// `Terminated`, so a launched child can never wedge in `Launching`. The
/// store's four-part CAS (fleet + task + attempt + owner-epoch) renders the
/// completion a no-op when the attempt was already settled or superseded.
///
/// **Shutdown residual (P1-4c):** the cleanup is spawned onto the current
/// Tokio runtime via [`tokio::runtime::Handle::try_current`] — so a `Drop`
/// with no runtime (e.g. a synchronous unit test) does not panic. During
/// runtime/process shutdown the in-process cleanup may not run at all (a
/// dropped/never-polled cleanup task, or no runtime). Recovery then falls to
/// BOOT reconciliation: `FleetKernelStore::reconcile` interrupts the stale
/// (foreign-`owner_epoch`) lease on the next boot. That boot-reconcile contract
/// is the owning daemon's (a later wiring PR), not this crate's.
struct LaunchGuard {
    store: Arc<FleetKernelStore>,
    fleet_id: String,
    task_id: String,
    attempt_id: String,
    owner_epoch: u64,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// PR B — the shared escalation slot. On a cancel-drop, if the agent already
    /// recorded an escalation here, the guard settles ESCALATED (child Blocked),
    /// not `Terminated` — so a cancel/timeout can never drop a recorded request.
    escalation: EscalationSlot,
    /// PR B (codex round-3, defect 1) — the SAME token tracker `run_attempt`
    /// handed the agent, so a cancel-drop escalation settle commits the REAL
    /// spend (with the attempt's reserved tokens as a never-zero floor), not 0.
    tracker: Arc<TokenTracker>,
    /// PR B (codex round-4, defect 1) — the attempt's reservation
    /// (`PoolConfig::projected_tokens`), the RELIABLE never-zero escalation floor
    /// on a cancel-drop settle (no fallible store re-fetch).
    reserved_tokens: u64,
    /// The worktree cleanup context when the attempt runs in a git worktree;
    /// `None` for the scratch fallback. Handed back by [`LaunchGuard::disarm`]
    /// for the completion cleanup. An interrupted (armed) drop does NOT use it:
    /// the checkout stays where it is, with whatever work it holds.
    worktree_cleanup: Option<WorktreeCleanup>,
    armed: bool,
}

/// The context needed to free a fleet task's worktree directories while keeping
/// its branch: the canonical repo root, the `fleet-work` containment root (a
/// removal is refused if a directory is not provably under it), the checkout
/// this dispatch created, and the task's `stem` (the name all of its
/// directories start with). Carried by [`LaunchGuard`] and returned by
/// [`LaunchGuard::disarm`] for the completion cleanup, and used for the
/// prep→launch rollback.
///
/// A checkout may hold the ONLY copy of work that was never committed (the
/// agent was cut off, the store failed mid-recovery, a snapshot could not be
/// taken). It is therefore removed in exactly two cases: the task was ACCEPTED,
/// so its branch provably holds the delivered commit; or this dispatch created
/// it empty and no attempt ever ran in it. An interrupted or unaccepted attempt
/// leaves it in place — the next attempt of the generation recovers what it
/// holds, and a dispatch that has nothing to recover from it removes it.
#[derive(Debug, Clone)]
struct WorktreeCleanup {
    repo_root: PathBuf,
    work_root: PathBuf,
    checkout: PathBuf,
    stem: PathBuf,
}

impl LaunchGuard {
    /// Consume the guard on the normal path so its [`Drop`] is a no-op. Returns
    /// the [`WorktreeCleanup`] (if any) so the caller can run the COMPLETION
    /// checkout cleanup itself (remove the checkout, keep the branch) on a
    /// genuinely completed attempt.
    fn disarm(mut self) -> Option<WorktreeCleanup> {
        self.armed = false;
        self.worktree_cleanup.take()
    }
}

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // P1-4c: only spawn if a runtime is in scope. A `Drop` outside any
        // runtime (a sync unit test, or process shutdown) would otherwise
        // PANIC in `tokio::spawn`; here it degrades to boot reconciliation.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                fleet_id = %self.fleet_id, task_id = %self.task_id, attempt_id = %self.attempt_id,
                "fleet worker: drop-guard could not complete the attempt (no runtime); \
                 boot reconciliation will interrupt the stale lease",
            );
            return;
        };
        let store = self.store.clone();
        let tracker = self.tracker.clone();
        let reserved_tokens = self.reserved_tokens;
        let fleet_id = std::mem::take(&mut self.fleet_id);
        let task_id = std::mem::take(&mut self.task_id);
        let attempt_id = std::mem::take(&mut self.attempt_id);
        let owner_epoch = self.owner_epoch;
        let now = (self.clock)();
        // PR B — if the agent recorded an escalation before this run was
        // cancelled, PRECEDENCE goes to the escalation: settle NON-terminally
        // (child Blocked), never `Terminated`. Take it out of the slot so the
        // decision is made synchronously here (no await between the check and
        // the spawn). `record_escalation`'s own four-part CAS no-ops if
        // `run_attempt` already committed it.
        let pending = self
            .escalation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        const INTERRUPTED: &str = "attempt interrupted before completion";
        runtime.spawn(async move {
            // `complete_child`/`record_escalation` both require the attempt to be
            // `Running`. A pre-poll abort leaves it `Launching` (its
            // `mark_running` never ran), so best-effort advance it first.
            // `mark_running` is a CAS (needs Launching + current attempt): it
            // succeeds for a still-Launching attempt, and harmlessly errors for
            // one already Running (the normal interrupted case) or superseded —
            // either way the settle op's own four-part CAS then settles or no-ops.
            let _ = store.mark_running(&task_id, &attempt_id).await;
            if let Some(request) = pending {
                // Cancelled AFTER an escalation was recorded. Settle the REAL
                // tokens the agent spent — read live from the SAME shared tracker
                // `run_attempt` handed the agent (an atomic, always reliable) —
                // with the attempt's RESERVED tokens (threaded in reliably from the
                // pool config, NOT re-fetched) as a never-zero floor, exactly like
                // the normal `run_attempt` escalation path. It is impossible to
                // settle 0 while real tokens were used: a 0-commit here would
                // release the reservation while committing nothing, letting the
                // fresh post-grant attempt double-spend the budget.
                let tracked = tracked_tokens(&tracker);
                let tokens = escalation_tokens_with_floor(tracked, reserved_tokens);
                if let Err(err) = store
                    .record_escalation(
                        &fleet_id,
                        &task_id,
                        &attempt_id,
                        request,
                        tokens,
                        owner_epoch,
                        now,
                    )
                    .await
                {
                    tracing::warn!(
                        %fleet_id, %task_id, %attempt_id, error = %err,
                        "fleet worker: drop-guard escalation settle failed (advisory; recovery reconciles)",
                    );
                }
                return;
            }
            let snapshot = ChildResultSnapshot {
                output: String::new(),
                success: false,
                tokens_used: 0,
                files: Vec::new(),
                error: Some(INTERRUPTED.to_string()),
            };
            if let Err(err) = store
                .complete_child(
                    &fleet_id,
                    &task_id,
                    &attempt_id,
                    AcceptanceVerdict::Terminated {
                        reason: INTERRUPTED.to_string(),
                    },
                    snapshot,
                    0,
                    owner_epoch,
                    now,
                )
                .await
            {
                tracing::warn!(
                    %fleet_id, %task_id, %attempt_id, error = %err,
                    "fleet worker: drop-guard completion failed (advisory; recovery reconciles)",
                );
            }
            // The interrupted attempt's worktree checkout is deliberately LEFT
            // where it is: it may hold uncommitted work (see
            // `WorktreeCleanup`). The next attempt commits what it holds and
            // retires it; a dispatch with nothing to recover from it removes it.
        });
    }
}

#[cfg(test)]
mod t11_pool_pruning_tests {
    use super::*;

    #[tokio::test]
    async fn t11_pool_prunes_idle_per_fleet_and_preflight_entries() {
        let per_fleet = Arc::new(Mutex::new(HashMap::new()));
        for i in 0..64 {
            let sem = FleetWorkerPool::per_fleet_sem(&per_fleet, &format!("fleet-{i}"), 2).await;
            drop(sem);
        }
        let active_a = FleetWorkerPool::per_fleet_sem(&per_fleet, "fleet-live", 2).await;
        let active_b = FleetWorkerPool::per_fleet_sem(&per_fleet, "fleet-live", 2).await;
        assert!(
            Arc::ptr_eq(&active_a, &active_b),
            "concurrent tasks for the same live fleet must share the same semaphore"
        );
        let len = per_fleet.lock().await.len();
        assert!(
            len <= 1,
            "per_fleet map leaked {len} completed fleet semaphores (expected <= 1)"
        );
    }
}
