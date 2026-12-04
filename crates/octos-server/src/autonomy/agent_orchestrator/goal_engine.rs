//! Goal lifecycle, scopes, ledger sync, token budgets, verifier, and task-row reconciliation.

use super::*;

impl InProcessAgentOrchestrator {
    /// #1935 codex round 3 (TOCTOU) — capture the goal identity AND the
    /// objective the completion verifier will judge in ONE state-lock
    /// acquisition. Reading them through two separate calls
    /// (`goal_id_for_session` + `goal_objective_for_test`) left a window
    /// where a clear/recreate between the reads paired the OLD objective
    /// with the NEW goal_id (or a same-objective recreate slipped both
    /// optional checks) — a mixed snapshot that
    /// [`Self::maybe_complete_goal_from_model`]'s per-field rechecks could
    /// not catch. Every verifier call site takes this snapshot, grades
    /// `snapshot.objective`, and passes the whole snapshot to the completion
    /// gate, which re-checks BOTH fields against the live record.
    ///
    /// Returns `None` when the session has no goal under its scoped key or
    /// the goal belongs to a different profile — there is nothing safe to
    /// verify, so callers skip the verifier spend entirely.
    pub(crate) fn goal_verification_snapshot(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> Option<GoalVerificationSnapshot> {
        let key = self.scoped_goal_key(session_id);
        let state = self.state();
        let goal = state.goals.get(&key)?;
        if goal.profile_id != profile_id {
            return None;
        }
        Some(GoalVerificationSnapshot {
            goal_id: goal.goal_id.clone(),
            objective: goal.objective.clone(),
            revision: goal.revision,
        })
    }

    /// #1666 residue — register (or clear) the per-project goal-store scope
    /// for a wire session id. The goal/autonomy half of `appui.sessions_in_cwd`
    /// isolation, called from `register_session_ledger_scope` right beside
    /// `ledger.set_session_scope` so the goal store and the ledger agree on
    /// each session's cwd scope. Mirrors
    /// [`UiProtocolLedger::set_session_scope`].
    /// Returns the goal-store key this registration establishes for
    /// `session_id`, computed INSIDE the same `goal_scopes` lock acquisition
    /// (#2065): registration and capture used to be two
    /// separate lock acquisitions (`set_goal_scope` then `scoped_goal_key`),
    /// a TOCTOU on a multi-thread runtime — a concurrent same-wire open
    /// could flip the last-writer-wins map between them and the caller
    /// would pin the OTHER open's key. A caller that pins the RETURNED key
    /// cannot observe an interleaved flip; the race is unrepresentable at
    /// this capture site.
    pub(crate) fn set_goal_scope(
        &self,
        session_id: &SessionKey,
        scope: Option<String>,
    ) -> SessionKey {
        // #1973 fix-round 4b — GC snapshot: the scoped-goal keys currently in
        // the store, taken (and the state lock RELEASED) BEFORE the
        // goal_scopes lock — the two locks must never nest in that order
        // anywhere else, and this way they never nest at all.
        let gc_live_goal_keys = self.goal_key_snapshot_for_scope_gc();
        let mut scopes = lock_unpoisoned(&self.shared.goal_scopes);
        // Same injective encoding as `scoped_goal_key`, evaluated under THIS
        // lock so it reflects exactly the registration below.
        let registered_key = match scope.as_deref() {
            Some(scope) => SessionKey(format!("{}\u{0}~cwd-{scope}", session_id.0)),
            None => session_id.clone(),
        };
        let changed = match scope {
            Some(scope) => {
                self.mark_scope_wire_live(session_id);
                scopes.insert(session_id.0.clone(), scope.clone()) != Some(scope)
            }
            None => scopes.remove(session_id.0.as_str()).is_some(),
        };
        // #1973 fix A — persist the mutation so a restart still resolves the
        // scope. Skipped when nothing changed: `session/open` re-registers the
        // SAME scope on every open, and rewriting an identical file each time
        // is pure churn.
        if changed {
            self.persist_goal_scopes_locked(&scopes, Some(&gc_live_goal_keys));
        }
        registered_key
    }

    /// PR 4b — register `scope` for `session_id` ONLY when no scope is registered
    /// yet, holding the `goal_scopes` lock across the check + insert. Returns
    /// whether this call registered the scope (`true`) or found an established one
    /// it left untouched (`false`). The goal-scope twin of
    /// `SessionWorkspaceStore::set_if_absent`: the fleet-keeper Gate-D re-seed uses
    /// it so a headless seed can only ever fill a gap and never clobber a live
    /// `session/open` cwd scope (a check via `scoped_goal_key` then a separate
    /// `set_goal_scope` would race that authoritative live write).
    pub(crate) fn set_goal_scope_if_absent(&self, session_id: &SessionKey, scope: &str) -> bool {
        use std::collections::hash_map::Entry;
        // #1973 fix-round 4b — GC snapshot BEFORE the goal_scopes lock (see
        // `set_goal_scope`).
        let gc_live_goal_keys = self.goal_key_snapshot_for_scope_gc();
        let mut scopes = lock_unpoisoned(&self.shared.goal_scopes);
        let registered = match scopes.entry(session_id.0.clone()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(slot) => {
                slot.insert(scope.to_owned());
                true
            }
        };
        // #1973 fix A — a genuine registration is a mutation; persist it.
        if registered {
            self.mark_scope_wire_live(session_id);
            self.persist_goal_scopes_locked(&scopes, Some(&gc_live_goal_keys));
        }
        registered
    }

    /// #1973 fix-round 4b — record that `session_id`'s wire was registered
    /// LIVE this process (by `session/open` or the Gate-D re-seed), so the
    /// sidecar GC keeps its entry even before a goal exists under it. Only
    /// ever called while the caller holds the `goal_scopes` lock, which is
    /// what serializes access to this set (it is never locked together with
    /// anything else).
    pub(super) fn mark_scope_wire_live(&self, session_id: &SessionKey) {
        lock_unpoisoned(&self.shared.live_goal_scope_wires).insert(session_id.0.clone());
    }

    /// #1973 fix-round 4b — the scoped-goal keys currently in the store, for
    /// the sidecar GC's keep-if-goal-exists filter. Takes and RELEASES the
    /// state lock; callers must invoke it BEFORE taking the `goal_scopes`
    /// lock so the two never nest.
    pub(super) fn goal_key_snapshot_for_scope_gc(&self) -> std::collections::HashSet<String> {
        self.state().goals.keys().map(|key| key.0.clone()).collect()
    }

    /// #1973 fix A — install the `goal-scopes.json` sidecar path (first call
    /// wins) and load its persisted scopes into the registry. Called from
    /// serve boot right BEFORE [`Self::configure_supervisor_store`], so
    /// restored SCOPED goals (stored under `<wire>\u{0}~cwd-<scope>`) resolve
    /// through [`Self::scoped_goal_key`] immediately — and their persisted
    /// continuations pass [`Self::goal_target_is_dispatchable`] — without
    /// waiting for a client to reopen the session.
    ///
    /// The load fills VACANT keys only: a live `session/open` registration
    /// that raced boot is authoritative and must never be clobbered by the
    /// file (same rule as `set_goal_scope_if_absent`). A missing file is a
    /// clean first boot; an unreadable/unparsable file is an error the caller
    /// logs — the registry then simply starts empty (the pre-fix behavior).
    ///
    /// #1973 fix-round 4a — the MERGED map is written back to the file under
    /// the same lock. A registration that raced in BEFORE this configure had
    /// no sidecar path to persist to, so without the write-back it survives
    /// this boot (occupied entry beats the load) but is silently lost on the
    /// NEXT restart. The write-back is verbatim — no GC: goals are restored
    /// AFTER this call (`configure_supervisor_store`), so the
    /// keep-if-goal-exists filter would wipe every loaded entry here.
    pub fn configure_goal_scopes_sidecar(&self, path: PathBuf) -> std::io::Result<()> {
        let path = self.shared.goal_scopes_sidecar.get_or_init(|| path);
        // File read BEFORE the lock (I/O stays off the mutex where possible)…
        let loaded: HashMap<String, String> = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => return Err(error),
        };
        // …merge + write-back UNDER it, so no registration can interleave
        // between the merge and the flush.
        let mut scopes = lock_unpoisoned(&self.shared.goal_scopes);
        for (wire, scope) in loaded {
            scopes.entry(wire).or_insert(scope);
        }
        self.persist_goal_scopes_locked(&scopes, None);
        Ok(())
    }

    /// #1973 fix A — write the CURRENT scope map to the sidecar, atomically
    /// (write `.tmp`, then rename), while the caller still holds the
    /// `goal_scopes` lock — that lock is what serializes concurrent mutators
    /// so a slow writer can never overwrite a newer map with a stale one. The
    /// write is a few hundred bytes of JSON on the rare `session/open` scope
    /// mutation path, so holding the (sync, never-awaited) mutex across it is
    /// cheap. Best-effort: persistence failure must never break session open —
    /// it is logged, and the in-memory registry stays correct for THIS boot.
    ///
    /// #1973 fix-round 4b — **GC policy**: when the caller supplies the
    /// scoped-goal-key snapshot (`gc_live_goal_keys`, mutation-driven saves),
    /// the FILE keeps only entries that are (a) backed by a goal under their
    /// scoped key, or (b) registered live this process (`session/open` /
    /// Gate-D re-seed — tracked in `live_goal_scope_wires`). Everything else
    /// is a goalless leftover from a prior boot that nothing can resolve to
    /// work at restart, so it is pruned — this is what bounds the sidecar's
    /// growth. `None` (the boot write-back, before goals restore) writes the
    /// map verbatim. The GC never touches the in-memory registry.
    pub(super) fn persist_goal_scopes_locked(
        &self,
        scopes: &HashMap<String, String>,
        gc_live_goal_keys: Option<&std::collections::HashSet<String>>,
    ) {
        let Some(path) = self.shared.goal_scopes_sidecar.get() else {
            return;
        };
        let to_write: HashMap<&String, &String> = match gc_live_goal_keys {
            None => scopes.iter().collect(),
            Some(goal_keys) => {
                let live = lock_unpoisoned(&self.shared.live_goal_scope_wires);
                scopes
                    .iter()
                    .filter(|(wire, scope)| {
                        live.contains(wire.as_str())
                            || goal_keys.contains(&format!("{wire}\u{0}~cwd-{scope}"))
                    })
                    .collect()
            }
        };
        let payload = match serde_json::to_vec_pretty(&to_write) {
            Ok(payload) => payload,
            Err(error) => {
                tracing::warn!(%error, "goal-scopes sidecar: failed to serialize scope map");
                return;
            }
        };
        let tmp = path.with_extension("json.tmp");
        let written = std::fs::write(&tmp, &payload).and_then(|()| std::fs::rename(&tmp, path));
        if let Err(error) = written {
            tracing::warn!(
                %error,
                path = %path.display(),
                "goal-scopes sidecar: failed to persist scope map; scoped goals may be \
                 invisible after a restart until their session reopens"
            );
        }
    }

    /// The cwd scope currently registered for a wire session id, or `None` if
    /// none is. The read accessor to [`Self::set_goal_scope`]; PR 4b's
    /// fleet-keeper re-seed uses it to gate a scoped seed on the wire's goal
    /// scope being absent (so a pair is only ever seeded into a FRESH wire).
    pub(crate) fn goal_scope(&self, session_id: &SessionKey) -> Option<String> {
        lock_unpoisoned(&self.shared.goal_scopes)
            .get(session_id.0.as_str())
            .cloned()
    }

    /// #1666 residue — the STORAGE identity for a wire session id in the goal
    /// store: the id itself, or `<id>\u{0}~cwd-<scope>` when a per-project
    /// scope is registered. Mirrors [`UiProtocolLedger::storage_session_id`]
    /// byte-for-byte (same NUL-separated, injective encoding) so the goal store
    /// isolates cwds exactly as the ledger already isolates transcripts.
    pub(crate) fn scoped_goal_key(&self, session_id: &SessionKey) -> SessionKey {
        let scopes = lock_unpoisoned(&self.shared.goal_scopes);
        match scopes.get(session_id.0.as_str()) {
            Some(scope) => SessionKey(format!("{}\u{0}~cwd-{scope}", session_id.0)),
            None => session_id.clone(),
        }
    }

    /// #1666 residue — whether a (possibly cwd-scoped) goal-continuation
    /// target is safe to dispatch on the AppUI tick path. A SCOPED goal target
    /// fires ONLY when its cwd scope is the one CURRENTLY registered for its
    /// wire id (the most-recently-opened folder — the same last-write-wins
    /// scope the ledger and `session_workspaces()` resolve by). This stops a
    /// backgrounded folder's goal from firing a continuation that
    /// `run_standalone_turn` would then execute against the currently-active
    /// folder's workspace (which resolves by the plain wire id), i.e. the
    /// continuation-side twin of the get/set leak. Unscoped targets (loops,
    /// gateway sessions) are always dispatchable.
    pub(crate) fn goal_target_is_dispatchable(&self, target: &SessionKey) -> bool {
        if !target.0.contains("\u{0}~cwd-") {
            return true;
        }
        let wire = wire_key_from_goal_key(target);
        self.scoped_goal_key(&wire) == *target
    }

    /// #1973 fix C — the full solo-boot goal park, plus a sync of each parked
    /// goal's durable SQLite ledger row. The park used to flip the in-memory +
    /// supervisor state to `paused` while the goals-row kept saying `active` —
    /// a durable lie that outlived the boot (and every audit read of the
    /// ledger). `profile_data_dir_for` maps a parked goal's `profile_id` to
    /// its PROFILE data dir (serve boot resolves through the profile
    /// registry); `None` for a profile skips its sync (no registry entry, or
    /// the no-op resolver the plain [`Self::pause_restored_goals_for_solo_boot`]
    /// passes). The sync reuses [`Self::sync_transition_to_ledger`] — a park is
    /// a genuine `active → paused` status change, so it upserts the row AND
    /// appends a decision — and runs strictly AFTER the state lock drops
    /// (ledger writes are file I/O).
    pub fn pause_restored_goals_for_solo_boot_with_ledger_sync(
        &self,
        profile_data_dir_for: &dyn Fn(&str) -> Option<PathBuf>,
    ) -> Vec<(String, SessionKey)> {
        let mut parked_snapshots: Vec<(AutonomyGoalRecord, SessionKey)> = Vec::new();
        let paused = {
            let mut state = self.state();
            let state = &mut *state;
            let supervisor_store = state.supervisor_store.as_ref();
            let now = now_ms();
            let mut paused = Vec::new();
            for (session_id, goal) in state.goals.iter_mut() {
                if goal.status != "active" {
                    continue;
                }
                goal.status = "paused".to_owned();
                goal.updated_at_ms = now;
                persist_goal_state_with_store(supervisor_store, session_id, goal, false);
                paused.push((goal.goal_id.clone(), session_id.clone()));
                parked_snapshots.push((goal.clone(), session_id.clone()));
            }
            let parked: std::collections::HashSet<&str> =
                paused.iter().map(|(goal_id, _)| goal_id.as_str()).collect();
            let orphaned: Vec<_> = state
                .continuations
                .pending_items()
                .filter(|item| {
                    item.reason == MasterContinuationReason::GoalContinue
                        && item
                            .goal_id
                            .as_ref()
                            .is_some_and(|goal_id| parked.contains(goal_id.as_str()))
                })
                .map(|item| (item.group_id.clone(), item.dedupe_key.clone()))
                .collect();
            for (group_id, dedupe_key) in orphaned {
                cancel_pending_continuation(state, &dedupe_key);
                if let Some(store) = state.supervisor_store.as_ref() {
                    let _ = store.record_continuation_completed(
                        group_id.as_str(),
                        dedupe_key.as_str(),
                        now_ms_u64(),
                        Some("discarded:solo_boot_parked_goal".into()),
                        0,
                    );
                }
                tracing::info!(
                    dedupe_key = %dedupe_key.as_str(),
                    "solo boot: retired queued goal continuation alongside its parked goal"
                );
            }
            paused
        };
        // #1973 fix C — ledger sync outside the state lock. Best-effort per
        // goal (the sync helper swallows ledger I/O errors); a missing profile
        // dir skips that goal's sync, matching the pre-fix behavior. This is a
        // SYNC boot-time caller, so it uses the blocking core directly with
        // the plain open profile (`retry_contended_open: false` — the bounded
        // retry stays exclusive to the #1865 `spawn_blocking` facade); boot
        // runs once before serving, so inline ledger I/O here is fine.
        for (snapshot, session_id) in parked_snapshots {
            if let Some(profile_dir) = profile_data_dir_for(&snapshot.profile_id) {
                self.sync_transition_to_ledger_blocking(
                    &profile_dir,
                    &snapshot,
                    "solo boot: goal parked paused (resume with /goal resume)",
                    &session_id,
                    true,
                    false,
                );
            }
        }
        paused
    }

    /// #25 — OPERATOR-owned goal transitions: `reopen` (→ `active`) and
    /// `archive` (→ `archived`, an irreversible terminal state). This is the
    /// escape hatch for the blocked/paused deadlock: `MODEL_ALLOWED_TRANSITIONS`
    /// (goal_tool.rs) deliberately admits only `complete`/`blocked`, and the
    /// completion gate accepts only `active|budget_limited`, so a `blocked`
    /// or `paused` goal previously had NO model-reachable way back out —
    /// and an orphaned goal whose session scope was taken over by a
    /// replacement had no closing path at all. Only the operator (CLI /
    /// outer loop) may call this; the model NEVER can (the tool schema does
    /// not expose these statuses, and this method is not routed through the
    /// model-actor paths).
    ///
    /// Transition rules (enforced under the state lock, before mutation):
    /// - `reopen`: `blocked|paused|budget_limited` → `active`. Refuses from
    ///   `complete`/`archived` (terminal) and from an already-`active` goal.
    ///   A reopen must not resurrect an over-budget goal as `active` (that
    ///   silently reverts `budget_limited` while still over cap) — raise the
    ///   budget via `set_goal` first.
    /// - `archive`: any status → `archived`. Refuses only from `archived`
    ///   itself (idempotence guard).
    /// - `archived` is TERMINAL: once archived there is no transition back —
    ///   neither through this method nor through `set_goal`'s status field
    ///   (its validation enum does not admit `archived`, so even the user
    ///   wire path cannot forge it; archiving is only ever produced here).
    ///
    /// `session_id` is the session the goal is addressed under (the CLI
    /// resolves the goal's persisted `session_id` from the supervisor event
    /// stream); `scoped_goal_key` maps it to the storage key exactly like
    /// every other goal path. On success the mutation is persisted to the
    /// supervisor event stream (the AUTHORITATIVE goal-state layer that
    /// `restore_goal_from_group` replays at boot) and — when
    /// `ledger_data_dir` is `Some` — synced into the goal-ledger SQLite
    /// row + decisions (best-effort, outside the state lock).
    ///
    /// Returns the post-transition goal JSON snapshot.
    pub fn operator_transition_goal(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: Option<&str>,
        action: &str,
        reason: &str,
        ledger_data_dir: Option<&Path>,
    ) -> Result<Value, String> {
        let target_status = match action {
            "reopen" => "active",
            "archive" => "archived",
            other => {
                return Err(format!(
                    "unknown operator goal action `{other}` (use `reopen` or `archive`)"
                ));
            }
        };
        let key = self.scoped_goal_key(session_id);
        let snapshot = {
            let mut state = self.state();
            let Some(goal) = state.goals.get_mut(&key) else {
                return Err(format!(
                    "no goal is set for session `{session_id}` (check the session id, or pass \
                     the session under whose scope the goal was created)"
                ));
            };
            if goal.profile_id != profile_id {
                return Err(format!(
                    "goal `{}` belongs to profile `{}`, not `{profile_id}`",
                    goal.goal_id, goal.profile_id
                ));
            }
            if expected_goal_id.is_some_and(|expected| expected != goal.goal_id) {
                return Err(format!(
                    "goal identity mismatch: session `{session_id}` currently owns `{}`, not `{}`",
                    goal.goal_id,
                    expected_goal_id.unwrap_or_default()
                ));
            }
            let prior_status = goal.status.clone();
            match action {
                "reopen" => {
                    match prior_status.as_str() {
                        "blocked" | "paused" | "budget_limited" => {}
                        "active" => {
                            return Err(format!(
                                "goal `{}` is already active; nothing to reopen",
                                goal.goal_id
                            ));
                        }
                        other => {
                            return Err(format!(
                                "cannot reopen goal `{gid}` from terminal status `{other}` \
                                 (reopen is only allowed from blocked|paused|budget_limited)",
                                gid = goal.goal_id
                            ));
                        }
                    }
                    // Same over-budget guard as `set_goal`'s reactivation
                    // guard: never leave an over-budget goal `active`.
                    if goal.token_budget > 0 && goal.tokens_used >= goal.token_budget {
                        return Err(format!(
                            "cannot reopen goal `{}`: it has exhausted its token budget \
                             ({} >= {}); raise the budget above the tokens already used first",
                            goal.goal_id, goal.tokens_used, goal.token_budget
                        ));
                    }
                    // Mirror `set_goal`'s reactivation bookkeeping: a fresh
                    // wrap-up window, forgiven failure streak, restarted
                    // rate-limit window.
                    goal.wrap_up_emitted = false;
                    goal.wrap_up_generation = goal.wrap_up_generation.wrapping_add(1);
                    goal.consecutive_failed_turns = 0;
                    let now = now_ms();
                    goal.rate_window_start_ms = now;
                    goal.rate_window_count = 0;
                }
                "archive" => {
                    if prior_status == "archived" {
                        return Err(format!(
                            "goal `{}` is already archived (terminal)",
                            goal.goal_id
                        ));
                    }
                }
                _ => unreachable!("action validated above"),
            }
            // Operator-path mutation bumps the ABA revision exactly like the
            // user wire path, so a verifier snapshot taken before the
            // operator acted can never be honored after it.
            goal.revision = goal.revision.wrapping_add(1);
            goal.status = target_status.to_owned();
            goal.updated_at_ms = now_ms();
            let snapshot = goal.clone();
            if snapshot.status == "active" {
                enqueue_goal_continuation(&mut state, &key, &snapshot.profile_id, &snapshot);
            } else if snapshot.status == "archived" {
                // An online archive is a scheduler fence, not merely a status
                // repaint. Retire every queued, not-yet-started continuation
                // bound to this exact goal while holding the same state lock
                // as the status transition. An in-flight turn is deliberately
                // left alone; its goal-id/status/revision gates may settle
                // cost but cannot re-activate the archived record.
                let queued = state
                    .continuations
                    .pending_items()
                    .filter(|item| item.reason == MasterContinuationReason::GoalContinue)
                    .filter(|item| {
                        item.goal_id
                            .as_ref()
                            .is_some_and(|goal_id| goal_id.as_str() == snapshot.goal_id)
                    })
                    .map(|item| (item.group_id.clone(), item.dedupe_key.clone()))
                    .collect::<Vec<_>>();
                for (group_id, dedupe_key) in queued {
                    cancel_pending_continuation(&mut state, &dedupe_key);
                    if let Some(store) = state.supervisor_store.as_ref() {
                        let _ = store.record_continuation_completed(
                            group_id.as_str(),
                            dedupe_key.as_str(),
                            now_ms_u64(),
                            Some("discarded:goal_archived_by_operator".into()),
                            0,
                        );
                    }
                }
            }
            persist_goal_state(&state, &key, &snapshot, false);
            snapshot
        };
        tracing::info!(
            session = %key,
            goal_id = %snapshot.goal_id,
            action = %action,
            status = %snapshot.status,
            reason = %reason,
            "operator transitioned goal (#25 reopen/archive exit)"
        );
        if let Some(data_dir) = ledger_data_dir {
            self.sync_transition_to_ledger_blocking(data_dir, &snapshot, reason, &key, true, false);
        }
        Ok(autonomy_goal_json(&snapshot))
    }

