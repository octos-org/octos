//! Module 2 — `run_attempt`: the per-attempt executor.
//!
//! It receives an already-launched `attempt_id` (the pool launches; this
//! runs it to a recorded terminal state) and:
//!
//! 1. CASes the attempt `Leased/Launching → Running` — a `Superseded` outcome
//!    is a lost race (`Aborted`), a store `Err` is infra (`RecordError`);
//! 2. builds a [`Task`] from the task's brief + acceptance criteria;
//! 3. mints a fresh closed-registry [`octos_agent::Agent`];
//! 4. runs it under a HARD [`tokio::time::timeout`] (the agent loop has no
//!    internal wall-clock deadline);
//! 5. maps the result to an [`AcceptanceVerdict`] — a timeout/infra-error is
//!    `Terminated`, a `success:false` stop is `Rejected`, a `success:true`
//!    run is gated on acceptance (`Accepted`/`Rejected`);
//! 6. records the real outcome + snapshot to the store, then unblocks
//!    dependents.
//!
//! An attempt in a git WORKTREE has exactly one way to run, wrapped around
//! steps 2–5 by [`crate::worktree_run`]: before the agent, admission binds the
//! immutable base revision and recovers whatever an interrupted attempt left in
//! the checkout (it is never reset); after the agent, the checkout is committed
//! and the gate verifies that committed tree, leaving a receipt bound to it. A
//! SCRATCH attempt has no tree: its gate checks its working directory.
//!
//! # Known v1 limitations (documented, not yet fixed)
//!
//! - **Token under-commit on non-success paths (P2-2).** A timeout or infra
//!   error drops the [`octos_core::TaskResult`], so its [`TokenUsage`] is lost
//!   and the attempt commits `0` tokens against the fleet budget (see
//!   [`Computed::terminated`]). Upstream `turn_state` also does not fold
//!   `reasoning_tokens`, so even a committed count can under-report. This is a
//!   soft-budget v1 limitation (kernel spec §6): the budget is advisory, so an
//!   under-commit only weakens admission pressure, never correctness.
//!   Best-effort usage capture on the timeout path is a possible follow-up.
//! - **`split_whitespace` argv for `CommandExit` (P3).** A `CommandExit`
//!   verifier's command is split on whitespace into program + argv with NO
//!   shell, which is injection-resistant but quoting-naive: `test -f "out
//!   file.txt"` splits into four tokens and would falsely reject. Acceptance
//!   commands must use un-quoted, whitespace-free argv tokens for v1.
//! - **`FileExists` confinement is point-in-time (TOCTOU, P2).**
//!   [`check_file_exists_confined`] resolves + containment-checks the path
//!   (`canonicalize`) and then `metadata`s it as two separate syscalls; a
//!   concurrent writer could swap an in-workspace file for an external symlink
//!   between the two, and `metadata` would follow it. This is acceptable ONLY
//!   under v1's single-writer-per-task-workspace assumption: the confinement is
//!   a point-in-time check, not a race-proof absolute guarantee against a
//!   hostile concurrent mutator of the task's own workspace.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use octos_agent::TokenTracker;
use octos_agent::sandbox::Sandbox;
use octos_agent::validators::{
    ValidatorInvocation, ValidatorOutcome, ValidatorPhase, ValidatorRunner, ValidatorStatus,
};
use octos_agent::workspace_policy::{Validator, ValidatorPhaseKind, ValidatorSpec};
use octos_core::{Message, Task, TaskContext, TaskKind, TaskResult, TokenUsage};
use octos_fleet::{
    AcceptanceVerdict, ChildResultSnapshot, CompleteOutcome, EscalationRequest, EvidenceRef, Fleet,
    FleetKernelStore, MarkRunningOutcome, TaskView, Verifier, WorktreeBinding,
};

use crate::escalate::EscalationSlot;
use crate::worktree_run::{Admission, KillPoint, Stop, WorktreeRun, kill_point};
use crate::{AgentFactory, SandboxGrant};

/// The controller-repo context for a WORKTREE attempt, threaded into
/// [`run_attempt`] so it can bind the task branch's base revision, recover and
/// verify the work in the checkout, and refuse to record a phantom success on
/// an unchanged tree. `None` for the scratch fallback (no worktree, no branch).
#[derive(Debug, Clone)]
pub struct WorktreeContext {
    /// Canonical controller repository root.
    pub repo_root: PathBuf,
    /// The task-stable `fleet/<fleet>/<task>` branch the checkout is on.
    pub branch: String,
    /// The repository's `.git` common dir (objects/refs/worktree-admin), OUTSIDE
    /// the checkout cwd. Threaded into the sandbox grant (`repo_git_dir`) so the
    /// worker's `git commit` can rw the ONLY path beyond its cwd it needs — a
    /// TARGETED bind, not full-`/`.
    pub git_dir: PathBuf,
    /// The pool's `fleet-work` root. Every directory of this task lies under it,
    /// and nothing is created or removed outside it.
    pub work_root: PathBuf,
    /// `<work_root>/<fleet>/<task>`: the name every directory of this task
    /// starts with. A clean checkout for a verification is `<stem>.verify-…`.
    pub stem: PathBuf,
    /// The directory an INTERRUPTED attempt of this generation worked in, when
    /// it may still hold work that attempt never committed. This attempt does
    /// not work there: it commits what the directory holds, retires it, and
    /// continues in its own. `None` when there is nothing to recover.
    pub recover_from: Option<PathBuf>,
}

/// Settle an escalation NON-terminally via the store's four-part fence, mapping
/// the store outcome to an [`AttemptOutcome`]. Shared by `run_attempt` (the
/// normal path) so the mapping lives in one place.
#[allow(clippy::too_many_arguments)] // store + ids + request + settlement inputs are irreducible here
async fn settle_escalation(
    store: &FleetKernelStore,
    fleet_id: &str,
    task_id: &str,
    attempt_id: &str,
    request: EscalationRequest,
    actual_tokens: u64,
    owner_epoch: u64,
    now_ms: u64,
) -> AttemptOutcome {
    match store
        .record_escalation(
            fleet_id,
            task_id,
            attempt_id,
            request.clone(),
            actual_tokens,
            owner_epoch,
            now_ms,
        )
        .await
    {
        Ok(CompleteOutcome::Completed) => {
            tracing::info!(
                %fleet_id, %task_id, %attempt_id, tokens = actual_tokens,
                "fleet worker: attempt escalated — child Blocked pending an operator grant decision",
            );
            AttemptOutcome::Escalated { request }
        }
        // A stale/superseded attempt lost the fence: NOT ours (relaunch/recovery
        // owns it), so the pool disarms.
        Ok(CompleteOutcome::Superseded) => AttemptOutcome::Superseded,
        Err(err) => {
            tracing::error!(
                %fleet_id, %task_id, %attempt_id, error = %err,
                "fleet worker: record_escalation errored",
            );
            AttemptOutcome::RecordError {
                reason: err.to_string(),
            }
        }
    }
}

