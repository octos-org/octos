//! Fleet kernel store & per-profile FleetWorkerPool wiring, plan/dispatch/escalation, and settle convergence.

use super::*;

// #1857 PR 5a — fleet worker pool defaults (serve boot). Conservative single-
// host values; not yet operator-configurable (5a is the dispatch backbone, not
// the tuning surface).
/// Max fleet attempts running across ALL fleets and ALL profiles on this host at once.
const FLEET_POOL_GLOBAL_CONCURRENCY: usize = 4;
/// Max fleet attempts running per single fleet at once.
const FLEET_POOL_PER_FLEET_CONCURRENCY: usize = 2;
/// Hard wall-clock ceiling for one attempt's agent run.
const FLEET_POOL_ATTEMPT_DEADLINE_SECS: u64 = 600;
/// Lease TTL stamped at launch. Chosen > the attempt deadline so boot
/// reconciliation reclaims only genuinely-abandoned (crashed-owner) leases, not
/// a healthy in-flight attempt.
const FLEET_POOL_LEASE_TTL_MS: u64 = 900_000;
/// Tokens reserved on the fleet budget at launch (soft admission). #1857 PR 5a
/// fix (MEDIUM): reduced from 50k — that is a whole small goal's budget, so a
/// modestly-budgeted goal would have EVERY task rejected. This is a per-attempt
/// admission estimate, not a hard cap (the attempt's real usage is committed on
/// completion), so a conservative 12k admits many more tasks per budget while
/// still bounding fan-out.
const FLEET_POOL_PROJECTED_TOKENS: u64 = 12_000;

/// #1857 PR 5a fix (HIGH 1) — a fleet worker's shell reach is bounded ONLY by
/// the sandbox (the closed worker tool set is a denylist, not a boundary). Fail
/// closed: the pool must be installed ONLY when the configured sandbox
/// constructs a REAL isolating backend — never [`NoSandbox`], which a disabled
/// sandbox (or `Auto` finding no backend on this host) yields and which would
/// give the worker unbounded network/host reach. Returns whether `sandbox_cfg`
/// yields real isolation.
///
/// [`NoSandbox`]: octos_agent::sandbox::NoSandbox
fn fleet_sandbox_is_isolating(sandbox_cfg: &octos_agent::sandbox::SandboxConfig) -> bool {
    let sandbox = octos_agent::sandbox::create_sandbox(sandbox_cfg);
    // A refusing resolution (explicit mode unhonorable on this host, or
    // sandbox.fail_closed with no backend) is fail-closed but useless to a
    // pool: every worker command would refuse. Treat it like a missing
    // backend — the pool is not installed — matching the pre-refusal
    // behaviour where these configs resolved to `NoSandbox` and were caught
    // by `is_noop()`.
    !sandbox.is_noop() && sandbox.refusal().is_none()
}

/// Whether the resolved sandbox backend can run the fleet WORKTREE flow (§5):
/// grant a `FsGrant::Host` worker FULL daemon-user FS write together with the
/// reads git needs, AND run the POSIX sh strings the flow feeds the worker.
/// Computed from the base sandbox's `supports_repo_git_write()` AND
/// `runs_posix_sh()`: the write capability is `true` for bwrap and macOS,
/// `false` for docker, Landlock, AppContainer, and no sandbox; the sh
/// capability keeps a future full-FS backend that wraps `cmd /C` from
/// degrading every worktree attempt into empty-branch rejections (#2707 — the
/// populate/commit commands are POSIX sh, see `octos-core`'s `git_worktree`).
/// When either is `false`, the pool falls back to a scratch workspace for every
/// task (a worktree worker whose `git commit` can't reach `<repo>/.git` would
/// lose its deliverable when the checkout is removed). Threaded into
/// `PoolConfig.repo_git_write_supported`.
fn fleet_sandbox_supports_worktree(sandbox_cfg: &octos_agent::sandbox::SandboxConfig) -> bool {
    let sandbox = octos_agent::sandbox::create_sandbox(sandbox_cfg);
    sandbox.supports_repo_git_write() && sandbox.runs_posix_sh()
}

impl InProcessAgentOrchestrator {
    pub fn set_fleet_store(&self, store: FleetKernelStore) {
        let mut state = self.state();
        state.fleet_store = Some(store);
    }

    /// Install the host-wide fleet worker pool settings (shared fleet store,
    /// owner epoch, and ONE shared host concurrency semaphore) at serve boot so
    /// startup, lazily bootstrapped, and live-reloaded `ProfileRuntime`s all
    /// register pools sharing the single host-wide worker limit.
    pub fn configure_fleet_pool_host(&self, store: FleetKernelStore, owner_epoch: u64) {
        let mut state = self.state();
        state.fleet_pool_host = Some(FleetPoolHostConfig {
            store: Arc::new(store),
            host_semaphore: Arc::new(tokio::sync::Semaphore::new(FLEET_POOL_GLOBAL_CONCURRENCY)),
            owner_epoch,
        });
    }

    /// Build and register (or replace) the [`FleetWorkerPool`] for `rt` using
    /// the host-wide shared semaphore configured by [`Self::configure_fleet_pool_host`].
    /// No-op when fleet dispatch is not configured on this host; unregisters
    /// any stale pool if the profile's reloaded sandbox is no longer isolating.
    pub fn ensure_fleet_pool_for_profile(&self, rt: &crate::runtime::ProfileRuntime) {
        let Some(host) = self.state().fleet_pool_host.clone() else {
            return;
        };
        // PR-3 requires a network-isolated sandbox: the worker tool set is a
        // denylist, not a boundary, so the shell's reach is bounded only by the
        // sandbox. Base the sandbox on the profile default with network OFF;
        // PR A re-enables raw egress PER-ATTEMPT only for a `Full` network
        // grant (see the factory closure below). `None`/`Hosts` keep it off
        // (`Hosts` is enforced by the granted web tools, not raw egress).
        let mut sandbox_cfg = rt.default_sandbox.clone();
        sandbox_cfg.allow_network = false;
        // #1857 PR 5a fix (HIGH 1) — FAIL CLOSED: install the pool ONLY when
        // the sandbox is a REAL isolating backend. Leave the pool unset so
        // goal_dispatch cleanly reports "unavailable" instead of running a
        // fleet worker unsandboxed.
        if !fleet_sandbox_is_isolating(&sandbox_cfg) {
            self.unregister_fleet_pool(&rt.profile_id);
            tracing::error!(
                keeper_profile = %rt.profile_id,
                sandbox_mode = ?sandbox_cfg.mode,
                "fleet dispatch disabled for profile: no network-isolating sandbox available \
                 (requires a real backend: bwrap / macos / docker). goal_dispatch \
                 will report the pool unavailable."
            );
            return;
        }
        // §5 gate condition 3: compute the repo-`.git`-write capability BEFORE
        // the factory closure moves `sandbox_cfg` in.
        let repo_git_write_supported = fleet_sandbox_supports_worktree(&sandbox_cfg);
        let sandbox_factory: octos_fleet_worker::SandboxFactory = Arc::new(
            move |_cwd: &std::path::Path, grant: octos_fleet_worker::SandboxGrant| {
                let mut cfg = sandbox_cfg.clone();
                cfg.allow_network = grant.allow_network;
                cfg.repo_git_write = grant.repo_git_dir;
                // #1976 — fold the per-path SHELL write fence onto the base
                // config. macOS enforces it as SBPL regex rules; bwrap/docker
                // degrade the workspace to read-only for the shell (warned in
                // create_sandbox). Deny-wins with the file tools' own fence.
                cfg.write_allow_globs = grant.write_allow_globs;
                Arc::<dyn octos_agent::sandbox::Sandbox>::from(
                    octos_agent::sandbox::create_sandbox(&cfg),
                )
            },
        );
        // #1976 — the `[denied]` write-grant violation sink: a fenced worker's
        // refused write is returned to the model by the tool AND recorded here
        // as a durable `[denied]`-class finding on the offending task's goal
        // ledger. Detached to the blocking pool (sqlite I/O) so a rare
        // violation never stalls the worker's async turn.
        let denial_data_dir = rt.data_dir.clone();
        let denial_profile_id = rt.profile_id.clone();
        let orchestrator = self.clone();
        let violation_sink: octos_agent::tools::write_grant::WriteGrantViolationSink = Arc::new(
            move |v: octos_agent::tools::write_grant::WriteGrantViolation| {
                let data_dir = denial_data_dir.clone();
                let profile_id = denial_profile_id.clone();
                let orch = orchestrator.clone();
                let record = move || {
                    orch.record_fleet_write_grant_denial(
                        &data_dir,
                        &profile_id,
                        &v.workspace,
                        &v.detail,
                    );
                };
                match tokio::runtime::Handle::try_current() {
                    Ok(handle) => {
                        handle.spawn_blocking(record);
                    }
                    Err(_) => record(),
                }
            },
        );
        let factory = Arc::new(
            octos_fleet_worker::AgentFactory::new(
                rt.llm.clone(),
                rt.memory.clone(),
                sandbox_factory,
            )
            .with_violation_sink(violation_sink),
        );
        let cfg = octos_fleet_worker::PoolConfig {
            global_concurrency: FLEET_POOL_GLOBAL_CONCURRENCY,
            per_fleet_concurrency: FLEET_POOL_PER_FLEET_CONCURRENCY,
            deadline: std::time::Duration::from_secs(FLEET_POOL_ATTEMPT_DEADLINE_SECS),
            owner_epoch: host.owner_epoch,
            lease_ttl_ms: FLEET_POOL_LEASE_TTL_MS,
            projected_tokens: FLEET_POOL_PROJECTED_TOKENS,
            // Each attempt gets its own `<profile_data_dir>/fleet-work/<fleet>/<task>` cwd.
            workspace_root: rt.data_dir.join("fleet-work"),
            // Bind this pool strictly to its owning ProfileRuntime.
            keeper_profile_id: rt.profile_id.clone(),
            repo_git_write_supported,
        };
        let pool = octos_fleet_worker::FleetWorkerPool::with_shared_global_semaphore(
            Arc::clone(&host.store),
            factory,
            cfg,
            Arc::new(|| chrono::Utc::now().timestamp_millis().max(0) as u64),
            Arc::clone(&host.host_semaphore),
        );
        self.register_fleet_pool(rt.profile_id.clone(), Arc::new(pool), rt.data_dir.clone());
        tracing::info!(
            keeper_profile = %rt.profile_id,
            "fleet worker pool registered for profile (goal keeper dispatch enabled)"
        );
    }