    /// #979 / M15-C2 — record an actual goal continuation turn as
    /// having fired. Bumps `continuations_used`, the sliding rate
    /// window, token and time counters, and — if this fires the
    /// token-budget exhaustion edge — enqueues the wrap-up turn and
    /// transitions the goal to `budget_limited`.
    /// #1129 codex P2 re-review #2 — dispatch-only timestamp update
    /// for the AppUI tick path. Only bumps `last_continued_at_ms` and
    /// the `updated_at_ms` field so the 30s min-delay gate fires
    /// immediately on dispatch. Does NOT touch `continuations_used`
    /// or the sliding rate-window counter — those are the
    /// caller-budget accountants and must only be incremented when a
    /// turn actually consumes tokens (which the AppUI path can't
    /// observe yet — see follow-up #1133).
    ///
    /// Returns true if the timestamp was updated, false if the goal
    /// was not found or the profile didn't match.
    /// #1129 codex P1 re-review #3 — count the dispatch toward the
    /// continuation budget + sliding-window cap so AppUI-backed
    /// active goals can't recur indefinitely. We deliberately do NOT
    /// bump `tokens_used` here — token spend is observed by the real
    /// LLM turn (only `SessionActor` records this today; AppUI parity
    /// is tracked in #1133). Counting dispatch against the
    /// continuation budget is the conservative interim: the 12/hr
    /// hard cap fires correctly, and the derived continuation budget
    /// (`token_budget / 2500`) bounds total fires until token-side
    /// accounting catches up.
    ///
    /// #1140 codex P2 follow-up — dispatch-time stamp that ONLY
    /// touches `last_continued_at_ms` (and `updated_at_ms`), with NO
    /// counter increments. Used by the AppUI tick path before a goal
    /// turn starts so `due_loop_targets` doesn't keep seeing the
    /// same goal as due every 2s while the turn is in flight. The
    /// post-turn `record_goal_turn` then handles the full counter
    /// + token accounting once `run_standalone_turn` returns.
    ///
    /// Returns true if the timestamp was updated, false if the goal
    /// is not found or the profile didn't match.
    pub(crate) fn record_goal_dispatch_timestamp_only(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> bool {
        let now = now_ms();
        let mut state = self.state();
        let Some(goal) = state.goals.get_mut(session_id) else {
            return false;
        };
        if goal.profile_id != profile_id {
            return false;
        }
        goal.last_continued_at_ms = now;
        goal.updated_at_ms = now;
        let snapshot = goal.clone();
        persist_goal_state(&state, session_id, &snapshot, false);
        true
    }

    /// #2003 — refresh an EXISTING in-flight marker to prove the turn holding
    /// it is still making progress.
    ///
    /// The staleness horizon ([`IN_FLIGHT_STALE_AFTER_MS`]) exists so a leaked
    /// [`GoalDispatchInFlightGuard`] cannot wedge a session forever. But a
    /// legitimately long turn (a big peer fleet's synthesis turn ran ~13
    /// minutes; a larger fleet can exceed the horizon) would otherwise have its
    /// marker age out MID-FLIGHT and stop protecting the session.
    ///
    /// Liveness here deliberately means OBSERVABLE PROGRESS, not "the guard
    /// object still exists". A naive periodic heartbeat tied to the guard's
    /// existence would keep re-stamping in exactly the case the horizon is for
    /// — a turn wedged forever awaiting something that never resolves, whose
    /// future (and therefore guard) is still alive — and would silently revert
    /// the fix. Driving the refresh from real turn output means a producing
    /// turn stays protected while a stuck one still ages out and is rescued.
    ///
    /// No-op when the session has no marker: this must never CREATE one, or a
    /// stray progress event could mark an idle session busy.
    pub(crate) fn touch_goal_dispatch_in_flight(&self, session_id: &SessionKey) {
        if let Some(marker) = self.state().in_flight_goal_sessions.get_mut(session_id) {
            marker.marked_at_ms = now_ms_u64();
        }
    }

    /// #2066 round 5 (codex fix 1) — GENERATION-MATCHED marker refresh: a
    /// heartbeat may only refresh the marker incarnation its OWN turn
    /// claimed. The key-only [`Self::touch_goal_dispatch_in_flight`] let a
    /// stale turn A — evicted at the staleness horizon and replaced by turn
    /// B on the same scoped key — refresh B's marker whenever A resumed
    /// producing, keeping a wedged replacement protected indefinitely (the
    /// same A/B incarnation hazard the claim guard's generation exists for,
    /// #2003). No-ops with a debug log when the held marker's generation
    /// differs from the caller's; never creates a marker.
    pub(crate) fn touch_goal_dispatch_in_flight_generation(
        &self,
        session_id: &SessionKey,
        generation: u64,
    ) {
        let mut state = self.state();
        match state.in_flight_goal_sessions.get_mut(session_id) {
            Some(marker) if marker.generation == generation => {
                marker.marked_at_ms = now_ms_u64();
            }
            Some(marker) => {
                tracing::debug!(
                    session = %session_id,
                    held_generation = marker.generation,
                    caller_generation = generation,
                    "in-flight refresh skipped: the marker belongs to a different \
                     turn incarnation"
                );
            }
            None => {}
        }
    }

    /// #2003 — clear the marker ONLY if it is still the incarnation `generation`
    /// claimed. This is what makes staleness eviction safe: an evicted turn that
    /// unwinds late must not wipe the marker a NEWER turn now holds, or the
    /// rescue silently hands the session to two concurrent turns (#1529).
    ///
    /// Returns whether it cleared, so callers/tests can assert the identity
    /// check actually fired.
    pub(crate) fn clear_goal_dispatch_in_flight_generation(
        &self,
        session_id: &SessionKey,
        generation: u64,
    ) -> bool {
        let mut state = self.state();
        let owned = state
            .in_flight_goal_sessions
            .get(session_id)
            .is_some_and(|marker| marker.generation == generation);
        if owned {
            state.in_flight_goal_sessions.remove(session_id);
        }
        owned
    }

    // #2066 round 2 (codex R2) — `goal_dispatch_in_flight_guard` (the
    // UNCONDITIONAL mark-and-guard, #1140) is deleted: its one production
    // caller — the AppUI continuation spawn — silently OVERWROTE whatever
    // marker existed (a clear's claim, another dispatcher's live turn) and
    // was the root of the launch-from-destroyed-state race. Every production
    // claim is now atomic: [`Self::try_claim_goal_in_flight`] (dispatch +
    // interactive), [`Self::drain_and_claim_ready_continuation_for_session`]
    // (session actor), and `claim_clear_dispatch_slot` (the clear path). The
    // source guard `appui_continuation_spawn_should_use_atomic_try_claim_
    // source_guard` pins the spawn site against reintroduction.

    /// #1650 — atomic, OWNER-AWARE claim of the in-flight marker for an
    /// interactive turn, returning a drop-guard ONLY if the marker was
    /// free.
    ///
    /// Unlike the deleted unconditional `goal_dispatch_in_flight_guard`,
    /// this checks-and-inserts under a single lock and
    /// returns `None` if another dispatcher already owns the marker —
    /// e.g. a `SessionActor` `GoalContinue` running for the same session
    /// on the CLI/gateway path (which AppUI's `active_turns` can't see).
    /// That prevents an interactive turn from becoming a SECOND owner of
    /// the non-refcounted `in_flight_goal_sessions` entry, whose Drop
    /// would otherwise wipe the other dispatcher's marker and admit a
    /// concurrent continuation.
    ///
    /// The interactive accountant uses this to keep the goal non-runnable
    /// from turn start until its post-loop charge commits — closing the
    /// window where, on the multi-threaded serve runtime, a queued
    /// `GoalContinue` could drain in the gap between `try_emit_terminal`
    /// and the charge and run past a just-crossed budget. When the marker
    /// is already held the interactive turn still charges (the spend is
    /// real); it simply doesn't add redundant marker protection.
    pub(crate) fn try_claim_goal_in_flight(
        &'static self,
        session_id: &SessionKey,
    ) -> Option<GoalDispatchInFlightGuard> {
        let mut state = self.state();
        if in_flight_marker_is_held(&state, session_id) {
            return None;
        }
        let generation = next_in_flight_generation();
        state.in_flight_goal_sessions.insert(
            session_id.clone(),
            InFlightMarker {
                generation,
                marked_at_ms: now_ms_u64(),
            },
        );
        Some(GoalDispatchInFlightGuard {
            orchestrator: self,
            session_id: session_id.clone(),
            generation,
            disarmed: false,
        })
    }

    /// Charge a completed turn's tokens to the session's goal.
    ///
    /// #1982 — returns the goal snapshot ONLY when the goal is TERMINAL
    /// (`complete`/`blocked`) after the charge. The additive offload owns the
    /// turn's token/time delta in either case; the terminal caller additionally
    /// syncs the post-transition metadata and stable counter base through
    /// [`Self::reconcile_terminal_goal_ledger`], without appending a decision.
    /// #2066 round 2 (codex R1c) — `expected_goal_id` is the goal identity
    /// the continuation was DISPATCHED under (`QueuedMasterContinuation::
    /// goal_id`, threaded through both autonomous accountant call sites).
    /// The live charge is now identity-bound like the interactive path: when
    /// the binding is `Some` and the session's live goal is a DIFFERENT
    /// incarnation (the old goal was cleared and a new one created
    /// mid-turn), the charge must not land on the replacement and is
    /// dropped. `None` keeps the pre-existing unbound live charge for legacy
    /// persisted continuations.
    pub(crate) fn record_goal_turn(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: Option<&str>,
        tokens_consumed: u64,
        elapsed_seconds: u64,
        // #2083 — profile data dir for the additive ledger settle of this
        // turn's charge; `None` skips the durable settle (the in-memory
        // accounting still lands). The charge is profile-checked below, so
        // the caller's profile dir IS the goal owner's ledger root.
        ledger_data_dir: Option<&Path>,
    ) -> Option<AutonomyGoalRecord> {
        let now = now_ms();
        let now_system = SystemTime::now();
        let mut state = self.state();
        let live_chargeable = state.goals.get(session_id).is_some_and(|goal| {
            goal.profile_id == profile_id
                && expected_goal_id.is_none_or(|goal_id| goal_id == goal.goal_id)
        });
        if !live_chargeable {
            return None;
        }
        let goal = state
            .goals
            .get_mut(session_id)
            .expect("live_chargeable checked the record exists under this lock");
        // #26b — capture the revision BEFORE the turn's accounting so the
        // turn-end hook can tell "the model acted" (revision bumped by a
        // goal_update / status change) from an inert re-read.
        let prior_revision = goal.revision;
        let wrap_up = record_goal_turn_internal(goal, tokens_consumed, elapsed_seconds, now);
        if ledger_data_dir.is_some() {
            goal.ledger_additive_tokens =
                goal.ledger_additive_tokens.saturating_add(tokens_consumed);
            goal.ledger_additive_time_seconds = goal
                .ledger_additive_time_seconds
                .saturating_add(elapsed_seconds);
        }
        let goal_snapshot = goal.clone();
        persist_goal_state(&state, session_id, &goal_snapshot, false);
        // The additive writer exclusively owns this turn's token/time delta.
        // `goal_ledger_row` removes every such delta from the snapshot's
        // counter base, so terminal/base syncs cannot replay the charge.
        if let Some(profile_dir) = ledger_data_dir {
            Self::offload_goal_charge_delta(
                goal_ledger_row(&goal_snapshot),
                profile_dir.to_path_buf(),
                tokens_consumed,
                elapsed_seconds,
            );
        }
        if let Some(prompt) = wrap_up {
            // #1131 — Enqueue a one-shot wrap-up turn under the
            // dedicated `GoalWrapUp` reason so the prompt renderer
            // emits the wrap-up directive verbatim instead of the
            // standard "Advance the goal..." template. The shared
            // `enqueue_goal_wrap_up` applies the explicit dedupe key so
            // the wrap-up cannot collide with the normal-continuation
            // key shape.
            enqueue_goal_wrap_up(&mut state, session_id, &goal_snapshot, prompt, now_system);
        }
        // #26b — the turn-end continuation hook: while the goal is still
        // LIVE (active, budget unspent, not terminal), the session keeps
        // work queued (an active goal means unfinished business), so
        // re-arm a ZERO-DELAY continuation immediately instead of waiting
        // for an external driver. Guards (all three = the #26b 防呆):
        // ①progress gate — a turn that neither spent tokens nor bumped the
        //   revision made no observable progress; after
        //   GOAL_NO_PROGRESS_TURN_LIMIT such turns in a row the hook parks
        //   the goal `blocked` (user-resumable) instead of spinning.
        // ②budget gate — an exhausted goal already flipped
        //   budget_limited above; the policy layer would refuse anyway.
        // ③status-link gate — only an `active` goal of THIS profile
        //   re-arms (terminal / cleared / foreign goals never do).
        if goal_snapshot.status == "active"
            && goal_snapshot.token_budget > 0
            && goal_snapshot.tokens_used < goal_snapshot.token_budget
        {
            let progressed = tokens_consumed > 0 || goal_snapshot.revision != prior_revision;
            {
                let live = state
                    .goals
                    .get_mut(session_id)
                    .expect("goal_snapshot was just cloned from this slot");
                if progressed {
                    live.no_progress_turns = 0;
                } else {
                    live.no_progress_turns = live.no_progress_turns.saturating_add(1);
                    if live.no_progress_turns >= GOAL_NO_PROGRESS_TURN_LIMIT {
                        live.revision = live.revision.wrapping_add(1);
                        live.status = "blocked".to_owned();
                        tracing::warn!(
                            goal_id = %live.goal_id,
                            limit = GOAL_NO_PROGRESS_TURN_LIMIT,
                            "goal parked: turn-end hook saw no progress — resuming requires the user path"
                        );
                        let parked = live.clone();
                        persist_goal_state(&state, session_id, &parked, false);
                        return Some(parked);
                    }
                }
            }
            let live = state
                .goals
                .get(session_id)
                .cloned()
                .expect("goal re-read under the same lock");
            if enqueue_goal_continuation(&mut state, session_id, profile_id, &live).is_some() {
                tracing::info!(
                    goal_id = %goal_snapshot.goal_id,
                    "goal turn-end hook re-armed a zero-delay continuation (#26b)"
                );
            }
        }
        if matches!(goal_snapshot.status.as_str(), "complete" | "blocked") {
            Some(goal_snapshot)
        } else {
            None
        }
    }

    /// #1982 — sync terminal metadata and the stable counter base after a
    /// goal completed/blocked MID-TURN (see [`Self::record_goal_turn`]).
    /// `status_changed == false` appends NO decision row. The turn's cost is
    /// settled only by the additive charge, including when these writes commit
    /// in the opposite order. A missing ledger file remains a no-op here; the
    /// additive charge itself can create a row when one is needed.
    pub(crate) fn reconcile_terminal_goal_ledger(
        &self,
        decided_by: &SessionKey,
        snapshot: &AutonomyGoalRecord,
        ledger_data_dir: &std::path::Path,
    ) {
        // This reconcile remains a metadata/base sync, not a second charge or
        // an unconditional reason to create a ledger for a non-peer goal.
        let ledger_path =
            Self::goal_ledger_dir(ledger_data_dir).join(ledger_file_name(&snapshot.goal_id));
        if !ledger_path.is_file() {
            return;
        }
        let this = self.clone();
        let ledger_data_dir = ledger_data_dir.to_path_buf();
        let snapshot = snapshot.clone();
        let decided_by = decided_by.clone();
        offload_goal_ledger_io(move || {
            // `status_changed == false` syncs the base and returns before the
            // decision append; counters already settled additively are MAX-preserved.
            this.sync_transition_to_ledger_blocking(
                &ledger_data_dir,
                &snapshot,
                "post-turn token reconcile",
                &decided_by,
                false,
                false,
            );
        });
    }

    /// #1650 — the `goal_id` of the session's active goal for
    /// `profile_id`, or `None` when there is no goal, it is outside the
    /// profile scope, or it is not `active`. Captured at TURN START by
    /// the interactive accountant so the post-turn charge can (a) bind
    /// to exactly this goal (reject a mid-turn clear+recreate) and (b)
    /// decide whether to hold the goal in-flight for the turn.
    pub(crate) fn active_goal_id(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> Option<String> {
        // #1666 scoping: resolve the same cwd-scoped store key
        // `model_create_goal` writes under (identity when no scope is
        // registered). Used by peer_handoff auto-bind — a raw lookup would
        // miss a scoped goal and stage the peer goal-less.
        let key = self.scoped_goal_key(session_id);
        let state = self.state();
        let goal = state.goals.get(&key)?;
        if goal.profile_id == profile_id && goal.status == "active" {
            Some(goal.goal_id.clone())
        } else {
            None
        }
    }

    /// #20a (smart worktree fencing) — the count of this profile's goals
    /// whose status is `active`, across ALL store keys. Pure in-memory map
    /// scan (one MutexGuard, no I/O) — cheap enough to evaluate on the
    /// `peer_handoff` staging path only. Used by the collision predicate:
    /// more than one active goal in the instance means concurrent work
    /// streams, so an unspecified peer worktree auto-fences.
    pub(crate) fn profile_active_goal_count(&self, profile_id: &str) -> usize {
        let state = self.state();
        state
            .goals
            .values()
            .filter(|goal| goal.profile_id == profile_id && goal.status == "active")
            .count()
    }

    /// #20b — scan `goal-ledgers/` for ANY recorded main-tree owner. The owner
    /// goal records sovereignty in its OWN ledger, but the shell guard runs for
    /// whichever goal issued the command — usually NOT the owner — so the owner
    /// must be discovered by enumeration, not by reading the caller's ledger.
    /// Returns the first owner found. Best-effort and fail-open: a missing dir,
    /// an unreadable/corrupt ledger, or no claim anywhere yields `None`, which
    /// the guard treats as "no owner → never block". This runs only on the shell
    /// path (one bounded dir scan per command), never a hot loop.
    pub(crate) fn scan_main_tree_owner(
        &self,
        profile_data_dir: &std::path::Path,
    ) -> Option<String> {
        let dir = Self::goal_ledger_dir(profile_data_dir);
        let entries = std::fs::read_dir(&dir).ok()?;
        // #34c — pick the EARLIEST claim ACROSS ledgers, never the first
        // directory entry: `read_dir` order is inode/allocation order, so
        // with two goals each claiming in their OWN ledger (kv_put OR IGNORE
        // is first-writer-wins only WITHIN one file), the old scan returned
        // whichever .db the OS listed first — nondeterministic (CI red,
        // local green). Fix: compare claim timestamps (earliest wins); ties
        // broken by goal id lexicographic order (a deterministic, documented
        // tiebreak — identical ms claims are a same-clock race, and a stable
        // order beats coin-flipping).
        let mut earliest: Option<(i64, String)> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("db") {
                continue;
            }
            let Ok(ledger) = octos_fleet::GoalLedger::open(&path) else {
                continue;
            };
            let Ok(Some((owner, claimed_at))) =
                ledger.kv_get_with_time(octos_fleet::GoalLedger::MAIN_TREE_OWNER_KEY)
            else {
                continue;
            };
            let wins = match &earliest {
                None => true,
                Some((best_at, best_owner)) => (claimed_at, &owner) < (*best_at, best_owner),
            };
            if wins {
                earliest = Some((claimed_at, owner));
            }
        }
        earliest.map(|(_, owner)| owner)
    }

    /// #20b — record `goal_id` as the first goal to land a non-default
    /// branch on the main tree. First-writer-wins: when the tree already has
    /// an owner the incumbent's id is kept (and logged), so a second goal
    /// branching the main tree later cannot silently take sovereignty. The
    /// claim is persisted through the goal's own ledger, so it is recovered
    /// by any process that reopens the ledger after a restart.
    pub(crate) fn claim_main_tree_owner(&self, profile_data_dir: &std::path::Path, goal_id: &str) {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        if let Err(error) = std::fs::create_dir_all(&ledger_dir) {
            tracing::warn!(%error, "main-tree owner claim: ledger dir create failed (best-effort)");
            return;
        }
        let ledger_path = Self::goal_ledger_path(profile_data_dir, goal_id);
        let ledger = match octos_fleet::GoalLedger::open(&ledger_path) {
            Ok(ledger) => ledger,
            Err(error) => {
                tracing::warn!(%error, ledger = %ledger_path.display(),
                    "main-tree owner claim: ledger open failed (best-effort)");
                return;
            }
        };
        let now = current_epoch_ms() as i64;
        match ledger.claim_main_tree_owner(goal_id, now) {
            Ok(owner) if owner != goal_id => tracing::info!(
                owner = %owner,
                claimant = %goal_id,
                "main tree already owned — claim ignored (first-writer-wins)"
            ),
            Ok(_) => tracing::info!(owner = %goal_id, "main-tree owner recorded"),
            Err(error) => tracing::warn!(%error, "main-tree owner claim failed (best-effort)"),
        }
    }

    /// #20b — wire the shell tool's main-tree sovereignty provider for this
    /// profile. Installed once per profile runtime; the closure is
    /// process-global (the shell tool consults one provider) so it re-reads
    /// the main-tree branch and the caller-bound goal's ledger on EVERY shell
    /// execution, never caching a stale owner or branch. When the main tree
    /// sits on a non-default branch and the bound goal is not yet the owner,
    /// this also best-effort CLAIMS the owner for that goal — the "first goal
    /// to land a branch on the main tree" rule.
    ///
    /// `main_tree_root` is the session workspace root (the shared main tree).
    /// Fail-open throughout: a non-git tree, an unreadable branch, or a
    /// missing ledger simply yields no owner, and the guard stays out of the
    /// way — exactly the solo-CLI / single-goal default.
    pub(crate) fn install_main_tree_sovereignty(
        profile_data_dir: std::path::PathBuf,
        main_tree_root: std::path::PathBuf,
    ) {
        let profile_data_dir_for_closure = profile_data_dir.clone();
        octos_agent::tools::shell::set_main_tree_sovereignty_provider(Some(std::sync::Arc::new(
            move |caller_goal_id: Option<&str>| {
                let root = main_tree_root.clone();
                // Read the main tree's CURRENT branch (fail-open on any error).
                let branch = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&root)
                    .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
                    .output()
                    .ok()
                    .filter(|out| out.status.success())
                    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
                    .filter(|b| !b.is_empty());
                let orchestrator = default_agent_orchestrator();
                // If the tree is on a non-default branch and the CALLER's goal
                // is bound, that goal is the one working the tree — claim it
                // (first-writer-wins) so later cross-goal checkouts are refused.
                if let (Some(b), Some(goal)) = (branch.as_deref(), caller_goal_id) {
                    if b != "main" && b != "master" {
                        // Complete the claim BEFORE scanning ledgers below so
                        // the shell sovereignty decision never observes a stale
                        // pre-claim `None` owner.
                        orchestrator.claim_main_tree_owner(&profile_data_dir_for_closure, goal);
                    }
                }
                // The owner is recorded in SOME goal's ledger (whichever goal
                // first branched the tree) — the caller is usually a DIFFERENT
                // goal, so reading only the caller's ledger would miss it. Scan
                // the goal-ledgers dir for any recorded owner (first found
                // wins; ledger_kv is first-writer-wins per-ledger, and a single
                // tree has one true owner, so any hit is authoritative).
                let owner_goal_id =
                    orchestrator.scan_main_tree_owner(&profile_data_dir_for_closure);
                Some(octos_agent::tools::shell::MainTreeSovereigntyContext {
                    main_tree_root: root,
                    main_tree_branch: branch,
                    owner_goal_id,
                    caller_goal_id: caller_goal_id.map(str::to_owned),
                })
            },
        )));
    }

    /// #2056 round 2 (H2b) — the goal BOUND to this session, whatever its
    /// status. [`Self::active_goal_id`] additionally requires `active`, which
    /// is right for recording NEW work and wrong for reconciling work that has
    /// already been recorded: a paused, blocked, budget-limited or completed
    /// goal keeps its ledger, and its stranded task rows are still wrong.
    /// `budget_limited` in particular is not an edge case — a goal that spends
    /// its budget sits there for the rest of its life.
    ///
    /// A CLEARED goal has no record at all (`clear_goal` REMOVES it from the
    /// state map), so this returns `None` for it without a status test.
    pub(crate) fn bound_goal_id(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> Option<String> {
        let key = self.scoped_goal_key(session_id);
        let state = self.state();
        let goal = state.goals.get(&key)?;
        (goal.profile_id == profile_id).then(|| goal.goal_id.clone())
    }

    /// #1650 — charge an *interactive* (user-driven) turn's token spend
    /// against the session's active goal so the goal chip's token
    /// counter climbs while the user works.
    ///
    /// Unlike [`Self::record_goal_turn`] (the autonomous-continuation
    /// accountant) this touches ONLY the accounting fields the user
    /// watches climb — `tokens_used`, `time_used_seconds`,
    /// `updated_at_ms` — and deliberately does NOT advance
    /// `continuations_used`, `last_continued_at_ms`, the sliding rate
    /// window, or the completion sentinel. Interactive turns are not
    /// continuations: folding them into the recurrence machinery would
    /// corrupt the autonomous fire cadence and the hourly cap.
    ///
    /// When the charge crosses `token_budget` it DOES flip the goal to
    /// `budget_limited` and enqueue the one-shot wrap-up (via the shared
    /// [`enqueue_goal_wrap_up`], exactly as `record_goal_turn` does).
    /// The flip is required, not cosmetic: an ALREADY-QUEUED
    /// `GoalContinue` is admitted by the drain-time schedulability check
    /// solely because the goal is still `active`
    /// ([`goal_policy_allows_fire`] only gates the *enqueue* path on the
    /// token count), so without the status flip one more autonomous turn
    /// would fire after exhaustion.
    ///
    /// Charges the goal keyed to `session_id` only when it is `active`
    /// AND `goal.profile_id == profile_id`. The profile match mirrors
    /// `record_goal_turn` and is a hard isolation requirement: an
    /// unprofiled/shared session key can be driven by a different
    /// authenticated profile than the one that owns the goal, so an
    /// unmatched charge would both miscount and leak the goal snapshot
    /// across tenants. Returns a `SessionGoalUpdated`-shaped wire value
    /// so the caller can push a live notification and refresh the
    /// TUI/web goal chip; `None` when the session has no active goal for
    /// `profile_id` (the common interactive case) or the turn spent
    /// nothing.
    pub(crate) fn charge_active_goal_tokens(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: &str,
        tokens_consumed: u64,
        elapsed_seconds: u64,
        // #2083 — profile data dir for the additive ledger settle of this
        // charge; `None` skips the durable settle.
        ledger_data_dir: Option<&Path>,
    ) -> Option<Value> {
        // Turn charges keep the strict active-only gate — `false` here means
        // every pre-existing caller is byte-identical in behavior.
        self.charge_goal_tokens_gated(
            session_id,
            profile_id,
            expected_goal_id,
            tokens_consumed,
            elapsed_seconds,
            false,
            ledger_data_dir,
        )
    }

    /// Shared charge body for [`Self::charge_active_goal_tokens`] (turn
    /// charges, `allow_budget_limited = false`) and
    /// [`Self::charge_goal_verifier_usage`] (`true`).
    ///
    /// #1935 codex blocker — `allow_budget_limited`: each sentinel path
    /// charges the TURN's spend first; when that flip crosses the budget the
    /// goal is `budget_limited` by the time the verifier's own usage lands,
    /// and the strict active-only gate would silently drop the verifier
    /// charge exactly when the budget matters most. `budget_limited` is an
    /// accounting freeze for SCHEDULING (no further autonomous fires), not a
    /// ledger freeze — the verifier ran as part of concluding an active
    /// goal's turn, so its spend must still count. `complete` / `blocked` /
    /// `paused` goals never accrue on either path.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn charge_goal_tokens_gated(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: &str,
        tokens_consumed: u64,
        elapsed_seconds: u64,
        allow_budget_limited: bool,
        // #2083 — profile data dir for the additive ledger settle; `None`
        // skips the durable settle (the in-memory charge still lands).
        ledger_data_dir: Option<&Path>,
    ) -> Option<Value> {
        if tokens_consumed == 0 && elapsed_seconds == 0 {
            return None;
        }
        // #1966 (#1666 family) — resolve the cwd-SCOPED goal key. The caller
        // passes the plain wire session id; under `appui.sessions_in_cwd` the
        // goal record lives under `<wire>\0~cwd-<scope>`, so the previous raw
        // lookup silently skipped the charge on the DEFAULT coding-session
        // path: the turn BOUND to the goal (via the re-scoping
        // `active_goal_id`) but never charged it — no tokens_used growth, no
        // budget_limited flip, no chip event. `scoped_goal_key` is a no-op
        // for an already-scoped key (the scope registry is keyed by wire ids
        // only), so callers that pass a scoped key stay correct.
        let key = self.scoped_goal_key(session_id);
        let now = now_ms();
        let now_system = SystemTime::now();
        let mut state = self.state();
        // The live record is chargeable only when it exists, belongs to this
        // profile (isolation — never charge or leak a goal owned by a
        // different profile on a shared session key), AND is the same
        // incarnation the caller bound at TURN START (a mid-turn
        // clear+recreate must not charge the replacement).
        let live_chargeable = state
            .goals
            .get(&key)
            .is_some_and(|goal| goal.profile_id == profile_id && goal.goal_id == expected_goal_id);
        if !live_chargeable {
            return None;
        }
        let goal = state
            .goals
            .get_mut(&key)
            .expect("live_chargeable checked the record exists under this lock");
        // Only an actively-accruing goal advances on a TURN charge. A paused /
        // budget_limited / complete goal must not creep forward on a stray
        // interactive turn. The verifier charge (`allow_budget_limited`)
        // additionally admits `budget_limited` — see the doc comment above —
        // but never complete/blocked/paused.
        let status_ok =
            goal.status == "active" || (allow_budget_limited && goal.status == "budget_limited");
        if !status_ok {
            return None;
        }
        goal.updated_at_ms = now;
        goal.tokens_used = goal.tokens_used.saturating_add(tokens_consumed);
        goal.time_used_seconds = goal.time_used_seconds.saturating_add(elapsed_seconds);
        // Budget exhaustion: flip to `budget_limited` and enqueue the
        // one-shot wrap-up, mirroring `record_goal_turn_internal` minus
        // the continuation/rate-window bumps that only apply to
        // autonomous turns. The flip STOPS an already-queued
        // `GoalContinue` from draining past the cap (drain-time
        // schedulability gates on `status == "active"`, not on the live
        // token count).
        let goal_id = goal.goal_id.clone();
        let wrap_up_prompt = {
            let exhausted = goal.token_budget > 0
                && goal.tokens_used >= goal.token_budget
                && !goal.wrap_up_emitted;
            if exhausted {
                goal.status = "budget_limited".to_owned();
                goal.wrap_up_emitted = true;
                Some(goal_budget_wrap_up_prompt(
                    &goal_id,
                    goal.tokens_used,
                    goal.token_budget,
                ))
            } else {
                None
            }
        };
        if ledger_data_dir.is_some() {
            goal.ledger_additive_tokens =
                goal.ledger_additive_tokens.saturating_add(tokens_consumed);
            goal.ledger_additive_time_seconds = goal
                .ledger_additive_time_seconds
                .saturating_add(elapsed_seconds);
        }
        let snapshot = goal.clone();
        let profile_for_event = snapshot.profile_id.clone();
        // #1966 — persist and enqueue under the SCOPED key: the supervisor
        // group id and any wrap-up continuation must address the same record
        // the map holds, or restart/drain would resolve a different goal.
        persist_goal_state(&state, &key, &snapshot, false);
        // The additive writer exclusively owns this delta. The base captured
        // below excludes all deltas handed to that writer, including earlier
        // turns and verifier calls, so any later transition snapshot commutes
        // with this offload instead of replaying it. The profile check above
        // proves the caller's dir is the goal owner's ledger root.
        if let Some(profile_dir) = ledger_data_dir {
            Self::offload_goal_charge_delta(
                goal_ledger_row(&snapshot),
                profile_dir.to_path_buf(),
                tokens_consumed,
                elapsed_seconds,
            );
        }
        if let Some(prompt) = wrap_up_prompt {
            enqueue_goal_wrap_up(&mut state, &key, &snapshot, prompt, now_system);
        }
        // #1959 (codex #1) — stamp the generation like every other goal-event
        // producer so the send guard can order this token-charge update.
        // #2065: watermark identity = the scoped key this charge mutated
        // under (per-scope guard streams).
        let generation = next_goal_event_generation(&mut state, &key);
        // #1966 — the event carries the WIRE key: clients key goal chips by
        // the wire session id, never the internal scoped storage form.
        Some(json!({
            "session_id": wire_key_from_goal_key(&key),
            "profile_id": profile_for_event,
            "goal": autonomy_goal_json(&snapshot),
            "generation": generation,
            "transition_actor": "backend",
        }))
    }