/// Minimum acceptance-phase budget (P1-5b floor). A run that finishes right at
/// the deadline still gets this small window to verify, rather than a 0ms
/// timeout. Real deadlines dwarf it, so it only binds at the deadline edge.
const ACCEPTANCE_MIN_BUDGET: Duration = Duration::from_secs(2);

/// Slack added on top of a command validator's own `timeout_ms` for the coarse
/// outer backstop (round-4 P1). The per-validator `timeout_ms` is what actually
/// kills the subprocess (its cancellation-safe internal `timeout` +
/// `kill_child_process`); the backstop only guards against a validator that
/// hangs OUTSIDE that awaited kill path, so it must be comfortably longer than
/// the validator's internal SIGTERM→SIGKILL grace or it would preempt the kill.
const ACCEPTANCE_BACKSTOP_GRACE: Duration = Duration::from_secs(2);

/// Terminal disposition of a single attempt run — returned for logging and
/// tests, never persisted (the durable record is written to the store).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// The attempt completed and its verdict was recorded (child terminal).
    Completed { verdict: AcceptanceVerdict },
    /// The completion CAS found the attempt stale/superseded: its result was
    /// dropped and no state changed (deliberately not an error).
    Superseded,
    /// `mark_running` returned `Superseded` — the attempt was stale/superseded
    /// (a lost race) before the run started, so it is genuinely NOT ours: it
    /// was NOT completed and the pool disarms the guard. Recovery/relaunch
    /// reconciles it.
    Aborted { reason: String },
    /// A store CAS itself errored (`mark_running` or `complete_child` hit an
    /// I/O / parse / invariant break): the attempt may still be live and ours,
    /// so the pool KEEPS the guard armed (its `Drop` un-wedges the child) and
    /// the caller logs and lets recovery reconcile.
    RecordError { reason: String },
    /// PR B — the attempt yielded on a mid-task ESCALATION: it recorded a
    /// request for a wider grant and `record_escalation` settled it
    /// NON-terminally (child `Blocked` + `pending_escalation`, the yielded
    /// attempt's REAL tokens committed). The keeper's `goal_grant`/`goal_deny`
    /// decides what happens next. This is a SETTLED terminal disposition for the
    /// attempt, so the pool disarms the guard (no double-settle) — the child is
    /// simply parked on the operator, not wedged in `Launching`.
    Escalated { request: EscalationRequest },
}