    /// Remove a profile's [`FleetWorkerPool`] and ledger data directory when
    /// the profile runtime is invalidated or deleted so stale provider/sandbox
    /// handles are never reused.
    pub fn unregister_fleet_pool(&self, profile_id: &str) {
        let mut state = self.state();
        state.fleet_pools.remove(profile_id);
        state.fleet_ledger_data_dirs.remove(profile_id);
        if state.default_fleet_profile_id.as_deref() == Some(profile_id) {
            state.default_fleet_profile_id = state.fleet_pools.keys().next().cloned();
        }
    }

    /// The installed fleet-kernel store, cloned out of the lock (`Arc`
    /// internals → cheap). `None` on boot paths without a fleet kernel. The
    /// symmetric read accessor to [`Self::set_fleet_store`] (mirrors the
    /// `supervisor_store` pair); the drain loop owns its own store clone — live
    /// readers are the goal↔fleet binding paths below and the serve-boot
    /// readers (PR 5a worker-pool install; PR 4b re-seed rehydration).
    pub fn fleet_store(&self) -> Option<FleetKernelStore> {
        self.state().fleet_store.clone()
    }

    /// #1857 PR 5a / T-22 — register a per-profile live [`FleetWorkerPool`]
    /// and its goal-ledger data directory for `profile_id` (each
    /// `ProfileRuntime` owns its own LLM, episodic memory, sandbox, and data
    /// dir instead of sharing one hardcoded keeper profile).
    pub fn register_fleet_pool(
        &self,
        profile_id: impl Into<String>,
        pool: Arc<FleetWorkerPool>,
        ledger_data_dir: std::path::PathBuf,
    ) {
        let profile_id = profile_id.into();
        let mut state = self.state();
        let should_default =
            state.default_fleet_profile_id.is_none() || profile_id == octos_core::MAIN_PROFILE_ID;
        state.fleet_pools.insert(profile_id.clone(), pool);
        state
            .fleet_ledger_data_dirs
            .insert(profile_id.clone(), ledger_data_dir);
        if should_default {
            state.default_fleet_profile_id = Some(profile_id);
        }
    }

    /// Look up the [`FleetWorkerPool`] registered for `profile_id`.
    /// Never falls back across different tenant profiles so a goal on profile B
    /// cannot silently run on profile A's LLM/sandbox.
    pub fn fleet_pool_for_profile(&self, profile_id: &str) -> Option<Arc<FleetWorkerPool>> {
        self.state().fleet_pools.get(profile_id).cloned()
    }

    /// True when at least one profile has an active [`FleetWorkerPool`] wired.
    pub fn has_any_fleet_pool(&self) -> bool {
        !self.state().fleet_pools.is_empty()
    }

    /// #1857 PR 5a — install a live fleet worker pool under its own
    /// `pool.keeper_profile_id()`. Mirrors [`Self::set_fleet_store`]; `None`
    /// on the chat/gateway boot paths (no fleet kernel) and in unit tests that
    /// don't dispatch.
    pub fn set_fleet_pool(&self, pool: Arc<FleetWorkerPool>) {
        let profile_id = pool.keeper_profile_id().to_string();
        let mut state = self.state();
        let should_default =
            state.default_fleet_profile_id.is_none() || profile_id == octos_core::MAIN_PROFILE_ID;
        state.fleet_pools.insert(profile_id.clone(), pool);
        if should_default {
            state.default_fleet_profile_id = Some(profile_id);
        }
    }

    /// The default installed fleet worker pool (`Arc` clone out of the lock).
    /// Prefer [`Self::fleet_pool_for_profile`] whenever a `profile_id` is known.
    pub fn fleet_pool(&self) -> Option<Arc<FleetWorkerPool>> {
        let state = self.state();
        if let Some(default_id) = state.default_fleet_profile_id.as_deref()
            && let Some(pool) = state.fleet_pools.get(default_id)
        {
            return Some(Arc::clone(pool));
        }
        state.fleet_pools.values().next().cloned()
    }

    /// #1865/#1964 — install the default keeper profile's data dir for
    /// fleet-driven goal-ledger syncs. Prefer [`Self::register_fleet_pool`] in
    /// multi-profile serve boots.
    pub fn set_fleet_ledger_data_dir(&self, data_dir: std::path::PathBuf) {
        let mut state = self.state();
        if let Some(default_id) = state.default_fleet_profile_id.clone() {
            state
                .fleet_ledger_data_dirs
                .insert(default_id, data_dir.clone());
        }
        state.fleet_ledger_data_dir = Some(data_dir);
    }

    /// Look up the goal-ledger data dir for `profile_id`, falling back to the
    /// legacy single-profile `fleet_ledger_data_dir` only when no per-profile
    /// dirs are registered.
    pub(crate) fn fleet_ledger_data_dir_for_profile(
        &self,
        profile_id: &str,
    ) -> Option<std::path::PathBuf> {
        let state = self.state();
        if let Some(dir) = state.fleet_ledger_data_dirs.get(profile_id) {
            return Some(dir.clone());
        }
        if state.fleet_ledger_data_dirs.is_empty() {
            return state.fleet_ledger_data_dir.clone();
        }
        None
    }

    /// The default keeper profile's data dir for fleet-driven ledger syncs (see
    /// [`Self::set_fleet_ledger_data_dir`]); `None` when never wired.
    #[allow(dead_code)]
    pub(crate) fn fleet_ledger_data_dir(&self) -> Option<std::path::PathBuf> {
        let state = self.state();
        if let Some(default_id) = state.default_fleet_profile_id.as_deref()
            && let Some(dir) = state.fleet_ledger_data_dirs.get(default_id)
        {
            return Some(dir.clone());
        }
        state.fleet_ledger_data_dir.clone()
    }

    /// #1857 PR 4a — drain the fleet outbox once against this orchestrator's
    /// continuation scheduler. Thin wrapper over the singleton-free core
    /// [`crate::autonomy::fleet_wake::drain_fleet_outbox_once`]: it supplies a
    /// `commit_wake` closure that takes the `StdMutex` guard **only** for the
    /// synchronous enqueue + durable persist, so the core's async store I/O
    /// never runs under the guard.
    ///
    /// The wake rides the SAME durable-persist path as `peer_send_input`
    /// (`persist_continuation_queued_checked` + rollback on failure): the core
    /// acks the outbox event ONLY when the continuation is
    /// [`WakeCommit::Durable`](crate::autonomy::fleet_wake::WakeCommit::Durable) — i.e.
    /// persisted to the supervisor store (so it is restored on restart), or a
    /// duplicate of an already-recorded occurrence. No store (in-memory serve)
    /// or a persist error yields `NotDurable`, so the event is left for
    /// redelivery rather than acking a wake that a crash could lose. Returns the
    /// number of outbox events acked.
    pub(crate) async fn drain_fleet_outbox(&self, store: &FleetKernelStore) -> eyre::Result<usize> {
        // #1973 fix D — consume any boot-resume wakes whose durable persist
        // failed: this tick IS their one bounded retry.
        self.retry_stashed_fleet_wakes();
        crate::autonomy::fleet_wake::drain_fleet_outbox_once(
            store,
            now_ms_u64,
            crate::autonomy::fleet_wake::FLEET_WAKE_MAX_BATCH,
            |req| self.commit_fleet_keeper_wake(req),
        )
        .await
    }