    /// #1958 / #1935 — fold a goal-completion VERIFIER call's token usage
    /// into the goal's `tokens_used`. The verifier makes a real LLM call at
    /// every verifier site — the three sentinel accountants (SessionActor
    /// gateway, AppUI autonomous, AppUI interactive) AND the `goal_update`
    /// tool, which since codex round 5 charges DIRECTLY through this method
    /// too (its former `ToolResult.tokens_used` stamp rode turn totals into
    /// the active-only post-turn charge and was rejected exactly when the
    /// tool had just completed the goal). This is the single goal-side
    /// charge route for verifier spend.
    ///
    /// Interactive-shaped charge (delegates to the shared
    /// [`Self::charge_goal_tokens_gated`] body): input+output tokens only, no
    /// elapsed seconds, no continuation / rate-window side effects. Callers
    /// must charge BEFORE [`Self::maybe_complete_goal_from_model`] — a goal
    /// that has flipped to `complete` can no longer be charged. No-op when
    /// the caller holds no goal binding (`expected_goal_id` is `None` — the
    /// binding is what rejects a mid-verify goal replacement) or the verifier
    /// reported zero usage (the provider-error fail-safe path).
    ///
    /// #1935 codex blocker — charges with `allow_budget_limited = true`: the
    /// sentinel paths charge the TURN first, and when that flips the goal to
    /// `budget_limited` the verifier's own spend must still land (the strict
    /// active-only gate would drop it exactly at the budget boundary).
    pub(crate) fn charge_goal_verifier_usage(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: Option<&str>,
        usage: &octos_llm::TokenUsage,
        // #2083 — profile data dir for the additive ledger settle of this
        // charge; `None` skips the durable settle.
        ledger_data_dir: Option<&Path>,
    ) -> Option<Value> {
        let expected_goal_id = expected_goal_id?;
        let tokens = u64::from(usage.input_tokens).saturating_add(u64::from(usage.output_tokens));
        if tokens == 0 {
            return None;
        }
        self.charge_goal_tokens_gated(
            session_id,
            profile_id,
            expected_goal_id,
            tokens,
            0,
            true,
            ledger_data_dir,
        )
    }

    /// Goal-completion verification shared by the goal_update tool and the
    /// three sentinel call sites: at most `VERIFIER_MAX_ATTEMPTS` calls of
    /// [`run_goal_completion_verifier_with_usage`], each charged to the goal
    /// as soon as it returns. A retry happens only for a retryable call
    /// failure or an empty response, and only while the snapshotted goal is
    /// still active.
    pub(crate) async fn verify_goal_completion_bounded(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        snapshot: &GoalVerificationSnapshot,
        provider: Arc<dyn LlmProvider>,
        evidence: &str,
        data_dir: Option<&std::path::Path>,
    ) -> crate::autonomy::goal_loop_runtime::GoalVerifierOutcome {
        use crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind;
        let mut attempts: u32 = 0;
        loop {
            attempts += 1;
            let call = run_goal_completion_verifier_with_usage(
                provider.clone(),
                &snapshot.objective,
                evidence,
            )
            .await;
            let _ = self.charge_goal_verifier_usage(
                session_id,
                profile_id,
                Some(&snapshot.goal_id),
                &call.usage,
                data_dir,
            );
            let retryable = match call.kind {
                Some(GoalVerifierFailureKind::CallFailed) => call.call_error_retryable,
                Some(GoalVerifierFailureKind::EmptyResponse) => true,
                _ => false,
            };
            if retryable
                && attempts < VERIFIER_MAX_ATTEMPTS
                && self.goal_status_is_active(session_id, profile_id, snapshot)
            {
                continue;
            }
            return crate::autonomy::goal_loop_runtime::GoalVerifierOutcome {
                verdict: call.verdict,
                kind: call.kind,
                attempts,
            };
        }
    }

    /// Retry gate for the verifier's second attempt (spec v4 Decision 3,
    /// status-based): `true` only when the goal bound to the snapshot is
    /// still `active`. The charge return value is deliberately NOT consulted
    /// — it has five `None` branches that do not mean "not exhausted".
    /// The goal must STILL be the exact incarnation the verifier snapshotted.
    /// Three outer-review fixes over the original body:
    /// 1. The lookup must go through `scoped_goal_key` — the goal store is
    ///    keyed by the cwd-scoped key (#1666), so a scoped session's goal is
    ///    INVISIBLE under its bare wire id (the old bare `get(session_id)`
    ///    always returned false for scoped sessions... when the wire key
    ///    itself held a DIFFERENT goal it could even gate on the wrong goal).
    /// 2. Identity is the full snapshot (goal_id + objective + revision), not
    ///    merely (id, status): a second chat is only safe when the goal the
    ///    user sees is still the goal the first attempt judged.
    pub(super) fn goal_status_is_active(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        snapshot: &GoalVerificationSnapshot,
    ) -> bool {
        let key = self.scoped_goal_key(session_id);
        let state = self.state();
        state
            .goals
            .get(&key)
            .map(|g| {
                g.goal_id == snapshot.goal_id
                    && g.objective == snapshot.objective
                    && g.revision == snapshot.revision
                    && g.profile_id == profile_id
                    && g.status == "active"
            })
            .unwrap_or(false)
    }

    /// #979 / M15-C2 — flip the goal to `complete` when the model
    /// emits a known completion sentinel during a goal turn.
    pub(crate) fn maybe_complete_goal_from_model(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        assistant_content: &str,
        verdict: &GoalCompletionVerdict,
        // #1935 codex round 3 (stale-verdict TOCTOU) — the goal_id + the
        // exact objective the verifier judged, captured under ONE lock via
        // [`Self::goal_verification_snapshot`] BEFORE the verifier await.
        // Both fields are re-checked against the live record below: a
        // clear/recreate (new id, even with identical objective text) fails
        // the id check; a same-id objective edit fails the objective check.
        // Required — a caller without a snapshot has nothing safe to
        // complete and must not call at all.
        snapshot: &GoalVerificationSnapshot,
        // #1957 (codex #1) — profile data dir. The sentinel-driven completion
        // path used to flip `status = "complete"` in memory only, leaving the
        // durable ledger showing the goal still `active`. When `Some`, sync the
        // completion into the ledger (guarded upsert + a decision row) using the
        // snapshot we just flipped — same treatment as the `goal_update` tool
        // path in `model_transition_goal`. `None` skips the sync (tests).
        ledger_data_dir: Option<&std::path::Path>,
    ) -> bool {
        if !detect_goal_complete_sentinel(assistant_content) {
            return false;
        }
        // Loop-engineering completion gate: the model's `<goal:complete>`
        // sentinel is the agent's CLAIM, not proof. An INDEPENDENT verifier
        // (a separate cheap-lane pass — see `run_goal_completion_verifier`)
        // must confirm the objective is actually met before we flip to
        // `complete`; otherwise the goal stays Active and the scheduler
        // re-queues. This is what stops the agent grading its own homework.
        if !verdict.is_done() {
            return false;
        }
        let mut state = self.state();
        let Some(goal) = state.goals.get_mut(session_id) else {
            return false;
        };
        if goal.profile_id != profile_id {
            return false;
        }
        if goal.status == "complete" {
            // Idempotent re-claim of an already-complete goal — silent.
            return false;
        }
        // #1935 codex (stale-verdict TOCTOU) — a sentinel completion may only
        // conclude a goal that is still concluding: `active`, or
        // `budget_limited` (the turn/verifier charge crossed the budget while
        // the reply was in flight). A goal the user PAUSED — or the breaker
        // BLOCKED — mid-verify keeps its `goal_id`, so the id recheck below
        // would admit the flip; refuse on status instead.
        if !matches!(goal.status.as_str(), "active" | "budget_limited") {
            tracing::warn!(
                session_id = %session_id,
                goal_id = %goal.goal_id,
                status = %goal.status,
                "stale verifier verdict: goal left the completable states \
                 (active|budget_limited) during verification"
            );
            return false;
        }
        // CRITICAL: Revalidate goal identity to prevent stale verifier verdicts.
        // If the goal changed between the snapshot (taken for the verifier)
        // and completing it here, the Done verdict may be for the WRONG goal.
        if goal.goal_id != snapshot.goal_id {
            tracing::warn!(
                session_id = %session_id,
                expected_goal_id = %snapshot.goal_id,
                actual_goal_id = %goal.goal_id,
                "stale verifier verdict: goal changed between verifier call and completion"
            );
            return false;
        }
        // #1935 codex (stale-verdict TOCTOU) — same-id objective edit: the
        // verdict certifies the objective the VERIFIER saw, not whatever the
        // record says now.
        if goal.objective != snapshot.objective {
            tracing::warn!(
                session_id = %session_id,
                goal_id = %goal.goal_id,
                "stale verifier verdict: objective was edited between \
                 verifier call and completion"
            );
            return false;
        }
        // #1935 codex round 4 (ABA) — same-id, same-objective-text replace
        // (edit away and back, or an identical-text user re-set) still bumps
        // the revision, so a verdict rendered against the PREVIOUS incarnation
        // refuses here even though every other field matches.
        if goal.revision != snapshot.revision {
            tracing::warn!(
                session_id = %session_id,
                goal_id = %goal.goal_id,
                snapshot_revision = snapshot.revision,
                current_revision = goal.revision,
                "stale verifier verdict: goal was mutated between verifier \
                 call and completion (ABA)"
            );
            return false;
        }
        // The verified flip is itself an intent write.
        goal.revision = goal.revision.wrapping_add(1);
        goal.status = "complete".to_owned();
        goal.updated_at_ms = now_ms();
        let snapshot = goal.clone();
        persist_goal_state(&state, session_id, &snapshot, false);
        // Drop the state lock before any ledger file I/O.
        drop(state);
        // #1957 (codex #1) — sync the sentinel completion into the durable
        // ledger. `status_changed` is always true here: we returned early above
        // if the goal was already `complete`, so this is a genuine transition.
        // Inline blocking core (this fn is sync; its sentinel call sites in
        // session_actor/ui_protocol own their own threading) with
        // `retry_contended_open: false` — the plain default-profile open, so
        // this path's blocking behavior is exactly its pre-#1865 self (review
        // round 3; the async facade + retry profile exist for the
        // fleet/goal_update paths only).
        if let Some(data_dir) = ledger_data_dir {
            let this = self.clone();
            let data_dir = data_dir.to_path_buf();
            let session_id = session_id.clone();
            offload_goal_ledger_io(move || {
                this.sync_transition_to_ledger_blocking(
                    &data_dir,
                    &snapshot,
                    "goal completion sentinel confirmed by verifier",
                    &session_id,
                    true,
                    false,
                );
            });
        }
        true
    }

    /// Whether `content` carries the agent's self-declared goal-completion
    /// sentinel. Callers use this to decide whether to spend an INDEPENDENT
    /// verifier LLM call (only when completion is actually claimed) before
    /// passing the verdict to [`Self::maybe_complete_goal_from_model`].
    pub(crate) fn goal_completion_claimed(&self, content: &str) -> bool {
        detect_goal_complete_sentinel(content)
    }