/// Run one launched attempt to a recorded terminal state. See the module
/// docs for the sequence. `actual_now_ms` is the wall clock threaded into
/// the store's `complete_child` (settlement timestamp) and the follow-on
/// readiness promotion.
#[allow(clippy::too_many_arguments)] // store + ids + view + factory + cwd + worktree + deadline + epoch + clock + escalation slot are irreducible
pub async fn run_attempt(
    store: Arc<FleetKernelStore>,
    fleet_id: &str,
    task_id: &str,
    attempt_id: &str,
    task_view: &TaskView,
    factory: &AgentFactory,
    working_dir: &Path,
    // Some(ctx) when this attempt runs in a git worktree (the pool allocated one
    // for a `FsGrant::Host` task on a git controller root under a supporting
    // backend); None for the scratch-cwd fallback. A worktree attempt is
    // bound, recovered and verified by `worktree_run`.
    worktree: Option<&WorktreeContext>,
    deadline: Duration,
    owner_epoch: u64,
    // PR B — the shared escalation slot the always-on `escalate` valve writes
    // into. Created by the pool BEFORE arming the LaunchGuard and passed to BOTH,
    // so a cancel that drops this run still settles escalated (not `Terminated`).
    escalation_slot: EscalationSlot,
    // PR B — the shared token tracker the agent folds each response's cumulative
    // spend into (via `run_task_with_tracker`). Created by the pool alongside the
    // escalation slot and shared into the LaunchGuard, so a cancel-drop escalation
    // settle reads the REAL spend from the SAME tracker this run updated — never 0.
    tracker: Arc<TokenTracker>,
    // PR B (codex round-4, defect 1) — the tokens this attempt RESERVED at launch
    // (the pool's `projected_tokens`, == the attempt's `reserved_tokens`), threaded
    // in reliably as the never-zero escalation floor so the settle never depends on
    // a fallible re-fetch. See [`escalation_tokens_with_floor`].
    reserved_tokens: u64,
    actual_now_ms: impl Fn() -> u64,
) -> AttemptOutcome {
    // 1. CAS Leased/Launching -> Running, distinguishing a genuine lost race
    //    from an infra error (round-4 P1):
    //    - `Superseded` — the attempt is stale/superseded or not the child's
    //      current one: genuinely NOT ours, so `Aborted` (the pool disarms the
    //      guard; relaunch/recovery owns the fallout).
    //    - `Err` — a real store/infra failure: the still-`Launching` attempt may
    //      still be ours, so `RecordError` (the pool KEEPS the guard armed so
    //      its `Drop` un-wedges the child). Never conflate the two.
    match store.mark_running(task_id, attempt_id).await {
        Ok(MarkRunningOutcome::Running) => {}
        Ok(MarkRunningOutcome::Superseded) => {
            tracing::warn!(
                %fleet_id, %task_id, %attempt_id,
                "fleet worker: mark_running superseded (attempt not ours); aborting without completing",
            );
            return AttemptOutcome::Aborted {
                reason: "mark_running superseded".to_string(),
            };
        }
        Err(err) => {
            tracing::error!(
                %fleet_id, %task_id, %attempt_id, error = %err,
                "fleet worker: mark_running infra error; keeping guard armed for drop-cleanup",
            );
            return AttemptOutcome::RecordError {
                reason: format!("mark_running errored: {err}"),
            };
        }
    }

    // 2. Render the brief the Task is built from (step 3a builds the Task,
    //    once the agent whose model reads it exists). For a worktree attempt,
    //    add the deliverable hint (belt-and-suspenders on the auto-commit):
    //    the worker's deliverable is a COMMIT on its branch.
    let mut brief = render_brief(task_view);
    if worktree.is_some() {
        brief.push_str(
            "\n## Deliverable\nYou are working inside a `git worktree` on your own branch. Your \
             deliverable is a COMMIT on that branch: make your changes here, then `git add -A` and \
             `git commit`. (Any changes you leave uncommitted are auto-committed on completion, but \
             an empty branch with no changes counts as NO deliverable.)\n",
        );
    }
    // (A worktree attempt that resumes recovered work appends a note to the
    // brief before step 3a builds the Task from it.)
    let attempt_started = Instant::now();

    // The sandbox scope comes from THIS task's grant (projected fresh per
    // attempt), not a hardcode:
    // - `allow_network` (PR A): `None`/`Hosts` → no raw egress (the shell cannot
    //   `curl`; `Hosts` is enforced by the granted web tools); `Full` → raw
    //   egress (git/npm/etc.).
    // - `repo_git_dir` (PR C, codex fix #2a): set ONLY for an actual WORKTREE
    //   worker (to the prepared checkout's `<repo>/.git`), NOT from `fs.is_host()`
    //   alone. The pool allocates a worktree only when the FULL gate holds —
    //   `FsGrant::Host` AND `NetworkGrant::Full` (a coherent full-trust grant) AND
    //   a git repo AND a supporting backend — so a SCRATCH-fallback worker
    //   (restricted grant, non-git, or unsupported backend) stays cwd-confined and
    //   never gets the extra `.git` write. It is a TARGETED bind, never full-`/`,
    //   so no host AF_UNIX socket is exposed above the worker's grant.
    let grant = SandboxGrant {
        allow_network: task_view.grant.network.allows_raw_egress(),
        repo_git_dir: worktree.map(|w| w.git_dir.clone()),
        // #1976 — project the per-path write fence into the sandbox scope so
        // the SHELL is bounded to the same allowlist as the file tools (macOS
        // OS-enforced; other backends degrade to read-only workspace). A
        // fence and a worktree (`FsGrant::Host`) are mutually exclusive by
        // construction — `validate()` rejects `write_paths` under `Host`, and
        // the pool only allocates a worktree for a full-trust Host grant — so
        // `write_allow_globs` and `repo_git_dir` are never both `Some`.
        write_allow_globs: task_view.grant.write_paths.clone(),
    };

    // P1-3-fix: ONE sandbox instance for the whole attempt, shared by the
    // agent's granted registry AND the acceptance validators — so a
    // non-idempotent factory can never sandbox the agent while handing the
    // validators a weaker (e.g. no-op) sandbox.
    let sandbox = factory.sandbox_for(working_dir, grant.clone());

    // PR B — the agent folds each response's cumulative spend into `tracker` (via
    // `run_task_with_tracker`), so an escalation that ends on the TIMEOUT /
    // run-error path — where the dropped `TaskResult` discards its token count —
    // still settles the REAL tokens used, never 0. `escalate` is a tool call, so
    // an escalation implies at least one response landed and the tracker is
    // populated; a 0-commit would let the fresh post-grant attempt spend the same
    // budget twice. Both `escalation_slot` AND `tracker` are caller-supplied (the
    // pool shares them with the LaunchGuard, so a cancel-drop settles honestly).

    // #1857 PR 5a fix (H1, codex round 2) — ATTEMPT-TIME fail-closed. The serve
    // boot probe checks ONE sandbox instance, but the factory reconstructs the
    // sandbox PER attempt and `SandboxMode::Auto` can fall through to `NoSandbox`
    // if the backend (e.g. bwrap) became unavailable AFTER boot. The closed tool
    // set is a denylist, not a boundary — the shell's network/host reach is
    // bounded ONLY by the sandbox — so a no-op sandbox here means running a fleet
    // worker unsandboxed. REFUSE: settle the attempt `Terminated` (via the normal
    // `complete_child` path below, so the child ends terminal, not silently
    // unsandboxed) WITHOUT ever building or running the agent.
    // codex fix #2b — per-attempt full-FS-write verification for a worktree
    // worker: BOOT guarantees ≠ RUNTIME guarantees. `SandboxMode::Auto`
    // re-resolves the backend per factory call, so the pool's boot-time
    // `repo_git_write_supported` probe can be stale (the backend degraded, e.g.
    // bwrap became unavailable and Auto fell to a backend that can't grant the
    // `.git` write). A worktree worker under such a sandbox would fail its git
    // ops and lose the deliverable. Verify the RESOLVED sandbox actually supports
    // it (mirrors the PR 5a per-attempt network check) and fail closed otherwise.
    // #2707 — the same verification must also cover the SHELL the flow feeds the
    // worker: `worktree_populate_command` / `deliverable_commit_command` are
    // POSIX sh strings `cmd /C` cannot run, so a full-FS backend wrapping the
    // Windows shell would run the attempt and degrade it into empty-branch
    // rejections far from the gate.
    let worktree_backend_ok =
        worktree.is_none() || (sandbox.supports_repo_git_write() && sandbox.runs_posix_sh());

    // EVERY worktree attempt takes the recover-and-verify path (see
    // `worktree_run`): there is no other way to run a task in a worktree. A
    // scratch attempt (`worktree = None`) has no tree to bind and none of this.
    let tree_run = worktree.map(|worktree| WorktreeRun {
        store: &store,
        fleet_id,
        task_id,
        attempt_id,
        owner_epoch,
        task_view,
        admitted_test: task_view.failing_test.as_ref(),
        worktree,
        sandbox: &sandbox,
        checkout: working_dir,
        factory,
        grant: &grant,
        clean_checkouts: AtomicUsize::new(0),
        clock: &actual_now_ms,
    });

    // The base a worktree attempt was admitted against; set by `stage_tree`
    // when the agent is to run, and read back by the verification after it.
    let mut bound_base: Option<WorktreeBinding> = None;

    let computed = if sandbox.is_noop() {
        tracing::error!(
            %fleet_id, %task_id, %attempt_id,
            "fleet worker: no isolating sandbox available at attempt time; terminating the \
             attempt instead of running the agent unsandboxed",
        );
        Computed::terminated("no isolating sandbox available at attempt time".to_string())
    } else if let Some(refusal) = sandbox.refusal() {
        tracing::error!(
            %fleet_id, %task_id, %attempt_id, %refusal,
            "fleet worker: sandbox resolution refused at attempt time; terminating the \
             attempt (every command would refuse to run)",
        );
        Computed::terminated(format!("sandbox unavailable at attempt time: {refusal}"))
    } else if !worktree_backend_ok {
        tracing::error!(
            %fleet_id, %task_id, %attempt_id,
            "fleet worker: worktree attempt but the resolved sandbox no longer supports full-FS \
             write or POSIX sh (backend degraded since boot); terminating rather than losing \
             the deliverable",
        );
        Computed::terminated(
            "worktree attempt: resolved sandbox no longer supports full-FS write or POSIX sh"
                .to_string(),
        )
    } else if task_view.failing_test.is_some() && worktree.is_none() {
        // The pool refuses to dispatch a task that names a failing test without
        // a worktree; this is the same refusal for any other caller. In a
        // scratch directory there is no base revision for the test to fail on.
        tracing::error!(
            %fleet_id, %task_id, %attempt_id,
            "fleet worker: task names a failing test but has no git worktree; terminating the \
             attempt",
        );
        Computed::terminated(
            "a task that names a failing test requires an isolated git worktree".to_string(),
        )
    } else if let Some(staged) =
        stage_tree(tree_run.as_ref(), deadline, &mut brief, &mut bound_base).await
    {
        match staged {
            Staged::Stop(outcome) => return outcome,
            Staged::Settled(computed) => {
                if let Some(reason) = &computed.error {
                    tracing::error!(
                        %fleet_id, %task_id, %attempt_id, %reason,
                        "fleet worker: attempt settled before the agent ran",
                    );
                }
                computed
            }
        }
    } else if tree_run.is_some() && deadline <= attempt_started.elapsed() {
        Computed::terminated(format!(
            "deadline exceeded after {}s, before the agent could start",
            deadline.as_secs()
        ))
    } else {
        // A worktree attempt has already spent part of the deadline on
        // admission, so its agent gets what is left; a scratch attempt spent
        // nothing and gets the full deadline.
        let deadline = if tree_run.is_some() {
            deadline.saturating_sub(attempt_started.elapsed())
        } else {
            deadline
        };
        // 3. Fresh, granted-registry agent (cannot park, cannot fan out; holds
        //    EXACTLY the operator-granted tools) under the shared sandbox. Its
        //    per-tool timeouts AND per-command shell ceiling are clamped to
        //    `deadline` (P1-2). An incoherent grant (rejected at parse) fails
        //    closed here too: terminate the attempt without running.
        match factory.build_agent(
            working_dir,
            sandbox.clone(),
            deadline,
            &task_view.grant,
            escalation_slot.clone(),
        ) {
            Err(err) => {
                tracing::error!(
                    %fleet_id, %task_id, %attempt_id, error = %err,
                    "fleet worker: invalid worker grant; terminating the attempt",
                );
                Computed::terminated(format!("invalid worker grant: {err}"))
            }
            Ok(agent) => 'run: {
                // 3a. The first message: the brief, and with it the inputs the
                //     task declared, whole. They are read as this worker's own
                //     `read_file` would read them, so a declaration never
                //     reaches past the worker's grant. A required input that
                //     cannot be delivered ends the attempt here, before any
                //     model call, with the report of every input as its reason.
                let first = match first_message(brief, task_view, working_dir, &agent).await {
                    Ok(first) => first,
                    Err(reason) => {
                        tracing::warn!(
                            %fleet_id, %task_id, %attempt_id, %reason,
                            "fleet worker: declared task inputs not delivered; terminating the attempt",
                        );
                        break 'run Computed::terminated(reason);
                    }
                };
                let input_images = first.media.clone();
                let task = Task::new(
                    TaskKind::Custom {
                        name: "fleet_task".to_string(),
                        params: serde_json::json!({
                            "fleet_id": fleet_id,
                            "task_id": task_id,
                            "attempt_id": attempt_id,
                        }),
                    },
                    TaskContext {
                        working_dir: working_dir.to_path_buf(),
                        working_memory: vec![first],
                        ..Default::default()
                    },
                );

                // 4. Run under a HARD deadline — `run_task` is cancel-safe to
                //    drop and has NO internal wall-clock cap, so the timeout
                //    wrapper is mandatory. `run_task_with_tracker` folds each
                //    response's cumulative tokens into `tracker` as it goes, so a
                //    timeout that DROPS the future still leaves the real spend
                //    readable (budget honesty on the escalation settle below).
                let start = Instant::now();
                let run =
                    tokio::time::timeout(deadline, agent.run_task_with_tracker(&task, &tracker))
                        .await;
                let elapsed = start.elapsed();
                // An endpoint that refuses image parts makes the provider send
                // the request again without them (a required one fails the
                // run instead): say when the model was not shown a declared
                // image after all.
                let unseen = input_images
                    .iter()
                    .filter(|path| octos_llm::vision::take_input_image_dropped(path))
                    .count();
                if unseen > 0 {
                    tracing::warn!(
                        %fleet_id, %task_id, %attempt_id, unseen,
                        "fleet worker: the endpoint refused image input; the model was not \
                         shown these optional declared images",
                    );
                }

                // 4a. DETERMINISM (codex round-2): read the escalation slot
                //     IMMEDIATELY after the turn, BEFORE `run_acceptance`. If the
                //     agent escalated, the attempt YIELDS — SKIP acceptance
                //     entirely (its `CommandExit` validators + side effects must
                //     NOT run, and a cancel during that window must not let the
                //     LaunchGuard record `Terminated`) and settle NON-terminally.
                //     The escalation WINS over any verdict the turn produced.
                let escalation = escalation_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(request) = escalation {
                    // Budget honesty: the REAL tokens the yielded attempt used —
                    // the final `TaskResult` count when the turn returned cleanly,
                    // else the tracker, which the agent updated after every
                    // response so it holds the cumulative spend even when a
                    // timeout dropped the `TaskResult`. Take the max so neither
                    // under-reports, with the attempt's reserved tokens as a
                    // never-zero floor (see `escalation_tokens_with_floor`). The
                    // pool's LaunchGuard uses the SAME helper on a cancel-drop.
                    let result_tokens = match &run {
                        Ok(Ok(result)) => total_tokens(&result.token_usage),
                        _ => 0,
                    };
                    let tracked = result_tokens.max(tracked_tokens(&tracker));
                    let tokens = escalation_tokens_with_floor(tracked, reserved_tokens);
                    return settle_escalation(
                        &store,
                        fleet_id,
                        task_id,
                        attempt_id,
                        request,
                        tokens,
                        owner_epoch,
                        actual_now_ms(),
                    )
                    .await;
                }

                // 5-6. Not escalated — map the result to a verdict + snapshot
                //      inputs (acceptance runs only on the clean success path).
                match run {
                    Err(_elapsed) => Computed::terminated(format!(
                        "deadline exceeded after {}s",
                        deadline.as_secs()
                    )),
                    Ok(Err(report)) => Computed::terminated(format!("run failed: {report}")),
                    Ok(Ok(result)) if !result.success => {
                        let reason = if result.output.trim().is_empty() {
                            "run did not succeed".to_string()
                        } else {
                            result.output.clone()
                        };
                        Computed::rejected(reason, &result)
                    }
                    Ok(Ok(result)) => {
                        // P1-5b: bound the acceptance phase by the REMAINING
                        // deadline so a slow `CommandExit` validator can't hold
                        // both permits past the fleet deadline. A small floor
                        // keeps a right-at-the-edge run from getting a 0ms
                        // acceptance budget.
                        let remaining = deadline
                            .checked_sub(elapsed)
                            .unwrap_or(Duration::ZERO)
                            .max(ACCEPTANCE_MIN_BUDGET);
                        match (tree_run.as_ref(), bound_base.as_ref()) {
                            // A worktree attempt: the checkout is committed
                            // (INSIDE the worker's sandbox — §4b), that commit
                            // is checked in a clean checkout of its own, and
                            // each command leaves a receipt bound to it. A tree
                            // with no change relative to the base is NO
                            // deliverable (`worktree_run`).
                            (Some(run), Some(base)) => match run.verify(base, remaining).await {
                                Ok((verdict, error)) => {
                                    Computed::from_verdict(verdict, error, &result)
                                }
                                Err(Stop(outcome)) => return outcome,
                            },
                            // The agent only runs on a worktree after admission
                            // bound its base, so this cannot happen. If it ever
                            // does, there is nothing to verify against: fail
                            // closed rather than accept an unbound tree.
                            (Some(_), None) => Computed::terminated(
                                "worktree attempt has no bound base revision".to_string(),
                            ),
                            // A scratch attempt: the mechanical gate over its
                            // working directory.
                            (None, _) => {
                                let (verdict, error) = run_acceptance(
                                    task_view,
                                    working_dir,
                                    factory,
                                    sandbox.clone(),
                                    deadline.as_secs().max(1),
                                    remaining,
                                )
                                .await;
                                Computed::from_verdict(verdict, error, &result)
                            }
                        }
                    }
                }
            }
        }
    };

    // An escalation (if any) was already settled + returned INSIDE the agent arm
    // above, BEFORE acceptance ran — so reaching here means the turn did NOT
    // escalate and the normal verdict applies.
    // (Test-only: a test can stop the attempt here, as if the host had been
    // killed after the verdict was computed and before it was committed.)
    kill_point(&store, KillPoint::BeforeCompletion).await;
    let now = actual_now_ms();

    // 7. Record the real outcome + snapshot to the store DIRECTLY (not
    //    `Fleet::record_outcome`, which cannot carry the snapshot).
    let snapshot = ChildResultSnapshot {
        output: computed.output,
        success: matches!(computed.verdict, AcceptanceVerdict::Accepted { .. }),
        tokens_used: computed.actual_tokens,
        files: computed.files,
        error: computed.error,
    };
    match store
        .complete_child(
            fleet_id,
            task_id,
            attempt_id,
            computed.verdict.clone(),
            snapshot,
            computed.actual_tokens,
            owner_epoch,
            now,
        )
        .await
    {
        Ok(CompleteOutcome::Completed) => {
            // Unblock dependents. `ready_tasks` is self-healing + atomic, so a
            // failure here is advisory — recovery/the keeper re-derives it.
            if let Err(err) = Fleet::bind(store.clone(), fleet_id).ready_tasks(now).await {
                tracing::warn!(
                    %fleet_id, error = %err,
                    "fleet worker: post-completion ready_tasks failed (advisory)",
                );
            }
            AttemptOutcome::Completed {
                verdict: computed.verdict,
            }
        }
        Ok(CompleteOutcome::Superseded) => AttemptOutcome::Superseded,
        Err(err) => {
            tracing::error!(
                %fleet_id, %task_id, %attempt_id, error = %err,
                "fleet worker: complete_child errored",
            );
            AttemptOutcome::RecordError {
                reason: err.to_string(),
            }
        }
    }
}