    /// #1973 fix D — stash a boot-resume keeper wake whose durable persist
    /// failed (and was rolled back), for ONE bounded retry on the next
    /// fleet-outbox drain tick. Before this, such a wake was dropped with no
    /// retry at all: the fleet stayed `Ready` with no keeper wake for the
    /// whole boot even when the persist failure was transient.
    pub(crate) fn stash_fleet_wake_retry(&self, request: MasterContinuationRequest) {
        lock_unpoisoned(&self.shared.fleet_wake_retry).push(request);
    }

    /// #1973 fix D — re-attempt every stashed boot-resume wake ONCE through
    /// the same durable-commit gate ([`Self::commit_fleet_keeper_wake`]),
    /// returning how many committed durably. The stash is drained up front and
    /// a failed re-attempt is NEVER re-queued — one retry, bounded and honest:
    /// a wake whose persist fails twice is lost for THIS boot (loud warn
    /// below; the fleet stays Ready with no keeper wake until the next fleet
    /// event or a restart re-runs the boot-resume pass, which re-derives the
    /// wake from the store). The ~3s gap to the next drain tick is the
    /// backoff — long enough for a transient I/O condition (fsync pressure,
    /// disk-full-then-freed) to clear, with no sleep on the boot path.
    pub(crate) fn retry_stashed_fleet_wakes(&self) -> usize {
        let stashed: Vec<MasterContinuationRequest> = {
            let mut retry = lock_unpoisoned(&self.shared.fleet_wake_retry);
            std::mem::take(&mut *retry)
        };
        if stashed.is_empty() {
            return 0;
        }
        let mut committed = 0usize;
        for request in stashed {
            let dedupe_key = request.dedupe_key.clone();
            match self.commit_fleet_keeper_wake(request) {
                crate::autonomy::fleet_wake::WakeCommit::Durable => {
                    committed += 1;
                    tracing::info!(
                        dedupe_key = ?dedupe_key,
                        "fleet boot-resume wake retry committed durably"
                    );
                }
                crate::autonomy::fleet_wake::WakeCommit::NotDurable => tracing::warn!(
                    dedupe_key = ?dedupe_key,
                    "fleet boot-resume wake retry FAILED to persist; dropping it for this boot \
                     — the fleet stays Ready with no keeper wake until the next fleet event or \
                     a restart re-runs boot-resume"
                ),
            }
        }
        committed
    }

    /// The durable-commit half of [`Self::drain_fleet_outbox`]: enqueue the
    /// keeper wake and report whether it is durably recorded (the ack gate).
    /// Locks the runtime state ONLY for this synchronous enqueue + persist.
    ///
    /// Durability requires a supervisor store — with none, nothing is durable,
    /// so BOTH a fresh `Queued` continuation AND a redelivery that collapses to
    /// `Duplicate` return `NotDurable` (the outbox event is then left for
    /// redelivery rather than acking a wake a crash could lose). With a store, a
    /// `Queued` continuation is durable once persisted (a persist error rolls
    /// the enqueue back, so it could not later surface as a `Duplicate`), and a
    /// `Duplicate` means the occurrence is already durably queued → `Durable`.
    pub(crate) fn commit_fleet_keeper_wake(
        &self,
        request: MasterContinuationRequest,
    ) -> crate::autonomy::fleet_wake::WakeCommit {
        use crate::autonomy::fleet_wake::WakeCommit;
        let mut state = self.state();
        // Same gate for both arms: a duplicate is only durable if a store exists
        // to have persisted the original occurrence (codex P1).
        let has_store = state.supervisor_store.is_some();
        match state.continuations.enqueue(request) {
            MasterContinuationEnqueueOutcome::Duplicate { .. } if has_store => WakeCommit::Durable,
            // No store → the pending occurrence is in-memory only, NOT durable.
            MasterContinuationEnqueueOutcome::Duplicate { .. } => WakeCommit::NotDurable,
            MasterContinuationEnqueueOutcome::Queued(continuation) => {
                match persist_continuation_queued_checked(&mut state, &continuation) {
                    // Persisted to the durable store → survives a restart.
                    Ok(()) if has_store => WakeCommit::Durable,
                    // No supervisor store: in-memory only, NOT durable — do not
                    // ack (leave the event for redelivery).
                    Ok(()) => WakeCommit::NotDurable,
                    Err(err) => {
                        tracing::error!(
                            ?err,
                            "fleet keeper wake durable persist failed; rolling back enqueue"
                        );
                        cancel_pending_continuation(&mut state, &continuation.dedupe_key);
                        WakeCommit::NotDurable
                    }
                }
            }
        }
    }

    /// #1857 PR 5a fix (H3, codex round 3) — the ONE gate for binding a goal's
    /// fleet: validate `fleet_id` belongs to this goal
    /// ([`Self::fleet_belongs_to_goal`]: controller == the SCOPED goal key AND
    /// profile == the goal's profile) and ONLY THEN [`Fleet::bind`] it. Every
    /// path that acts on `goal.fleet_id` (goal_plan's already-planned fast path,
    /// goal_dispatch, goal_get's snapshot) routes through here, so no path can
    /// ever bind — or read/mutate/complete-from — a fleet that isn't the goal's.
    pub(super) async fn resolve_owned_fleet(
        store: Arc<FleetKernelStore>,
        fleet_id: &str,
        expected_controller: &SessionKey,
        expected_profile: &str,
    ) -> Result<Fleet, String> {
        Self::fleet_belongs_to_goal(&store, fleet_id, expected_controller, expected_profile)
            .await?;
        Ok(Fleet::bind(store, fleet_id))
    }

    /// The `fleet_id` currently BOUND to `controller`'s goal, or `None` if no
    /// goal is set for that key. `controller` is the fleet's
    /// `controller_session_key`, which `goal_plan` binds to the SCOPED goal key
    /// — the same key the goals map is keyed by — so this is a direct lookup
    /// (never re-scope an already-scoped key).
    ///
    /// The fleet boot-resume pass uses this to skip an ORPHANED fleet: a
    /// `goal_clear` removes a goal WITHOUT terminalizing its fleet, and a
    /// re-plan rebinds the controller to a fresh fleet — in both cases the
    /// keeper's `goal_dispatch` resolves ONLY the current goal's fleet (see
    /// [`Self::resolve_owned_fleet`]), so a superseded fleet has no keeper to
    /// drive it and waking it is useless (and would surface stale metadata).
    pub(crate) fn goal_bound_fleet_id(&self, controller: &SessionKey) -> Option<String> {
        self.state()
            .goals
            .get(controller)
            .and_then(|goal| goal.fleet_id.clone())
    }

    /// #1935 codex round 5 — bind a just-created fleet to the goal that was
    /// snapshotted BEFORE the async fleet creation. `model_create_fleet_plan`
    /// awaits `Fleet::create` between its goal snapshot and this bind; a goal
    /// cleared+recreated (or otherwise user-mutated — the revision catches a
    /// same-id edit) in that window must NOT receive the fleet. Pre-fix the
    /// bind blindly attached the fleet to whichever goal occupied the key,
    /// handing the replacement a plan decomposed from a DIFFERENT objective.
    ///
    /// On refusal the just-created fleet stays UNBOUND and is inert:
    /// `goal_dispatch` resolves the fleet exclusively through `goal.fleet_id`
    /// (see [`Self::resolve_owned_fleet`]), so an unbound fleet can never
    /// dispatch tasks or wake a keeper — the same benign-orphan class as the
    /// H3 uuid-collision note in `model_create_fleet_plan`. Cancelling the
    /// orphan is another lane's API and is deliberately NOT attempted here;
    /// the keeper simply re-runs `goal_plan` against the current goal.
    ///
    /// #1935 codex round 6 — `expected_fleet_id` is a CAS on the binding
    /// itself: the goal's CURRENT `fleet_id` must equal the pre-await
    /// snapshot's value (normally `None`; a legitimate re-bind passes the
    /// existing id). Two `goal_plan` calls racing in one parallel batch both
    /// snapshot `fleet_id = None` at the same revision and both create
    /// distinct UUID fleets; the first bind neither bumps the revision nor
    /// was occupancy checked, so the second silently OVERWROTE the first
    /// binding (orphaning a "successfully planned" fleet and violating the
    /// tool's documented idempotency). With the CAS the second caller loses
    /// cleanly with the same re-run error.
    pub(super) fn bind_fleet_to_goal(
        &self,
        key: &SessionKey,
        expected_goal_id: &str,
        expected_revision: u64,
        expected_fleet_id: Option<&str>,
        fleet_id: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        let mut state = self.state();
        let refusal = match state.goals.get_mut(key) {
            None => Some(("cleared", String::new(), 0_u64)),
            Some(goal)
                if goal.goal_id != expected_goal_id || goal.revision != expected_revision =>
            {
                Some(("replaced or mutated", goal.goal_id.clone(), goal.revision))
            }
            Some(goal) if goal.fleet_id.as_deref() != expected_fleet_id => Some((
                "bound to another fleet (concurrent goal_plan)",
                goal.goal_id.clone(),
                goal.revision,
            )),
            Some(goal) => {
                goal.fleet_id = Some(fleet_id.to_owned());
                goal.updated_at_ms = now_ms as i64;
                let snapshot = goal.clone();
                persist_goal_state(&state, key, &snapshot, false);
                None
            }
        };
        if let Some((how, current_goal_id, current_revision)) = refusal {
            tracing::warn!(
                fleet_id = %fleet_id,
                expected_goal_id = %expected_goal_id,
                expected_revision,
                current_goal_id = %current_goal_id,
                current_revision,
                "goal_plan bind refused: goal was {how} during planning — the \
                 unbound fleet is inert (goal_dispatch resolves via goal.fleet_id)"
            );
            return Err("goal changed during planning — re-run goal_plan".to_owned());
        }
        Ok(())
    }