    /// #1696/#1698 — `SessionGoalUpdated`-shaped snapshot of the session's
    /// CURRENT goal, for the autonomous post-turn accountant to push to the
    /// owning connection after `record_goal_turn` / a model `goal_update`.
    /// Without this push, autonomous transitions (complete via the goal
    /// tool, blocked via the circuit breaker, budget_limited) repainted
    /// nothing until an explicit `goal/get`.
    pub(crate) fn session_goal_updated_event_json(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> Option<Value> {
        let mut state = self.state();
        // Build the goal JSON in a scoped borrow so the immutable `goal`
        // reference is released before the mutable generation bump below.
        let goal_json = {
            let goal = state
                .goals
                .get(session_id)
                .filter(|goal| goal.profile_id == profile_id)?;
            autonomy_goal_json(goal)
        };
        // #1666 residue — `session_id` here is the goal STORE identity (the
        // cwd-scoped key for an AppUI folder), but the client keys the goal
        // chip by the plain WIRE id and would drop an event carrying a scoped
        // key. Emit the wire id in the event while looking up under the scoped
        // key. Unscoped/gateway keys strip to themselves (no-op).
        let wire_id = wire_key_from_goal_key(session_id);
        // #1959 — stamp a monotonic generation so a stale update can't
        // resurrect a cleared goal on the client (see the field's doc comment).
        // #2065: the watermark identity is the SCOPED key this fn looked up
        // under (the caller's turn-pinned key), not the wire id emitted.
        let generation = next_goal_event_generation(&mut state, session_id);
        Some(json!({
            "session_id": wire_id,
            "profile_id": profile_id,
            "goal": goal_json,
            "generation": generation,
            "transition_actor": "backend",
        }))
    }

    /// #2065 — the SCOPED goal-store key a goal event's `generation` was
    /// built from, registered at allocation time by
    /// [`next_goal_event_generation`]. The transport's #1959 send guard
    /// keys its watermark map by THIS identity rather than the plain wire
    /// session id the frames carry (falling back to the wire id for
    /// unstamped/unregistered generations — legacy events, hand-built test
    /// frames, FIFO-evicted entries).
    ///
    /// Two cwd scopes can share one wire session id (`appui.sessions_in_cwd`
    /// — the same session key opened from two folders), and the guard is
    /// strictly monotonic per key. Wire-keyed, the two scopes shared one
    /// watermark, so scope A's later-ALLOCATED clear suppressed scope B's
    /// earlier-built repaint when B's frame reached the guard second: B's
    /// live goal chip silently stopped repainting. Per-scope identities
    /// keep the two streams independent, which is what the guard's
    /// monotonicity assumption requires. The four goal-event producers
    /// (set / clear / token-charge / turn repaint) all allocate through
    /// [`next_goal_event_generation`], so every stamped frame is covered.
    pub(crate) fn goal_event_watermark_key(&self, generation: u64) -> Option<SessionKey> {
        if generation == 0 {
            return None;
        }
        self.state()
            .goal_event_scope_index
            .get(&generation)
            .cloned()
    }

    /// #1696 — read-only goal snapshot for the model's `goal_get` tool.
    /// Never errors: no goal (or a goal outside the profile scope) renders
    /// as `status: "none"` so the model gets a stable shape either way.
    pub(crate) fn model_goal_snapshot(&self, session_id: &SessionKey, profile_id: &str) -> Value {
        // #1666 residue — the `goal_get` tool runs inside a turn keyed by the
        // plain wire session id; resolve it to the cwd-scoped store identity so
        // the model reads THIS folder's goal, not another folder's.
        let key = self.scoped_goal_key(session_id);
        let state = self.state();
        match state
            .goals
            .get(&key)
            .filter(|goal| goal.profile_id == profile_id)
        {
            Some(goal) => model_goal_json(goal),
            None => json!({ "status": "none" }),
        }
    }

    /// Peer-agent-based goal: snapshot a goal DIRECTLY by its `goal_id`,
    /// bypassing session-key resolution. Used when a peer session calls
    /// `goal_get` — the peer's session key does NOT carry the goal (the
    /// master staged it), but the peer's Agent was populated with the goal
    /// id from `peers/<slug>/goal` at boot, which the tool threads through
    /// `ToolContext.goal_id`.
    ///
    /// # Authorization
    ///
    /// The goal must be OWNED by `originator_session` (the session that
    /// staged the peer) under `profile_id`. This mirrors the binding check
    /// in [`Self::model_goal_record_peer_finding`] — without it, any peer
    /// on this profile that learns a foreign goal's UUID could read its
    /// objective/budget.
    pub(crate) fn model_goal_snapshot_by_id(
        &self,
        goal_id: &str,
        profile_id: &str,
        originator_session: &str,
    ) -> Value {
        // #1666 scoped-key match (see model_goal_record_peer_finding): compare
        // the originator's scoped key too, else a cwd-scoped goal is unreadable
        // by its own peer.
        let originator_scoped = self.scoped_goal_key(&SessionKey(originator_session.to_owned()));
        let state = self.state();
        let found = state.goals.iter().find(|(key, goal)| {
            goal_owned_by(
                key,
                goal,
                goal_id,
                profile_id,
                &originator_scoped,
                originator_session,
            )
        });
        match found {
            Some((_key, goal)) => model_goal_json(goal),
            None => json!({ "status": "none" }),
        }
    }

    /// Peer-agent-based goal: list the (slug, goal_id, task_id, result)
    /// tuples for every peer currently staged under `peers_root` whose
    /// `goal` file points at `goal_id`. This is the ledger-association
    /// mechanism for goal-scoped peers: each peer's `result.md` is the
    /// finding it produced, surfaced to the master on `goal_get` so a
    /// keeper can synthesize results without manually `peer_gather`-ing
    /// each peer. Result text is capped (first 500 chars) to keep the
    /// snapshot bounded; peers with no result yet are included with
    /// `result = null` so the master can see work-in-progress.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn model_goal_peer_findings(
        &self,
        peers_root: &std::path::Path,
        goal_id: &str,
        profile_id: &str,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        let Ok(read_dir) = std::fs::read_dir(peers_root) else {
            return out;
        };
        // Goal-binding pre-computation: collect every (scoped_key_str, base_key_str)
        // pair whose goal record matches `goal_id` AND `profile_id`. A peer is
        // surfaced ONLY if its originator session matches one of these —
        // otherwise it is a foreign-goal injection attempt and excluded from
        // the live findings view. The profile filter mirrors the durable
        // ledger write path (`model_goal_record_peer_finding`): a same-ID
        // goal owned under ANOTHER profile must not authorize this
        // profile's live findings.
        let goal_owner_keys: std::collections::HashSet<String> = {
            let state = self.state();
            state
                .goals
                .iter()
                .filter(|(_key, goal)| goal.goal_id == goal_id && goal.profile_id == profile_id)
                .flat_map(|(key, _goal)| {
                    let mut set = std::collections::HashSet::new();
                    set.insert(key.to_string());
                    set.insert(key.base_key().to_owned());
                    set
                })
                .collect()
        };
        for entry in read_dir.flatten() {
            let slug = entry.file_name().to_string_lossy().into_owned();
            // Use the same fd-anchored, symlink-refusing gate as the rest of
            // the peer blackboard scan (`staged_peer_dir` + `read_peer_file`).
            // This refuses to surface a peer whose dir or `goal`/`result.md`
            // leaf is a symlink, so a hostile staged dir cannot redirect the
            // read outside `peers_root` or inject fabricated findings.
            let Some(dir) = staged_peer_dir_for_ledger(peers_root, &slug) else {
                continue;
            };
            let Some(body) = read_peer_file_for_ledger(&dir, "goal") else {
                continue;
            };
            let mut lines = body.lines();
            let peer_goal_id = lines.next().map(str::trim).unwrap_or("");
            if peer_goal_id != goal_id {
                continue;
            }
            // Goal-binding: the peer's originator session must own this
            // goal. Without this check, any same-profile caller that learns
            // a foreign goal's UUID could stage a peer "for" that goal and
            // inject live findings (the ledger write is separately gated,
            // but the live view here would still surface them).
            let originator = read_peer_file_for_ledger(&dir, "originator")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let Some(originator) = originator else {
                continue;
            };
            if !goal_owner_keys.contains(&originator) {
                continue;
            }
            let peer_task_id = lines
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let result_full = read_peer_file_for_ledger(&dir, "result.md");
            let result = result_full.map(|r| {
                let trimmed = r.trim();
                let capped: String = trimmed.chars().take(500).collect();
                if capped.len() < trimmed.len() {
                    format!("{capped}…")
                } else {
                    capped
                }
            });
            let result_updated_unix = std::fs::metadata(dir.join("result.md"))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs());
            out.push(json!({
                "peer_slug": slug,
                "task_id": peer_task_id,
                "result": result,
                "result_updated_unix": result_updated_unix,
            }));
        }
        out
    }

    /// Peer-agent-based goal: list the DURABLE findings persisted to this
    /// goal's ledger (the write half is `model_goal_record_peer_finding`,
    /// called when a goal-scoped peer completes a turn). These survive
    /// across restarts and peer-result overwrites — the authoritative
    /// history of what each peer contributed to the goal. Returns the same
    /// summary shape as `model_goal_peer_findings` so the tool can merge
    /// the two views.
    pub(crate) fn model_goal_ledger_findings(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
    ) -> Vec<Value> {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        let ledger_path = ledger_dir.join(ledger_file_name(goal_id));
        if !ledger_path.is_file() {
            return Vec::new();
        }
        let Ok(ledger) = octos_fleet::GoalLedger::open(&ledger_path) else {
            return Vec::new();
        };
        // Read all findings for this goal (no cursor — goal_get is called
        // rarely enough that a full scan is acceptable).
        let findings = ledger
            .list_findings_since(goal_id, 0)
            .unwrap_or_else(|_| Vec::new());
        findings
            .into_iter()
            .map(|f| {
                json!({
                    "finding_id": f.finding_id,
                    "task_id": f.task_id,
                    "kind": f.kind,
                    "lifecycle": f.lifecycle,
                    "assertion": f.assertion,
                    "created_by": f.created_by,
                    "created_at_ms": f.created_at_ms,
                })
            })
            .collect()
    }

    /// #1945 — the ledger DIGEST read path, the bounded counterpart of
    /// [`Self::model_goal_ledger_findings`]: reduce the goal's durable ledger
    /// to a fixed-size compact summary — task counts by status, finding counts
    /// by lifecycle and by kind, and the goal's total learning cost. `goal_get`
    /// folds this in as `ledger_digest`, so a master re-orienting after a
    /// restart reads counts, never a row dump that grows with the goal.
    /// Returns `None` when this goal has no ledger file (or it cannot be
    /// read): absent, not zeros, so a fresh goal adds nothing to the snapshot.
    ///
    /// codex round — computed from direct SQL aggregates (`GROUP BY` / `SUM`
    /// in `GoalLedger`), NOT from `digest_from_ledger`, on two counts: the
    /// path digest's `cost_by_path` SKIPS every finding with `task_id = NULL`
    /// — exactly what ordinary peers write (peer_handoff stages no fleet
    /// task) and exactly the rows the #1965 cost lane populates — and running
    /// a second full findings scan inside this tool path (on top of the
    /// `ledger_findings` dump above) is O(N) per `goal_get`. digest.rs stays
    /// untouched for the future PM path-digest.
    pub(crate) fn model_goal_ledger_digest(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
    ) -> Option<Value> {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        let ledger_path = ledger_dir.join(ledger_file_name(goal_id));
        if !ledger_path.is_file() {
            return None;
        }
        // NOTE: `GoalLedger::open` is read-write + `CREATE TABLE IF NOT
        // EXISTS` DDL (WAL) — inherited from every existing reader, incl. the
        // findings dump above; there is no read-only open variant yet.
        let ledger = octos_fleet::GoalLedger::open(&ledger_path).ok()?;
        // Tasks by status. HONEST-SEMANTICS caveat: production's only task
        // writer today is the `running` FK stub in
        // [`Self::model_goal_record_peer_finding`] and nothing ever updates a
        // task row's status, so real ledgers read `{"running": N}` until a
        // task-status writer lands.
        let tasks: std::collections::BTreeMap<String, u64> = ledger
            .task_status_counts(goal_id)
            .ok()?
            .into_iter()
            .collect();
        let by_lifecycle: std::collections::BTreeMap<String, u64> = ledger
            .findings_count_by_lifecycle(goal_id)
            .ok()?
            .into_iter()
            .collect();
        let by_kind: std::collections::BTreeMap<String, u64> = ledger
            .findings_count_by_kind(goal_id)
            .ok()?
            .into_iter()
            .collect();
        let total: u64 = by_lifecycle.values().sum();
        // Total learning cost over ALL findings — including task-less ones.
        // NOTE: reads 0 for production-written ledgers until #1965 lands (the
        // finding writer hardcodes `cost_tokens: 0` today).
        let cost_tokens = ledger.total_cost_tokens(goal_id).ok()?;
        Some(json!({
            "tasks": tasks,
            "findings": {
                "total": total,
                "by_lifecycle": by_lifecycle,
                "by_kind": by_kind,
            },
            "cost_tokens": cost_tokens,
        }))
    }

    /// #1935 codex round 4 (A1) — like [`Self::model_transition_goal`], but
    /// when `expected_snapshot` is `Some`, the transition re-checks the goal's
    /// (id, objective, revision) against the caller's one-lock
    /// [`GoalVerificationSnapshot`] INSIDE the same lock that performs the
    /// mutation. The `goal_update` tool previously read the objective and the
    /// goal id in separate lock acquisitions, re-read the id after the
    /// verifier await, and then transitioned UNCONDITIONALLY in yet another
    /// acquisition — a goal swapped between its re-read and the transition
    /// still completed on a stale verdict. Passing the snapshot into the
    /// transition closes that window the same way
    /// [`Self::maybe_complete_goal_from_model`] does for the sentinel paths.
    /// Resolves the scoped key, then delegates to the shared
    /// [`Self::model_transition_goal_at_key`] core (no fleet expectation —
    /// the snapshot is the verifier paths' guard).
    pub(crate) async fn model_transition_goal_guarded(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        status: &str,
        reason: &str,
        expected_snapshot: Option<&GoalVerificationSnapshot>,
        ledger_data_dir: Option<&std::path::Path>,
    ) -> Result<Value, String> {
        let key = self.scoped_goal_key(session_id);
        self.model_transition_goal_at_key(
            &key,
            profile_id,
            status,
            reason,
            ledger_data_dir,
            None,
            expected_snapshot,
        )
        .await
    }

    /// #1865 — the storage-key core of [`Self::model_transition_goal`]: takes
    /// the goals-map key DIRECTLY (already scoped — or the fleet's persisted
    /// `controller_session_key`, which IS the scoped key `goal_plan` bound).
    /// The fleet paths (`drive_goal_terminal_transition`, and through it the
    /// eager settle monitor) use this so a transition always lands on the
    /// EXACT goal the fleet is bound to, even if the wire session's cwd scope
    /// was re-registered while an attempt ran.
    ///
    /// #1865 review FIX 2 — `expected_fleet_id`: when `Some`, the transition
    /// commits ONLY if the goal's CURRENT `fleet_id` still equals it, checked
    /// UNDER the state lock immediately before the flip. The fleet callers'
    /// out-of-lock fences (reconciler binding check, `resolve_owned_fleet`)
    /// all run BEFORE awaits; a `goal_clear` + re-plan landing inside that
    /// await window would otherwise let a STALE fleet's evidence terminalize
    /// the REPLACEMENT goal. Fleet-driven callers pass their in-hand fleet id;
    /// the `goal_update` wrapper passes `None` (no fleet expectation).
    ///
    /// #1935 codex round 4/train-merge — `expected_snapshot` is the verifier
    /// paths' twin guard (id, objective, revision under this same lock);
    /// fleet callers pass `None`. The shared mutation body enforces BOTH
    /// re-checks and bumps the revision exactly once per committed
    /// transition.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn model_transition_goal_at_key(
        &self,
        key: &SessionKey,
        profile_id: &str,
        status: &str,
        reason: &str,
        ledger_data_dir: Option<&std::path::Path>,
        expected_fleet_id: Option<&str>,
        expected_snapshot: Option<&GoalVerificationSnapshot>,
    ) -> Result<Value, String> {
        if !matches!(status, "complete" | "blocked") {
            return Err(format!(
                "status `{status}` is not a model-allowed transition (only complete|blocked)"
            ));
        }
        // Do the mutation + persist under the lock, then DROP it before any
        // ledger file I/O below.
        let (snapshot, status_changed) = {
            let mut state = self.state();
            let Some(goal) = state.goals.get_mut(key) else {
                return Err("no goal is set for this session".to_owned());
            };
            if goal.profile_id != profile_id {
                return Err("goal is outside this profile's scope".to_owned());
            }
            // Review FIX 2 — the authoritative, under-lock binding recheck.
            if let Some(expected) = expected_fleet_id {
                if goal.fleet_id.as_deref() != Some(expected) {
                    tracing::warn!(
                        session = %key,
                        goal_id = %goal.goal_id,
                        expected_fleet = %expected,
                        bound_fleet = %goal.fleet_id.as_deref().unwrap_or("<none>"),
                        "refusing fleet-driven goal transition: the goal's fleet \
                         binding changed while the fleet state was being read \
                         (stale monitor/backstop must not terminalize the \
                         replacement goal)"
                    );
                    return Err(format!(
                        "goal is no longer driven by fleet `{expected}`; transition refused"
                    ));
                }
            }
            if goal.status == "archived" {
                // #2237 — an archived goal is terminal and operator-only;
                // point the model at the create path instead of a generic
                // stale-verdict refusal.
                return Err("goal is archived; create a new goal instead".to_owned());
            }
            if goal.status == "complete" {
                return Err("goal is already complete".to_owned());
            }
            // #1935 codex round 4 (A1) — verifier-gated transitions re-check
            // the one-lock snapshot here, under the SAME lock that mutates:
            // id (clear+recreate), objective (same-id edit), and revision
            // (same-id same-text ABA replace) all refuse.
            if let Some(expected) = expected_snapshot {
                // #1935 codex round 5 — status-gate parity with the sentinel
                // path (`maybe_complete_goal_from_model`): a verifier-gated
                // completion may only conclude a goal that is still concluding
                // (`active` | `budget_limited`). A breaker-blocked or paused
                // goal must not be completed by a stale Done verdict.
                // Unguarded callers (fleet terminal transitions, escalation
                // denials, `blocked` declarations) pass no snapshot and keep
                // their pre-existing semantics.
                if !matches!(goal.status.as_str(), "active" | "budget_limited") {
                    return Err(format!(
                        "goal left the completable states (active|budget_limited) \
                         during verification (now `{}`) — stale verdict rejected",
                        goal.status
                    ));
                }
                if goal.goal_id != expected.goal_id
                    || goal.objective != expected.objective
                    || goal.revision != expected.revision
                {
                    return Err(format!(
                        "goal changed during verification (verified {} rev {}, \
                         found {} rev {}) — stale verdict rejected",
                        expected.goal_id, expected.revision, goal.goal_id, goal.revision
                    ));
                }
            }
            let status_changed = goal.status != status;
            // A model-owned transition is an intent write (#1935 round 4).
            goal.revision = goal.revision.wrapping_add(1);
            goal.status = status.to_owned();
            goal.updated_at_ms = now_ms();
            let snapshot = goal.clone();
            persist_goal_state(&state, key, &snapshot, false);
            (snapshot, status_changed)
        };
        tracing::info!(
            session = %key,
            goal_id = %snapshot.goal_id,
            status = %status,
            reason = %reason,
            "model transitioned goal via goal_update tool"
        );
        // #1957 — sync the transition into the durable ledger using the snapshot
        // we JUST transitioned (no re-fetch → codex #3). Best-effort. The
        // guarded `upsert_goal_counter_base` makes this newer state win over a stale
        // finding-path upsert (codex #2), and a decision is appended only on a
        // real status change (codex #5 — `blocked → blocked` retries add none).
        // Awaited (not detached) so a caller returning implies the ledger row
        // is settled — the write itself runs on the blocking pool (FIX 1).
        if let Some(data_dir) = ledger_data_dir {
            self.sync_transition_to_ledger(data_dir, &snapshot, reason, key, status_changed)
                .await;
        }
        Ok(autonomy_goal_json(&snapshot))
    }

    /// #1957 — sync a JUST-transitioned goal snapshot into the durable ledger.
    /// Async facade over [`Self::sync_transition_to_ledger_blocking`]: the
    /// whole body (contended open + SQLite writes) is synchronous rusqlite
    /// I/O — `GoalLedger::open_with_busy_retry` waits up to 1s PER lock
    /// acquisition across ≤3 attempts, a practical worst case in single-digit
    /// seconds (per-op timeout, NOT a wall-clock bound) — so it runs on the
    /// BLOCKING pool via `tokio::task::spawn_blocking` (review FIX 1; same
    /// treatment as the escalation timeout sweep). AWAITED, not detached, so
    /// "the transition call returned" still implies "the ledger row is
    /// settled" — multiple settling children may briefly occupy blocking-pool
    /// threads, but they can no longer pin executor workers.
    pub(super) async fn sync_transition_to_ledger(
        &self,
        profile_data_dir: &std::path::Path,
        snapshot: &AutonomyGoalRecord,
        reason: &str,
        decided_by: &SessionKey,
        status_changed: bool,
    ) {
        let this = self.clone();
        let profile_data_dir = profile_data_dir.to_path_buf();
        let snapshot = snapshot.clone();
        let reason = reason.to_owned();
        let decided_by = decided_by.clone();
        let joined = tokio::task::spawn_blocking(move || {
            this.sync_transition_to_ledger_blocking(
                &profile_data_dir,
                &snapshot,
                &reason,
                &decided_by,
                status_changed,
                // Bounded-retry open profile — this closure is the ONLY place
                // it is enabled, and it always runs on the blocking pool.
                true,
            );
        })
        .await;
        if let Err(error) = joined {
            tracing::warn!(%error, "goal-ledger transition sync task failed (best-effort)");
        }
    }

    /// #1957 — the blocking core of [`Self::sync_transition_to_ledger`]:
    /// upsert the goals-row (guarded, so a stale finding upsert can't undo it)
    /// AND — only when the status actually changed — append a `decisions` row.
    /// Takes the caller's IN-HAND snapshot, never a re-fetch, so it always
    /// targets the goal the transition mutated even if another folder re-bound
    /// the same wire session concurrently (codex #3). Best-effort: a ledger
    /// failure never affects the in-memory transition. Opens (creates) the
    /// ledger, since a transition can be the FIRST ledger write for a
    /// finding-less goal.
    ///
    /// #1865 review round 3 — `retry_contended_open` picks the open profile:
    /// - `true` (the fleet/goal_update transition sync, reached ONLY through
    ///   the `spawn_blocking` facade above): `open_with_busy_retry`, because
    ///   two connections racing the FIRST WAL initialization of a fresh
    ///   ledger can fail `database is locked` through the wal-index/shm
    ///   recovery path the busy handler does not cover (the #1865 flake
    ///   root-cause). Busy-only, ≤3 attempts, 1s per lock acquisition —
    ///   practical worst case single-digit seconds, on the blocking pool.
    /// - `false` (the sentinel completion path,
    ///   [`Self::maybe_complete_goal_from_model`] — a sync fn whose call
    ///   sites another lane owns): plain `GoalLedger::open`, i.e. rusqlite's
    ///   default busy handling — the EXACT pre-#1865 blocking profile for
    ///   that path (call sites untouched; this restores the core's behavior
    ///   for them after this branch briefly routed them through the retry).
    ///
    /// #1973 fix-round — when the guarded base upsert is NOT admitted and this
    /// is a status transition, re-read and retry ONCE via targeted status-CAS
    /// ([`octos_fleet::GoalLedger::cas_goal_status`]). The retry is
    /// ORDERING-GATED on `snapshot.updated_at_ms >= row.updated_at_ms`, so an
    /// older transition cannot overwrite a newer status. Complete stays
    /// terminal on both layers. Cost columns MAX-merge the stable base, never
    /// reject the whole snapshot merely because an additive charge landed.
    /// The decision is appended ONLY when the row's status now reflects the
    /// transition, so the audit trail cannot contradict the goals row.
    pub(super) fn sync_transition_to_ledger_blocking(
        &self,
        profile_data_dir: &std::path::Path,
        snapshot: &AutonomyGoalRecord,
        reason: &str,
        decided_by: &SessionKey,
        status_changed: bool,
        retry_contended_open: bool,
    ) {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        if std::fs::create_dir_all(&ledger_dir).is_err() {
            return;
        }
        let ledger_path = ledger_dir.join(ledger_file_name(&snapshot.goal_id));
        let opened = if retry_contended_open {
            octos_fleet::GoalLedger::open_with_busy_retry(&ledger_path)
        } else {
            octos_fleet::GoalLedger::open(&ledger_path)
        };
        let ledger = match opened {
            Ok(ledger) => ledger,
            Err(error) => {
                tracing::warn!(%error, ledger = %ledger_path.display(),
                    "goal-ledger open failed; transition sync skipped (best-effort)");
                return;
            }
        };
        let snapshot_ts = snapshot.updated_at_ms.max(0) as u64;
        let row = goal_ledger_row(snapshot);
        let admitted = ledger.upsert_goal_counter_base(&row).unwrap_or(false);
        if !admitted && status_changed {
            // Guarded rejection of a genuine status transition. Retry ONCE via
            // the targeted status-CAS, but ONLY when this transition is still
            // at least as new as the row (ordering gate), the row is not
            // terminal (complete gate), and the status actually differs. An older
            // transition, or one racing a terminal row, is dropped here and
            // the decision gate below keeps the audit trail consistent.
            if let Ok(Some(current)) = ledger.get_goal(&snapshot.goal_id) {
                let retry_admissible = snapshot_ts >= current.updated_at_ms
                    && current.status != "complete"
                    && current.status != snapshot.status;
                if retry_admissible {
                    // True CAS on the exact (status, updated_at_ms) pair just
                    // read: any interleaved write defeats it and the newer
                    // state wins (one shot, never re-attempted). Combined
                    // with the `snapshot_ts >= current.updated_at_ms` gate
                    // above, the stamp written can never regress the row's
                    // clock.
                    let _ = ledger.cas_goal_status(
                        &snapshot.goal_id,
                        &snapshot.status,
                        &current.status,
                        current.updated_at_ms,
                        snapshot_ts,
                    );
                }
            }
        }
        // codex #5 — no decision row for a no-op (e.g. `blocked → blocked`
        // retry after a lost response), so the audit trail can't fill with
        // indistinguishable duplicates.
        if !status_changed {
            return;
        }
        // #1973 fix-round — append the decision ONLY when the row actually
        // reflects the transition, so the audit trail can never claim a
        // status the goals-row rejected.
        //
        // DOCUMENTED RESIDUAL (codex-acknowledged): this re-read and the
        // append below are NOT atomic with the write above. A writer racing
        // into the gap can flip the row after our status landed, suppressing
        // a decision for a transition that DID happen — an UNDER-REPORT of
        // the audit trail, never a contradiction (a decision is only ever
        // appended while the row was observed carrying that very status).
        let row_reflects_transition = ledger
            .get_goal(&snapshot.goal_id)
            .ok()
            .flatten()
            .is_some_and(|current| current.status == snapshot.status);
        if !row_reflects_transition {
            tracing::warn!(
                goal_id = %snapshot.goal_id,
                intended_status = %snapshot.status,
                "goal ledger sync: the guarded goals-row did not admit this status \
                 transition (terminal row wins); no decision appended"
            );
            return;
        }
        let now_ms = current_epoch_ms();
        let decision = octos_fleet::Decision {
            decision_id: format!("dec-{}-{}", snapshot.goal_id, uuid::Uuid::now_v7()),
            goal_id: snapshot.goal_id.clone(),
            task_id: None,
            question: format!("transition goal to `{}`", snapshot.status),
            options_considered: None,
            choice: snapshot.status.clone(),
            rationale: reason.chars().take(1000).collect(),
            based_on_findings: None,
            based_on_rev: 0,
            decided_at_ms: now_ms,
            decided_by: decided_by.to_string(),
        };
        let _ = ledger.append_decision(&decision);
        // OLP L1 (slice 5): goal_transition event, best-effort.
        crate::obs_events::append_obs_event(
            profile_data_dir,
            &crate::obs_events::ObsEvent::new(
                "goal_transition",
                &format!("goal transitioned to `{}`", snapshot.status),
            )
            .goal_id(Some(&snapshot.goal_id)),
        );
    }

    /// Settle a live turn charge through
    /// [`octos_fleet::GoalLedger::charge_goal_counters`]. `base_snapshot`
    /// excludes every additive delta accumulated by this goal incarnation;
    /// both this write and the absolute snapshot MAX-fold that same base.
    /// Therefore snapshot-first and charge-first both store `MAX(row, base) +
    /// delta`: the snapshot cannot replay the charge, and a later MAX cannot
    /// erase it when the durable row started behind the base.
    ///
    /// Idempotency assumption: per-charge
    /// SINGLE DELIVERY — one offload per accountant charge, no dedupe key.
    ///
    /// Runs through [`offload_goal_ledger_io`] so the accountants (which fire
    /// on tokio worker threads) never do ledger I/O inline. Best-effort like
    /// every ledger sync: failures warn, never propagate; the open uses the
    /// busy-retry profile for transient contention.
    pub(super) fn offload_goal_charge_delta(
        base_snapshot: octos_fleet::Goal,
        ledger_data_dir: std::path::PathBuf,
        tokens_delta: u64,
        time_delta: u64,
    ) {
        offload_goal_ledger_io(move || {
            let goal_id = base_snapshot.goal_id.clone();
            let ledger_dir = Self::goal_ledger_dir(&ledger_data_dir);
            if std::fs::create_dir_all(&ledger_dir).is_err() {
                return;
            }
            let ledger_path = ledger_dir.join(ledger_file_name(&goal_id));
            let written =
                octos_fleet::GoalLedger::open_with_busy_retry(&ledger_path).and_then(|ledger| {
                    ledger.charge_goal_counters(&base_snapshot, tokens_delta, time_delta)
                });
            if let Err(error) = written {
                tracing::warn!(%error, goal_id = %goal_id, tokens_delta, time_delta,
                    "goal charge delta: ledger write failed (best-effort; charge dropped)");
            }
        });
    }

    /// #2066 round 3 (codex fix 1) — the CLEAR path's durable stamp, replacing
    /// its round-1/2 use of the generic [`Self::sync_transition_to_ledger_blocking`]
    /// (whose all-or-nothing guarded upsert is exactly what made stamp-vs-settle
    /// order-dependent: a same-millisecond stamp landing after the settle
    /// overwrote the settled delta; a newer-timestamp settle made a later
    /// stamp reject and lose the entire pre-clear lag). The dedicated writer
    /// ([`octos_fleet::GoalLedger::stamp_goal_cleared`]) MAX-merges counters
    /// per column and CASEs status, so it commutes with the settle deltas in
    /// every arrival order. The audit decision is gated on the STORED status
    /// (a `complete` row keeps `complete` and gets no `cleared` decision —
    /// the same honest-audit gate the generic sync applied). Best-effort like
    /// every ledger stamp; the other transitions keep the generic sync
    /// unchanged.
    pub(super) fn stamp_goal_cleared_blocking(
        &self,
        profile_data_dir: &std::path::Path,
        snapshot: &AutonomyGoalRecord,
        decided_by: &SessionKey,
    ) {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        if std::fs::create_dir_all(&ledger_dir).is_err() {
            return;
        }
        let ledger_path = ledger_dir.join(ledger_file_name(&snapshot.goal_id));
        let ledger = match octos_fleet::GoalLedger::open(&ledger_path) {
            Ok(ledger) => ledger,
            Err(error) => {
                tracing::warn!(%error, ledger = %ledger_path.display(),
                    "goal-ledger open failed; clear stamp skipped (best-effort)");
                return;
            }
        };
        let row = goal_ledger_row(snapshot);
        let stored = match ledger.stamp_goal_cleared(&row) {
            Ok(stored) => stored,
            Err(error) => {
                tracing::warn!(%error, goal_id = %snapshot.goal_id,
                    "goal-ledger clear stamp failed (best-effort)");
                return;
            }
        };
        if stored != "cleared" {
            // `complete` outranks `cleared`; the counters still merged, and
            // the audit trail must not claim a status the row refused.
            tracing::warn!(
                goal_id = %snapshot.goal_id,
                stored_status = %stored,
                "goal ledger clear stamp: the row kept its terminal status; \
                 no cleared decision appended"
            );
            return;
        }
        let now_ms = current_epoch_ms();
        let decision = octos_fleet::Decision {
            decision_id: format!("dec-{}-{}", snapshot.goal_id, uuid::Uuid::now_v7()),
            goal_id: snapshot.goal_id.clone(),
            task_id: None,
            question: "transition goal to `cleared`".to_owned(),
            options_considered: None,
            choice: "cleared".to_owned(),
            rationale: "goal cleared by user".to_owned(),
            based_on_findings: None,
            based_on_rev: 0,
            decided_at_ms: now_ms,
            decided_by: decided_by.to_string(),
        };
        let _ = ledger.append_decision(&decision);
    }

    /// #2066 round 2 (codex R2) — the post-claim dispatch recheck: after a
    /// dispatcher atomically claims the in-flight slot it must confirm, under
    /// current state, that the goal it drained a continuation for still
    /// exists (same profile, and the same incarnation when the continuation
    /// carries a `goal_id`). A clear landing between the drain and the claim
    /// removes the record; launching from the drained prompt anyway would
    /// run a turn for a deleted goal whose charge lands nowhere.
    pub(crate) fn goal_dispatch_target_matches(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        expected_goal_id: Option<&str>,
    ) -> bool {
        let state = self.state();
        state.goals.get(session_id).is_some_and(|goal| {
            goal.profile_id == profile_id
                && expected_goal_id.is_none_or(|goal_id| goal_id == goal.goal_id)
        })
    }

    /// #1973 fix B — the shared body behind both `clear_goal` trait entry
    /// points. On top of the original remove + `persist_goal_cleared`, a clear
    /// now also:
    ///
    /// 1. **Terminalizes the bound fleet.** The cleared record's `fleet_id`
    ///    (when set, with a fleet store installed) is cancelled in the kernel
    ///    store via [`FleetKernelStore::cancel_fleet`] on a SPAWNED task —
    ///    best-effort by contract: a store error (or a missing tokio runtime)
    ///    must never block or fail the clear, so the in-memory/goal-store
    ///    outcome is identical whether or not the cancel lands. Before this,
    ///    the orphan stayed `Active` in redb forever and every boot-resume
    ///    pass re-scanned it just to skip it as orphaned.
    /// 2. **Syncs the durable ledger goals-row** (when the caller resolved a
    ///    profile data dir): upsert the row as `cleared` + append a decision,
    ///    via the same guarded [`Self::sync_transition_to_ledger`] the other
    ///    transitions use — so the row stops claiming `active`. The guard's
    ///    complete-is-terminal clause still wins: clearing an already-complete
    ///    goal keeps the row `complete` (only the decision row records the
    ///    clear), which is the honest audit shape.
    ///
    /// Lock discipline matches `model_transition_goal`: mutation + persist +
    /// generation stamp under the state lock, fleet spawn + ledger file I/O
    /// strictly after it drops.
    pub(super) fn clear_goal_impl(
        &self,
        request: GoalSessionRequest,
        ledger_data_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        // #1666 residue — clear the cwd-scoped goal for this wire session id so
        // `goal_clear` in folder B never removes folder A's goal.
        let key = self.scoped_goal_key(&request.session_id);
        // #2066 round 2 (codex R4) — the claim guard is DECLARED before the
        // state-lock scope: on unwind, locals drop in reverse declaration
        // order, so the MutexGuard inside the block releases before this
        // guard's Drop re-locks the state (no self-deadlock), and the claim
        // is released on every exit path, panic included.
        let mut clear_claim_guard: Option<ClearDispatchClaimGuard> = None;
        let (removed, generation, fleet_store, supervisor_store) = {
            let mut state = self.state();
            let removed = match state.goals.get(&key) {
                Some(goal) if goal.profile_id == request.profile_id => state.goals.remove(&key),
                Some(_) => {
                    return Err(scoped_error(
                        kinds::GOAL_UNAVAILABLE,
                        "goal is outside the requested profile scope",
                        &request.session_id,
                        &request.profile_id,
                    ));
                }
                None => None,
            };
            if removed.is_some() {
                // #2064(a) — serialize with the continuation dispatcher,
                // under the SAME lock that removed the record: claim the
                // dispatch marker when it is free (released by the guard
                // after the durable stamp below, generation-keyed), so a
                // dispatcher racing this clear cannot claim-and-launch from
                // the state being destroyed. When a turn is already IN
                // FLIGHT the marker is left untouched (stealing it would
                // strip the running turn's #1529 protection); the clear
                // stamps `cleared` immediately.
                clear_claim_guard = claim_clear_dispatch_slot(&mut state, &key).map(|generation| {
                    ClearDispatchClaimGuard {
                        orchestrator: self.clone(),
                        key: key.clone(),
                        generation,
                    }
                });
            }
            // #1959 — stamp the same monotonic generation as
            // `SessionGoalUpdated` so the client can order a clear against a
            // racing stale update. A stale update always bumps before this
            // clear (its goal read preceded the removal above), so
            // `update.generation < clear.generation`. #2065: watermark
            // identity = the scoped key this clear resolved and removed under.
            let generation = next_goal_event_generation(&mut state, &key);
            let fleet_store = state.fleet_store.clone();
            let supervisor_store = state.supervisor_store.clone();
            (removed, generation, fleet_store, supervisor_store)
        };
        let cleared = removed.is_some();
        if let Some(goal) = removed {
            // Persist the cleared goal record OUTSIDE `self.state()` AND
            // synchronously before acknowledging `session/goal/clear`, so an
            // immediate process/stdio exit cannot resurrect the cleared goal
            // on restart while still never holding the global runtime mutex
            // across disk I/O.
            persist_goal_cleared_durable(supervisor_store.as_ref(), &key, &request.profile_id);
            if let (Some(fleet_id), Some(store)) = (goal.fleet_id.clone(), fleet_store) {
                match tokio::runtime::Handle::try_current() {
                    Ok(handle) => {
                        let goal_id = goal.goal_id.clone();
                        handle.spawn(async move {
                            match store.cancel_fleet(&fleet_id, now_ms_u64()).await {
                                Ok(true) => tracing::info!(
                                    fleet_id = %fleet_id,
                                    goal_id = %goal_id,
                                    "goal_clear: terminalized the cleared goal's fleet (Cancelled)"
                                ),
                                Ok(false) => {}
                                Err(error) => tracing::warn!(
                                    fleet_id = %fleet_id,
                                    goal_id = %goal_id,
                                    %error,
                                    "goal_clear: failed to terminalize the cleared goal's fleet; \
                                     it stays live in the kernel store (boot-resume will skip it \
                                     as orphaned)"
                                ),
                            }
                        });
                    }
                    // No async runtime (sync test/tool context): the clear
                    // stands; the fleet stays live and boot-resume's orphan
                    // guard keeps skipping it — exactly the pre-fix shape.
                    Err(_) => tracing::warn!(
                        fleet_id = %fleet_id,
                        "goal_clear: no async runtime to terminalize the cleared goal's fleet"
                    ),
                }
            }
            if let Some(data_dir) = ledger_data_dir {
                let mut snapshot = goal;
                snapshot.status = "cleared".to_owned();
                snapshot.updated_at_ms = now_ms();
                let this = self.clone();
                let data_dir = data_dir.to_path_buf();
                let decided_by = request.session_id.clone();
                // Move `clear_claim_guard` into the offloaded work so the claim
                // is only released after the durable stamp lands, without
                // blocking a Tokio worker thread on SQLite open.
                let offloaded_guard = clear_claim_guard.take();
                offload_goal_ledger_io(move || {
                    this.stamp_goal_cleared_blocking(&data_dir, &snapshot, &decided_by);
                    drop(offloaded_guard);
                });
            }
        }
        // #2064(a)/#2066 round 2 (codex R4) — release the clear's own claim
        // now that the durable stamp landed. The guard's Drop is
        // generation-keyed (never wipes a marker a newer turn claimed) and
        // fires on EVERY exit path, unwind included — the raw generation it
        // replaces leaked the marker on a panic between claim and release,
        // and the #2003 staleness horizon is only a conditional backstop
        // (a stale marker survives while nonterminal supervised work exists).
        drop(clear_claim_guard);
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "cleared": cleared,
            "goal": Value::Null,
            "generation": generation,
            "transition_actor": "user"
        }))
    }

    /// Peer-agent-based goal: record a peer finding into the goal's durable
    /// ledger. This is the persistence half of `model_goal_peer_findings`
    /// (which scans live `result.md` files): once a peer completes, its
    /// result is frozen as a `Finding` row so the master can list findings
    /// across restarts even if the peer's `result.md` is later overwritten.
    ///
    /// #1965 — `cost_tokens` is the peer turn's accumulated token spend. It
    /// charges the master goal's `tokens_used` (one shared budget pool with
    /// master turns) under the state lock, right on the ownership-checked
    /// record this function already resolves, and lands verbatim on the
    /// `Finding` row so cost-against-yield per path stays truthful. Honesty
    /// note (codex round): today only a COMPLETED turn delivers real usage —
    /// the agent loop bails with a bare `Err` that carries no usage, so
    /// errored/rate-limited turns arrive here with 0 and interrupted turns
    /// never reach the turn-terminal writer at all; those turns UNDER-charge.
    /// Partial-usage preservation on failure is a tracked follow-up.
    ///
    /// Returns the new finding's `finding_id` plus `goal_still_active` — the
    /// goal's POST-charge scheduling eligibility (`status == "active"`), so
    /// the caller can skip the goal-progress master wake once the charge has
    /// flipped the goal to `budget_limited` (a post-budget wake would queue
    /// an uncharged, unaccounted master turn past the cap; the wrap-up
    /// continuation the flip enqueued carries the reorientation instead).
    /// Errors when the goal is not found under this profile (a peer whose
    /// master is on a different profile must not write into its ledger).
    ///
    /// # Goal-binding check
    ///
    /// We additionally require the goal record's OWNING session (the master
    /// session that created the goal) to MATCH the session that staged the
    /// peer (`originator_session`). Without this, any same-profile caller
    /// that learns a foreign goal's UUID could hand off a peer "for" that
    /// goal and inject findings into the foreign ledger. The binding is
    /// derived from the goal store directly: a goal record's HashMap key is
    /// the (cwd-scoped) session key that created it, so we walk the goals
    /// map and require the goal's session to match the peer's originator.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn model_goal_record_peer_finding(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
        profile_id: &str,
        originator_session: &str,
        peer_slug: &str,
        task_id: Option<&str>,
        content: &str,
        cost_tokens: u64,
    ) -> Result<(String, bool), String> {
        // Verify the goal exists under this profile AND that its owning
        // session matches the peer's originator (the goal-binding check).
        //
        // The HashMap key is the SCOPED goal key (`scoped_goal_key`, #1666):
        // for a cwd-scoped session it is `dev:local:tui#coding\0~cwd-<scope>`.
        // The originator recorded on the peer is the plain wire id
        // (`dev:local:tui#coding`). Neither `key.to_string()` (carries the
        // scope suffix) nor `key.base_key()` (splits on `#` → `dev:local:tui`)
        // can equal that plain id, so a scoped goal was rejected as "not
        // owned" and the peer's finding never reached the ledger (soak
        // #1953). Resolve the originator's OWN scoped key and compare directly
        // — it equals the goal's stored key (the same resolution `active_goal_id`
        // used to auto-bind the peer here in the first place).
        let originator_scoped = self.scoped_goal_key(&SessionKey(originator_session.to_owned()));
        // #1957 — capture the REAL goal record (not just verify ownership) so we
        // can sync its authoritative objective/status/tokens into the ledger
        // instead of the old placeholder stub.
        //
        // #1965 — the capture is now a CHARGE-then-capture: peer turns draw on
        // the SAME budget pool as master turns, so before snapshotting we add
        // the peer turn's `cost_tokens` to the ownership-checked goal, all
        // under the state lock. Mirrors `charge_active_goal_tokens` (budget
        // flip + one-shot wrap-up) MINUS the continuation / rate-window /
        // elapsed-time bumps: a peer finding is not a continuation, and peer
        // wall-clock overlaps the master's, so charging elapsed time here
        // would double-count it. The flip is gated on `status == "active"`
        // (#1696 parity) — a goal the model completed or the user paused
        // mid-flight must not be yanked to `budget_limited` by a straggler
        // peer, while the straggler's REAL spend still lands on `tokens_used`
        // (the budget bounds TOTAL goal spend; overshoot is real). v1
        // non-goals: no cross-session live chip event to the master's
        // connection (no such transport exists — the flip still gates
        // scheduling immediately and the master's next turn repaints the
        // chip), and in-flight peers are not halted on exhaustion.
        let goal_row = {
            let mut state = self.state();
            let now = now_ms();
            let now_system = SystemTime::now();
            // `.find` yields `&(&K,&mut V)`, hence `**key` for the scoped-key
            // compare.
            let charged = state
                .goals
                .iter_mut()
                .find(|(key, goal)| {
                    goal_owned_by(
                        key,
                        goal,
                        goal_id,
                        profile_id,
                        &originator_scoped,
                        originator_session,
                    )
                })
                .map(|(key, goal)| {
                    goal.tokens_used = goal.tokens_used.saturating_add(cost_tokens);
                    goal.ledger_additive_tokens =
                        goal.ledger_additive_tokens.saturating_add(cost_tokens);
                    goal.updated_at_ms = now;
                    let exhausted = goal.status == "active"
                        && goal.token_budget > 0
                        && goal.tokens_used >= goal.token_budget
                        && !goal.wrap_up_emitted;
                    let wrap_up_prompt = if exhausted {
                        goal.status = "budget_limited".to_owned();
                        goal.wrap_up_emitted = true;
                        Some(goal_budget_wrap_up_prompt(
                            &goal.goal_id,
                            goal.tokens_used,
                            goal.token_budget,
                        ))
                    } else {
                        None
                    };
                    (key.clone(), goal.clone(), wrap_up_prompt)
                });
            charged.map(|(owning_key, snapshot, wrap_up_prompt)| {
                persist_goal_state(&state, &owning_key, &snapshot, false);
                if let Some(prompt) = wrap_up_prompt {
                    enqueue_goal_wrap_up(&mut state, &owning_key, &snapshot, prompt, now_system);
                }
                // The additive writer owns this finding's cost just like the
                // other turn charges; the snapshot carries only its base.
                goal_ledger_row(&snapshot)
            })
            // The state lock drops here — all ledger file I/O below runs
            // unlocked (mirrors `charge_active_goal_tokens`).
        };
        let Some(goal_row) = goal_row else {
            return Err(format!(
                "goal `{goal_id}` is not owned by originator session `{originator_session}` \
                 under profile `{profile_id}` — refusing to record peer finding into a \
                 foreign goal's ledger"
            ));
        };
        // The ledger is keyed by goal_id; open (creating on first use) the
        // per-profile goal ledger under the orchestrator's data dir. We use
        // a stable path so all peers of the same goal land in the same file.
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        std::fs::create_dir_all(&ledger_dir).map_err(|e| {
            format!(
                "failed to create goal ledger dir {}: {e}",
                ledger_dir.display()
            )
        })?;
        let ledger_path = ledger_dir.join(ledger_file_name(goal_id));
        let ledger = octos_fleet::GoalLedger::open(&ledger_path)
            .map_err(|e| format!("failed to open goal ledger {}: {e}", ledger_path.display()))?;
        // FK constraint: findings reference goals(goal_id). Refresh metadata
        // through the base snapshot, then settle the peer cost exactly once
        // through the additive writer (never through that snapshot's totals).
        let _ = ledger.upsert_goal_counter_base(&goal_row);
        ledger
            .charge_goal_counters(&goal_row, cost_tokens, 0)
            .map_err(|error| format!("failed to settle peer goal charge: {error}"))?;
        let now_ms = current_epoch_ms();
        // FK constraint: findings with task_id reference tasks(task_id), so
        // we must ALSO upsert a task stub when task_id is Some (codex PR
        // review merge blocker). Same minimal-stub pattern as goals above.
        // #2055 — explicit if-absent upsert: registration usually created
        // the real row first (possibly already settled terminal by #2054),
        // and this stub must PRESERVE it rather than rely on a swallowed
        // UNIQUE violation.
        if let Some(task_id_str) = task_id {
            let task_stub = running_task_row(
                task_id_str.to_owned(),
                goal_id.to_owned(),
                String::new(),
                Some(peer_slug.to_owned()),
                now_ms,
            );
            let _ = ledger.create_task_if_absent(&task_stub);
        }
        let finding_id = format!("peer-{}-{}", peer_slug, uuid::Uuid::now_v7());
        let finding = octos_fleet::Finding {
            rowid: None,
            finding_id: finding_id.clone(),
            seq: 0, // assigned by store on insert
            task_id: task_id.map(str::to_owned),
            goal_id: goal_id.to_owned(),
            kind: "observation".to_owned(),
            lifecycle: "observed".to_owned(),
            confidence: "medium".to_owned(),
            review_state: "unreviewed".to_owned(),
            assertion: octos_core::truncated_utf8(
                content,
                MAX_PEER_FINDING_ASSERTION_CHARS,
                " …[truncated]",
            ),
            evidence: None,
            config_version: None,
            derived_from: None,
            supersedes: Vec::new(),
            // #1965 — the peer turn's REAL spend (already charged to the
            // master goal above), not a hardcoded 0.
            cost_tokens,
            created_at_ms: current_epoch_ms(),
            created_by: format!("peer:{peer_slug}"),
        };
        ledger
            .append_finding(&finding)
            .map_err(|e| format!("failed to append peer finding: {e}"))?;
        // #1965 codex round — report the POST-charge scheduling eligibility
        // from the same fresh snapshot the ledger row was built from, so the
        // caller's wake gate and the durable row can never disagree.
        Ok((finding_id, goal_row.status == "active"))
    }

    /// #1976 — record a fleet worker's per-path WRITE-grant violation as a
    /// `[denied]`-class finding in the offending task's goal ledger. The wire
    /// for the file tools' `WriteGrantViolationSink`: the tool already
    /// returned the refusal to the model (never silent); THIS makes it
    /// DURABLE audit alongside the peer/verifier findings the master lists.
    ///
    /// Unlike [`Self::model_goal_record_peer_finding`] this is HOST-generated
    /// (not a model call), so there is no token charge and no originator
    /// auth: the grant itself is the authority. The violation carries the
    /// worker's `workspace` (`<fleet-work>/<fleet_id>/<task_id>`), from which
    /// we recover `fleet_id`/`task_id` and resolve the goal that binds the
    /// fleet under `profile_id`. Best-effort by contract — a resolution miss
    /// or ledger error is logged and dropped (the tool refusal already
    /// bounded the worker); it never blocks the worker.
    pub fn record_fleet_write_grant_denial(
        &self,
        profile_data_dir: &std::path::Path,
        profile_id: &str,
        workspace: &std::path::Path,
        detail: &str,
    ) {
        // `<...>/fleet-work/<fleet_id>/<task_id>` — the pool's per-attempt cwd.
        let mut components = workspace.components().rev();
        let task_id = components
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned());
        let fleet_id = components
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned());
        let (Some(task_id), Some(fleet_id)) = (task_id, fleet_id) else {
            tracing::warn!(
                workspace = %workspace.display(),
                "write-grant denial: could not recover fleet/task from workspace path; dropping finding"
            );
            return;
        };
        // Resolve the goal that binds THIS fleet under this profile (the
        // reverse of `goal_bound_fleet_id`). Capture the authoritative goal
        // row so the ledger's goals FK row is real, mirroring the peer path.
        let goal_row = {
            let state = self.state();
            state
                .goals
                .values()
                .find(|goal| {
                    goal.fleet_id.as_deref() == Some(fleet_id.as_str())
                        && goal.profile_id == profile_id
                })
                .map(goal_ledger_row)
        };
        let Some(goal_row) = goal_row else {
            tracing::warn!(
                %fleet_id,
                %profile_id,
                "write-grant denial: no goal binds this fleet; dropping finding (tool already refused)"
            );
            return;
        };
        let goal_id = goal_row.goal_id.clone();
        let profile_data_dir = profile_data_dir.to_path_buf();
        let detail = detail.to_owned();
        let fleet_id = fleet_id.to_owned();
        let task_id = task_id.to_owned();
        offload_goal_ledger_io(move || {
            let ledger_dir = Self::goal_ledger_dir(&profile_data_dir);
            if let Err(e) = std::fs::create_dir_all(&ledger_dir) {
                tracing::warn!(error = %e, "write-grant denial: cannot create ledger dir; dropping finding");
                return;
            }
            let ledger_path = ledger_dir.join(ledger_file_name(&goal_id));
            let Ok(ledger) = octos_fleet::GoalLedger::open(&ledger_path) else {
                tracing::warn!(path = %ledger_path.display(), "write-grant denial: cannot open ledger; dropping finding");
                return;
            };
            // FK: goals row before findings; task stub before a task-scoped finding.
            let _ = ledger.upsert_goal_counter_base(&goal_row);
            let now_ms = current_epoch_ms();
            // #2055 — if-absent upsert preserves a registration-created (and
            // possibly already-settled) row; see model_goal_record_peer_finding.
            let task_stub = running_task_row(
                task_id.clone(),
                goal_id.clone(),
                String::new(),
                None,
                now_ms,
            );
            let _ = ledger.create_task_if_absent(&task_stub);
            let finding = octos_fleet::Finding {
                rowid: None,
                finding_id: format!("denied-{fleet_id}-{}", uuid::Uuid::now_v7()),
                seq: 0,
                task_id: Some(task_id),
                goal_id,
                // A denied write is a hard, evidenced CONSTRAINT the worker hit —
                // high confidence (it is a fact: the write was refused).
                kind: "constraint".to_owned(),
                lifecycle: "observed".to_owned(),
                confidence: "high".to_owned(),
                review_state: "unreviewed".to_owned(),
                assertion: detail.chars().take(500).collect(),
                evidence: None,
                config_version: None,
                derived_from: None,
                supersedes: Vec::new(),
                cost_tokens: 0,
                created_at_ms: now_ms,
                created_by: "host:write-grant".to_owned(),
            };
            if let Err(e) = ledger.append_finding(&finding) {
                tracing::warn!(error = %e, "write-grant denial: append_finding failed; dropping");
            }
        });
    }

    /// Peer-agent-based goal: record a peer escalation into the goal's
    /// durable ledger. This is the WIRE for `append_escalation` — called
    /// when a goal-scoped peer parks on `awaiting_input` (approval /
    /// question / other). Mirrors the binding check in
    /// [`Self::model_goal_record_peer_finding`]: the goal must be owned by
    /// `originator_session` under `profile_id`, otherwise the write is
    /// refused (a peer whose master is on a different goal must not inject
    /// escalations into a foreign goal's ledger).
    ///
    /// #1965 — deliberately NO `cost_tokens` / budget charge here: an
    /// escalation parks MID-turn, and the whole turn's spend is charged
    /// exactly once by the turn-terminal finding write. Charging here too
    /// would double-count the parked turn.
    ///
    /// Returns the new escalation's `escalation_id`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn model_goal_record_peer_escalation(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
        profile_id: &str,
        originator_session: &str,
        peer_slug: &str,
        task_id: Option<&str>,
        question: &str,
    ) -> Result<String, String> {
        // Same goal-binding check as `model_goal_record_peer_finding` (incl.
        // the #1666 scoped-key match): the goal record's owning session must
        // match the peer's originator.
        let originator_scoped = self.scoped_goal_key(&SessionKey(originator_session.to_owned()));
        // #1957 — capture the REAL goal so the ledger row carries its
        // authoritative objective/status/tokens (see the finding path).
        let goal_row = {
            let state = self.state();
            state
                .goals
                .iter()
                .find(|(key, goal)| {
                    goal_owned_by(
                        key,
                        goal,
                        goal_id,
                        profile_id,
                        &originator_scoped,
                        originator_session,
                    )
                })
                .map(|(_, goal)| goal_ledger_row(goal))
        };
        let Some(goal_row) = goal_row else {
            return Err(format!(
                "goal `{goal_id}` is not owned by originator session `{originator_session}` \
                 under profile `{profile_id}` — refusing to record peer escalation into a \
                 foreign goal's ledger"
            ));
        };
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        std::fs::create_dir_all(&ledger_dir).map_err(|e| {
            format!(
                "failed to create goal ledger dir {}: {e}",
                ledger_dir.display()
            )
        })?;
        let ledger_path = ledger_dir.join(ledger_file_name(goal_id));
        let ledger = octos_fleet::GoalLedger::open(&ledger_path)
            .map_err(|e| format!("failed to open goal ledger {}: {e}", ledger_path.display()))?;
        // FK constraint: escalations reference goals(goal_id) — upsert the goal
        // row (with REAL fields, #1957) BEFORE appending an escalation.
        let _ = ledger.upsert_goal_counter_base(&goal_row);
        let now_ms = current_epoch_ms();
        // FK constraint: escalations with task_id reference tasks(task_id),
        // so we must ALSO upsert a task stub when task_id is Some (codex PR
        // review merge blocker). Same minimal-stub pattern as findings above.
        // #2055 — if-absent upsert preserves a registration-created (and
        // possibly already-settled) row.
        if let Some(task_id_str) = task_id {
            let task_stub = running_task_row(
                task_id_str.to_owned(),
                goal_id.to_owned(),
                String::new(),
                Some(peer_slug.to_owned()),
                now_ms,
            );
            let _ = ledger.create_task_if_absent(&task_stub);
        }
        let escalation_id = format!("esc-{}-{}", peer_slug, uuid::Uuid::now_v7());
        let escalation = octos_fleet::Escalation {
            escalation_id: escalation_id.clone(),
            goal_id: goal_id.to_owned(),
            task_id: task_id.map(str::to_owned),
            peer_id: peer_slug.to_owned(),
            question: question.chars().take(500).collect(),
            context: None,
            status: "open".to_owned(),
            default_action: None,
            default_after_secs: None,
            created_at_ms: current_epoch_ms(),
            resolved_at_ms: None,
            resolved_by: None,
            resolution: None,
        };
        ledger
            .append_escalation(&escalation)
            .map_err(|e| format!("failed to append peer escalation: {e}"))?;
        // OLP L1 (slice 5): structured event, best-effort.
        crate::obs_events::append_obs_event(
            profile_data_dir,
            &crate::obs_events::ObsEvent::new("escalation", &escalation.question)
                .goal_id(Some(goal_id))
                .slug(Some(peer_slug)),
        );
        // OLP-CTRL (slice 4): operator notification for the escalation.
        // When the profile has a notification channel configured, emit an
        // `escalation_notify` event row carrying the channel target so the
        // gateway's outbound path (the same sender cron Notify mode uses)
        // delivers a verbatim notice containing the slug and goal_id.
        // UNCONFIGURED → silent skip (no failure, no warn spam), per
        // contract.
        crate::autonomy::escalation_notify::maybe_notify_escalation(
            profile_data_dir,
            profile_id,
            goal_id,
            peer_slug,
            &escalation.question,
        );
        Ok(escalation_id)
    }

    /// #1961 — the resolution half of [`Self::model_goal_record_peer_escalation`].
    /// When `peer_respond` answers a peer's parked question/approval, mark the
    /// peer's OPEN escalation resolved in the goal ledger. Best-effort: returns
    /// the number of rows updated, and a missing ledger / no-open-escalation is
    /// a benign `Ok(0)` (a goal-less peer never recorded one). The ledger is
    /// opened, not created — if the goal never recorded an escalation there is
    /// nothing to resolve.
    pub(crate) fn model_goal_resolve_peer_escalation(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
        peer_slug: &str,
        resolution: &str,
        resolved_by: &str,
    ) -> Result<usize, String> {
        let ledger_path = Self::goal_ledger_dir(profile_data_dir).join(ledger_file_name(goal_id));
        if !ledger_path.exists() {
            return Ok(0);
        }
        let ledger = octos_fleet::GoalLedger::open(&ledger_path)
            .map_err(|e| format!("failed to open goal ledger {}: {e}", ledger_path.display()))?;
        let now_ms = current_epoch_ms() as i64;
        ledger
            .resolve_escalation(peer_slug, resolution, resolved_by, now_ms)
            .map_err(|e| format!("failed to resolve peer escalation: {e}"))
    }

    /// #1967 — the READ surface for peer escalations: list this goal's OPEN
    /// escalation rows for `goal_get`. The write half
    /// ([`Self::model_goal_record_peer_escalation`]) has run since #1961 but
    /// no production SELECT existed — an open escalation was invisible to the
    /// master model unless it happened to catch the park-time wake. Mirrors
    /// [`Self::model_goal_ledger_findings`]: no binding check here because
    /// `goal_get` already authorized the goal_id it passes, and a missing /
    /// unopenable ledger is an empty list, never an error. Question text is
    /// re-capped at ≤300 chars INCLUDING the truncation ellipsis (the
    /// producer caps at 500) to keep the goal_get snapshot compact.
    pub(crate) fn model_goal_ledger_open_escalations(
        &self,
        profile_data_dir: &std::path::Path,
        goal_id: &str,
    ) -> Vec<Value> {
        let ledger_dir = Self::goal_ledger_dir(profile_data_dir);
        let ledger_path = ledger_dir.join(ledger_file_name(goal_id));
        if !ledger_path.is_file() {
            return Vec::new();
        }
        let Ok(ledger) = octos_fleet::GoalLedger::open(&ledger_path) else {
            return Vec::new();
        };
        let now_ms = now_ms_u64();
        ledger
            .list_open_escalations(goal_id)
            .unwrap_or_default()
            .into_iter()
            .map(|e| {
                // #1967 codex round — the cap INCLUDES the ellipsis: a
                // >300-char question renders as 299 chars + '…' (exactly
                // 300), never 301, so the surface's ≤300 contract holds for
                // the whole rendered string. An exactly-300-char question
                // passes through untouched (`nth(300)` = a 301st char
                // exists). The producer caps at 500, so this re-cap only
                // bites on long questions.
                let question = if e.question.chars().nth(300).is_some() {
                    let capped: String = e.question.chars().take(299).collect();
                    format!("{capped}…")
                } else {
                    e.question
                };
                json!({
                    "escalation_id": e.escalation_id,
                    "peer_id": e.peer_id,
                    "task_id": e.task_id,
                    "question": question,
                    "created_at_ms": e.created_at_ms,
                    "age_seconds": now_ms.saturating_sub(e.created_at_ms) / 1000,
                    "default_action": e.default_action,
                    "default_after_secs": e.default_after_secs,
                })
            })
            .collect()
    }

    /// Directory holding this profile's per-goal ledgers. Resolved under the
    /// profile's persistent `data_dir` so ledgers (a) survive restarts and
    /// `/tmp` cleanup, (b) are profile-isolated (a peer on profile A cannot
    /// read/write profile B's ledger), and (c) cannot be redirected via
    /// environment variables. Created on first write with restrictive
    /// permissions (0755) by `model_goal_record_peer_finding`.
    pub(super) fn goal_ledger_dir(profile_data_dir: &std::path::Path) -> std::path::PathBuf {
        profile_data_dir.join("goal-ledgers")
    }

    /// #2056 — the one place the per-goal ledger FILE path is derived, shared
    /// by the task-row binding, the boot reconciliation sweep and the tests
    /// that assert on the file the production paths actually wrote.
    pub(crate) fn goal_ledger_path(
        profile_data_dir: &std::path::Path,
        goal_id: &str,
    ) -> std::path::PathBuf {
        Self::goal_ledger_dir(profile_data_dir).join(ledger_file_name(goal_id))
    }

    /// #2055 — goal binding for ledger task-row creation on an autonomous
    /// goal-continuation turn, keyed DIRECTLY by the already-scoped goal
    /// store key the continuation carries (family-2, like `record_goal_turn`
    /// / `set_goal_workspace_binding` — never re-scoped). Interactive turns
    /// use [`Self::active_goal_id`] instead (wire key + re-scope), matching
    /// how their #1935 `interactive_goal_binding` snapshot was resolved.
    pub(crate) fn active_goal_id_under_goal_key(
        &self,
        goal_session_key: &SessionKey,
        profile_id: &str,
    ) -> Option<String> {
        let state = self.state();
        let goal = state.goals.get(goal_session_key)?;
        (goal.profile_id == profile_id && goal.status == "active").then(|| goal.goal_id.clone())
    }

    /// #2056 round 2 (H2b) — [`Self::bound_goal_id`] under an ALREADY-SCOPED
    /// goal store key (family-2, never re-scoped), the continuation-side twin
    /// of [`Self::active_goal_id_under_goal_key`] without the active-only
    /// filter. See [`Self::bound_goal_id`] for why reconciliation must not
    /// inherit that filter.
    pub(crate) fn bound_goal_id_under_goal_key(
        &self,
        goal_session_key: &SessionKey,
        profile_id: &str,
    ) -> Option<String> {
        let state = self.state();
        let goal = state.goals.get(goal_session_key)?;
        (goal.profile_id == profile_id).then(|| goal.goal_id.clone())
    }

    /// #2055 — record a task the `TaskSupervisor` just registered: stash the
    /// ledger binding (synchronously — this is all the `on_register`
    /// callback pays on the caller's thread) and offload the row creation to
    /// the blocking pool. Called from the `on_register` closures the runtime
    /// modes wire next to their settle listener.
    ///
    /// Best-effort BY CONTRACT: registration must never fail, block, or
    /// panic on ledger I/O — the synchronous part is one state read plus one
    /// map insert, every I/O error in the offloaded part is swallowed with a
    /// `tracing::debug!`, and a lost offload (process exit) is converged
    /// later by the settle side, which is self-sufficient (it creates the
    /// row with the terminal status when none exists). Locates the ledger
    /// exactly like [`Self::model_goal_record_peer_finding`]
    /// (`<profile_data_dir>/goal-ledgers/<goal_id>.db`).
    pub(crate) fn record_goal_task_registration(
        &self,
        profile_data_dir: &Path,
        profile_id: &str,
        goal_id: &str,
        task: &octos_agent::BackgroundTask,
    ) {
        // Round 3 — opportunistic retention purge on every map touch (no
        // background sweeper): expired correction windows drop here.
        self.purge_expired_goal_task_bindings();
        // Goal snapshot for the FK-parent goals row. Captured ONCE, at stash
        // time, and carried on the binding for both the creation offload and
        // any later settle — it is only ever inserted-if-absent (H3: the
        // registration path must never update a goals row; `upsert_goal`'s
        // monotonic guard admits equal millisecond timestamps, so a delayed
        // stale snapshot could regress an administrative transition). A goal
        // cleared between binding resolution and this callback simply skips
        // the write — no goal, no row. The state lock drops before anything
        // else.
        let Some(goal_row) = self.goal_ledger_row_snapshot(profile_id, goal_id) else {
            tracing::debug!(
                goal_id,
                profile_id,
                task_id = %task.id,
                "goal task-row registration skipped: goal record no longer present"
            );
            return;
        };
        let binding =
            GoalTaskLedgerBinding::for_task(goal_row, task, profile_data_dir.to_path_buf());
        // Stash BEFORE the offload so a terminal racing in can already
        // resolve the binding; the settle write sequence converges with the
        // creation in either order.
        self.stash_goal_task_binding(&task.id, binding.clone(), true);
        let task_id = task.id.clone();
        offload_goal_ledger_io(move || {
            Self::record_goal_task_row_blocking(&binding, &task_id);
        });
    }

    /// #2055 / #2056 — the FK-parent `goals` row snapshot carried on a task
    /// binding, captured under ONE state-lock acquisition. Only ever
    /// inserted-if-absent downstream (H3: neither the registration nor the
    /// reconcile path may UPDATE a goals row — `upsert_goal`'s monotonic guard
    /// admits equal millisecond timestamps, so a delayed stale snapshot could
    /// regress an administrative transition). `None` ⇒ the goal is gone ⇒ no
    /// row, which is correct behavior rather than an error.
    ///
    /// Carries the counter BASE for BOTH cost dimensions. Additive deltas are
    /// deliberately excluded because their own writer may still be in flight.
    /// This snapshot can be the FIRST writer (`create_goal_if_absent`), where
    /// the same base used by those charges makes either commit order converge.
    pub(super) fn goal_ledger_row_snapshot(
        &self,
        profile_id: &str,
        goal_id: &str,
    ) -> Option<octos_fleet::Goal> {
        let state = self.state();
        state
            .goals
            .values()
            .find(|goal| goal.goal_id == goal_id && goal.profile_id == profile_id)
            .map(goal_ledger_row)
    }

    /// Stash `binding` for `task_id`. With `replace_existing = false` an
    /// existing entry is left alone and `false` is returned (#2056: the boot
    /// reconciliation sweep must not replace a live incarnation's binding).
    pub(super) fn stash_goal_task_binding(
        &self,
        task_id: &str,
        binding: GoalTaskLedgerBinding,
        replace_existing: bool,
    ) -> bool {
        let mut bindings = lock_unpoisoned(&self.shared.goal_task_ledger_bindings);
        if !replace_existing && bindings.contains_key(task_id) {
            return false;
        }
        bindings.insert(task_id.to_owned(), binding);
        true
    }

    /// #2055 — the blocking half of [`Self::record_goal_task_registration`]:
    /// FK-parent goals row via the never-updating
    /// [`octos_fleet::GoalLedger::create_goal_if_absent`] (the bundled
    /// SQLite enforces `foreign_keys=1`, and this can be the ledger file's
    /// very first write), then the `running` task row via the idempotent
    /// [`octos_fleet::GoalLedger::create_task_if_absent`] — so
    /// re-registration across relaunch/restart preserves an existing row and
    /// its status, including one the settle side already wrote terminal.
    /// Runs on the blocking pool (or a non-executor thread), so the
    /// contended-open profile (`open_with_busy_retry`) applies — the
    /// fresh-WAL first-init race the plain `open` documents is exactly the
    /// creation-vs-settle race this path can hit.
    pub(super) fn record_goal_task_row_blocking(binding: &GoalTaskLedgerBinding, task_id: &str) {
        let ledger_dir = Self::goal_ledger_dir(&binding.profile_data_dir);
        if let Err(error) = std::fs::create_dir_all(&ledger_dir) {
            tracing::debug!(
                goal_id = %binding.goal_row.goal_id,
                task_id,
                path = %ledger_dir.display(),
                %error,
                "goal task-row registration skipped: ledger dir unavailable"
            );
            return;
        }
        let now = now_ms_u64();
        let row = running_task_row(
            task_id.to_owned(),
            binding.goal_row.goal_id.clone(),
            binding.title.clone(),
            binding.assigned_peer.clone(),
            now,
        );
        let written = octos_fleet::GoalLedger::open_with_busy_retry(binding.ledger_path())
            .and_then(|ledger| {
                ledger.create_goal_if_absent(&binding.goal_row)?;
                ledger.create_task_if_absent(&row)
            });
        if let Err(error) = written {
            tracing::debug!(
                goal_id = %binding.goal_row.goal_id,
                task_id,
                %error,
                "goal task-row registration write failed; settle will converge if the task finishes"
            );
        }
    }

    /// #2056 — the boot-time reconciliation sweep: repair goal-ledger task
    /// rows whose terminal delivery was lost. Fired by
    /// `TaskSupervisor::on_restore` at the end of every `enable_persistence`
    /// (see [`install_goal_task_row_observers`]), with the rebuilt table.
    ///
    /// **Why here.** The gap is that `settle_goal_task_row_from_change` is
    /// binding-driven and the binding map is in-memory: a crash between a task
    /// reaching a terminal state and the ledger write landing loses the
    /// transition permanently. On restart the supervisor rebuilds terminal
    /// rows from its JSONL by DIRECT INSERT — no `on_register`, no
    /// `on_change` — so nothing re-drives the settle, and the orphan sweep in
    /// `enable_persistence` reasons about supervisor state only. The restore
    /// observer is the one moment where the rebuilt table exists AND the
    /// ledger is reachable: the sweep cannot live inside `enable_persistence`
    /// itself, because octos-agent carries no octos-fleet dependency and that
    /// API is a synchronous `std::io` call that must not park on SQLite.
    ///
    /// **Direction: LEDGER-first, never supervisor-first.** The sweep
    /// enumerates the rows the ledger says a reconcile may still legitimately
    /// move (`GoalLedger::tasks_open_to_correction`, `authority < 1`) with the
    /// rank each currently holds, and settles those whose restored supervisor
    /// row is terminal AND strictly outranks the stored verdict. Consequences,
    /// each deliberate:
    ///
    /// - **The cut is by RANK, not by "has a verdict".** Round 2 (H1) — an
    ///   earlier form of this excluded every existing verdict, which stranded
    ///   the single most important repair: an observer-provisional failure
    ///   lands rank 0 and the owner's later completion is EXPLICITLY allowed
    ///   to displace it, so a completion whose delivery is lost after the
    ///   JSONL append leaves `failed`/0 in the ledger with no way back.
    ///   Rank 0 is therefore a candidate; ranks 1 and 2 are not.
    /// - **A settled row is still never re-examined**, and that exclusion is
    ///   load-bearing rather than an optimisation: the sweep's own rank can be
    ///   HIGHER than one that already landed (an orphan-swept `Failed` is
    ///   final-failure rank 2, which the strictly-greater rule would admit
    ///   over a completion's rank 1), so the SQL guard alone would not save
    ///   the row. That case is not hypothetical — a completion can settle
    ///   while its JSONL append is lost, leaving the rebuilt row non-terminal
    ///   for the orphan sweep to reap as `Failed`. Nothing legitimate is lost
    ///   by refusing to look: within one supervisor the terminal guard forbids
    ///   completed → failed outright.
    /// - **The rank comparison happens before the write, too.** A candidate
    ///   whose restored verdict does not outrank the stored one is skipped
    ///   entirely rather than issuing a no-op `UPDATE`, so a boot that owes
    ///   nothing writes nothing.
    /// - **The read-to-write window is the live path's own rule, not a hole.**
    ///   If a verdict lands between the query and the `UPDATE`, the admission
    ///   rule decides — exactly as it would have for the live delivery this
    ///   sweep is replacing, and that rule is order-independent by
    ///   construction. Reaching the window at all needs a concurrent writer
    ///   for a task whose binding this process just claimed, i.e. a second
    ///   process on the same ledger file.
    /// - **Rows absent from this supervisor are left alone.** Nested/child
    ///   supervisors keep their OWN task ledgers while sharing the goal, so
    ///   "not in my rebuilt table" means "not mine", not "dead". Failing them
    ///   would falsely kill live work; a stale `running` is the safer error.
    /// - **The reverse divergence needs no action.** A ledger row that is
    ///   terminal while the supervisor rebuilt it as running is simply excluded
    ///   (it has a verdict), and the supervisor repairs its own side through
    ///   the orphan sweep. Nothing is ever written back into the supervisor:
    ///   the ledger is a mirror, and a second re-entry path is exactly what
    ///   #2020 removed.
    ///
    /// **Cost.** The synchronous part is a scan of the in-memory rebuilt table
    /// for terminal rows; with none there is no further work at all. Otherwise
    /// one filesystem metadata probe for the ledger file (the only I/O when
    /// the goal has no ledger — no SQLite open, no write), then one
    /// `open_with_busy_retry` plus one goal-scoped candidate query, then one
    /// settle per row whose restored verdict outranks the stored one. All of
    /// it is offloaded to the blocking pool, so nothing lands on the restoring
    /// thread. The candidate set shrinks monotonically — a settled row is
    /// stamped rank 1 or 2 and can never re-enter the query — so the steady
    /// state is one probe plus one empty read. #2091's
    /// `idx_tasks_open_to_correction(goal_id, authority, created_at_ms,
    /// task_id)` narrows the scan to candidates; SQLite still sorts that small
    /// result because the authority range precedes the ordering keys.
    /// The trade is one additional four-key task index maintained on task-row
    /// inserts/updates in this small per-goal SQLite file.
    ///
    /// **Scope limit, stated plainly.** The sweep repairs the goal BOUND to
    /// this session, whatever its status (round 2 — a paused or budget-limited
    /// goal is reconciled; only registration is active-only). A session whose
    /// goal was cleared or replaced still leaves the previous goal's rows
    /// unrepaired: the record is gone, so there is nothing to scope a sweep
    /// to. Repairing those needs an enumeration over `goal-ledgers/` that is
    /// not tied to a session restore at all, which is a different mechanism.
    pub(crate) fn reconcile_goal_task_rows_after_restore(
        &self,
        profile_data_dir: &Path,
        profile_id: &str,
        goal_id: &str,
        restored: &[octos_agent::BackgroundTask],
    ) {
        // Terminal rows only, keyed by task id — the same authority rule the
        // live change-feed settle applies (`terminal_settle_authority`).
        let terminal: HashMap<String, octos_agent::BackgroundTask> = restored
            .iter()
            .filter(|task| terminal_settle_authority(task).is_some())
            .map(|task| (task.id.clone(), task.clone()))
            .collect();
        if terminal.is_empty() {
            return;
        }
        let Some(goal_row) = self.goal_ledger_row_snapshot(profile_id, goal_id) else {
            tracing::debug!(
                goal_id,
                profile_id,
                "goal task-row reconcile skipped: goal record no longer present"
            );
            return;
        };
        let this = self.clone();
        let data_dir = profile_data_dir.to_path_buf();
        let goal_id = goal_id.to_owned();
        offload_goal_ledger_io(move || {
            this.reconcile_goal_task_rows_blocking(&data_dir, &goal_id, goal_row, terminal);
        });
    }

    /// The blocking half of [`Self::reconcile_goal_task_rows_after_restore`]:
    /// read the candidate set, then re-drive the EXISTING settle path for each
    /// row this supervisor can vouch for AND outrank. Nothing here duplicates
    /// the settle logic — the sweep re-stashes the binding the crashed process
    /// lost and hands the restored task to `settle_goal_task_row_from_change`,
    /// so the authority mapping, the FK-parent seeding, the bounded retry, the
    /// generation fence, the flight accounting and the binding lifecycle are
    /// all the live path's, unmodified.
    ///
    /// Runs on the blocking pool (or a non-executor thread), so
    /// `open_with_busy_retry` — and therefore the `authority` migration — is
    /// legal here; a read through the plain `open` would run no migration and
    /// the `authority` predicate would not exist on a legacy file.
    pub(super) fn reconcile_goal_task_rows_blocking(
        &self,
        profile_data_dir: &Path,
        goal_id: &str,
        goal_row: octos_fleet::Goal,
        terminal: HashMap<String, octos_agent::BackgroundTask>,
    ) {
        let ledger_path = Self::goal_ledger_path(profile_data_dir, &goal_row.goal_id);
        if !ledger_path.exists() {
            // No ledger file ⇒ this goal never recorded a task row ⇒ nothing
            // can be owed. Opening would CREATE the file (and its schema) for
            // nothing, on every restore. (One metadata probe, no SQLite open.)
            return;
        }
        let candidates = match octos_fleet::GoalLedger::open_with_busy_retry(&ledger_path)
            .and_then(|ledger| ledger.tasks_open_to_correction(goal_id))
        {
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::debug!(
                    goal_id,
                    %error,
                    "goal task-row reconcile skipped: ledger unreadable"
                );
                return;
            }
        };
        let mut settled = 0usize;
        for (row, stored_authority) in candidates {
            let Some(task) = terminal.get(&row.task_id) else {
                // Not this supervisor's task (a nested child supervisor's row,
                // or one still legitimately running elsewhere). Not ours to
                // settle.
                continue;
            };
            // Round 2 (H1) — the candidate set now includes correctable rank-0
            // rows, so apply the SAME strictly-greater rule the SQL guard
            // applies, HERE, before doing any work: a redelivery whose rank
            // matches what already landed must not even open a write.
            let Some((authority, _)) = terminal_settle_authority(task) else {
                continue;
            };
            if authority.rank() <= stored_authority {
                continue;
            }
            let binding = GoalTaskLedgerBinding::for_task(
                goal_row.clone(),
                task,
                profile_data_dir.to_owned(),
            );
            if !self.stash_goal_task_binding(&row.task_id, binding, false) {
                // A live incarnation already owns this task's binding.
                continue;
            }
            // Re-drive the ONE settle path with the restored task snapshot.
            self.settle_goal_task_row_from_change(task);
            settled += 1;
        }
        if settled > 0 {
            tracing::info!(
                goal_id,
                settled,
                "goal task-row boot reconcile re-drove stranded terminal deliveries"
            );
        }
    }

    /// #2054 (review round 2) — the change-feed settle: fired for every task
    /// status change through the NAMED `on_change_listeners` observer (see
    /// [`install_goal_task_row_settle_listener`]), filtering to terminal
    /// statuses. The change feed — not the `on_terminal` sink — because:
    ///
    /// - `TaskSupervisor::cancel` emits ONLY `notify_change`; on the sink,
    ///   every cancelled goal-bound task leaked its binding and a `running`
    ///   row forever.
    /// - the sink's once-per-task dedupe swallows the owner's correcting
    ///   completion after an observer-provisional failure
    ///   (task_supervisor.rs:2527); the change feed delivers it, and the
    ///   ledger's authority-ranked writer admits it over the provisional
    ///   verdict.
    /// - the feed's multi-fire redelivery is absorbed by the ranked
    ///   writer's first-wins-within-a-rank idempotency.
    ///
    /// Emits NO continuation, event, notification, or wake — this writes
    /// ledger cells and nothing else (`completed → sink → ChildCompleted →
    /// wake` is a cycle whose fresh ids defeat dedupe). All I/O runs on the
    /// blocking pool via [`offload_goal_ledger_io`].
    ///
    /// Binding lifecycle: the entry is removed only AFTER a successful write
    /// (a BUSY/open failure keeps it so a redelivered change event retries),
    /// and only for FINAL terminals — completion, cancellation, and
    /// owner-reported failure. An observer-provisional failure
    /// (`failed_by_observer`) keeps its entry so the correction can still
    /// settle; the owner's authoritative re-mark or completion then closes
    /// it.
    ///
    /// Fidelity note: cancellation settles as `"failed"` — the ledger keeps
    /// the #2054 status vocabulary; the two are distinguishable only through
    /// the persisted authority rank.
    pub(crate) fn settle_goal_task_row_from_change(&self, task: &octos_agent::BackgroundTask) {
        let Some((authority, remove_on_success)) = terminal_settle_authority(task) else {
            return;
        };
        // Fetch + flight-mark under ONE lock acquisition. The attempt-0 hold
        // is taken as an OWNING guard (round 7): it rides the offload
        // closure into the blocking core, so even a closure that never runs
        // (pool/runtime shutdown) releases it on drop.
        let Some(binding) = lock_unpoisoned(&self.shared.goal_task_ledger_bindings)
            .get(&task.id)
            .cloned()
        else {
            return;
        };
        self.purge_expired_goal_task_bindings();
        let this = self.clone();
        let task_id = task.id.clone();
        offload_goal_ledger_io(move || {
            this.settle_goal_task_row_blocking(&binding, &task_id, authority, remove_on_success);
        });
    }

    /// #2054 — the blocking half of the change-feed settle. SELF-SUFFICIENT:
    /// seeds the FK-parent goals row and the task row (as `running`) if the
    /// creation offload has not landed yet, then applies the
    /// authority-ranked [`octos_fleet::GoalLedger::settle_task_status`] —
    /// creation-then-settle and settle-then-creation converge, and the
    /// persisted rank makes the outcome independent of write delivery order
    /// (see [`octos_fleet::TaskSettleAuthority`]). An `Ok(false)` from the
    /// ranked write is a normal no-op (redelivery or an outranked write).
    ///
    /// Bounded retry: `open_with_busy_retry` covers only the OPEN, a write can
    /// still exhaust the busy handler, and cancellation emits exactly ONE
    /// change event — so a failed settle is retried up to
    /// [`GOAL_TASK_SETTLE_ATTEMPTS`] times with [`goal_task_settle_backoff`].
    pub(super) fn settle_goal_task_row_blocking(
        &self,
        binding: &GoalTaskLedgerBinding,
        task_id: &str,
        authority: octos_fleet::TaskSettleAuthority,
        remove_on_success: bool,
    ) {
        let ledger_dir = Self::goal_ledger_dir(&binding.profile_data_dir);
        for attempt in 0..GOAL_TASK_SETTLE_ATTEMPTS {
            let now = now_ms_u64();
            let seed_row = running_task_row(
                task_id.to_owned(),
                binding.goal_row.goal_id.clone(),
                binding.title.clone(),
                binding.assigned_peer.clone(),
                now,
            );
            let written = std::fs::create_dir_all(&ledger_dir)
                .map_err(|error| eyre::eyre!("ledger dir unavailable: {error}"))
                .and_then(|()| octos_fleet::GoalLedger::open_with_busy_retry(binding.ledger_path()))
                .and_then(|ledger| {
                    ledger.create_goal_if_absent(&binding.goal_row)?;
                    ledger.create_task_if_absent(&seed_row)?;
                    ledger.settle_task_status(task_id, authority, now)
                });
            match written {
                Ok(moved) => {
                    let mut bindings = lock_unpoisoned(&self.shared.goal_task_ledger_bindings);
                    if remove_on_success {
                        bindings.remove(task_id);
                    } else if let Some(entry) = bindings.get_mut(task_id) {
                        entry
                            .retained_since
                            .get_or_insert_with(std::time::Instant::now);
                    }
                    drop(bindings);
                    tracing::debug!(
                        task_id,
                        goal_id = %binding.goal_row.goal_id,
                        authority = ?authority,
                        moved,
                        remove_on_success,
                        attempt,
                        "goal task-row terminal settle"
                    );
                    return;
                }
                Err(error) => {
                    tracing::debug!(
                        task_id,
                        goal_id = %binding.goal_row.goal_id,
                        authority = ?authority,
                        attempt,
                        %error,
                        "goal task-row terminal settle failed"
                    );
                    if attempt + 1 < GOAL_TASK_SETTLE_ATTEMPTS {
                        std::thread::sleep(goal_task_settle_backoff(attempt));
                    }
                }
            }
        }
    }

    /// #2055 review round 3 (liveness consult in round 4) — drop correction
    /// windows older than [`PROVISIONAL_CORRECTION_RETENTION`], but NEVER a
    /// live task's: eligibility requires BOTH an expired `retained_since`
    /// stamp AND the process-global worker liveness
    /// ([`octos_agent::task_is_live`]) reporting the worker gone — a
    /// still-running provisionally-failed worker keeps its correction
    /// window however long it runs. A binding with no stamp (task live or
    /// settle still retrying) is never eligible at all. Called
    /// opportunistically from registration and settle map touches; no
    /// background sweeper.
    pub(super) fn purge_expired_goal_task_bindings(&self) {
        lock_unpoisoned(&self.shared.goal_task_ledger_bindings).retain(|task_id, binding| {
            match binding.retained_since {
                Some(retained_since) => {
                    retained_since.elapsed() < PROVISIONAL_CORRECTION_RETENTION
                        || octos_agent::task_is_live(task_id)
                }
                None => true,
            }
        });
    }

    /// #1857 PR 5a — stash the controller workspace binding on the goal record
    /// at goal-turn start. THE LOAD-BEARING SEAM: `run_standalone_turn` resolves
    /// one atomic `session_workspaces().snapshot(wire)` and calls this with the
    /// already-SCOPED `goal_session_key`, so by the time `goal_plan` runs the
    /// root and its runtime-hint provenance are paired on the durable goal.
    /// `Fleet::create_with_workspace_provenance` then stamps both onto the fleet
    /// and its later wake. Keyed by the scoped goal key DIRECTLY (family-2, like
    /// `record_goal_turn`), never re-scoped. A `None` binding (a headless turn
    /// with no established workspace) leaves a prior binding intact. Returns
    /// whether a matching goal record was updated.
    pub(crate) fn set_goal_workspace_binding(
        &self,
        goal_session_key: &SessionKey,
        binding: Option<(String, bool)>,
    ) -> bool {
        let Some((root, has_runtime_hint)) = binding else {
            return false;
        };
        let mut state = self.state();
        let Some(goal) = state.goals.get_mut(goal_session_key) else {
            return false;
        };
        if goal.controller_workspace_root.as_deref() == Some(root.as_str())
            && goal.controller_workspace_has_runtime_hint == Some(has_runtime_hint)
        {
            // Already current — skip the persist churn.
            return true;
        }
        goal.controller_workspace_root = Some(root);
        goal.controller_workspace_has_runtime_hint = Some(has_runtime_hint);
        goal.updated_at_ms = now_ms();
        let snapshot = goal.clone();
        persist_goal_state(&state, goal_session_key, &snapshot, false);
        true
    }

    /// #1857 PR 5a fix (H3, codex round 2) — confirm a fleet record genuinely
    /// belongs to THIS goal before binding it (for re-attach or dispatch): its
    /// `controller_session_key` must equal the goal's SCOPED key and its
    /// `profile_id` the goal's profile. Guards against binding an UNRELATED fleet
    /// — e.g. a legacy deterministic `goal_NN` id reused after clear+restart, or
    /// any stale/corrupted `goal.fleet_id` — whose tasks would dispatch under,
    /// and whose completion would wake, the WRONG controller. Ok(()) on match;
    /// Err(reason) on mismatch or a missing/unreadable record.
    pub(super) async fn fleet_belongs_to_goal(
        store: &FleetKernelStore,
        fleet_id: &str,
        expected_controller: &SessionKey,
        expected_profile: &str,
    ) -> Result<(), String> {
        match store.get_fleet(fleet_id).await {
            Ok(Some(rec)) => {
                if &rec.controller_session_key == expected_controller
                    && rec.profile_id == expected_profile
                {
                    Ok(())
                } else {
                    Err(format!(
                        "fleet `{fleet_id}` does not belong to this goal (controller/profile \
                         mismatch); refusing to bind an unrelated fleet"
                    ))
                }
            }
            Ok(None) => Err(format!("fleet `{fleet_id}` not found; refusing to bind")),
            Err(e) => Err(format!(
                "failed to load fleet `{fleet_id}` for validation: {e}"
            )),
        }
    }

    /// `create_goal` tool (codex parity): the MODEL starts a new goal when the
    /// user or system/developer instructions explicitly ask for one. Rejects if
    /// this session already has an UNFINISHED goal; a `complete` goal MAY be
    /// replaced (mirrors codex's `create_goal`, which "starts a new active goal
    /// when no goal exists or replaces the current goal when it is complete").
    /// Always creates an `active`, model-attributed goal owned by `profile_id` —
    /// pause/resume/budget stay user-owned exactly as in `model_transition_goal`.
    /// #2237 — the TERMINAL goal statuses. Admission (and terminal
    /// replacement) must key on "is this goal unfinished", not on a single
    /// literal: an OPERATOR-ARCHIVED goal is just as finished as a complete
    /// one, and refusing it dead-locked the session (issue #2237: no new
    /// goal, no goal_update, no `/goal stop`).
    pub(super) fn goal_status_is_terminal(status: &str) -> bool {
        matches!(status, "complete" | "archived")
    }

    pub(crate) fn model_create_goal(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        objective: &str,
        token_budget: Option<u64>,
    ) -> Result<Value, String> {
        let trimmed = objective.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_OBJECTIVE_BYTES {
            return Err("objective is empty or exceeds the backend policy limit".to_owned());
        }
        if token_budget.is_some_and(|budget| budget > GOAL_MAX_TOKEN_BUDGET) {
            return Err("token budget exceeds the backend policy limit".to_owned());
        }
        // Reject when an unfinished goal already exists (codex: "Fails if an
        // unfinished goal exists"). Scope the state guard so `set_goal` can
        // re-lock below without deadlocking.
        // #1666 residue — inspect/replace THIS folder's goal under the
        // cwd-scoped store identity. `set_goal` below is handed the plain wire
        // `session_id` and re-resolves the same scope, so the two agree.
        let key = self.scoped_goal_key(session_id);
        {
            let mut state = self.state();
            if let Some(existing) = state.goals.get(&key) {
                if existing.profile_id != profile_id {
                    return Err(
                        "a goal outside this profile's scope already exists for this session"
                            .to_owned(),
                    );
                }
                // #2237 — ANY terminal status (complete | archived) admits a
                // new goal; only genuinely unfinished states refuse.
                if !Self::goal_status_is_terminal(&existing.status) {
                    return Err(format!(
                        "cannot create a new goal because this session has an unfinished goal \
                         (status `{}`); complete or clear the existing goal first",
                        existing.status
                    ));
                }
            }
            // Fix B (codex HIGH): replacing a COMPLETE goal must mint a FRESH
            // goal identity, not reuse the finished record. `set_goal` reuses
            // the existing record in place — carrying the old goal_id, token /
            // continuation counters, rate window, and wrap_up_emitted flag —
            // so delegating to it over a complete goal would resurrect the old
            // goal_id and its spent counters (and any queued continuations
            // keyed on it). Drop the completed record here so `set_goal`'s
            // create branch runs instead: a new goal_id and all counters
            // zeroed. Stale continuations still keyed on the old goal_id then
            // fail the goal-id identity check in
            // `pending_continuation_is_schedulable`. (`remove` is a no-op when
            // no goal exists, so the fresh-goal path is unaffected.)
            state.goals.remove(&key);
        }
        self.set_goal(GoalSetRequest {
            session_id: session_id.clone(),
            profile_id: profile_id.to_owned(),
            objective: trimmed.to_owned(),
            status: Some("active".to_owned()),
            token_budget,
            transition_actor: Some("model".to_owned()),
        })
        .map(|value| value.get("goal").cloned().unwrap_or(value))
        .map_err(|err| err.message)
    }

    /// Whole-job orchestration inputs for a session: (non-terminal sub-agents,
    /// queued master continuations). Combined with the session's in-flight turn
    /// (tracked in the AppUI `active_turns` registry) this drives the
    /// `session/orchestration` status — `active` is true when any of the three
    /// is non-zero, so the client's job indicator stays live across the
    /// sub-agent-complete → master-re-entry gap.
    ///
    /// Only continuations that pass `pending_continuation_is_schedulable`
    /// count: an unschedulable item (e.g. a boot-restored `LoopFire` whose
    /// owning loop is paused) is skipped by every scheduler drain and can
    /// never become a turn, so counting it would pin the client's
    /// "re-entering" indicator on forever with zero actual work.
    pub(crate) fn session_orchestration_counts(&self, session_id: &SessionKey) -> (u32, u32) {
        let state = self.state();
        let state = &*state;
        let running_agents = state
            .agents
            .values()
            .filter(|agent| {
                agent.session_id == *session_id && !is_agent_terminal_status(&agent.status)
            })
            .count() as u32;
        let session_str = session_id.to_string();
        let pending_continuations = state
            .continuations
            .pending_items()
            .filter(|item| {
                item.session_id.as_str() == session_str
                    && pending_continuation_is_schedulable(state, item)
            })
            .count() as u32;
        (running_agents, pending_continuations)
    }

    /// Sessions that currently have active orchestration from the
    /// orchestrator's view: a non-terminal sub-agent OR a queued master
    /// continuation that the scheduler would actually run (same
    /// schedulability gate as `session_orchestration_counts` — unschedulable
    /// zombies must not keep a session's job indicator alive). The AppUI tick
    /// unions this with its in-flight-turn set to decide which sessions to
    /// emit `session/orchestration` for.
    pub(crate) fn sessions_with_active_orchestration(
        &self,
    ) -> std::collections::HashSet<SessionKey> {
        let state = self.state();
        let state = &*state;
        let mut sessions = std::collections::HashSet::new();
        for agent in state.agents.values() {
            if !is_agent_terminal_status(&agent.status) {
                sessions.insert(agent.session_id.clone());
            }
        }
        for item in state.continuations.pending_items() {
            if !pending_continuation_is_schedulable(state, item) {
                continue;
            }
            // #1666 residue — a goal continuation is enqueued under the
            // cwd-scoped store identity, but the client's orchestration
            // indicator (and the `subscribed`/`live_forwarders` set it is
            // reconciled against) is keyed by the plain wire id. Strip the cwd
            // scope so a scoped goal still lights the "orchestrating" chip on
            // its wire session instead of being dropped as an unknown key.
            sessions.insert(wire_key_from_goal_key(&SessionKey(
                item.session_id.as_str().to_owned(),
            )));
        }
        sessions
    }
}