/// What bringing the working tree to a known state decided, when it decided
/// anything other than "run the agent".
enum Staged {
    /// A store fence was lost or the store failed; return this outcome as-is.
    Stop(AttemptOutcome),
    /// The attempt is settled without running the agent.
    Settled(Computed),
}

/// Bring the attempt's working tree to a known state before the agent runs.
/// `None` means "run the agent".
///
/// - A scratch attempt has no tree to stage.
/// - A worktree attempt runs its admission (see [`crate::worktree_run`]), which
///   may settle the attempt outright — refused, terminated, or already verified
///   from recovered work with no model call. When the agent is to run, the base
///   it was admitted against is left in `bound_base`, and a resume note (if
///   any) is appended to `brief`.
async fn stage_tree<C: Fn() -> u64>(
    tree_run: Option<&WorktreeRun<'_, C>>,
    deadline: Duration,
    brief: &mut String,
    bound_base: &mut Option<WorktreeBinding>,
) -> Option<Staged> {
    let run = tree_run?;
    match run.admit(deadline).await {
        Err(Stop(outcome)) => Some(Staged::Stop(outcome)),
        Ok(Admission::Settled {
            verdict,
            error,
            output,
        }) => Some(Staged::Settled(Computed::settled_without_agent(
            verdict, error, output,
        ))),
        Ok(Admission::RunAgent { base, resume }) => {
            if let Some(note) = resume {
                brief.push_str(&note);
            }
            *bound_base = Some(base);
            None
        }
    }
}