    pub(super) fn keeper_fleet_id(
        &self,
        key: &SessionKey,
        profile_id: &str,
        pool: Option<&Arc<FleetWorkerPool>>,
        what: &str,
        no_fleet: &str,
    ) -> Result<String, String> {
        let state = self.state();
        let goal = keeper_goal(&state, key, profile_id, pool, what)?;
        goal.fleet_id.clone().ok_or_else(|| no_fleet.to_owned())
    }

    pub(super) async fn owned_fleet(
        &self,
        fleet_id: &str,
        key: &SessionKey,
        profile_id: &str,
    ) -> Result<Fleet, String> {
        let Some(store) = self.fleet_store() else {
            return Err("fleet kernel store is not available".to_owned());
        };
        Self::resolve_owned_fleet(Arc::new(store), fleet_id, key, profile_id).await
    }

    /// #1857 PR 5a — `goal_plan` tool: lazily create the durable fleet this goal
    /// drives and decompose the objective onto `tasks`. Idempotent — a goal that
    /// already has a `fleet_id` returns "already planned" rather than recreating
    /// the fleet. Binds the fleet's `controller_session_key` to the SCOPED goal
    /// key (MANDATORY for the `ChildDone` wake round-trip: the wake targets
    /// `controller.to_string()`) and stamps the controller workspace root
    /// captured at turn start — refusing to create a fleet without it, which
    /// would be un-rehydratable after a restart.
    pub(crate) async fn model_create_fleet_plan(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        tasks: Vec<TaskSpec>,
        registry_credentials_allowed: bool,
        now_ms: u64,
    ) -> Result<Value, String> {
        if tasks.is_empty() {
            return Err("goal_plan requires at least one task".to_owned());
        }
        if !registry_credentials_allowed
            && tasks
                .iter()
                .any(|task| task.grant.cargo_registry_credentials)
        {
            return Err(
                "cargo registry credential delegation requires DangerFullAccess on the keeper"
                    .to_owned(),
            );
        }
        // The tool passes the PLAIN wire key; re-scope to THIS folder's goal
        // (mirrors `model_transition_goal`).
        let key = self.scoped_goal_key(session_id);
        // #1857 PR 5a fix (HIGH 4) — the pool binds ONE keeper profile; a goal
        // on a different profile must NOT run its tasks on this pool's
        // model/sandbox (its completion wake would return to the OTHER profile).
        // Captured before the state lock (`fleet_pool` takes its own lock); also
        // carries the per-task token projection for the MEDIUM warning below.
        let pool = self.fleet_pool_for_profile(profile_id);
        let (
            existing_fleet,
            root,
            workspace_has_runtime_hint,
            objective,
            token_budget,
            goal_id,
            goal_revision,
        ) = {
            let state = self.state();
            let goal = keeper_goal(&state, &key, profile_id, pool.as_ref(), "fleet dispatch is")?;
            (
                goal.fleet_id.clone(),
                goal.controller_workspace_root.clone(),
                goal.controller_workspace_has_runtime_hint,
                goal.objective.clone(),
                goal.token_budget,
                goal.goal_id.clone(),
                // #1935 codex round 5 — snapshot the revision alongside the id
                // so the post-await bind can refuse a goal replaced (or user-
                // mutated) during fleet creation.
                goal.revision,
            )
        };
        if let Some(fleet_id) = existing_fleet.as_deref() {
            // #1857 PR 5a fix (H3, codex round 3) — validate the existing binding
            // belongs to this goal before returning it: never surface a foreign
            // fleet id from a stale/corrupt `goal.fleet_id`.
            let Some(store) = self.fleet_store() else {
                return Err(
                    "fleet kernel store is not available (serve boot did not open it)".to_owned(),
                );
            };
            Self::resolve_owned_fleet(Arc::new(store), fleet_id, &key, profile_id).await?;
            return Ok(json!({
                "status": "already_planned",
                "fleet_id": fleet_id,
            }));
        }
        let Some(root) = root else {
            // The old message said "create the plan on a live session", which
            // sends the reader to check session liveness — never the cause. The
            // binding is captured under `if let Some(goal_ctx) = goal_context`
            // (ui_protocol, "THE LOAD-BEARING SEAM"), so ONLY a goal turn
            // captures it. An interactive turn never does, which means calling
            // `goal_plan` straight from chat fails here 100% of the time no
            // matter how live the session is. Name the real precondition and the
            // actual remedy.
            return Err(
                "workspace root not resolved for this goal, so `goal_plan` cannot run here. \
                 The controller root is captured at GOAL-TURN start (it is required so a \
                 fleet-completion wake can rehydrate the keeper after a restart), and an \
                 INTERACTIVE turn never captures it — so calling `goal_plan` directly from \
                 chat always fails, however live the session is. Start the goal instead \
                 (`session/goal/set`, or `/goal` in the TUI) and let the keeper call \
                 `goal_plan` on its own turn."
                    .to_owned(),
            );
        };
        let Some(store) = self.fleet_store() else {
            return Err(
                "fleet kernel store is not available (serve boot did not open it)".to_owned(),
            );
        };
        let store = Arc::new(store);
        // #1857 PR 5a fix (H3, codex round 2) — GLOBALLY-UNIQUE fleet id. The
        // goal id is a REUSED sequence (`goal_NN`): after `goal_clear` + restart,
        // `next_goal_seq` is rebuilt only from SURVIVING goals, so a new goal can
        // take the same `goal_NN` a cleared goal once held. A deterministic
        // `fleet_id == goal_id` would then collide with the cleared goal's
        // orphaned fleet and re-attach an UNRELATED fleet (wrong controller /
        // profile / root) — dispatching its tasks and waking the WRONG keeper. A
        // uuid suffix makes the id globally unique, so a re-plan across the crash
        // window at worst orphans a never-dispatched fleet (benign) and NEVER
        // rebinds a foreign one. Idempotency for THIS goal is preserved by the
        // `goal.fleet_id.is_some()` early return above (already planned → bind).
        let fleet_id = format!("{goal_id}-{}", uuid::Uuid::now_v7());
        let budget = FleetBudget {
            token_budget,
            tokens_reserved: 0,
            tokens_committed: 0,
            hard: false,
        };
        let task_count = tasks.len();
        Fleet::create_with_workspace_provenance(
            store.clone(),
            fleet_id.clone(),
            // The SCOPED controller session key — the wake round-trip target.
            key.clone(),
            Some(root),
            workspace_has_runtime_hint,
            profile_id,
            budget,
            objective,
            tasks,
            now_ms,
        )
        .await
        .map_err(|e| format!("failed to create fleet plan: {e}"))?;
        // Stash the binding on the goal record (single-lock RMW; persist).
        // #1935 codex round 5/6 — guarded: the goal snapshotted BEFORE the
        // `Fleet::create` await must still occupy the key AND still carry the
        // snapshot's fleet binding (None here — the already-planned early
        // return above fired otherwise), or the bind is refused and the tool
        // errors (see `bind_fleet_to_goal`).
        self.bind_fleet_to_goal(
            &key,
            &goal_id,
            goal_revision,
            existing_fleet.as_deref(),
            &fleet_id,
            now_ms,
        )?;
        tracing::info!(
            session = %session_id,
            fleet_id = %fleet_id,
            tasks = task_count,
            "goal keeper created a fleet plan via goal_plan tool"
        );
        let mut result = json!({
            "status": "planned",
            "fleet_id": fleet_id,
            "tasks": task_count,
        });
        // #1857 PR 5a fix (MEDIUM) — warn when the goal's WHOLE token budget
        // can't fund even one task: every launch would be RejectedBudgetExceeded,
        // so goal_dispatch would otherwise report a silent no-op. Surface it at
        // plan time so the keeper (or user) raises the budget first.
        if let Some(pool) = &pool {
            let projected = pool.projected_tokens();
            if token_budget < projected {
                result["budget_warning"] = json!(format!(
                    "goal token budget {token_budget} is below the per-task projection \
                     {projected}; tasks will be rejected for budget until the budget is raised"
                ));
            }
        }
        Ok(result)
    }