/// #2055 review round 3 — bounded retry budget for a settle whose ledger
/// write failed (BUSY exhaustion, transient I/O). Cancellation emits exactly
/// one change event, so without a retry a transient failure left the row
/// `running` forever; five attempts with exponential backoff cover
/// multi-second contention without unbounded queues.
pub(super) const GOAL_TASK_SETTLE_ATTEMPTS: u32 = 5;

/// Exponential backoff for the settle retry chain. With
/// [`GOAL_TASK_SETTLE_ATTEMPTS`] = 5 the reachable waits are 100ms, 200ms,
/// 400ms, and 800ms (a failure at attempt N schedules attempt N+1 after
/// `backoff(N)`; attempt 4's failure exhausts the budget, so the 2s cap
/// below is reached only if the attempt budget is ever raised).
pub(super) fn goal_task_settle_backoff(attempt: u32) -> std::time::Duration {
    let base = std::time::Duration::from_millis(100);
    let capped = base.saturating_mul(1u32 << attempt.min(4));
    capped.min(std::time::Duration::from_secs(2))
}

/// #2055/#2054 — everything the ledger I/O for one task's row needs, captured
/// at registration-stash time so BOTH the offloaded row creation and any
/// later settle can run without re-entering orchestrator state: the FK-parent
/// goals-row snapshot (only ever inserted if absent — never an update), the
/// task row seed, and the profile data dir the per-goal ledger path derives
/// from (`<profile_data_dir>/goal-ledgers/<goal_id>.db`).
#[derive(Debug, Clone)]
pub(super) struct GoalTaskLedgerBinding {
    goal_row: octos_fleet::Goal,
    title: String,
    assigned_peer: Option<String>,
    profile_data_dir: PathBuf,
    /// `None` while the task is live (or its settle is still retrying);
    /// stamped ONCE when a provisional-failed settle first SUCCEEDS and the
    /// binding is retained purely as the correction window — the purge
    /// deadline ([`PROVISIONAL_CORRECTION_RETENTION`]) applies only to that
    /// state, so a legitimately long-running task can never be purged
    /// mid-flight, and a redelivery no-op never refreshes the clock.
    retained_since: Option<std::time::Instant>,
}