/// The verdict plus the fields fed into the [`ChildResultSnapshot`].
struct Computed {
    verdict: AcceptanceVerdict,
    output: String,
    files: Vec<String>,
    error: Option<String>,
    actual_tokens: u64,
}

impl Computed {
    /// Timeout / infra error — no `TaskResult` to draw from, so `0` tokens are
    /// committed (P2-2 soft-budget v1 limitation; see the module docs).
    fn terminated(reason: String) -> Self {
        Self {
            verdict: AcceptanceVerdict::Terminated {
                reason: reason.clone(),
            },
            output: String::new(),
            files: Vec::new(),
            error: Some(reason),
            actual_tokens: 0,
        }
    }

    /// A `success:false` run stop (budget / max-tokens / content-filter).
    fn rejected(reason: String, result: &TaskResult) -> Self {
        Self {
            verdict: AcceptanceVerdict::Rejected {
                reason: reason.clone(),
            },
            output: result.output.clone(),
            files: files_to_strings(result),
            error: Some(reason),
            actual_tokens: total_tokens(&result.token_usage),
        }
    }

    /// An attempt settled without running the agent: no model was called, so
    /// no tokens are committed and no files are attributed to a run.
    fn settled_without_agent(
        verdict: AcceptanceVerdict,
        error: Option<String>,
        output: String,
    ) -> Self {
        Self {
            verdict,
            output,
            files: Vec::new(),
            error,
            actual_tokens: 0,
        }
    }

    /// A `success:true` run mapped through the acceptance gate.
    fn from_verdict(
        verdict: AcceptanceVerdict,
        error: Option<String>,
        result: &TaskResult,
    ) -> Self {
        Self {
            verdict,
            output: result.output.clone(),
            files: files_to_strings(result),
            error,
            actual_tokens: total_tokens(&result.token_usage),
        }
    }
}

fn files_to_strings(result: &TaskResult) -> Vec<String> {
    result
        .files_modified
        .iter()
        .map(|p| p.display().to_string())
        .collect()
}

/// The meaningful token fields, summed: input + output + reasoning. Cache
/// read/write tokens are excluded (they are not fresh work).
fn total_tokens(usage: &TokenUsage) -> u64 {
    u64::from(usage.input_tokens)
        + u64::from(usage.output_tokens)
        + u64::from(usage.reasoning_tokens)
}

/// The live cumulative spend the agent folded into `tracker` after every LLM
/// response (input + output). Read outside any await — the fields are atomics.
/// The pool's [`crate::pool`] LaunchGuard reads the SAME tracker on a cancel so
/// its escalation settle commits the real spend, not 0.
pub(crate) fn tracked_tokens(tracker: &TokenTracker) -> u64 {
    u64::from(tracker.input_tokens.load(Ordering::Relaxed))
        + u64::from(tracker.output_tokens.load(Ordering::Relaxed))
}