    /// #1857 PR 5a — `goal_dispatch` tool: launch every ready task of this
    /// goal's fleet onto the live worker pool. Each `pool.dispatch` auto-appends
    /// the `ChildDone` wake on completion (no extra wiring). Errors when the goal
    /// has no fleet yet (`goal_plan` first) or the pool/store is unset.
    pub(crate) async fn model_dispatch_fleet(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        now_ms: u64,
    ) -> Result<Value, String> {
        let key = self.scoped_goal_key(session_id);
        // #1857 PR 5a fix (HIGH 4) — fetch the pool BEFORE the state lock so its
        // bound keeper profile can fence a cross-profile goal (mirrors
        // `model_create_fleet_plan`), then reuse the same handle to dispatch.
        let pool = self.fleet_pool_for_profile(profile_id);
        let fleet_id = self.keeper_fleet_id(
            &key,
            profile_id,
            pool.as_ref(),
            "fleet dispatch is",
            "this goal has no fleet plan yet — call goal_plan first",
        )?;
        let Some(pool) = pool else {
            return Err(
                "fleet worker pool is not available (serve boot did not build it)".to_owned(),
            );
        };
        // #1857 PR 5a fix (H3) — validate + bind through the ONE ownership gate:
        // a stale/foreign binding must never dispatch someone else's tasks or
        // wake the wrong controller.
        let fleet = self.owned_fleet(&fleet_id, &key, profile_id).await?;
        let ready = fleet
            .ready_tasks(now_ms)
            .await
            .map_err(|e| format!("failed to resolve ready tasks: {e}"))?;
        let mut dispatched = Vec::new();
        let mut rejected = Vec::new();
        for task_id in ready {
            match pool.dispatch(&fleet_id, &task_id).await {
                // Launch-and-return: the detached background run drives the
                // attempt + appends the wake. #1865 — the JoinHandle is no
                // longer DROPPED: the settle monitor awaits it and reconciles
                // the goal the moment the attempt settles, so a fully-succeeded
                // (or terminally-failed) fleet converges its goal WITHOUT the
                // keeper model ever calling goal_get.
                Ok(d) => match d.launch {
                    LaunchOutcome::Launched { attempt_id } => {
                        self.spawn_fleet_settle_monitor(&key, profile_id, &fleet_id, d.handle);
                        dispatched.push(json!({
                            "task_id": task_id,
                            "attempt_id": attempt_id,
                        }));
                    }
                    other => rejected.push(json!({
                        "task_id": task_id,
                        "reason": format!("{other:?}"),
                    })),
                },
                Err(e) => rejected.push(json!({
                    "task_id": task_id,
                    "error": e.to_string(),
                })),
            }
        }
        // #1857 PR 5a fix (MEDIUM) — surface the dispatch outcome so a
        // budget-starved fleet is NOT reported as a silent success: the keeper
        // sees explicit counts and, when launches were rejected for budget, a
        // clear `budget_exhausted` flag + summary telling it to raise the budget.
        let dispatched_count = dispatched.len();
        let rejected_count = rejected.len();
        let budget_label = format!("{:?}", LaunchOutcome::RejectedBudgetExceeded);
        let budget_rejected = rejected
            .iter()
            .filter(|r| r.get("reason").and_then(|v| v.as_str()) == Some(budget_label.as_str()))
            .count();
        let mut result = json!({
            "fleet_id": fleet_id,
            "dispatched": dispatched,
            "rejected": rejected,
            "dispatched_count": dispatched_count,
            "rejected_count": rejected_count,
        });
        if budget_rejected > 0 {
            result["budget_exhausted"] = json!(true);
            result["summary"] = json!(format!(
                "{dispatched_count} task(s) launched, {budget_rejected} rejected: fleet token \
                 budget exhausted — raise the goal budget to launch the remaining task(s)"
            ));
        }
        Ok(result)
    }

    /// PR B — `goal_grant` tool: APPROVE a worker's mid-task escalation. The
    /// keeper widens the blocked task's [`WorkerGrant`] to the KEEPER-chosen
    /// grant (the worker's request is advisory) and resumes it, then re-dispatches
    /// the now-ready task so a fresh attempt rebuilds from the wider grant.
    ///
    /// Security: the ownership gate ([`Self::resolve_owned_fleet`]) runs BEFORE
    /// any edit — a stale/foreign binding can never have its grant widened. The
    /// keeper-chosen grant is re-`validate()`d here (unknown tool / web-without-
    /// network / empty-hosts rejected exactly as at plan time), so an escalation
    /// can never inject a grant the host cannot honor. Only THIS path mutates
    /// `PlanTask.grant`; the worker itself never can.
    pub(crate) async fn model_grant_escalation(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        task_id: &str,
        grant: Option<WorkerGrant>,
        registry_credentials_allowed: bool,
        now_ms: u64,
    ) -> Result<Value, String> {
        let key = self.scoped_goal_key(session_id);
        // Fetch the pool BEFORE the state lock so its bound keeper profile can
        // fence a cross-profile goal (mirrors `model_dispatch_fleet`).
        let pool = self.fleet_pool_for_profile(profile_id);
        let fleet_id = self.keeper_fleet_id(
            &key,
            profile_id,
            pool.as_ref(),
            "fleet grants are",
            "this goal has no fleet plan yet — nothing to grant",
        )?;
        // THE ownership gate — before any edit, mirrors dispatch/snapshot.
        let fleet = self.owned_fleet(&fleet_id, &key, profile_id).await?;

        // The task must be Blocked on a pending escalation — reject a grant on a
        // task that isn't actually waiting (a stale/duplicate approval).
        let view = fleet
            .view()
            .await
            .map_err(|e| format!("failed to read fleet: {e}"))?;
        let Some(task) = view.tasks.iter().find(|t| t.task_id == task_id) else {
            return Err(format!("task `{task_id}` is not in this goal's fleet"));
        };
        // Verify the child is actually `Blocked` (not merely that a request field
        // exists): a task the operator already resolved is not grantable. This is
        // the out-of-txn early-out; `set_task_grant` re-checks `Blocked` INSIDE
        // the write-txn (the authoritative CAS against a racing deny).
        if task.status != octos_fleet::ChildStatus::Blocked {
            return Err(format!(
                "task `{task_id}` is not Blocked on an escalation (status {:?}) — nothing to grant",
                task.status
            ));
        }
        let Some(requested) = task.pending_escalation.as_ref().map(|e| &e.requested_grant) else {
            return Err(format!(
                "task `{task_id}` has no pending escalation to grant (status {:?})",
                task.status
            ));
        };
        // The keeper picks the actual grant. If it supplied none, approve the
        // worker's requested grant AS-IS (advisory → chosen). Either way it is
        // re-`validate()`d — an incoherent grant never reaches the plan/worker,
        // and the keeper can always grant LESS than requested.
        let chosen = grant.unwrap_or_else(|| requested.clone());
        if chosen.cargo_registry_credentials && !registry_credentials_allowed {
            return Err(
                "cargo registry credential delegation requires DangerFullAccess on the keeper"
                    .to_owned(),
            );
        }
        chosen
            .validate()
            .map_err(|e| format!("invalid grant: {e}"))?;

        // Apply the targeted grant-widen + Blocked→Ready resume (revision-fenced;
        // NOT a replan). Then re-dispatch the newly-ready task.
        match fleet
            .apply_edit(
                PlanEdit::SetGrant {
                    task_id: task_id.to_owned(),
                    grant: chosen,
                },
                view.revision,
                now_ms,
            )
            .await
        {
            Ok(PlanMutateOutcome::Mutated { revision }) => {
                let dispatch = self
                    .model_dispatch_fleet(session_id, profile_id, now_ms)
                    .await?;
                Ok(json!({
                    "status": "granted",
                    "fleet_id": fleet_id,
                    "task_id": task_id,
                    "revision": revision,
                    "dispatch": dispatch,
                }))
            }
            Ok(PlanMutateOutcome::RevisionMismatch { actual }) => Err(format!(
                "the fleet plan changed under this grant (expected revision {}, found {actual}); \
                 re-read with goal_get and retry",
                view.revision
            )),
            // The in-txn `Blocked` CAS refused: a concurrent `goal_deny` (or a
            // prior grant) resolved this task first, so the grant is REJECTED with
            // no mutation — grant and deny are mutually exclusive.
            Ok(PlanMutateOutcome::RejectedNotBlocked { .. }) => Err(format!(
                "task `{task_id}` is no longer Blocked (a deny or another grant won the race); \
                 the grant was NOT applied — re-read with goal_get"
            )),
            Ok(other) => Err(format!("unexpected grant outcome: {other:?}")),
            Err(e) => {
                // A structural error (e.g. UnknownTask) surfaces as a plain message.
                Err(format!("failed to apply grant: {e}"))
            }
        }
    }