impl GoalTaskLedgerBinding {
    /// #2056 — the binding a supervisor task maps to, derived identically at
    /// registration and at boot reconciliation so a reconciled row cannot
    /// carry a different title or peer identity than the live path would have
    /// written. `assigned_peer` is derivable only for the native-specialist
    /// kind (peers and supervisor-spawned specialists), whose `tool_call_id`
    /// IS the agent id; every other kind has no peer identity.
    fn for_task(
        goal_row: octos_fleet::Goal,
        task: &octos_agent::BackgroundTask,
        profile_data_dir: PathBuf,
    ) -> Self {
        let assigned_peer = (task.tool_name == "native_agent" && !task.tool_call_id.is_empty())
            .then(|| task.tool_call_id.clone());
        Self {
            goal_row,
            title: task.tool_name.clone(),
            assigned_peer,
            profile_data_dir,
            retained_since: None,
        }
    }

    fn ledger_path(&self) -> PathBuf {
        InProcessAgentOrchestrator::goal_ledger_path(&self.profile_data_dir, &self.goal_row.goal_id)
    }
}

/// #2055 review round 2 (H9) — run goal-ledger I/O off the async executor.
/// The registration/settle observers fire synchronously inside tokio-driven
/// paths (SpawnTool's async execute, the session actor), and the I/O behind
/// them is contended-open SQLite with multi-second busy budgets — so inside
/// a runtime it goes to the blocking pool (detached: the observers are
/// fire-and-forget by contract and must never stall registration), mirroring
/// `sync_transition_to_ledger`'s `spawn_blocking` treatment. Without a
/// runtime (plain threads, sync tests) the work runs inline — such a thread
/// is not an executor worker, which is the only thing H9 protects.
pub(super) fn offload_goal_ledger_io(work: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn_blocking(work);
        }
        Err(_) => work(),
    }
}