/// The tokens an escalation settle should commit — it must be IMPOSSIBLE to
/// settle 0 while real tokens were used. `tracked` is the yielded attempt's REAL
/// live spend, read directly from the shared [`TokenTracker`] the agent updates
/// after every response (an atomic, so always reliable) — on the normal path
/// max'd with the final `TaskResult`. `reserved` is the attempt's RESERVED
/// tokens (the budget-admission estimate), passed in RELIABLY by the pool (it is
/// `PoolConfig::projected_tokens`, the exact amount `launch_child` reserved) —
/// NOT re-fetched via a fallible store read that could zero the floor.
///
/// - `tracked > 0` (real work happened): settle `tracked` — the true spend,
///   never 0, and never inflated to the reservation.
/// - `tracked == 0` (genuinely no tracked spend, e.g. a cancel before any
///   response): fall back to `reserved` as the never-zero floor, so a fresh
///   post-grant attempt can't double-spend the budget.
///
/// A 0-settle is therefore possible ONLY when the attempt genuinely reserved 0
/// AND used 0 — nothing was spent, so there is nothing to re-spend. Shared by
/// `run_attempt` (the normal escalation path) and the pool's LaunchGuard (the
/// cancel path) so BOTH settle honestly from reliable inputs.
pub(crate) fn escalation_tokens_with_floor(tracked: u64, reserved: u64) -> u64 {
    if tracked > 0 { tracked } else { reserved }
}

/// The worker's first user message: `brief`, with the inputs the task declared
/// attached ([`octos_agent::task_inputs`]). `Err` carries the reason a required
/// input could not be delivered, followed by what became of every input.
async fn first_message(
    brief: String,
    task_view: &TaskView,
    working_dir: &Path,
    agent: &octos_agent::Agent,
) -> Result<Message, String> {
    use octos_agent::task_inputs::{
        InputAuthority, InputContext, input_budget_tokens, resolve_declared_inputs,
    };

    let mut message = Message::user(brief);
    if task_view.inputs.is_empty() {
        return Ok(message);
    }
    let llm = agent.llm_provider();
    // The window is a sync accessor some providers learn asynchronously; the
    // agent loop waits for it before its first window-dependent decision too.
    llm.ensure_ready().await;
    let budget_tokens = input_budget_tokens(llm.context_window());
    let accepts_images = llm.accepts_image_input();
    let inputs = task_view.inputs.clone();
    let base_dir = working_dir.to_path_buf();
    let scope = crate::closed_registry::filesystem_scope_of(&task_view.grant);
    let resolved = tokio::task::spawn_blocking(move || {
        resolve_declared_inputs(
            &inputs,
            &InputContext {
                authority: InputAuthority::Filesystem {
                    base_dir: &base_dir,
                    scope,
                },
                budget_tokens,
                accepts_images,
            },
        )
    })
    .await
    .map_err(|err| format!("task inputs could not be read: {err}"))?;
    match resolved {
        Ok(resolved) => {
            tracing::info!(
                delivered = resolved.report.delivered().count(),
                omitted = resolved.report.omitted().count(),
                used_tokens = resolved.report.used_tokens,
                budget_tokens = resolved.report.budget_tokens,
                "fleet worker: task inputs for the first request:\n{}",
                resolved.report.summary(),
            );
            resolved.attach_to(&mut message);
            Ok(message)
        }
        Err(err) => Err(format!("{err}\n{}", err.report.summary())),
    }
}

/// Render the task brief the worker agent sees: title + detail + the
/// acceptance criteria as text (so the agent knows what "done" means).
fn render_brief(task_view: &TaskView) -> String {
    let mut brief = format!("# Task: {}\n", task_view.title);
    if !task_view.detail.trim().is_empty() {
        brief.push('\n');
        brief.push_str(task_view.detail.trim());
        brief.push('\n');
    }
    if !task_view.acceptance.is_empty() {
        brief.push_str("\n## Acceptance criteria — ALL must hold\n");
        for crit in &task_view.acceptance {
            let how = match &crit.verifier {
                Verifier::FileExists { path } => format!("file `{path}` must exist"),
                Verifier::CommandExit { cmd, code } => {
                    format!("`{cmd}` must exit with code {code}")
                }
                Verifier::ValidatorRef { id } => format!("validator `{id}` must pass"),
                Verifier::Manual => "manual verification".to_string(),
            };
            brief.push_str(&format!("- {} ({})\n", crit.description, how));
        }
    }
    brief
}