    /// PR B — `goal_deny` tool: REFUSE a worker's mid-task escalation. Moves the
    /// blocked task's child `Blocked → Failed` (TERMINAL) with the keeper's
    /// reason. Terminality is load-bearing: a `Blocked` child is non-terminal
    /// and holds `is_complete` open, so a denial that left it `Blocked` would
    /// WEDGE the fleet — the goal could never complete.
    ///
    /// Security: the same [`Self::resolve_owned_fleet`] ownership gate as
    /// `goal_grant`/`goal_dispatch` runs before the store op — a foreign binding
    /// can never have its child failed.
    pub(crate) async fn model_deny_escalation(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        task_id: &str,
        reason: &str,
        now_ms: u64,
        // #1964 — the profile data dir the `goal_deny` tool carries
        // (`GoalDenyTool::with_data_dir`), so a deny-driven goal terminal syncs
        // the per-goal ledger like every other transition (#1957). `None`
        // skips the sync.
        ledger_data_dir: Option<&std::path::Path>,
    ) -> Result<Value, String> {
        let key = self.scoped_goal_key(session_id);
        let pool = self.fleet_pool_for_profile(profile_id);
        let fleet_id = self.keeper_fleet_id(
            &key,
            profile_id,
            pool.as_ref(),
            "fleet denials are",
            "this goal has no fleet plan yet — nothing to deny",
        )?;
        // THE ownership gate — before the terminal deny.
        let fleet = self.owned_fleet(&fleet_id, &key, profile_id).await?;
        match fleet
            .store()
            .deny_escalation(&fleet_id, task_id, reason, now_ms)
            .await
        {
            Ok(DenyEscalationOutcome {
                settled: CompleteOutcome::Completed,
                fleet_un_completable,
            }) => {
                // PR B (codex round-4, defect 2) — drive the goal terminal from the
                // DURABLE deny's OWN returned completability, computed in the same
                // write-txn — NOT a separate `fleet.view()` after the deny. The
                // denied task is now terminally `Failed`, so it strands any
                // dependents `Planned` and the fleet can never auto-complete; a
                // post-hoc view/read that got cancelled or errored would have left
                // the goal `active` forever. Because the transition depends only on
                // the value the durable op returned, a denied task ALWAYS resolves
                // the goal even if a later read would fail. (The `goal_get` snapshot
                // stays as a backstop for the non-deny paths.)
                if fleet_un_completable {
                    // #1964 — the deny-driven terminal now syncs the per-goal
                    // ledger through the tool-supplied data dir (was `None`,
                    // which silently skipped the sync on this path). At-key:
                    // the deny already resolved + ownership-gated `key`, so the
                    // transition lands on that exact goal — and re-verifies the
                    // fleet binding under the state lock (review FIX 2), since
                    // the deny's own awaits are a re-plan window too.
                    let _ = self
                        .model_transition_goal_at_key(
                            &key,
                            profile_id,
                            "blocked",
                            &format!(
                                "fleet cannot complete — task `{task_id}` was denied and will \
                                 not re-run without a replan",
                            ),
                            ledger_data_dir,
                            Some(&fleet_id),
                            // Fleet-driven transition: no verifier snapshot.
                            None,
                        )
                        .await;
                }
                Ok(json!({
                    "status": "denied",
                    "fleet_id": fleet_id,
                    "task_id": task_id,
                    "task_status": "Failed",
                }))
            }
            // The child wasn't Blocked (already resumed/failed/never escalated) —
            // an inert no-op, surfaced clearly rather than pretending to fail it.
            Ok(DenyEscalationOutcome {
                settled: CompleteOutcome::Superseded,
                ..
            }) => Err(format!(
                "task `{task_id}` has no pending escalation to deny (it is not Blocked)"
            )),
            Err(e) => Err(format!("failed to deny escalation: {e}")),
        }
    }

    /// PR B (codex round-3, defect 2) — resolve the goal to its terminal status
    /// from the CURRENT fleet completion state. Shared by `model_fleet_snapshot`
    /// (the lazy `goal_get` backstop), `model_deny_escalation` (the eager deny
    /// path), and the #1865 eager settle monitor
    /// ([`Self::reconcile_fleet_goal_terminal`]), so the un-completable rule
    /// lives in ONE place and a denied/failed/accepted task drives the goal
    /// terminal identically whether or not the keeper reads `goal_get`.
    ///
    /// - `complete` (every task `Succeeded`/`Accepted`) → transition the goal
    ///   `complete`;
    /// - else any `failed_tasks` (a terminally-`Failed` task can never become
    ///   `Succeeded`, so `is_complete` is false forever and any dependents wedge
    ///   `Planned`) → transition the goal `blocked`.
    ///
    /// `key` is the goals-map storage key (the SCOPED goal key == the fleet's
    /// persisted `controller_session_key`), NOT the plain wire id — the fleet
    /// paths must land on the exact goal the fleet is bound to even if the
    /// wire's cwd scope moved while an attempt ran.
    ///
    /// #1865 (deliberate design decision) — fleet completion is EVIDENCE-gated,
    /// NOT verifier-gated: every task reached `Succeeded` only through the
    /// kernel's acceptance gate (mechanical criteria verified per attempt) or
    /// an explicit keeper grant/deny decision, so "all tasks accepted" IS the
    /// completion evidence. The LLM completion verifier
    /// ([`run_goal_completion_verifier`]) exists to audit MODEL-CLAIMED
    /// completions (a `goal_update`/sentinel where the only evidence is the
    /// model's own say-so) and is intentionally NOT called here — adding it
    /// would gate durable, already-verified fleet evidence behind a fallible
    /// LLM call (and a new failure mode: a fully-accepted fleet stuck active
    /// because a verifier call errored).
    ///
    /// Returns whether the fleet is un-completable (a failed task strands it) so a
    /// caller (the snapshot) can surface it. Idempotent: the transition
    /// no-ops once the goal is already `complete`, and a `blocked → blocked`
    /// re-transition is harmless (and appends no duplicate ledger decision) —
    /// so the eager paths and the snapshot backstop can all run without
    /// conflict.
    ///
    /// #1964 residue — `ledger_data_dir` threads the keeper profile's data dir
    /// into the transition so fleet-driven terminals sync the per-goal SQLite
    /// ledger exactly like `goal_update`/sentinel transitions do (#1957);
    /// `None` skips the sync (no ledger in scope).
    ///
    /// #1865 review FIX 2 — `expected_fleet_id` is the fleet whose state
    /// `complete`/`failed_tasks` were computed FROM; the transition re-verifies
    /// the goal still binds it under the state lock (see
    /// [`Self::model_transition_goal_at_key`]), so evidence read from a fleet
    /// that was superseded mid-read can never terminalize the replacement goal.
    pub(super) async fn drive_goal_terminal_transition(
        &self,
        key: &SessionKey,
        profile_id: &str,
        complete: bool,
        failed_tasks: &[&str],
        ledger_data_dir: Option<&std::path::Path>,
        expected_fleet_id: Option<&str>,
    ) -> bool {
        let un_completable = !complete && !failed_tasks.is_empty();
        // Kernel acceptance already verifies completed work, so no model
        // verdict is needed. A failed prerequisite can leave dependents
        // planned forever, so it blocks the goal instead of waiting.
        let transition = if complete {
            Some(("complete", "all fleet tasks accepted".to_owned()))
        } else if un_completable {
            Some((
                "blocked",
                format!(
                    "fleet cannot complete — task(s) failed and will not re-run without a \
                     replan: {}",
                    failed_tasks.join(", ")
                ),
            ))
        } else {
            None
        };
        if let Some((status, reason)) = transition {
            let _ = self
                .model_transition_goal_at_key(
                    key,
                    profile_id,
                    status,
                    &reason,
                    ledger_data_dir,
                    expected_fleet_id,
                    // Fleet-driven transition: no verifier snapshot.
                    None,
                )
                .await;
        }
        un_completable
    }

