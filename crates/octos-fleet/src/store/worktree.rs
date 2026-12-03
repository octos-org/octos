//! The durable records behind a task that runs in a git worktree.
//!
//! A worktree task is never restarted from its branch's last commit when an
//! attempt is interrupted: it recovers what the attempt left. For that the
//! kernel remembers three things:
//!
//! - **the base** — [`FleetKernelStore::bind_worktree`] records the worktree
//!   and the immutable base revision once per fleet generation, before the
//!   worker edits anything;
//! - **which directory holds the work** —
//!   [`FleetKernelStore::mark_worktree_populated`]. Every attempt works in a
//!   directory of its own; the record moves to it only when it holds the tree;
//! - **every acceptance run** — [`FleetKernelStore::begin_verification`] writes the
//!   intent (command + exact tree) before the command starts and
//!   [`FleetKernelStore::commit_verification`] writes its outcome.
//!   [`FleetKernelStore::find_verification`] reads back a committed outcome for
//!   an exact run, so a caller can decide not to repeat it; an intent with no
//!   outcome is an unknown result, never a verdict.
//!
//! Every write here is fenced by the SAME four-part predicate as
//! [`FleetKernelStore::complete_child`] — the child's current attempt, attempt
//! `Running`, attempt generation == fleet generation, lease `owner_epoch` — and
//! by the terminal-fleet fence. A stale attempt's write is a typed `Superseded`
//! with zero mutation, never an error.

use super::*;

/// Result of [`FleetKernelStore::bind_worktree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindWorktreeOutcome {
    /// The binding now in force for this generation. Its `base_commit` /
    /// `base_tree` are the ones recorded when the generation was FIRST bound,
    /// whatever the request proposed.
    Bound(WorktreeBinding),
    /// The attempt lost the fence; nothing changed.
    Superseded,
}

/// Result of [`FleetKernelStore::begin_verification`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeginVerification {
    /// The intent is recorded: the caller runs the command, then commits its
    /// outcome under `op_id`.
    Run {
        op_id: String,
        /// How many earlier intents for this exact run have no outcome — runs
        /// that were started and whose result is unknown.
        unknown_prior: usize,
    },
    /// The attempt lost the fence; nothing changed.
    Superseded,
}