/// Run the mechanical acceptance gate over the task's criteria. Returns the
/// verdict and, on rejection, a human-readable reason.
///
/// - `FileExists{path}` is evaluated IN THE WORKER (P1-5a) via
///   [`check_file_exists_confined`]: lexically confined, then `canonicalize`d
///   and asserted to stay UNDER the canonical workspace root as a regular file
///   — so an in-workspace symlink (`out.txt -> /etc/passwd`) cannot escape the
///   way the symlink-following `ValidatorRunner` FileExists check would.
/// - `CommandExit{cmd, code:0}` → a required [`ValidatorSpec::Command`] run
///   through the [`ValidatorRunner`] (split into program + argv, NO shell;
///   passes iff exit `0`, so a non-zero expected `code` is unsupported).
///
/// **Fail-closed (P1-5a):** any criterion the executor cannot mechanically
/// verify — `Manual`, `ValidatorRef`, `CommandExit{code != 0}`, an empty
/// command, an absent file, or a workspace-escaping `FileExists` — REJECTS the
/// gate. Criteria carry no `required` flag, so all are treated as required; we
/// never drop-to-pass on the agent's own self-report. Only a task with NO
/// criteria at all falls back to the run's own `success` as the gate.
///
/// Command validators run under the SHARED `sandbox` instance the agent ran
/// under (P1-3-fix / P1-5c), and the whole `CommandExit` phase is bounded by
/// `remaining` (P1-5b) so it can't hold permits past the fleet deadline.
async fn run_acceptance(
    task_view: &TaskView,
    workspace_root: &Path,
    factory: &AgentFactory,
    sandbox: Arc<dyn Sandbox>,
    max_shell_timeout_secs: u64,
    mut remaining: Duration,
) -> (AcceptanceVerdict, Option<String>) {
    let mut command_validators: Vec<Validator> = Vec::new();
    let mut evidence: Vec<EvidenceRef> = Vec::new();
    // Fail-closed: criteria we cannot mechanically verify (or that fail /
    // escape the workspace) reject the gate — we never drop-to-pass.
    let mut unverifiable: Vec<String> = Vec::new();

    for crit in &task_view.acceptance {
        match &crit.verifier {
            Verifier::FileExists { path } => {
                match check_file_exists_confined(workspace_root, path) {
                    Ok(Some(canonical)) => evidence.push(EvidenceRef {
                        kind: "file_exists".to_string(),
                        locator: canonical.display().to_string(),
                        sha256: String::new(),
                        captured_at_ms: 0,
                    }),
                    Ok(None) => unverifiable.push(format!(
                        "{}: file `{path}` not found under the workspace",
                        crit.id
                    )),
                    Err(reason) => unverifiable.push(format!("{}: {reason}", crit.id)),
                }
            }
            Verifier::CommandExit { cmd, code } if *code == 0 => {
                let mut parts = cmd.split_whitespace();
                match parts.next() {
                    Some(prog) => command_validators.push(mechanical(
                        &crit.id,
                        ValidatorSpec::Command {
                            cmd: prog.to_string(),
                            args: parts.map(str::to_string).collect(),
                        },
                    )),
                    None => unverifiable.push(format!("{}: empty CommandExit command", crit.id)),
                }
            }
            other => unverifiable.push(format!(
                "{}: unsupported verifier {other:?} (v1 executor)",
                crit.id
            )),
        }
    }

    // (a) Any unverifiable/failed criterion fails the gate closed — an executor
    //     that cannot check "done" must not certify it done.
    if !unverifiable.is_empty() {
        let reason = format!(
            "acceptance cannot be verified — {}",
            unverifiable.join("; ")
        );
        tracing::warn!(
            %reason,
            "fleet worker: acceptance gate fails closed on unsupported/failed criteria",
        );
        return (
            AcceptanceVerdict::Rejected {
                reason: reason.clone(),
            },
            Some(reason),
        );
    }

    // No `CommandExit` validators — any `FileExists` criteria already passed
    // in-worker, so the (possibly empty) evidence set IS the gate.
    if command_validators.is_empty() {
        return (AcceptanceVerdict::Accepted { evidence }, None);
    }

    // (P1-5c) Command validators under the SHARED sandbox. (round-4 P1) Drive
    // them ONE AT A TIME with a SHRINKING remaining budget: each validator's
    // own `timeout_ms` is set to the remaining deadline, so the validator's
    // cancellation-safe internal `timeout` + `kill_child_process` actually
    // group-kills the subprocess AT the deadline. Dropping an outer
    // `tokio::time::timeout` future does NOT kill a Tokio child, so relying on
    // it alone would leak a `sleep`ing subprocess past the recorded terminal
    // state. Subtracting each run's elapsed keeps the TOTAL phase bounded by
    // the initial `remaining`.
    // The acceptance gate runs `CommandExit` validators through the SAME granted
    // registry the agent held (so the shell is configured identically). An
    // incoherent grant would already have failed the agent build above; handle
    // the Result defensively.
    let registry = match factory.build_registry_with(
        workspace_root,
        sandbox.clone(),
        max_shell_timeout_secs,
        &task_view.grant,
        // Acceptance validators never call tools, so the escalate valve here is
        // never invoked — a throwaway slot suffices (the agent path threads the
        // real one). Acceptance only runs on a NON-escalated turn anyway.
        Arc::new(Mutex::new(None)),
    ) {
        Ok(registry) => registry,
        Err(err) => {
            let reason = format!("invalid worker grant for acceptance: {err}");
            return (
                AcceptanceVerdict::Terminated {
                    reason: reason.clone(),
                },
                Some(reason),
            );
        }
    };
    let runner = ValidatorRunner::new(Arc::new(registry), workspace_root.to_path_buf())
        .with_sandbox(sandbox);
    let invocation = ValidatorInvocation::new(
        ValidatorPhase::Completion,
        workspace_root.to_path_buf(),
        "fleet-worker".to_string(),
    );

    let deadline_terminated = || {
        let reason = "acceptance deadline exceeded".to_string();
        (
            AcceptanceVerdict::Terminated {
                reason: reason.clone(),
            },
            Some(reason),
        )
    };

    let mut outcomes: Vec<ValidatorOutcome> = Vec::with_capacity(command_validators.len());
    for mut validator in command_validators {
        if remaining.is_zero() {
            // Earlier validators consumed the whole acceptance budget — fail
            // closed on the deadline rather than run one with a 0ms timeout.
            return deadline_terminated();
        }
        // Bound THIS validator by the remaining budget so its OWN timeout+kill
        // fire at the deadline (min with any pre-configured timeout).
        let budget_ms = u64::try_from(remaining.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        validator.timeout_ms = Some(match validator.timeout_ms {
            Some(configured) => configured.min(budget_ms),
            None => budget_ms,
        });

        let started = Instant::now();
        // Coarse outer backstop ONLY (grace beyond the per-validator budget so
        // the validator's own internal timeout+kill wins the race and returns a
        // `Timeout` outcome). It guards a validator hanging outside that awaited
        // kill path — never the killing itself.
        let slice = std::slice::from_ref(&validator);
        let batch = tokio::time::timeout(
            remaining + ACCEPTANCE_BACKSTOP_GRACE,
            runner.run_all(&invocation, slice),
        )
        .await;
        remaining = remaining.saturating_sub(started.elapsed());
        match batch {
            Ok(mut got) => outcomes.append(&mut got),
            // The backstop fired (a validator hung past its own killing budget):
            // we can't prove the subprocess died, so fail closed on the deadline.
            Err(_elapsed) => return deadline_terminated(),
        }
    }

    // A validator group-killed at its deadline reports `Timeout` — that is a
    // deadline overrun (Terminated), distinct from a clean `Fail` (Rejected).
    if outcomes
        .iter()
        .any(|o| o.status == ValidatorStatus::Timeout)
    {
        return deadline_terminated();
    }

    let passed = outcomes.iter().all(|o| o.required_gate_passed());

    if passed {
        evidence.extend(outcomes.iter().map(|o| {
            EvidenceRef {
                kind: o.kind.clone(),
                locator: o
                    .evidence_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| o.validator_id.clone()),
                sha256: String::new(),
                captured_at_ms: o.started_at.timestamp_millis().max(0) as u64,
            }
        }));
        (AcceptanceVerdict::Accepted { evidence }, None)
    } else {
        let failed: Vec<String> = outcomes
            .iter()
            .filter(|o| !o.required_gate_passed())
            .map(|o| format!("{}: {}", o.validator_id, o.reason))
            .collect();
        let reason = format!("acceptance failed — {}", failed.join("; "));
        (
            AcceptanceVerdict::Rejected {
                reason: reason.clone(),
            },
            Some(reason),
        )
    }
}

/// Cap for an in-sandbox worktree git op (populate/commit). Bounded so a hung
/// clean/smudge filter or `post-commit` hook can't retain pool permits; the
/// effective deadline is `min(this, attempt deadline)` (git ops are fast, so
/// this is a generous ceiling that only binds a pathological hang).
const WORKTREE_GIT_OP_DEADLINE: Duration = Duration::from_secs(120);