    /// #1865 — EAGER fleet→goal convergence, invoked from the settle monitor
    /// ([`Self::spawn_fleet_settle_monitor`]) the moment a dispatched attempt's
    /// background run resolves (its terminal store write — `complete_child` /
    /// `record_escalation` — has already committed by then, see
    /// `octos_fleet_worker::run_attempt`). Recomputes the fleet's completion
    /// state from the store and drives the SAME
    /// [`Self::drive_goal_terminal_transition`] the `goal_get` snapshot
    /// backstop uses — so a fully-succeeded fleet completes its goal (and a
    /// terminally-failed task blocks it) WITHOUT the keeper model ever calling
    /// `goal_get`. Best-effort by design: every early return leaves the goal
    /// to the existing lazy backstop (`model_fleet_snapshot`), which stays in
    /// place unchanged.
    ///
    /// Ownership: the goal may have been cleared or re-planned onto a NEW
    /// fleet while the attempt ran. TWO fences, one per direction:
    /// [`Self::goal_bound_fleet_id`] confirms the goal at `key` still binds
    /// THIS `fleet_id` (an orphaned fleet's record keeps its old controller
    /// key, so the fleet-side check alone can't see a re-plan — the lazy
    /// backstop is immune because it re-reads `goal.fleet_id` fresh, and this
    /// makes the monitor match it), and [`Self::resolve_owned_fleet`]
    /// re-validates the fleet record's controller/profile. Either miss →
    /// stale monitor → no transition.
    pub(crate) async fn reconcile_fleet_goal_terminal(
        &self,
        key: &SessionKey,
        profile_id: &str,
        fleet_id: &str,
    ) {
        if self.goal_bound_fleet_id(key).as_deref() != Some(fleet_id) {
            return;
        }
        let Some(store) = self.fleet_store() else {
            return;
        };
        let Ok(fleet) = Self::resolve_owned_fleet(Arc::new(store), fleet_id, key, profile_id).await
        else {
            return;
        };
        let Ok(view) = fleet.view().await else {
            return;
        };
        let complete = fleet.is_complete().await.unwrap_or(false);
        let failed_tasks: Vec<&str> = view
            .tasks
            .iter()
            .filter(|t| t.status == octos_fleet::ChildStatus::Failed)
            .map(|t| t.task_id.as_str())
            .collect();
        // #1964 — the keeper profile's data dir installed at serve boot beside
        // the pool, so the eager transition syncs the per-goal ledger.
        let ledger_data_dir = self.fleet_ledger_data_dir_for_profile(profile_id);
        self.drive_goal_terminal_transition(
            key,
            profile_id,
            complete,
            &failed_tasks,
            ledger_data_dir.as_deref(),
            // FIX 2 — the transition re-verifies this binding under the state
            // lock: the fence above ran BEFORE the view/is_complete awaits.
            Some(fleet_id),
        )
        .await;
    }

    /// #1865 — attach the eager convergence monitor to ONE dispatched attempt:
    /// await the pool's background-run [`tokio::task::JoinHandle`] (production
    /// previously just dropped it) and then reconcile the fleet's goal. This is
    /// the INGESTION point for fleet child terminal states: `run_attempt`
    /// returns only AFTER its terminal store write committed, so when the LAST
    /// gating child settles, the reconcile that follows sees the complete /
    /// un-completable fleet and drives the goal terminal — no `goal_get`
    /// needed.
    ///
    /// #1865 review FIX 3 — a `JoinError` (panic/abort) means the attempt did
    /// NOT settle its own child: the drop-guard's `Terminated` settle is
    /// SPAWNED separately (see `octos_fleet_worker::LaunchGuard`) and usually
    /// commits AFTER this handle resolves, so the immediate reconcile can read
    /// a still-`Running` child and no-op. On that path only, ONE delayed
    /// re-reconcile (~2s — generous against a spawned store write that takes
    /// milliseconds) runs so the panic path converges autonomously instead of
    /// waiting for the keeper's next `goal_get`. Still best-effort: a drop
    /// settle slower than the delay (or lost to runtime shutdown) is covered
    /// by the lazy backstop, exactly as before.
    pub(super) fn spawn_fleet_settle_monitor(
        &self,
        key: &SessionKey,
        profile_id: &str,
        fleet_id: &str,
        handle: Option<tokio::task::JoinHandle<octos_fleet_worker::AttemptOutcome>>,
    ) {
        let Some(handle) = handle else { return };
        let orchestrator = self.clone();
        let key = key.clone();
        let profile_id = profile_id.to_owned();
        let fleet_id = fleet_id.to_owned();
        tokio::spawn(async move {
            let joined = handle.await;
            orchestrator
                .reconcile_fleet_goal_terminal(&key, &profile_id, &fleet_id)
                .await;
            if let Err(join_error) = joined {
                tracing::warn!(
                    %fleet_id,
                    error = %join_error,
                    "fleet attempt task did not settle cleanly (panic/abort); \
                     scheduling one delayed goal reconcile for the drop-guard settle"
                );
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                orchestrator
                    .reconcile_fleet_goal_terminal(&key, &profile_id, &fleet_id)
                    .await;
            }
        });
    }

    /// #1857 PR 5a — the fleet plan view for the `goal_get` tool: objective,
    /// per-task title/status/verdict, the ready set, and status counts.
    /// `Ok(None)` when this goal drives no fleet (so `goal_get` renders just the
    /// budget snapshot), when no goal matches this profile, or when the kernel
    /// store is unavailable. ALSO the completion self-detection point:
    /// `FleetDrained` is not emitted in production, so when `Fleet::is_complete`
    /// holds (every task `Succeeded`/`Accepted`) it transitions the goal to
    /// `complete` here (idempotent — a re-call is a no-op).
    ///
    /// #1857 PR 5a fix (H3, codex round 3) — `Err` when `goal.fleet_id` does NOT
    /// belong to this goal: a stale/foreign binding must NOT expose or mutate
    /// (`ready_tasks` promotes) another controller's fleet, and must NEVER mark
    /// THIS goal complete from a foreign fleet. Ownership is validated through
    /// [`Self::resolve_owned_fleet`] before any read.
    pub(crate) async fn model_fleet_snapshot(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        // #1964 — the profile data dir the `goal_get` tool carries
        // (`GoalGetTool::with_data_dir`), so the snapshot backstop's goal
        // terminal syncs the per-goal ledger like every other transition
        // (#1957). `None` skips the sync.
        ledger_data_dir: Option<&std::path::Path>,
    ) -> Result<Option<Value>, String> {
        let key = self.scoped_goal_key(session_id);
        let fleet_id = {
            let state = self.state();
            let Some(goal) = state
                .goals
                .get(&key)
                .filter(|goal| goal.profile_id == profile_id)
            else {
                return Ok(None);
            };
            match goal.fleet_id.clone() {
                Some(id) => id,
                None => return Ok(None),
            }
        };
        let Some(store) = self.fleet_store() else {
            return Ok(None);
        };
        // Validate ownership BEFORE any read: a foreign binding errors here and
        // never reaches view/ready_tasks/is_complete (nor the completion
        // transition below).
        let fleet = Self::resolve_owned_fleet(Arc::new(store), &fleet_id, &key, profile_id).await?;
        let Ok(view) = fleet.view().await else {
            return Ok(None);
        };
        let summary = fleet.summary().await.ok();
        let ready = fleet.ready_tasks(now_ms_u64()).await.unwrap_or_default();
        let complete = fleet.is_complete().await.unwrap_or(false);
        // Completion self-detection: no `FleetDrained` in production, so the
        // keeper marks its OWN goal complete once every task is accepted. The
        // transition is idempotent (a second call errors and is ignored).
        //
        // PR B (codex round-2) — un-completable self-detection. A terminally
        // `Failed` task (a normal acceptance failure OR a `goal_deny`ed
        // escalation) can NEVER become `Succeeded`, so `is_complete` — which
        // requires ALL `Succeeded` — is false FOREVER, and any dependents wedge
        // `Planned`. Without this the goal would stay perpetually `active`. Mirror
        // the completion self-detection: mark the goal `blocked` (a terminal,
        // model-allowed status) so it reaches a terminal state. The keeper is
        // woken by the same `ChildDone` the deny/complete paths emit and may still
        // replan to recover (`goal_plan`/`goal_dispatch` work on a blocked goal;
        // a subsequent all-`Succeeded` fleet re-transitions it to `complete`).
        let failed_tasks: Vec<&str> = view
            .tasks
            .iter()
            .filter(|t| t.status == octos_fleet::ChildStatus::Failed)
            .map(|t| t.task_id.as_str())
            .collect();
        // Shared with the eager paths (`model_deny_escalation` + the #1865
        // settle monitor): the SAME un-completable rule + goal-terminal
        // transition. Here it is the BACKSTOP (a terminal state reached with no
        // live monitor — e.g. across a restart — still resolves the goal on the
        // keeper's next goal_get); the eager paths cover a keeper that never
        // reads goal_get. `Some(&fleet_id)` — the completion evidence above was
        // read from THIS fleet, so the transition re-verifies the binding under
        // the state lock (review FIX 2; the view/is_complete awaits are a
        // re-plan window for the backstop too).
        let un_completable = self
            .drive_goal_terminal_transition(
                &key,
                profile_id,
                complete,
                &failed_tasks,
                ledger_data_dir,
                Some(&fleet_id),
            )
            .await;
        let tasks: Vec<Value> = view
            .tasks
            .iter()
            .map(|t| {
                let verdict = match &t.verdict {
                    Some(AcceptanceVerdict::Accepted { .. }) => "accepted",
                    Some(AcceptanceVerdict::Rejected { .. }) => "rejected",
                    Some(AcceptanceVerdict::Terminated { .. }) => "terminated",
                    None => "",
                };
                let mut task = json!({
                    "task_id": t.task_id,
                    "title": t.title,
                    "status": format!("{:?}", t.status),
                    "verdict": verdict,
                });
                // PR B — surface a pending escalation so the keeper NOTICES it on
                // its next goal_get and decides (goal_grant / goal_deny). A
                // Blocked task carries the worker's advisory requested grant +
                // reason; this is how the request reaches the operator.
                if let Some(esc) = &t.pending_escalation {
                    task["pending_escalation"] = json!({
                        "reason": esc.reason,
                        "requested_grant": grant_to_json(&esc.requested_grant),
                        "decision_needed": "call goal_grant (widen + resume) or goal_deny (fail the task)",
                    });
                }
                task
            })
            .collect();
        Ok(Some(json!({
            "fleet_id": fleet_id,
            "objective": view.objective,
            "status": format!("{:?}", view.status),
            "complete": complete,
            // PR B — the fleet has a terminally-failed task and can never
            // auto-complete; the goal was transitioned `blocked`. The keeper may
            // replan (drop/adjust the failed task) to recover.
            "un_completable": un_completable,
            "failed_tasks": failed_tasks,
            "ready": ready,
            "tasks": tasks,
            "counts": summary.map(|s| json!({
                "total": s.total,
                "planned": s.planned,
                "ready": s.ready,
                "running": s.running,
                "blocked": s.blocked,
                "succeeded": s.succeeded,
                "failed": s.failed,
                "cancelled": s.cancelled,
            })),
        })))
    }