/// The plain WIRE session id underlying a (possibly cwd-scoped) goal-store
/// key: strips a `\u{0}~cwd-<scope>` suffix if present, else returns the key
/// unchanged. Used at the continuation-dispatch boundary so a goal enqueued
/// under a scoped key is still delivered to the session runtime / actor keyed
/// by the plain wire id (which is how `session_workspaces()`, `active_turns`,
/// and the ledger's live-subscriber map are all keyed). The NUL separator is
/// the same injective marker `storage_session_id` uses, so a legitimate wire
/// id can never be mistaken for a scoped key.
pub(crate) fn wire_key_from_goal_key(key: &SessionKey) -> SessionKey {
    match key.0.split_once("\u{0}~cwd-") {
        Some((wire, _)) => SessionKey(wire.to_owned()),
        None => key.clone(),
    }
}

/// #2054 / #2056 — THE terminal-authority rule for a supervisor task row.
/// Returns the [`octos_fleet::TaskSettleAuthority`] the ledger write carries
/// and whether a successful settle RELEASES the binding, or `None` when the
/// task is not terminal at all.
///
/// One function, two callers: the live change-feed settle
/// ([`InProcessAgentOrchestrator::settle_goal_task_row_from_change`]) and the
/// boot-time reconciliation sweep
/// ([`InProcessAgentOrchestrator::reconcile_goal_task_rows_after_restore`]).
/// The reconcile deliberately does NOT get a rule of its own: a row settled at
/// boot must land the same status and the same persisted rank it would have
/// landed had the delivery not been lost, so that whichever of the two
/// actually wins the race is immaterial.
///
/// An observer-provisional failure stays PROVISIONAL even when it is
/// reconciled from a restored row. Promoting it to a final failure "because
/// the owner is gone now" would let a boot sweep outrank a completion (rank 1)
/// that had already landed for the same task — the strictly-greater admission
/// rule would admit 2 over 1 — turning a lost delivery into a corrupted
/// verdict. Rank 0 can only ever displace "no verdict".
pub(super) fn terminal_settle_authority(
    task: &octos_agent::BackgroundTask,
) -> Option<(octos_fleet::TaskSettleAuthority, bool)> {
    match task.status {
        octos_agent::TaskStatus::Completed => {
            Some((octos_fleet::TaskSettleAuthority::Completion, true))
        }
        octos_agent::TaskStatus::Cancelled => {
            Some((octos_fleet::TaskSettleAuthority::FinalFailure, true))
        }
        octos_agent::TaskStatus::Failed if task.failed_by_observer => {
            Some((octos_fleet::TaskSettleAuthority::ProvisionalFailure, false))
        }
        octos_agent::TaskStatus::Failed => {
            Some((octos_fleet::TaskSettleAuthority::FinalFailure, true))
        }
        octos_agent::TaskStatus::Spawned | octos_agent::TaskStatus::Running => None,
        // #27c — a PARKED task carries no settle verdict (it awaits client
        // re-attachment); rank it with the non-verdict statuses.
        octos_agent::TaskStatus::Parked => None,
    }
}

/// #2054 (review round 2) — stable key for the goal-task-row settle observer
/// on `TaskSupervisor::on_change_listeners`. A NAMED listener (not the
/// primary `on_change`, which every runtime mode already owns for its own
/// wake wiring), re-installed idempotently wherever a supervisor is wired
/// and inherited by child/nested supervisors alongside `on_register`.
pub(crate) const GOAL_TASK_ROW_SETTLE_LISTENER_KEY: &str = "goal-task-row-settle";

/// #2054 (review round 2) — install the change-feed settle observer on a
/// supervisor. See [`InProcessAgentOrchestrator::settle_goal_task_row_from_change`]
/// for why settling rides the change feed rather than the `on_terminal`
/// sink (cancel coverage + the failed→complete owner correction).
pub(crate) fn install_goal_task_row_settle_listener(supervisor: &octos_agent::TaskSupervisor) {
    supervisor.set_on_change_listener(GOAL_TASK_ROW_SETTLE_LISTENER_KEY, |task| {
        default_agent_orchestrator().settle_goal_task_row_from_change(task);
    });
}

/// Restore consumers share a single callback slot. Compose them at
/// installation so each sees the restored table.
pub(crate) fn install_peer_restore_observers_composed(
    supervisor: &octos_agent::TaskSupervisor,
    profile_data_dir: &Path,
    resolve_register_binding: impl Fn() -> Option<(String, String)> + Send + Sync + 'static,
    on_restore: impl Fn(&[octos_agent::BackgroundTask]) + Send + Sync + 'static,
) {
    let data_dir = profile_data_dir.to_path_buf();
    supervisor.set_on_register(move |task| {
        // (goal_id, profile_id); `None` ⇒ no goal bound ⇒ no row — correct
        // behavior, not an error.
        let Some((goal_id, profile_id)) = resolve_register_binding() else {
            return;
        };
        default_agent_orchestrator().record_goal_task_registration(
            &data_dir,
            &profile_id,
            &goal_id,
            task,
        );
    });
    supervisor.set_on_restore(on_restore);
    install_goal_task_row_settle_listener(supervisor);
}

/// #2055 review round 3 — [`install_goal_task_row_observers`] with the
/// callback-time resolver: the session's ACTIVE goal is looked up on every
/// registration via [`InProcessAgentOrchestrator::active_goal_id`]. For
/// supervisors that outlive goals coming and going — the gateway actor's,
/// and the cached `session_runtime.tools` supervisor the out-of-turn WS
/// paths use — where a dispatch-time snapshot would go stale.
///
/// #2056 round 2 — reconciliation resolves through
/// [`InProcessAgentOrchestrator::bound_goal_id`] instead, which drops the
/// active-only filter.
///
/// `extra_restore_consumer` — when non-`None`, runs inside the SINGLE
/// `on_restore` callback AFTER the goal reconciliation, receiving the same
/// restored-table snapshot. `on_restore` is a single-callback slot, so
/// restore-time consumers that live beside the goal bookkeeping (e.g. peer
/// adoption, #8) must COMPOSE inside this one callback rather than race a
/// second `set_on_restore`. The registration resolver is untouched.
/// #8 — the boxed extra consumer composed into the shared `on_restore`
/// callback (see `install_goal_task_row_observers_resolving_at_callback_
/// composed`). A type alias keeps clippy's `type_complexity` happy.
pub(super) type ExtraRestoreConsumer =
    Box<dyn Fn(&[octos_agent::BackgroundTask]) + Send + Sync + 'static>;

pub(super) fn install_goal_task_row_observers_resolving_at_callback_composed(
    supervisor: &octos_agent::TaskSupervisor,
    session_id: &SessionKey,
    profile_id: &str,
    profile_data_dir: &Path,
    extra_restore_consumer: Option<ExtraRestoreConsumer>,
) {
    let register_session = session_id.clone();
    let register_profile = profile_id.to_owned();
    let register_resolver = move || {
        default_agent_orchestrator()
            .active_goal_id(&register_session, &register_profile)
            .map(|goal_id| (goal_id, register_profile.clone()))
    };
    // Installing an interim handler could consume a pending restore before
    // the other consumer is attached, so compose both into one handler.
    let reconcile_session = session_id.clone();
    let reconcile_profile = profile_id.to_owned();
    let reconcile_data_dir = profile_data_dir.to_path_buf();
    install_peer_restore_observers_composed(
        supervisor,
        profile_data_dir,
        register_resolver,
        move |restored| {
            if let Some(goal_id) =
                default_agent_orchestrator().bound_goal_id(&reconcile_session, &reconcile_profile)
            {
                default_agent_orchestrator().reconcile_goal_task_rows_after_restore(
                    &reconcile_data_dir,
                    &reconcile_profile,
                    &goal_id,
                    restored,
                );
            }
            if let Some(extra) = &extra_restore_consumer {
                extra(restored);
            }
        },
    );
}

/// #2055 review round 3 — [`install_goal_task_row_observers`] with the
/// callback-time resolver. See
/// [`install_goal_task_row_observers_resolving_at_callback_composed`] for the
/// full resolver contract; this is the goal-only variant (no restore-time
/// composition).
pub(crate) fn install_goal_task_row_observers_resolving_at_callback(
    supervisor: &octos_agent::TaskSupervisor,
    session_id: &SessionKey,
    profile_id: &str,
    profile_data_dir: &Path,
) {
    install_goal_task_row_observers_resolving_at_callback_composed(
        supervisor,
        session_id,
        profile_id,
        profile_data_dir,
        None,
    );
}

/// #2353 — takes the supervisor behind its `Arc` so the composed consumer can
/// capture a `Weak` and upgrade at fire time: a strong structural clone
/// stored back into the supervisor's own `on_restore` slot would cycle
/// (slot → closure → clone → the same slot) and pin the session's entire
/// inner supervisor state until process shutdown. When the upgrade fails the
/// session is gone, and there is nothing left to adopt or reconcile for, so
/// the callback simply no-ops. The same applies to child supervisors that
/// INHERIT the composed callback ([`octos_agent::TaskSupervisor::
/// inherit_registration_observers`], e.g. the `snapshot_excluding` path): a
/// child restoring after the parent's last owner dropped skips the adoption
/// half, while the goal-reconcile half still runs over the child's own
/// restored rows.
pub(crate) fn install_peer_restore_observers_resolving_at_callback(
    supervisor: &Arc<octos_agent::TaskSupervisor>,
    session_id: &SessionKey,
    profile_id: &str,
    profile_data_dir: &Path,
) {
    let restore_supervisor = Arc::downgrade(supervisor);
    let adoption_data_dir = profile_data_dir.to_path_buf();
    let adoption_profile = profile_id.to_owned();
    let adoption_master_session = session_id.to_string();
    install_goal_task_row_observers_resolving_at_callback_composed(
        supervisor,
        session_id,
        profile_id,
        profile_data_dir,
        // #14 (codex round 2) — the callback ORDER flips from #8's
        // reconcile-then-adopt to ADOPT-then-reconcile. The `restored` slice
        // is the PRE-adoption snapshot: feeding it to reconcile first settled
        // nothing for the parked peer rows (they are non-terminal in it), and
        // adoption's own `mark_completed` then fired the change-feed settle
        // with the task→goal binding already lost to the restart — the row
        // stayed `running` forever. Adoption first re-stashes the binding
        // from the staged dir's `goal` file (see
        // `adopt_parked_peer_tasks_with_results`), and reconcile afterwards
        // sees the POST-adoption table (`get_all_tasks()` — the same public
        // full snapshot `notify_restore` itself delivers; no new octos-agent
        // API needed), where the adopted rows are terminal with bindings
        // intact.
        Some(Box::new(move |_restored| {
            let Some(supervisor) = restore_supervisor.upgrade() else {
                // #2353 — the session's supervisor is gone; the parked rows it
                // would have adopted went with it.
                return;
            };
            crate::peers::adopt_parked_peer_tasks_with_results(
                &supervisor,
                &adoption_profile,
                &adoption_master_session,
                &adoption_data_dir,
                &supervisor.get_all_tasks(),
            );
            if let Some(goal_id) = default_agent_orchestrator().bound_goal_id(
                &SessionKey(adoption_master_session.clone()),
                &adoption_profile,
            ) {
                default_agent_orchestrator().reconcile_goal_task_rows_after_restore(
                    &adoption_data_dir,
                    &adoption_profile,
                    &goal_id,
                    &supervisor.get_all_tasks(),
                );
            }
        })),
    );
}

/// #2003 — how long an in-flight marker may stand before it is treated as
/// ABANDONED. The marker is released by [`GoalDispatchInFlightGuard::drop`], so
/// any path that stamps it and never drops the guard would otherwise wedge that
/// session forever: the in-flight check returns BEFORE draining anything, so a
/// single stale entry stalls every continuation kind at once (`goal_continue`,
/// `goal_wrap_up`, `child_completed`, `scatter_join_complete` were all observed
/// stuck together in the field).
///
/// 30 minutes is deliberately far above any real turn: goal turns of 10+
/// minutes are normal with a large peer fleet, and a LIVE turn re-stamps its
/// marker via `mark_goal_dispatch_in_flight`, so this can only evict a marker
/// nothing is maintaining. Self-healing, in the same spirit as #1920's
/// heartbeat reaper for orphaned background tasks.
pub(crate) const IN_FLIGHT_STALE_AFTER_MS: u64 = 30 * 60 * 1_000;

/// True when `session_id` has an in-flight marker that is still LIVE (present
/// and stamped within [`IN_FLIGHT_STALE_AFTER_MS`]). A stale entry reads as not
/// in flight so the session can be dispatched again; the entry itself is
/// harmless and is overwritten by the next mark or removed by the next clear.
/// #2003 — one incarnation of a session's in-flight marker.
///
/// The `generation` is what makes eviction SAFE. Without it, this sequence
/// silently reintroduces the #1529 double-dispatch the marker exists to stop:
///
///   1. turn A claims the marker and wedges (no token progress, no children,
///      so nothing refreshes it);
///   2. at the staleness horizon the marker is treated as abandoned and a NEW
///      turn B claims it — correct, that is the rescue;
///   3. turn A finally unwinds and its guard's `Drop` clears the marker —
///      except the marker is now B's, so B is left unprotected and turn C can
///      start alongside it.
///
/// Stamping the incarnation into both the entry and the guard makes step 3 a
/// no-op for A. Mirrors the identity re-check (`Arc::ptr_eq`) that Codex uses
/// before nulling its own active-turn slot.
#[derive(Debug, Clone, Copy)]
pub(super) struct InFlightMarker {
    pub(super) generation: u64,
    pub(super) marked_at_ms: u64,
}

/// Monotonic source of marker incarnations. Process-global because the marker
/// map is; wraps only after 2^64 claims.
pub(super) static IN_FLIGHT_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

pub(super) fn next_in_flight_generation() -> u64 {
    IN_FLIGHT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub(super) fn in_flight_marker_is_live(
    markers: &std::collections::HashMap<SessionKey, InFlightMarker>,
    session_id: &SessionKey,
) -> bool {
    markers.get(session_id).is_some_and(|marker| {
        now_ms_u64().saturating_sub(marker.marked_at_ms) < IN_FLIGHT_STALE_AFTER_MS
    })
}

/// #2064(a) — the clear path's half of the dispatcher serialization: claim
/// the SAME in-flight marker the continuation dispatcher holds, under the
/// same state lock that removes the goal record.
///
/// - Marker free → claim it (fresh generation, returned for the
///   generation-keyed release). While the clear holds the claim, a racing
///   dispatcher's `try_claim_goal_in_flight` / due-scan sees the session as
///   busy and cannot claim-and-launch from the state being destroyed; by the
///   time the claim frees, the goal is gone and nothing is schedulable
///   (`pending_continuation_is_schedulable` refuses absent goals).
/// - Marker held (a turn is in flight) → `None`, and the marker is NOT
///   touched: stealing it would strip the running turn's #1529 protection.
///   The caller stamps `cleared` immediately (deferring the stamp until the claim
///   frees would leave the durable row claiming `active` through a crash —
///   the exact lie #1973 fix B exists to prevent).
///
/// The claim STAYS a lock — folding it into goal status would reopen the
/// #1529 double-dispatch (established by the #2059-era review).
pub(super) fn claim_clear_dispatch_slot(
    state: &mut AutonomyRuntimeState,
    key: &SessionKey,
) -> Option<u64> {
    if in_flight_marker_is_held(state, key) {
        return None;
    }
    let generation = next_in_flight_generation();
    state.in_flight_goal_sessions.insert(
        key.clone(),
        InFlightMarker {
            generation,
            marked_at_ms: now_ms_u64(),
        },
    );
    Some(generation)
}

/// #2066 round 2 (codex R4) — RAII for the clear path's dispatch claim (the
/// #2059 flight-guard pattern). The raw generation had no unwind protection:
/// a panic between claim and release leaked the marker, and the #2003
/// staleness horizon is only a CONDITIONAL backstop — a stale marker stays
/// live while the session has any nonterminal supervised work
/// (`in_flight_marker_is_held`'s second arm), so it is not a guaranteed
/// rescue. This guard releases exactly once on every exit, unwind included,
/// generation-keyed (never wipes a marker a newer turn claimed).
///
/// Holds a CLONE of the (Arc-backed) orchestrator, so it needs no `'static`
/// borrow and works on test-local instances. Drop re-locks the state mutex —
/// the guard must therefore never be dropped while the caller still holds
/// the state lock (declare it BEFORE the lock scope; see `clear_goal_impl`).
#[must_use = "the clear's dispatch claim is released on drop"]
pub(super) struct ClearDispatchClaimGuard {
    orchestrator: InProcessAgentOrchestrator,
    key: SessionKey,
    generation: u64,
}

impl Drop for ClearDispatchClaimGuard {
    fn drop(&mut self) {
        self.orchestrator
            .clear_goal_dispatch_in_flight_generation(&self.key, self.generation);
    }
}

/// #2003 — whether a marked session still has SUPERVISED WORK running, i.e.
/// non-terminal background-task agents.
///
/// This is the second proof of life, and it covers a case the token heartbeat
/// structurally cannot: a turn BLOCKED awaiting its sub-agents emits no tokens
/// at all, so on token evidence alone it is indistinguishable from a wedged
/// turn and would lose its marker while legitimately working.
///
/// The lifecycle authority for that work is `TaskSupervisor`, and its state
/// already reaches the orchestrator through `upsert_background_task_agent` —
/// so we ASK that state rather than infer liveness, and no plumbing is needed.
///
/// Deliberately EXCLUDED: peers.
///
/// #1868 enrolled peers as supervised tasks on their MASTER's session, which
/// silently invalidated the earlier version of this rule. A peer is not proof
/// that the master's TURN is alive — it is a sovereign session doing its own
/// work, and it stays non-terminal from staging until `peer_close`, often for
/// hours. Counting it here would make a master that wedges WITH PEERS OPEN hold
/// a marker that can never go stale, disarming #2004's rescue in precisely the
/// case it exists for (the reported failure was a wedged master with five peers
/// running). The marker protects the master's own in-flight work; peer liveness
/// is answered by the fleet gate, not by this predicate.
pub(super) fn session_has_live_supervised_work(
    state: &AutonomyRuntimeState,
    session_id: &SessionKey,
) -> bool {
    state.agents.values().any(|agent| {
        agent.session_id == *session_id
            && !is_agent_terminal_status(&agent.status)
            && agent.backend_kind != PEER_HANDOFF_BACKEND_KIND
    })
}

/// The full in-flight predicate: a marker counts as held while it is either
/// FRESH or backed by live supervised work. Only a marker that is both stale
/// AND has nothing running is treated as abandoned.
pub(super) fn in_flight_marker_is_held(
    state: &AutonomyRuntimeState,
    session_id: &SessionKey,
) -> bool {
    in_flight_marker_is_live(&state.in_flight_goal_sessions, session_id)
        || (state.in_flight_goal_sessions.contains_key(session_id)
            && session_has_live_supervised_work(state, session_id))
}

/// #1140 codex P1 re-review #4 — RAII drop-guard returned by
/// `InProcessAgentOrchestrator::try_claim_goal_in_flight` (#2066 round 2:
/// the unconditional `goal_dispatch_in_flight_guard` constructor is deleted
/// — every production claim is atomic now). On
/// `Drop` it clears the in-flight marker for the captured session
/// id, so the marker is removed even when the AppUI turn is
/// aborted, panics, or returns through an early-terminal path
/// before the post-accounting block runs.
///
/// The guard is `must_use` to discourage accidental immediate drop at the
/// dispatch site.
#[must_use = "GoalDispatchInFlightGuard clears the in-flight marker on drop; hold it for the duration of the goal turn"]
pub(crate) struct GoalDispatchInFlightGuard {
    pub(super) orchestrator: &'static InProcessAgentOrchestrator,
    pub(super) session_id: SessionKey,
    /// #2003 — the marker incarnation THIS guard owns. `Drop` clears only when
    /// the stored marker still carries it, so a guard whose marker was already
    /// evicted (staleness) and re-claimed by a NEW turn cannot wipe the new
    /// owner's marker on its way out.
    pub(super) generation: u64,
    pub(super) disarmed: bool,
}

impl GoalDispatchInFlightGuard {
    /// #2066 round 5 (codex fix 1) — the marker incarnation this guard owns,
    /// for generation-matched refreshes
    /// ([`InProcessAgentOrchestrator::touch_goal_dispatch_in_flight_generation`]).
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for GoalDispatchInFlightGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            // #2003 — identity-checked: if this guard's marker was already
            // evicted by the staleness rescue and re-claimed by a newer turn,
            // clearing here would strip the NEW owner's protection and admit a
            // concurrent continuation. Only the owning incarnation may clear.
            self.orchestrator
                .clear_goal_dispatch_in_flight_generation(&self.session_id, self.generation);
        }
    }
}