/// Build the sandboxed git-op command: wrap it in the worker's sandbox, put it in
/// its own process group (so the timeout can group-kill a detached filter/hook
/// child), STRIP controller secrets from its environment, and keep git away
/// from every configuration outside the repository. A worktree attempt's
/// acceptance commands are built the same way, for the same reasons.
pub(crate) fn sandboxed_git_command(
    sandbox: &Arc<dyn Sandbox>,
    cwd: &Path,
    shell_cmd: &str,
) -> tokio::process::Command {
    let mut command = sandbox.wrap_command(shell_cmd, cwd);
    #[cfg(unix)]
    {
        // Own process group so the timeout can SIGTERM→SIGKILL the whole tree
        // (a planted filter/hook may detach a child).
        command.process_group(0);
    }
    // HIGH (controller-hijack, fix 1): strip provider/API keys + injection vars
    // exactly as the shell tool does, so a worker-planted `.git` `filter.*`/hook
    // that dumps `env` during the populate/commit never sees controller secrets
    // (a Full-network worker would otherwise exfiltrate them).
    octos_agent::sanitize_default_subprocess_env(&mut command);
    // Git reads no configuration from outside the repository — not the user's
    // (`~/.gitconfig`), not the system's — exactly as the agent's own `git`
    // commands do (the shell tool masks both). The repository's LOCAL config
    // still applies, at the worker's contained grant. Two reasons: what a task
    // produces must not depend on the personal settings of whoever runs the
    // server; and under a restricted-read sandbox, where `~/.gitconfig` exists
    // but may not be read, git would not start at all (it dies on a config
    // file it is denied instead of skipping it).
    command
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

/// Run a git shell command INSIDE the worker's sandbox, BOUNDED by
/// `min(deadline, WORKTREE_GIT_OP_DEADLINE)` with a cancellation-safe
/// process-group kill on timeout (codex fix #4; mirrors the command-validator
/// timeout). The child is spawned in its own process group so a detached
/// filter/hook child is reaped too.
///
/// `require_success` decides how a CLEAN (non-timeout) exit is judged:
/// - `true` (the POPULATE, `git reset --hard`): a NON-ZERO exit is a FAILURE
///   (`Err`) — an unpopulated tree means the agent would run in a partial/empty
///   checkout, so the attempt must fail rather than proceed (fix 4).
/// - `false` (the deliverable COMMIT): the exit code is NOT gated on — a clean
///   tree is a deliberate no-op (exit 0) and a worker's own broken `filter.*`
///   (contained) must not read as infra failure; the authoritative check is
///   whether the branch advanced, read host-side.
///
/// `Err` also on a spawn failure or a DEADLINE (the child + its group are
/// SIGTERM→SIGKILL'd).
pub(crate) async fn run_sandboxed_git(
    sandbox: &Arc<dyn Sandbox>,
    cwd: &Path,
    shell_cmd: &str,
    deadline: Duration,
    require_success: bool,
) -> Result<(), String> {
    let bounded = deadline
        .min(WORKTREE_GIT_OP_DEADLINE)
        .max(Duration::from_secs(1));
    let mut command = sandboxed_git_command(sandbox, cwd, shell_cmd);
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to spawn sandboxed git op: {e}"))?;
    let pid = child.id();
    match tokio::time::timeout(bounded, child.wait()).await {
        Ok(Ok(status)) => {
            if require_success && !status.success() {
                Err(format!("sandboxed git op exited with {status}"))
            } else {
                Ok(())
            }
        }
        Ok(Err(e)) => Err(format!("sandboxed git op wait failed: {e}")),
        Err(_elapsed) => {
            if let Some(pid) = pid {
                octos_agent::kill_child_process(pid).await;
            }
            Err(format!(
                "sandboxed git op timed out after {}s (killed)",
                bounded.as_secs()
            ))
        }
    }
}

/// codex fix #5 — POPULATE a `--no-checkout` worktree's working tree INSIDE the
/// worker's sandbox (via `git reset --hard`), so a worker-planted local smudge
/// filter runs at the WORKER's grant (contained), never host-side as the daemon
/// during the controller's `git worktree add`. Returns `None` on success;
/// `Some(reason)` on failure/timeout, so the caller terminates the attempt
/// rather than run the agent in an empty tree. Only for a checkout the
/// controller just created empty — a directory that holds an attempt's work is
/// never reset.
pub(crate) async fn populate_worktree(
    sandbox: &Arc<dyn Sandbox>,
    checkout: &Path,
    deadline: Duration,
) -> Option<String> {
    let cmd = octos_runtime_support::worktree_populate_command();
    // require_success = true (fix 4): a non-zero `git reset --hard` left the tree
    // unpopulated — FAIL the attempt rather than run the agent in an empty tree.
    match run_sandboxed_git(sandbox, checkout, &cmd, deadline, true).await {
        Ok(()) => None,
        Err(err) => Some(format!("worktree populate failed: {err}")),
    }
}

/// Evaluate a `FileExists` criterion IN THE WORKER, resistant to symlink
/// escape (P1-5a). Confines `path` lexically (via [`confined_relative`]), then
/// resolves it under `workspace_root` following symlinks (`canonicalize`) and
/// asserts the canonical target stays UNDER the canonical workspace root and is
/// a regular file.
///
/// Returns `Ok(Some(canonical))` when the file exists and is confined,
/// `Ok(None)` when it is simply absent (fail-closed "not found"), and `Err`
/// when it exists but escapes the workspace or isn't a regular file.
///
/// **Point-in-time only (TOCTOU, P2).** The containment `canonicalize` and the
/// follow-up `metadata` are distinct syscalls, so a concurrent writer that
/// swaps an in-workspace file for an external symlink between them can have
/// `metadata` follow the symlink. This is sound ONLY under v1's
/// single-writer-per-task-workspace assumption (see the module "Known v1
/// limitations"); it is a point-in-time confinement, not a race-proof absolute
/// guarantee against a hostile concurrent mutator of the task's own workspace.
pub(crate) fn check_file_exists_confined(
    workspace_root: &Path,
    path: &str,
) -> Result<Option<PathBuf>, String> {
    confined_relative(path)?;
    let target = workspace_root.join(path);
    // `canonicalize` follows symlinks and requires existence; a missing target
    // (or a dangling symlink) is "not found", not an escape.
    let canonical = match std::fs::canonicalize(&target) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    let canonical_root = std::fs::canonicalize(workspace_root)
        .map_err(|e| format!("cannot canonicalize workspace root: {e}"))?;
    if !canonical.starts_with(&canonical_root) {
        return Err(format!(
            "file `{path}` resolves OUTSIDE the workspace (symlink escape)"
        ));
    }
    match std::fs::metadata(&canonical) {
        Ok(m) if m.is_file() => Ok(Some(canonical)),
        Ok(_) => Err(format!("`{path}` exists but is not a regular file")),
        Err(e) => Err(format!("cannot stat `{path}`: {e}")),
    }
}

/// Reject a `FileExists` acceptance path that isn't lexically confined to the
/// task workspace. An absolute path (`/etc/passwd`) or one with a `..`
/// component (`../../etc/passwd`) could assert outside the worker's cwd. This
/// is the LEXICAL half; [`check_file_exists_confined`] adds symlink-resolved
/// confinement on top.
fn confined_relative(path: &str) -> Result<(), String> {
    use std::path::Component;
    let p = Path::new(path);
    if p.is_absolute() {
        return Err(format!(
            "FileExists path `{path}` must be workspace-relative, not absolute"
        ));
    }
    for comp in p.components() {
        match comp {
            Component::ParentDir => {
                return Err(format!(
                    "FileExists path `{path}` must not escape the workspace with `..`"
                ));
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(format!(
                    "FileExists path `{path}` must be workspace-relative"
                ));
            }
            Component::Normal(_) | Component::CurDir => {}
        }
    }
    Ok(())
}

/// A hard-required completion-phase validator for `spec`.
fn mechanical(id: &str, spec: ValidatorSpec) -> Validator {
    Validator {
        id: id.to_string(),
        required: true,
        soft_fail: false,
        timeout_ms: None,
        phase: ValidatorPhaseKind::Completion,
        spec,
    }
}