    /// Pending fleet-keeper (PR 4a) rehydration candidates for the global drain's
    /// pre-pass (PR 4b), as ONE bounded, validated, PAIRED [`FleetKeeperSeed`]
    /// per wire (codex round 2). The workspace root and the cwd scope for a wire
    /// come from the SAME continuation, closing the Gate-D isolation bypass that
    /// two independently-filtered accessors allowed (a scope from a rootless
    /// `wire\0~cwd-A` paired with a root from a rooted `wire\0~cwd-B` would admit
    /// A and run it in `/B`).
    ///
    /// Selection rules:
    /// - Only `External(fleet_keeper_wake)` continuations.
    /// - REQUIRE a `workspace_root`: a rootless keeper cannot pass Gate A, so it
    ///   is DROPPED entirely (never contributes a scope, never consumes the cap
    ///   — otherwise unordered rootless noise could exhaust the cap and re-strand
    ///   a valid keeper behind it every tick).
    /// - `wire` is the `wire_key_from_goal_key` strip (byte-identical to what the
    ///   drain gate probes — a raw scoped key would miss the lookup and strand
    ///   the keeper silently); `scope` is the cwd hash if the key is scoped.
    /// - Validate `is_dir` (a moved/deleted root that `validate_workspace_hint`
    ///   would recreate EMPTY is dropped + warned, BEFORE dedupe so an invalid
    ///   candidate cannot occupy a wire's slot).
    /// - Dedupe by `wire` (first-wins + warn on a genuine conflict), then cap the
    ///   VALID set at [`FLEET_KEEPER_SEED_CAP`].
    ///
    /// The `is_dir` stat and the dedupe/cap run OUTSIDE the state lock: the lock
    /// is held only for the raw snapshot (phase 1), never across filesystem I/O.
    pub(crate) fn pending_fleet_keeper_seeds(&self) -> Vec<FleetKeeperSeed> {
        // Phase 1 (under the state lock): snapshot the raw rooted candidates.
        // Rootless keepers are dropped here so they never reach dedupe/cap. No
        // filesystem I/O runs while the lock is held.
        let raw: Vec<(SessionKey, Option<String>, String, Option<bool>)> = {
            let state = self.state();
            state
                .continuations
                .pending_items()
                .filter(|it| {
                    matches!(
                        &it.reason,
                        MasterContinuationReason::External(kind) if kind == FLEET_KEEPER_EXTERNAL_KIND
                    )
                })
                .filter_map(|it| {
                    let root = it.metadata.get(FLEET_KEEPER_META_WORKSPACE_ROOT)?.clone();
                    let has_runtime_hint = it
                        .metadata
                        .get(FLEET_KEEPER_META_WORKSPACE_HAS_RUNTIME_HINT)
                        .and_then(|value| value.parse::<bool>().ok());
                    let (wire, scope) = match it.session_id.as_str().split_once("\u{0}~cwd-") {
                        Some((wire, scope)) => {
                            (SessionKey(wire.to_owned()), Some(scope.to_owned()))
                        }
                        None => (SessionKey(it.session_id.as_str().to_owned()), None),
                    };
                    Some((wire, scope, root, has_runtime_hint))
                })
                .collect()
        };

        // Phase 2 (no lock): is_dir validation → dedupe by wire → cap.
        let mut out: Vec<FleetKeeperSeed> = Vec::new();
        for (wire, scope, root, workspace_has_runtime_hint) in raw {
            if !std::path::Path::new(&root).is_dir() {
                tracing::warn!(
                    target = "octos::fleet",
                    wire_key = %wire.0,
                    root = %root,
                    "fleet-keeper seed: root is not an existing directory; dropping candidate"
                );
                continue;
            }
            if let Some(existing) = out.iter().find(|s| s.wire == wire) {
                if existing.root != root
                    || existing.scope != scope
                    || existing.workspace_has_runtime_hint != workspace_has_runtime_hint
                {
                    tracing::warn!(
                        target = "octos::fleet",
                        wire_key = %wire.0,
                        first_root = %existing.root,
                        first_scope = ?existing.scope,
                        conflicting_root = %root,
                        conflicting_scope = ?scope,
                        first_has_runtime_hint = ?existing.workspace_has_runtime_hint,
                        conflicting_has_runtime_hint = ?workspace_has_runtime_hint,
                        "fleet-keeper seed: two candidates for one wire key; keeping the first"
                    );
                }
                continue;
            }
            out.push(FleetKeeperSeed {
                wire,
                scope,
                root,
                workspace_has_runtime_hint,
            });
            if out.len() >= FLEET_KEEPER_SEED_CAP {
                // P2 (codex round 3): >CAP distinct valid wires this tick. The
                // rest are deferred to a later tick (they stay pending) — log it
                // so the silent-defer is observable rather than mysterious.
                tracing::warn!(
                    target = "octos::fleet",
                    cap = FLEET_KEEPER_SEED_CAP,
                    "fleet-keeper seeds hit the per-tick cap; remaining valid keepers deferred to a later drain tick"
                );
                break;
            }
        }
        out
    }
}

/// Use the goal_grant wire format so a keeper can reuse a surfaced
/// grant request.
pub(super) fn grant_to_json(grant: &WorkerGrant) -> Value {
    use octos_fleet::{FsGrant, NetworkGrant};
    let network = match &grant.network {
        NetworkGrant::None => json!({ "mode": "none" }),
        NetworkGrant::Full => json!({ "mode": "full" }),
        NetworkGrant::Hosts(hosts) => json!({ "mode": "hosts", "hosts": hosts }),
    };
    let fs = match grant.fs {
        FsGrant::Workspace => "workspace",
        FsGrant::Host => "host",
    };
    json!({
        "network": network,
        "tools": grant.tools,
        "fs": fs,
    })
}

/// The goal for a fleet tool call: it must exist, belong to this profile and,
/// when a pool is installed, to the pool's keeper profile.
pub(super) fn keeper_goal<'a>(
    state: &'a AutonomyRuntimeState,
    key: &SessionKey,
    profile_id: &str,
    pool: Option<&Arc<FleetWorkerPool>>,
    what: &str,
) -> Result<&'a AutonomyGoalRecord, String> {
    let Some(goal) = state.goals.get(key) else {
        return Err("no goal is set for this session".to_owned());
    };
    if goal.profile_id != profile_id {
        return Err("goal is outside this profile's scope".to_owned());
    }
    if let Some(pool) = pool
        && goal.profile_id != pool.keeper_profile_id()
    {
        return Err(format!(
            "{what} only available for the keeper profile `{}` in v1 \
             (this goal is on profile `{}`)",
            pool.keeper_profile_id(),
            goal.profile_id,
        ));
    }
    Ok(goal)
}