impl FleetKernelStore {
    /// Bind a task to its worktree and base revision.
    ///
    /// The first bind of a fleet generation records the request: its
    /// `base_commit` / `base_tree`, and its (still unpopulated) checkout. Every
    /// later bind of the SAME generation changes NOTHING and hands the stored
    /// binding back — the base is immutable however far the branch has advanced
    /// and whatever the caller read this time, and the recorded checkout keeps
    /// naming the directory that holds the work until
    /// [`Self::mark_worktree_populated`] moves it. A bind under a NEW generation
    /// (after a replan) replaces the binding.
    #[allow(clippy::too_many_arguments)] // 4-part predicate + the request are irreducible here
    pub async fn bind_worktree(
        &self,
        fleet_id: &str,
        child_id: &str,
        attempt_id: &str,
        owner_epoch: u64,
        request: WorktreeBindRequest,
        now_ms: u64,
    ) -> Result<BindWorktreeOutcome> {
        ensure_key_safe(&[fleet_id, child_id, attempt_id])?;
        let db = self.db.clone();
        let fleet_id = fleet_id.to_string();
        let child_id = child_id.to_string();
        let attempt_id = attempt_id.to_string();
        let held = self.io_gate.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || -> Result<BindWorktreeOutcome> {
            let _held = held;
            let wtx = db.begin_write()?;
            let binding = {
                let mut children = wtx.open_table(FLEET_CHILDREN)?;
                let attempts = wtx.open_table(ATTEMPTS)?;
                let fleets = wtx.open_table(FLEETS)?;
                let Some((mut child, _, fleet)) = current_attempt(
                    &children,
                    &attempts,
                    &fleets,
                    &fleet_id,
                    &child_id,
                    &attempt_id,
                    owner_epoch,
                )?
                else {
                    return Ok(BindWorktreeOutcome::Superseded);
                };

                if let Some(existing) = child.worktree.as_ref() {
                    if existing.generation == fleet.generation {
                        return Ok(BindWorktreeOutcome::Bound(existing.clone()));
                    }
                }
                let binding = WorktreeBinding {
                    generation: fleet.generation,
                    repo_root: request.repo_root,
                    branch: request.branch,
                    checkout: request.checkout,
                    base_commit: request.base_commit,
                    base_tree: request.base_tree,
                    bound_at_ms: now_ms,
                    populated: false,
                };
                child.worktree = Some(binding.clone());
                child.updated_at_ms = now_ms;
                children.insert(
                    child_key(&fleet_id, &child_id).as_str(),
                    serde_json::to_string(&child)?.as_str(),
                )?;
                binding
            };
            wtx.commit()?;
            Ok(BindWorktreeOutcome::Bound(binding))
        })
        .await
        .wrap_err("join bind_worktree")?
    }

    /// Record that `checkout` now holds the task's tree: the worker finished
    /// populating it, so a later attempt may trust and recover what it finds
    /// there. The binding's checkout moves to `checkout` and becomes populated
    /// in ONE write — the record never names a directory that is still empty as
    /// the one holding the work. A missing binding (or one from an older
    /// generation) is an `Err`: populate is only ever recorded after a
    /// successful [`Self::bind_worktree`].
    pub async fn mark_worktree_populated(
        &self,
        fleet_id: &str,
        child_id: &str,
        attempt_id: &str,
        owner_epoch: u64,
        checkout: &str,
        now_ms: u64,
    ) -> Result<CompleteOutcome> {
        ensure_key_safe(&[fleet_id, child_id, attempt_id])?;
        let db = self.db.clone();
        let fleet_id = fleet_id.to_string();
        let child_id = child_id.to_string();
        let attempt_id = attempt_id.to_string();
        let checkout = checkout.to_string();
        let held = self.io_gate.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || -> Result<CompleteOutcome> {
            let _held = held;
            let wtx = db.begin_write()?;
            {
                let mut children = wtx.open_table(FLEET_CHILDREN)?;
                let attempts = wtx.open_table(ATTEMPTS)?;
                let fleets = wtx.open_table(FLEETS)?;
                let Some((mut child, _, fleet)) = current_attempt(
                    &children,
                    &attempts,
                    &fleets,
                    &fleet_id,
                    &child_id,
                    &attempt_id,
                    owner_epoch,
                )?
                else {
                    return Ok(CompleteOutcome::Superseded);
                };
                let generation = fleet.generation;
                match child.worktree.as_mut() {
                    Some(binding) if binding.generation == generation => {
                        binding.checkout = checkout;
                        binding.populated = true;
                    }
                    _ => bail!(
                        "mark_worktree_populated: {fleet_id}/{child_id} has no worktree bound \
                         for generation {generation}"
                    ),
                }
                child.updated_at_ms = now_ms;
                children.insert(
                    child_key(&fleet_id, &child_id).as_str(),
                    serde_json::to_string(&child)?.as_str(),
                )?;
            }
            wtx.commit()?;
            Ok(CompleteOutcome::Completed)
        })
        .await
        .wrap_err("join mark_worktree_populated")?
    }

    /// The outcome already committed for an exact run, if there is one.
    ///
    /// "The exact run" is the current fleet generation plus the request's
    /// phase, criterion, command, commit and tree digest. Only a record that
    /// carries an exit code counts: an intent with no outcome, or an outcome
    /// with no exit code (the process was ended by a signal), is not a verdict.
    /// When several qualify the latest is returned.
    ///
    /// A plain read, not fenced: a superseded attempt may learn what was
    /// committed, and every write it would base on that is refused.
    pub async fn find_verification(
        &self,
        fleet_id: &str,
        child_id: &str,
        request: &VerificationRequest,
    ) -> Result<Option<VerificationRecord>> {
        ensure_key_safe(&[fleet_id, child_id])?;
        let Some(fleet) = self.get_fleet(fleet_id).await? else {
            return Ok(None);
        };
        let Some(child) = self.get_child(fleet_id, child_id).await? else {
            return Ok(None);
        };
        Ok(child.verifications.into_iter().rev().find(|record| {
            record.is_run(fleet.generation, request)
                && record
                    .result
                    .as_ref()
                    .is_some_and(|result| result.exit_status.is_some())
        }))
    }

    /// Record the INTENT to run `request.command` against the exact tree
    /// `(request.commit, request.tree_digest)`, before the command starts.
    ///
    /// A new intent is always appended — whether to run at all is the caller's
    /// decision, taken from [`Self::find_verification`]. Earlier intents for
    /// the same exact run that have no outcome are counted in `unknown_prior`.
    #[allow(clippy::too_many_arguments)] // 4-part predicate + the request are irreducible here
    pub async fn begin_verification(
        &self,
        fleet_id: &str,
        child_id: &str,
        attempt_id: &str,
        owner_epoch: u64,
        request: VerificationRequest,
        now_ms: u64,
    ) -> Result<BeginVerification> {
        ensure_key_safe(&[fleet_id, child_id, attempt_id])?;
        let db = self.db.clone();
        let fleet_id = fleet_id.to_string();
        let child_id = child_id.to_string();
        let attempt_id = attempt_id.to_string();
        let op_id = Uuid::new_v4().to_string();
        let held = self.io_gate.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || -> Result<BeginVerification> {
            let _held = held;
            let wtx = db.begin_write()?;
            let unknown_prior = {
                let mut children = wtx.open_table(FLEET_CHILDREN)?;
                let attempts = wtx.open_table(ATTEMPTS)?;
                let fleets = wtx.open_table(FLEETS)?;
                let Some((mut child, _, fleet)) = current_attempt(
                    &children,
                    &attempts,
                    &fleets,
                    &fleet_id,
                    &child_id,
                    &attempt_id,
                    owner_epoch,
                )?
                else {
                    return Ok(BeginVerification::Superseded);
                };
                let generation = fleet.generation;
                let unknown_prior = child
                    .verifications
                    .iter()
                    .filter(|r| r.is_run(generation, &request) && r.result.is_none())
                    .count();
                child.verifications.push(VerificationRecord {
                    op_id: op_id.clone(),
                    attempt_id: attempt_id.clone(),
                    generation,
                    phase: request.phase,
                    criterion_id: request.criterion_id,
                    command: request.command,
                    commit: request.commit,
                    tree_digest: request.tree_digest,
                    started_at_ms: now_ms,
                    result: None,
                });
                child.updated_at_ms = now_ms;
                children.insert(
                    child_key(&fleet_id, &child_id).as_str(),
                    serde_json::to_string(&child)?.as_str(),
                )?;
                unknown_prior
            };
            wtx.commit()?;
            Ok(BeginVerification::Run {
                op_id,
                unknown_prior,
            })
        })
        .await
        .wrap_err("join begin_verification")?
    }

    /// Commit the outcome of the run recorded as `op_id`, returning the
    /// completed record. `Ok(None)` when the attempt lost the fence or `op_id`
    /// is not one of ITS OWN intents — a late result from a superseded attempt
    /// is dropped, never attached. Committing an already-committed run returns
    /// the stored record unchanged.
    #[allow(clippy::too_many_arguments)] // 4-part predicate + the outcome are irreducible here
    pub async fn commit_verification(
        &self,
        fleet_id: &str,
        child_id: &str,
        attempt_id: &str,
        owner_epoch: u64,
        op_id: &str,
        exit_status: Option<i32>,
        output_sha256: String,
        now_ms: u64,
    ) -> Result<Option<VerificationRecord>> {
        ensure_key_safe(&[fleet_id, child_id, attempt_id])?;
        let db = self.db.clone();
        let fleet_id = fleet_id.to_string();
        let child_id = child_id.to_string();
        let attempt_id = attempt_id.to_string();
        let op_id = op_id.to_string();
        let held = self.io_gate.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || -> Result<Option<VerificationRecord>> {
            let _held = held;
            let wtx = db.begin_write()?;
            let record = {
                let mut children = wtx.open_table(FLEET_CHILDREN)?;
                let attempts = wtx.open_table(ATTEMPTS)?;
                let fleets = wtx.open_table(FLEETS)?;
                let Some((mut child, _, _)) = current_attempt(
                    &children,
                    &attempts,
                    &fleets,
                    &fleet_id,
                    &child_id,
                    &attempt_id,
                    owner_epoch,
                )?
                else {
                    return Ok(None);
                };
                let Some(record) = child
                    .verifications
                    .iter_mut()
                    .find(|r| r.op_id == op_id && r.attempt_id == attempt_id)
                else {
                    return Ok(None);
                };
                if record.result.is_some() {
                    return Ok(Some(record.clone()));
                }
                record.result = Some(VerificationResult {
                    exit_status,
                    output_sha256,
                    finished_at_ms: now_ms,
                });
                let record = record.clone();
                child.updated_at_ms = now_ms;
                children.insert(
                    child_key(&fleet_id, &child_id).as_str(),
                    serde_json::to_string(&child)?.as_str(),
                )?;
                record
            };
            wtx.commit()?;
            Ok(Some(record))
        })
        .await
        .wrap_err("join commit_verification")?
    }
}