/// A regular brief.md distinguishes a staged peer from another
/// directory under the peer root.
pub(super) fn staged_peer_dir_for_ledger(
    peers_root: &std::path::Path,
    slug: &str,
) -> Option<std::path::PathBuf> {
    if slug.is_empty()
        || slug.contains('/')
        || slug.contains('\\')
        || slug.contains("..")
        || slug.starts_with('.')
    {
        return None;
    }
    let dir = peers_root.join(slug);
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return None;
    }
    let brief = dir.join("brief.md");
    let brief_meta = std::fs::symlink_metadata(&brief).ok()?;
    if !brief_meta.is_file() || brief_meta.file_type().is_symlink() {
        return None;
    }
    Some(dir)
}

/// Skip unreadable or oversized peer files so one peer cannot prevent
/// the ledger snapshot.
pub(super) fn read_peer_file_for_ledger(peer_dir: &std::path::Path, leaf: &str) -> Option<String> {
    const CAP: usize = 64 * 1024;
    let path = peer_dir.join(leaf);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    if meta.len() > CAP as u64 {
        return None;
    }
    std::fs::read_to_string(&path).ok()
}

pub(super) fn model_goal_json(goal: &AutonomyGoalRecord) -> Value {
    json!({
        "status": goal.status,
        "goal_id": goal.goal_id,
        "objective": goal.objective,
        "tokens_used": goal.tokens_used,
        "token_budget": goal.token_budget,
        "tokens_remaining": goal.token_budget.saturating_sub(goal.tokens_used),
        "time_used_seconds": goal.time_used_seconds,
        "continuations_used": goal.continuations_used,
    })
}

pub(super) fn running_task_row(
    task_id: String,
    goal_id: String,
    title: String,
    assigned_peer: Option<String>,
    now_ms: u64,
) -> octos_fleet::Task {
    octos_fleet::Task {
        task_id,
        goal_id,
        title,
        detail: String::new(),
        status: "running".to_owned(),
        assigned_peer,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    }
}

/// A peer may name its master by the scoped goal key, the wire id, or the
/// key's base session.
pub(super) fn goal_owned_by(
    key: &SessionKey,
    goal: &AutonomyGoalRecord,
    goal_id: &str,
    profile_id: &str,
    originator_scoped: &SessionKey,
    originator_session: &str,
) -> bool {
    goal.goal_id == goal_id
        && goal.profile_id == profile_id
        && (key == originator_scoped
            || key.to_string() == originator_session
            || key.base_key() == originator_session)
}

pub(super) fn goal_runtime_view(goal: &AutonomyGoalRecord) -> GoalRuntime {
    let total_budget = goal_total_continuation_budget(goal);
    let mut runtime = GoalRuntime::new(
        goal.goal_id.clone(),
        goal.objective.clone(),
        GoalRuntimePolicy::fixed_interval(
            std::time::Duration::from_millis(GOAL_MIN_CONTINUATION_INTERVAL_MS as u64),
            total_budget,
        ),
    );
    runtime.continuations_used = goal.continuations_used;
    runtime.state = match goal.status.as_str() {
        "paused" => GoalRuntimeState::Paused,
        "complete" | "completed" | "cleared" => GoalRuntimeState::Completed,
        _ => GoalRuntimeState::Active,
    };
    if goal.last_continued_at_ms > 0 {
        let due_at = goal
            .last_continued_at_ms
            .saturating_add(GOAL_MIN_CONTINUATION_INTERVAL_MS);
        if let Some(system_time) = system_time_from_ms(due_at) {
            runtime.next_due = NextDueState::ScheduledAt(system_time);
        }
    }
    runtime
}

pub(super) fn system_time_from_ms(ms: i64) -> Option<SystemTime> {
    if ms <= 0 {
        return None;
    }
    UNIX_EPOCH.checked_add(std::time::Duration::from_millis(ms as u64))
}

pub(super) fn goal_policy_allows_fire(
    goal: &AutonomyGoalRecord,
    idle_state: GoalRuntimeIdleState,
    now_system: SystemTime,
    now_ms_value: i64,
) -> bool {
    if goal.status != "active" {
        return false;
    }
    if goal.tokens_used >= goal.token_budget && goal.token_budget > 0 {
        return false;
    }
    let runtime = goal_runtime_view(goal);
    match runtime.decide_when_idle(now_system, idle_state) {
        GoalPolicyDecision::ContinueNow { .. } => {}
        _ => return false,
    }
    let window_age = now_ms_value.saturating_sub(goal.rate_window_start_ms);
    if window_age < GOAL_RATE_WINDOW_MS && goal.rate_window_count >= GOAL_MAX_CONTINUATIONS_PER_HOUR
    {
        return false;
    }
    true
}

pub(super) fn goal_budget_wrap_up_prompt(
    goal_id: &str,
    tokens_used: u64,
    token_budget: u64,
) -> String {
    format!(
        "Goal `{goal_id}` has exhausted its token budget (used {tokens_used} / {token_budget} \
         tokens). Summarize the current state, call out the remaining work, and stop starting \
         new work. Then tell the user how to resume: reply `/goal <objective> --budget <N>` (with \
         N greater than {tokens_used}) to raise the budget and continue, or `/goal stop` to end \
         the goal."
    )
}

/// Absolute snapshots exclude deltas owned by the additive ledger
/// writer. Including them here would count the same charge twice.
pub(super) fn goal_ledger_row(snapshot: &AutonomyGoalRecord) -> octos_fleet::Goal {
    octos_fleet::Goal {
        goal_id: snapshot.goal_id.clone(),
        objective: snapshot.objective.clone(),
        status: snapshot.status.clone(),
        tokens_used: snapshot
            .tokens_used
            .saturating_sub(snapshot.ledger_additive_tokens),
        token_budget: snapshot.token_budget,
        time_used_seconds: snapshot
            .time_used_seconds
            .saturating_sub(snapshot.ledger_additive_time_seconds),
        continuations_used: snapshot.continuations_used,
        revision: 0,
        created_at_ms: snapshot.created_at_ms.max(0) as u64,
        updated_at_ms: snapshot.updated_at_ms.max(0) as u64,
    }
}

pub(super) fn record_goal_turn_internal(
    goal: &mut AutonomyGoalRecord,
    tokens_consumed: u64,
    elapsed_seconds: u64,
    now_ms_value: i64,
) -> Option<String> {
    goal.continuations_used = goal.continuations_used.saturating_add(1);
    goal.last_continued_at_ms = now_ms_value;
    goal.updated_at_ms = now_ms_value;
    goal.tokens_used = goal.tokens_used.saturating_add(tokens_consumed);
    goal.time_used_seconds = goal.time_used_seconds.saturating_add(elapsed_seconds);
    // Zero-token failures cannot exhaust a token budget. Bound the streak
    // to stop a permanently failing goal.
    if tokens_consumed == 0 {
        goal.consecutive_failed_turns = goal.consecutive_failed_turns.saturating_add(1);
        if goal.consecutive_failed_turns >= GOAL_MAX_CONSECUTIVE_FAILED_TURNS
            && goal.status == "active"
        {
            // Blocking invalidates outstanding verifier verdicts. Ordinary
            // accounting and budget exhaustion preserve their revision.
            goal.revision = goal.revision.wrapping_add(1);
            goal.status = "blocked".to_owned();
            return None;
        }
    } else {
        goal.consecutive_failed_turns = 0;
    }
    let window_age = now_ms_value.saturating_sub(goal.rate_window_start_ms);
    if window_age >= GOAL_RATE_WINDOW_MS {
        goal.rate_window_start_ms = now_ms_value;
        goal.rate_window_count = 1;
    } else {
        goal.rate_window_count = goal.rate_window_count.saturating_add(1);
    }
    // A turn can complete or block the goal before its final charge.
    // Preserve that decision when the charge crosses the budget.
    let budget_exhausted = goal.status == "active"
        && goal.token_budget > 0
        && goal.tokens_used >= goal.token_budget
        && !goal.wrap_up_emitted;
    if budget_exhausted {
        goal.status = "budget_limited".to_owned();
        goal.wrap_up_emitted = true;
        Some(goal_budget_wrap_up_prompt(
            &goal.goal_id,
            goal.tokens_used,
            goal.token_budget,
        ))
    } else {
        None
    }
}

pub(super) fn enqueue_goal_wrap_up(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    // A fresh wrap-up generation needs a distinct key so a tombstone from
    // a paused generation cannot suppress it on replay.
    goal: &AutonomyGoalRecord,
    wrap_up_prompt: String,
    now_system: SystemTime,
) {
    let wrap_up_request = MasterContinuationRequest::new(
        "coding-autonomy-goal",
        session_id.to_string(),
        goal.profile_id.clone(),
        MasterContinuationReason::GoalWrapUp,
        now_system,
    )
    .with_goal_id(goal.goal_id.clone())
    .with_metadata("objective", goal.objective.clone())
    .with_metadata("status", "budget_limited".to_owned())
    .with_metadata("wrap_up", "true".to_owned())
    .with_metadata("wrap_up_prompt", wrap_up_prompt)
    .with_dedupe_key(format!(
        "coding-autonomy-goal/wrap_up/{}/{}/{}",
        goal.profile_id, goal.goal_id, goal.wrap_up_generation
    ));
    enqueue_and_persist_continuation(state, wrap_up_request);
}

pub(super) fn detect_goal_complete_sentinel(content: &str) -> bool {
    // Only the trailing declaration counts because replies can discuss the
    // sentinel in prose or code.
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let last_line = lower
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or("");
    GOAL_COMPLETE_SENTINELS
        .iter()
        .any(|sentinel| last_line == *sentinel || last_line.ends_with(sentinel))
}

/// One provider attempt and its usage. The orchestrator owns retries
/// and charges each attempt against the goal budget.
pub(crate) struct SingleVerifierCall {
    pub verdict: GoalCompletionVerdict,
    pub kind: Option<crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind>,
    /// Only classified transient provider failures qualify for a retry.
    /// Authentication and quota failures end the attempt sequence.
    pub call_error_retryable: bool,
    pub usage: octos_llm::TokenUsage,
}

pub(crate) const VERIFIER_MAX_ATTEMPTS: u32 = 2;

pub(crate) const VERIFIER_CALL_ERROR_CHARS: usize = 400;

pub(crate) async fn run_goal_completion_verifier_with_usage(
    provider: Arc<dyn LlmProvider>,
    objective: &str,
    evidence: &str,
) -> SingleVerifierCall {
    let prompt = format!(
        "You are an INDEPENDENT completion verifier. Do not assume the work is \
done just because the agent said so.\n\nGOAL OBJECTIVE:\n{objective}\n\nThe \
agent's final reply (which claims the goal is complete):\n{evidence}\n\nJudge \
ONLY whether the objective is genuinely and fully satisfied by concrete \
evidence in the reply. If anything required is missing, unverified, or merely \
asserted, it is NOT done.\n\nAnswer with EXACTLY one line:\n`DONE` if the \
objective is fully met, or `NOT_DONE: <short reason>` otherwise."
    );
    let config = octos_llm::ChatConfig {
        // Reasoning tokens and the visible verdict share this limit.
        max_tokens: Some(2048),
        temperature: Some(0.0),
        tool_choice: Default::default(),
        stop_sequences: Vec::new(),
        reasoning_effort: None,
        response_format: None,
        context_management: None,
        sampling_params: None,
        // Each prompt contains one goal's evidence and will not be reused.
        cache_retention: octos_llm::CacheRetention::None,
        prompt_cache_context: None,
        media_scope_root: None,
    };
    let messages = vec![octos_core::Message::user(prompt)];
    match provider.chat(&messages, &[], &config).await {
        Ok(response) => {
            let reasoning_present = response
                .reasoning_content
                .as_deref()
                .is_some_and(|r| !r.trim().is_empty());
            let parsed = crate::autonomy::goal_loop_runtime::classify_verifier_reply(
                response.content.as_deref(),
                reasoning_present,
            );
            if matches!(
                parsed.kind,
                Some(crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::EmptyResponse)
            ) {
                tracing::warn!(
                    provider = %provider.provider_name(),
                    model = %provider.model_id(),
                    usage_in = response.usage.input_tokens,
                    usage_out = response.usage.output_tokens,
                    stop_reason = ?response.stop_reason,
                    "goal completion verifier returned EMPTY content (Ok but no text)"
                );
            }
            SingleVerifierCall {
                verdict: parsed.verdict,
                kind: parsed.kind,
                call_error_retryable: false,
                usage: response.usage,
            }
        }
        Err(error) => {
            tracing::warn!(
                provider = %provider.provider_name(),
                model = %provider.model_id(),
                error = %error,
                "goal completion verifier call failed"
            );
            // Provider errors without a typed retry policy are terminal for this
            // verification.
            let retryable = error
                .chain()
                .filter_map(|cause| cause.downcast_ref::<octos_llm::LlmError>())
                .next()
                .is_some_and(|llm| llm.is_retryable());
            // Bound the shared diagnostic by characters so both the ledger and the
            // caller receive valid UTF-8.
            let text: String = error
                .to_string()
                .chars()
                .take(VERIFIER_CALL_ERROR_CHARS)
                .collect();
            SingleVerifierCall {
                verdict: GoalCompletionVerdict::NotDone {
                    reason: format!("verifier call failed: {text}"),
                },
                kind: Some(crate::autonomy::goal_loop_runtime::GoalVerifierFailureKind::CallFailed),
                call_error_retryable: retryable,
                usage: octos_llm::TokenUsage::default(),
            }
        }
    }
}
pub(super) const VERIFIER_DIGEST_DOMAIN: &str = "octos-goal-verifier-evidence-v1";

/// Length prefixes separate fields. The revision distinguishes goal replacements
/// even when their text and evidence match.
pub(crate) fn verifier_evidence_digest(objective: &str, evidence: &str, revision: u64) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(VERIFIER_DIGEST_DOMAIN.as_bytes());
    hasher.update(format!("\0obj:{}\0", objective.len()).as_bytes());
    hasher.update(objective.as_bytes());
    hasher.update(format!("\0ev:{}\0", evidence.len()).as_bytes());
    hasher.update(evidence.as_bytes());
    hasher.update(format!("\0rev:{revision}\0").as_bytes());
    format!("{:x}", hasher.finalize())
}

pub(super) fn restore_goal_from_group(
    state: &mut AutonomyRuntimeState,
    group: &SupervisedGroupRecord,
) {
    let md = MetaReader(&group.metadata);
    let Some(session_id) = md.str("session_id") else {
        return;
    };
    let session_id = SessionKey(session_id.to_owned());
    if md.bool(AUTONOMY_GOAL_CLEARED).unwrap_or(false) {
        // Cleared goals still occupy IDs in durable ledgers. Count them before
        // the early return to prevent ID reuse.
        if let Some(goal_id) = md.str("goal_id") {
            state.next_goal_seq = state.next_goal_seq.max(sequence_suffix(goal_id));
        }
        state.goals.remove(&session_id);
        return;
    }
    let (Some(profile_id), Some(goal_id)) = (md.str("profile_id"), md.str("goal_id")) else {
        return;
    };
    let restored_tokens = md.u64("tokens_used").unwrap_or(0);
    let restored_time = md.u64("time_used_seconds").unwrap_or(0);
    // Detached writes can outlive rehydration. Preserve additive ownership
    // and monotonic totals only for the same goal incarnation.
    let (tokens_used, time_used_seconds, ledger_additive_tokens, ledger_additive_time_seconds) =
        state
            .goals
            .get(&session_id)
            .filter(|previous| previous.goal_id == goal_id)
            .map(|previous| {
                (
                    restored_tokens.max(previous.tokens_used),
                    restored_time.max(previous.time_used_seconds),
                    previous.ledger_additive_tokens,
                    previous.ledger_additive_time_seconds,
                )
            })
            .unwrap_or((restored_tokens, restored_time, 0, 0));
    let goal = AutonomyGoalRecord {
        profile_id: profile_id.to_owned(),
        goal_id: goal_id.to_owned(),
        no_progress_turns: 0,
        objective: md.string_or("objective", ""),
        status: md.string_or("status", "paused"),
        token_budget: md.u64("token_budget").unwrap_or(GOAL_DEFAULT_TOKEN_BUDGET),
        tokens_used,
        time_used_seconds,
        ledger_additive_tokens,
        ledger_additive_time_seconds,
        created_at_ms: md.ms_or("created_at_ms", group.created_at_ms),
        updated_at_ms: md.ms_or("updated_at_ms", group.updated_at_ms),
        continuations_used: md.u32_or("continuations_used", 0),
        last_continued_at_ms: md.i64("last_continued_at_ms").unwrap_or(0),
        rate_window_start_ms: md.i64("rate_window_start_ms").unwrap_or(0),
        rate_window_count: md.u32_or("rate_window_count", 0),
        wrap_up_emitted: md.bool("wrap_up_emitted").unwrap_or(false),
        consecutive_failed_turns: md.u32_or("consecutive_failed_turns", 0),
        fleet_id: md.string("fleet_id"),
        controller_workspace_root: md.string("controller_workspace_root"),
        controller_workspace_has_runtime_hint: md.bool("controller_workspace_has_runtime_hint"),
        revision: md.u64("revision").unwrap_or(0),
        wrap_up_generation: md.u32_or("wrap_up_generation", 0),
    };
    state.next_goal_seq = state.next_goal_seq.max(sequence_suffix(&goal.goal_id));
    state.goals.insert(session_id, goal);
}

/// Capture the scoped goal key under the state lock so the send guard
/// orders each workspace's updates against its own clears.
pub(super) fn next_goal_event_generation(
    state: &mut AutonomyRuntimeState,
    watermark_key: &SessionKey,
) -> u64 {
    const GOAL_EVENT_SCOPE_INDEX_CAP: usize = 4096;
    state.goal_event_generation += 1;
    let generation = state.goal_event_generation;
    state
        .goal_event_scope_index
        .insert(generation, watermark_key.clone());
    state.goal_event_scope_fifo.push_back(generation);
    while state.goal_event_scope_fifo.len() > GOAL_EVENT_SCOPE_INDEX_CAP {
        if let Some(evicted) = state.goal_event_scope_fifo.pop_front() {
            state.goal_event_scope_index.remove(&evicted);
        }
    }
    generation
}

pub(super) fn persist_goal_state(
    state: &AutonomyRuntimeState,
    session_id: &SessionKey,
    goal: &AutonomyGoalRecord,
    cleared: bool,
) {
    persist_goal_state_with_store(state.supervisor_store.as_ref(), session_id, goal, cleared);
}

pub(super) fn group_status_for_goal(status: &str) -> GroupStatus {
    match status {
        "active" => GroupStatus::Running,
        "complete" | "completed" | "cleared" => GroupStatus::Completed,
        // A blocked, paused or budget-limited goal can resume. Preserve its
        // status on the roster.
        "blocked" => GroupStatus::Blocked,
        "budget_limited" => GroupStatus::BudgetLimited,
        "paused" => GroupStatus::Paused,
        // Archiving is an operator-driven terminal transition.
        "archived" => GroupStatus::Completed,
        _ => GroupStatus::Cancelled,
    }
}

pub(super) fn build_goal_state_event(
    session_id: &SessionKey,
    goal: &AutonomyGoalRecord,
    cleared: bool,
) -> (String, SupervisorEvent) {
    let now = now_ms_u64();
    let mut group = SupervisedGroupRecord::new(autonomy_goal_group_id(session_id), now);
    group.parent_session_id = Some(session_id.to_string());
    group.objective = (!goal.objective.is_empty()).then(|| goal.objective.clone());
    group.status = if cleared {
        GroupStatus::Completed
    } else {
        group_status_for_goal(&goal.status)
    };
    group.updated_at_ms = now;
    meta!(
        group.metadata,
        AUTONOMY_RECORD_KIND => AUTONOMY_RECORD_GOAL,
        AUTONOMY_GOAL_CLEARED => cleared,
        "session_id" => session_id.to_string(),
        "profile_id" => goal.profile_id,
        "goal_id" => goal.goal_id,
        "objective" => goal.objective,
        "status" => goal.status,
        "token_budget" => goal.token_budget,
        "tokens_used" => goal.tokens_used,
        "time_used_seconds" => goal.time_used_seconds,
        "created_at_ms" => goal.created_at_ms,
        "updated_at_ms" => goal.updated_at_ms,
        "continuations_used" => goal.continuations_used as u64,
        "last_continued_at_ms" => goal.last_continued_at_ms,
        "rate_window_start_ms" => goal.rate_window_start_ms,
        "rate_window_count" => goal.rate_window_count as u64,
        "wrap_up_emitted" => goal.wrap_up_emitted,
        "consecutive_failed_turns" => goal.consecutive_failed_turns,
        "revision" => goal.revision,
        "wrap_up_generation" => goal.wrap_up_generation as u64,
    );
    // Optional bindings travel in the metadata bag so records without
    // fleet ownership restore with empty bindings.
    meta!(
        group.metadata,
        "fleet_id" => goal.fleet_id,
        "controller_workspace_root" => goal.controller_workspace_root,
        "controller_workspace_has_runtime_hint" => goal.controller_workspace_has_runtime_hint,
    );
    let event_id = format!(
        "autonomy_goal_state:{}:{}",
        group.group_id,
        unique_event_suffix()
    );
    (event_id, SupervisorEvent::GroupRegistered { group })
}

pub(super) fn persist_goal_cleared_durable(
    store: Option<&SupervisorStore>,
    session_id: &SessionKey,
    profile_id: &str,
) {
    let Some(store) = store else {
        return;
    };
    let now = now_ms();
    let goal = AutonomyGoalRecord {
        profile_id: profile_id.to_owned(),
        goal_id: format!("cleared_{}", now.max(0)),
        objective: String::new(),
        status: "cleared".to_owned(),
        token_budget: GOAL_DEFAULT_TOKEN_BUDGET,
        tokens_used: 0,
        time_used_seconds: 0,
        ledger_additive_tokens: 0,
        ledger_additive_time_seconds: 0,
        created_at_ms: now,
        updated_at_ms: now,
        continuations_used: 0,
        last_continued_at_ms: 0,
        rate_window_start_ms: now,
        rate_window_count: 0,
        wrap_up_emitted: false,
        consecutive_failed_turns: 0,
        no_progress_turns: 0,
        fleet_id: None,
        controller_workspace_root: None,
        controller_workspace_has_runtime_hint: None,
        revision: 0,
        wrap_up_generation: 0,
    };
    let (event_id, event) = build_goal_state_event(session_id, &goal, true);
    let _ = store.append_event(event_id, event);
}

pub(super) fn persist_goal_state_with_store(
    store: Option<&SupervisorStore>,
    session_id: &SessionKey,
    goal: &AutonomyGoalRecord,
    cleared: bool,
) {
    let Some(store) = store else {
        return;
    };
    let (event_id, event) = build_goal_state_event(session_id, goal, cleared);
    store.spawn_best_effort(move |store| {
        let _ = store.append_event(event_id, event);
    });
}

pub(super) fn autonomy_goal_json(goal: &AutonomyGoalRecord) -> Value {
    json!({
        "profile_id": goal.profile_id,
        "goal_id": goal.goal_id,
        "objective": goal.objective,
        "status": goal.status,
        "token_budget": goal.token_budget,
        "tokens_used": goal.tokens_used,
        "time_used_seconds": goal.time_used_seconds,
        "created_at_ms": goal.created_at_ms,
        "updated_at_ms": goal.updated_at_ms,
    })
}
