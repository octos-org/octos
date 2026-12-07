//! Continuation scheduler integration, due-loop firing, scatter/join, and self-paced loop parsing.

use super::*;

impl InProcessAgentOrchestrator {
    /// Solo-boot loop safety. Loops restored from a PRIOR process's
    /// supervisor store resume firing REAL model turns with nobody having
    /// asked this process for them — a forgotten test loop can burn a turn
    /// every interval for hours, invisible unless the operator reads the
    /// server log. On a `--solo` (single local operator) boot the surprising
    /// default is wrong: park every restored active loop as `paused` and let
    /// the operator resume explicitly (`/loop resume <id>`). The transition
    /// is persisted so the pause survives further restarts. Returns the
    /// paused `(loop_id, session_id)` pairs so the caller can log them.
    ///
    /// Parking also retires any boot-restored queued `LoopFire` belonging to
    /// a loop parked here. Left queued, such a fire is a permanent zombie:
    /// unschedulable at every drain (`pending_continuation_is_schedulable`
    /// rejects non-active loops), deliberately spared by the drain path's
    /// `stale_drop_should_tombstone` pause carve-out, and resurrected from
    /// the ledger on every future boot. Unlike the drain path we DO write
    /// the terminal ledger record here: the ledger's only consumer is boot
    /// restore, and after a solo park the fire must not come back — while a
    /// later `/loop resume` re-fires from the loop record's own persisted
    /// schedule (`next_run_at_ms`), which never consults this ledger entry.
    /// (The `Completed > Queued` upsert rank means a post-resume queued fire
    /// won't re-persist under the same dedupe key, but that is already true
    /// today after any loop's first drained fire completes — see
    /// `mark_continuation_completed` — so parking loses no durability the
    /// steady state ever had.)
    pub fn pause_restored_loops_for_solo_boot(&self) -> Vec<(String, SessionKey)> {
        let mut state = self.state();
        let state = &mut *state;
        let supervisor_store = state.supervisor_store.as_ref();
        let now = now_ms();
        let mut paused = Vec::new();
        for loop_record in state.loops.values_mut() {
            if loop_record.status != "active" {
                continue;
            }
            loop_record.status = "paused".to_owned();
            loop_record.updated_at_ms = now;
            persist_loop_state_with_store(supervisor_store, loop_record);
            paused.push((loop_record.loop_id.clone(), loop_record.session_id.clone()));
        }
        let parked: std::collections::HashSet<&str> =
            paused.iter().map(|(loop_id, _)| loop_id.as_str()).collect();
        let orphaned_fires: Vec<_> = state
            .continuations
            .pending_items()
            .filter(|item| {
                item.reason == MasterContinuationReason::LoopFire
                    && item
                        .loop_id
                        .as_ref()
                        .is_some_and(|loop_id| parked.contains(loop_id.as_str()))
            })
            .map(|item| {
                (
                    item.group_id.clone(),
                    item.dedupe_key.clone(),
                    item.loop_id.clone(),
                )
            })
            .collect();
        for (group_id, dedupe_key, loop_id) in orphaned_fires {
            cancel_pending_continuation(state, &dedupe_key);
            if let Some(store) = state.supervisor_store.as_ref() {
                let _ = store.record_continuation_completed(
                    group_id.as_str(),
                    dedupe_key.as_str(),
                    now_ms_u64(),
                    Some("discarded:solo_boot_parked_loop".into()),
                    // #26: discard-path tombstone — legacy shape (no revision
                    // match), byte-identical to pre-#26 apply behavior.
                    0,
                );
            }
            tracing::info!(
                loop_id = ?loop_id.as_ref().map(|id| id.as_str()),
                dedupe_key = %dedupe_key.as_str(),
                "solo boot: retired queued loop fire alongside its parked loop"
            );
        }
        paused
    }

    /// Atomic drain-and-claim for the cross-subsystem occupancy race (#1529).
    /// Runs the enqueue + pop AND the in-flight claim under a SINGLE state
    /// lock, returning the drained continuations plus a clearing guard when
    /// anything was drained. This is the only way to claim without a race
    /// window: setting the marker BEFORE the drain self-suppresses the
    /// session's own due-goal enqueue (which skips in-flight sessions);
    /// setting it AFTER the drain releases the lock in between, letting a
    /// concurrent AppUI tick re-enqueue and spawn a duplicate turn for the
    /// same due goal (both caught by codex re-review). Because the marker is
    /// set in the same lock scope as the pop, once this returns a continuation
    /// no other subsystem can re-enqueue for the session until the guard drops
    /// at the end of the turn. A session already in-flight drains nothing (its
    /// enqueue is suppressed) → the caller defers.
    pub(crate) fn drain_and_claim_ready_continuation_for_session(
        &'static self,
        session_id: &SessionKey,
        profile_id: &str,
        runtime_state: MasterContinuationRuntimeState,
        max_items: usize,
    ) -> (
        Vec<QueuedMasterContinuation>,
        Option<GoalDispatchInFlightGuard>,
    ) {
        let mut state = self.state();
        // Defer ENTIRELY if a turn is already in flight for this session —
        // before draining anything. The enqueue suppression only covers
        // goal/loop DUE-scans; a pre-queued loop / ChildCompleted / External
        // continuation would otherwise still be popped here, run concurrently
        // with the other subsystem's turn, AND its returned guard's drop would
        // clear that turn's marker (codex re-review). Checking first, under
        // the same lock, makes the whole claim generation-safe.
        if in_flight_marker_is_held(&state, session_id) {
            return (Vec::new(), None);
        }
        // #27 (round-4, #18 SF3) — retry site 3 (claim path): same pre-drain
        // re-attempt as `drain_ready_continuations_for_session`.
        retry_pending_unpersisted_scatters(&mut state);
        let kept = Self::drain_ready_continuations_locked(
            &mut state,
            session_id,
            profile_id,
            runtime_state,
            max_items,
        );
        let guard = if kept.is_empty() {
            None
        } else {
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
        };
        (kept, guard)
    }

    /// Enqueue due continuations for `(session, profile)` and drain up to
    /// `max_items` schedulable ones — the shared body of
    /// [`Self::drain_ready_continuations_for_session`] and
    /// [`Self::drain_and_claim_ready_continuation_for_session`], run under a
    /// caller-held state lock so the latter can claim the in-flight marker
    /// atomically with the pop.
    pub(super) fn drain_ready_continuations_locked(
        state: &mut AutonomyRuntimeState,
        session_id: &SessionKey,
        profile_id: &str,
        runtime_state: MasterContinuationRuntimeState,
        max_items: usize,
    ) -> Vec<QueuedMasterContinuation> {
        let now = now_ms();
        enqueue_due_loop_continuations(state, session_id, profile_id, runtime_state, now);
        // #1129 codex P1 follow-up: active goals whose
        // `last_continued_at_ms + GOAL_MIN_CONTINUATION_INTERVAL_MS`
        // is past must also be re-queued here. Previously the only
        // goal enqueue happened immediately after `record_goal_turn`
        // (which had just stamped `last_continued_at_ms = now`,
        // tripping the min-delay gate), so an active goal only ran
        // its initial continuation and never recurred.
        enqueue_due_goal_continuations(state, session_id, profile_id, runtime_state, now);
        // #1150 codex P2 follow-up to #1145: `pending_continuation_is_schedulable`
        // gates which sessions `due_loop_targets` surfaces, but the
        // scheduler's drain pops by `(session_key, profile)` without
        // re-applying the predicate. So a session correctly woken by
        // a fresh active continuation could drain an older stale
        // wrap-up first if both share the same `(session, profile)`
        // (lower sequence pops first under FIFO tie-break). Re-apply
        // the predicate here at the drain site and DROP unschedulable
        // items — do NOT re-enqueue. This matches `due_loop_targets`'s
        // silent-skip semantics for stale wrap-ups whose owning
        // entity has been paused/cleared/replaced.
        //
        // #1160 codex P3 follow-up to #1150/#1159: dropped stale items
        // already consumed a slot of the scheduler's `max_items`
        // budget, so a caller with `max_items=1` (production AppUI
        // tick loop) that finds a stale item at heap head returns an
        // empty vec — the fresh continuation queued behind it waits a
        // full tick (~30s) before draining. Refill from the scheduler
        // until `kept.len() == max_items` or the queue is empty for
        // this `(session, profile)`. The scheduler removes each popped
        // item from `pending_by_key` and pushes back any non-matching
        // heap entries, so repeated calls cannot revisit a previously
        // drained item.
        // Cap the initial allocation: callers (notably tests and
        // sweep paths) sometimes pass `usize::MAX` to mean
        // "everything", which would overflow `Vec::with_capacity`.
        let mut kept: Vec<QueuedMasterContinuation> = Vec::with_capacity(max_items.min(32));
        while kept.len() < max_items {
            let remaining = max_items - kept.len();
            let drained = state.continuations.drain_ready_for_session_if(
                runtime_state,
                remaining,
                &session_id.to_string(),
                profile_id,
                |item| {
                    (runtime_state.handles_workflow_activities
                        || !item.metadata.contains_key(WORKFLOW_ACTIVITY_META))
                        && !state
                            .pending_unpersisted_scatters
                            .contains_key(item.dedupe_key.as_str())
                },
            );
            if drained.is_empty() {
                break;
            }
            for item in drained {
                if pending_continuation_is_schedulable(&*state, &item) {
                    kept.push(item);
                } else {
                    // #1159 codex P2 follow-up: only TOMBSTONE drops whose
                    // owning entity is genuinely gone (goal cleared and
                    // replaced, loop deleted), where the same dedupe_key
                    // cannot recur. For the *paused* subset (loop status
                    // != active, goal status != active but goal_id still
                    // matches), leave the supervisor ledger untouched —
                    // resuming the entity is expected to re-queue the
                    // same dedupe_key, and a Completed tombstone would
                    // make `upsert_continuation` silently drop the new
                    // Queued event because Completed outranks Queued.
                    if stale_drop_should_tombstone(&*state, &item)
                        && let Some(store) = state.supervisor_store.as_ref()
                    {
                        let _ = store.record_continuation_completed(
                            item.group_id.as_str(),
                            item.dedupe_key.as_str(),
                            now_ms_u64(),
                            Some("discarded:stale_at_drain (#1150)".into()),
                            0,
                        );
                    }
                    tracing::debug!(
                        session_key = %session_id.0,
                        profile_id = %profile_id,
                        reason = ?item.reason,
                        continuation_id = ?item.id,
                        goal_id = ?item.goal_id,
                        loop_id = ?item.loop_id,
                        "dropping stale continuation at drain site (#1150)"
                    );
                }
            }
        }
        coalesce_terminal_continuations(state, session_id, profile_id, &mut kept);
        for item in &kept {
            retire_scatter_retry(state, item);
        }
        kept
    }

    pub(crate) fn due_loop_targets(
        &self,
        profile_filter: Option<&str>,
        max_items: usize,
    ) -> Vec<(SessionKey, String)> {
        self.due_loop_targets_with_filter(profile_filter, max_items, None)
    }

    /// Like [`Self::due_loop_targets`] but only counts a target toward
    /// `max_items` when `runnable(session, profile_id)` is true. The connection-independent
    /// global drain passes a "workspace is known in-memory" predicate so it can
    /// use a small `max_items` (bounded result + bounded allocation) yet never
    /// let deferred (workspace-unknown) sessions at the head of the queue starve
    /// runnable continuations behind them: the filter is applied BEFORE the
    /// limit, so non-runnable candidates are skipped without consuming a slot.
    /// (codex review of e1f611f4: filter-before-limit, replacing an unbounded
    /// `usize::MAX` scan that materialized the whole due set every tick.)
    pub(crate) fn due_loop_targets_with_filter(
        &self,
        profile_filter: Option<&str>,
        max_items: usize,
        runnable: Option<&LoopRunnableFilter<'_>>,
    ) -> Vec<(SessionKey, String)> {
        if max_items == 0 {
            return Vec::new();
        }

        let state = self.state();
        let now = now_ms();
        let now_system = SystemTime::now();
        let mut targets = Vec::new();
        for loop_record in state.loops.values() {
            // #1128 codex P1 follow-up: `due_loop_targets` previously
            // skipped every loop whose mode was not `fixed_interval`,
            // which meant self-paced and maintenance loops with a
            // recorded `next_run_at_ms` (set by
            // `apply_self_paced_response` after a model
            // `<<loop-next-in: ...>>` reply) never fired again
            // automatically. The schedule cue for every active mode is
            // the same — `next_run_at_ms <= now` — so we drop the mode
            // filter here and let the per-mode fire-decision logic
            // handle slash re-auth / budget / wait policies downstream.
            if loop_record.status != "active"
                || loop_record.expires_at_ms <= now
                || profile_filter.is_some_and(|profile_id| loop_record.profile_id != profile_id)
                || loop_record
                    .next_run_at_ms
                    .is_none_or(|next_run_at| next_run_at > now)
            {
                continue;
            }
            let target = (
                loop_record.session_id.clone(),
                loop_record.profile_id.clone(),
            );
            if runnable.is_some_and(|is_runnable| !is_runnable(&target.0, &target.1)) {
                continue;
            }
            if !targets.contains(&target) {
                targets.push(target);
                if targets.len() >= max_items {
                    break;
                }
            }
        }
        // #1129 codex P1 follow-up: include sessions whose active goal
        // is past the min-delay so the AppUI / session-actor scheduler
        // visits them too. The drain path
        // (`drain_ready_continuations_for_session`) is where the
        // actual goal-continuation enqueue happens; this scan only
        // tells the scheduler WHICH sessions need a visit. Without
        // this, sessions with a goal but no loop never tick again
        // after `set_goal`'s initial enqueue.
        if targets.len() < max_items {
            let idle_state = GoalRuntimeIdleState::idle();
            for (session_id, goal) in &state.goals {
                if profile_filter.is_some_and(|profile_id| goal.profile_id != profile_id) {
                    continue;
                }
                // #1140 codex P2 re-review #3: skip sessions whose
                // AppUI tick path has already dispatched a goal
                // continuation that hasn't reached post-accounting
                // yet. The `last_continued_at_ms` stamp alone is not
                // enough — for goal turns that run longer than
                // `GOAL_MIN_CONTINUATION_INTERVAL_MS` (30s), the
                // stamp expires before `record_goal_turn` re-stamps
                // it, opening a race where the scheduler tick can
                // re-dispatch in the await gap. The in-flight set is
                // cleared by `clear_goal_dispatch_in_flight` from the
                // post-accountant, so a session leaves the set
                // exactly when it's safe to re-dispatch.
                if in_flight_marker_is_held(&state, session_id) {
                    continue;
                }
                if !goal_policy_allows_fire(goal, idle_state, now_system, now) {
                    continue;
                }
                if runnable.is_some_and(|is_runnable| !is_runnable(session_id, &goal.profile_id)) {
                    continue;
                }
                let target = (session_id.clone(), goal.profile_id.clone());
                if !targets.contains(&target) {
                    targets.push(target);
                    if targets.len() >= max_items {
                        break;
                    }
                }
            }
        }
        // #1141 — sweep the master continuation queue itself so any
        // session with a pending continuation (e.g. the wrap-up turn
        // enqueued by `record_goal_turn` when token_budget is
        // exhausted) gets a scheduler visit even if its owning goal
        // is no longer `active` (e.g. `budget_limited`) and it has no
        // active loop. Without this sweep the wrap-up remains queued
        // indefinitely for goal-only AppUI sessions because the
        // loop+goal scans above gate on active status.
        // #1145 codex P1 follow-up: filter the pending-queue sweep so
        // a paused/cleared goal or paused/deleted loop with a queued
        // continuation doesn't get woken by the scheduler. The
        // existing control paths (pause/clear/delete) don't cancel
        // queued items, so we filter here at scheduling time.
        if targets.len() < max_items {
            let mut seen_targets: std::collections::HashSet<(SessionKey, String)> =
                targets.iter().cloned().collect();
            for item in state.continuations.pending_items() {
                if profile_filter.is_some_and(|profile_id| item.profile_id.as_str() != profile_id) {
                    continue;
                }
                if !pending_continuation_is_schedulable(&state, item) {
                    continue;
                }
                let session_key = SessionKey(item.session_id.as_str().to_owned());
                if runnable
                    .is_some_and(|is_runnable| !is_runnable(&session_key, item.profile_id.as_str()))
                {
                    continue;
                }
                let target = (session_key, item.profile_id.as_str().to_owned());
                if seen_targets.insert(target.clone()) {
                    targets.push(target);
                    if targets.len() >= max_items {
                        break;
                    }
                }
            }
        }
        targets
    }

    pub(crate) fn mark_continuation_started(&self, continuation: &QueuedMasterContinuation) {
        let mut state = self.state();
        retire_scatter_retry(&mut state, continuation);
        if let Some(store) = state.supervisor_store.as_ref() {
            // #26 (round-4, #18 B4) — the start carries the revision of the
            // payload this delivery actually resolved
            // (`QueuedMasterContinuation::persisted_attempt`); the store's
            // apply-side revision check keeps a late OLD-attempt start from
            // touching a NEWER queued revision.
            let _ = store.record_continuation_started(
                continuation.group_id.as_str(),
                continuation.dedupe_key.as_str(),
                now_ms_u64(),
                continuation.persisted_attempt,
            );
        }
    }

    pub(crate) fn mark_continuation_completed(
        &self,
        continuation: &QueuedMasterContinuation,
        result: Option<String>,
    ) {
        let mut state = self.state();
        retire_scatter_retry(&mut state, continuation);
        if let Some(store) = state.supervisor_store.as_ref() {
            // #26 (round-4, #18 B4) — same revision-match rule as the start:
            // an old turn's Completed for attempt 1 must not tombstone a
            // correction's attempt-2 Queued record that has not run yet.
            let _ = store.record_continuation_completed(
                continuation.group_id.as_str(),
                continuation.dedupe_key.as_str(),
                now_ms_u64(),
                result,
                continuation.persisted_attempt,
            );
        }
    }

    /// #979 / M15-C2 — after a goal-driven turn finishes, re-queue
    /// another continuation only if the runtime is idle AND the
    /// per-goal policy still allows another fire. This is the
    /// recurring path that keeps an active goal alive without
    /// burst-firing or busy-looping.
    pub(crate) fn maybe_enqueue_goal_after_turn(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        idle_state: GoalRuntimeIdleState,
    ) -> bool {
        let mut state = self.state();
        let Some(goal) = state.goals.get(session_id).cloned() else {
            return false;
        };
        if goal.profile_id != profile_id {
            return false;
        }
        enqueue_goal_continuation_with_idle(&mut state, session_id, profile_id, &goal, idle_state)
            .map(|outcome| matches!(outcome, MasterContinuationEnqueueOutcome::Queued(_)))
            .unwrap_or(false)
    }

    /// PR #1324 follow-up — enqueue a synthetic recovery continuation for a
    /// failed `spawn_only` task.
    ///
    /// The per-turn registry's `TaskSupervisor` outlives the turn (background
    /// tokio::spawn tasks may fail AFTER the turn terminates), and on the WS
    /// path the connection itself may have closed before the failure
    /// surfaces. The survivor in every runtime mode is the in-process master
    /// continuation queue, so we enqueue an
    /// `External("spawn_only_failure")` request carrying the recovery fields
    /// in metadata. `master_continuation_prompt` recognises the kind and
    /// renders the `[system-internal] Your previous ...` body via the shared
    /// [`crate::session_actor::build_recovery_prompt_body`] formatter.
    ///
    /// #2020: BOTH runtime modes now call this. It is reached two ways —
    /// directly from `on_failure` (which is what re-delivers a
    /// *fail-before-ack* failure once the deferred synth-ack stash drains,
    /// the case the unified `on_terminal` sink prompt-suppresses because the
    /// ack had not been recorded when its event was built), and from
    /// [`route_terminal_event_to_continuation_queue`] for an already-acked
    /// failure. Both carry the SAME dedupe key, so the pair collapses to one
    /// continuation; the scheduler's recently-claimed guard closes the drain
    /// race between them.
    ///
    /// The dedupe key is keyed on `task_id` so repeated `mark_failed`
    /// calls (live + cascade-fail, idempotent re-marks) collapse onto a
    /// single queued continuation.
    pub(crate) fn enqueue_spawn_only_failure_continuation(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        signal: &SpawnOnlyFailureSignal,
    ) -> MasterContinuationEnqueueOutcome {
        let mut request = external_request(
            SPAWN_ONLY_FAILURE_GROUP,
            session_id.to_string(),
            profile_id.to_owned(),
            SPAWN_ONLY_FAILURE_EXTERNAL_KIND,
        )
        .with_metadata(SPAWN_ONLY_FAILURE_META_TASK_ID, signal.task_id.clone())
        .with_metadata(SPAWN_ONLY_FAILURE_META_TOOL_NAME, signal.tool_name.clone())
        .with_metadata(
            SPAWN_ONLY_FAILURE_META_ERROR_MESSAGE,
            signal.error_message.clone(),
        )
        .with_dedupe_key(format!(
            "external/{kind}/{session}/{task}",
            kind = SPAWN_ONLY_FAILURE_EXTERNAL_KIND,
            session = session_id,
            task = signal.task_id,
        ));
        if !signal.tool_input.is_null() {
            request = request.with_metadata(
                SPAWN_ONLY_FAILURE_META_TOOL_INPUT,
                serde_json::to_string(&signal.tool_input).unwrap_or_else(|_| "{}".to_owned()),
            );
        }
        if !signal.suggested_alternatives.is_empty() {
            // Comma-separated list; the renderer in `master_continuation_prompt`
            // parses it back into a bullet block. We deliberately use a
            // separator (`,`) that the existing `parse_alternatives`
            // splitter does NOT recognise so an alternative containing
            // `, ` isn't mis-split — alternatives are joined as supplied
            // and rendered verbatim in the prompt.
            request = request.with_metadata(
                SPAWN_ONLY_FAILURE_META_ALTERNATIVES,
                signal.suggested_alternatives.join("\u{001f}"),
            );
        }
        if let Some(cmid) = signal
            .originating_client_message_id
            .as_ref()
            .filter(|cmid| !cmid.is_empty())
        {
            request = request.with_metadata(SPAWN_ONLY_FAILURE_META_ORIGINATING_CMID, cmid.clone());
        }
        let mut state = self.state();
        enqueue_and_persist_continuation(&mut state, request)
    }

    pub(crate) fn enqueue_cron_fire_continuation(
        &self,
        target_session: &SessionKey,
        profile_id: &str,
        job: &octos_bus::CronJob,
        run_id: &str,
        late: bool,
    ) -> std::io::Result<()> {
        let scheduled = job.state.delivery_fire_at_ms;
        let job_id = &job.id;
        let request = cron_fire_request(
            target_session,
            profile_id,
            job_id,
            scheduled.unwrap_or_default(),
            &job.payload.message,
            late,
        )
        .with_metadata("cron_run_id", run_id.to_owned());
        let request = if job.state.delivery_from_mailbox {
            request.with_metadata("cron_mailbox", "true".to_owned())
        } else {
            request
        };
        let request = match scheduled {
            Some(ms) => request
                .with_metadata(CRON_FIRE_META_SCHEDULED_MS, ms.to_string())
                .with_metadata(
                    CRON_FIRE_META_TIMEZONE,
                    job.timezone.as_deref().unwrap_or("UTC"),
                ),
            None => request.with_dedupe_key(format!(
                "external/{CRON_FIRE_EXTERNAL_KIND}/{target_session}/{job_id}/manual/{run_id}"
            )),
        };
        self.persist_cron_continuation(request)
    }

    fn persist_cron_continuation(&self, request: MasterContinuationRequest) -> std::io::Result<()> {
        let mut state = self.state();
        if state.supervisor_store.is_none() {
            return Err(std::io::Error::other("cron continuation store unavailable"));
        }
        if let MasterContinuationEnqueueOutcome::Queued(continuation) =
            state.continuations.enqueue(request)
            && let Err(error) = persist_continuation_queued_checked(&mut state, &continuation)
        {
            cancel_pending_continuation(&mut state, &continuation.dedupe_key);
            return Err(error);
        }
        Ok(())
    }

    /// #436 — enqueue a `peer_send_input` injection as a master continuation
    /// on the TARGET peer session's queue. The serve `peer_send_input` tool
    /// calls this after resolving a slug to the peer's wire `SessionKey`; the
    /// continuation is drained on the peer's next `appui_continuation_tick`
    /// (or the connection-independent global drain) and rendered verbatim as
    /// the peer's next user turn by `master_continuation_prompt`.
    ///
    /// Dedupe keys on the UNIQUE per-call `occurrence_id` (#436 P1 #4), so two
    /// DISTINCT injections (separate tool calls, even identical text) each get
    /// a fresh turn, while a genuine retry of the SAME call collapses. Returns
    /// a real delivery status (#436 P1 #3): a durable-store write failure rolls
    /// the enqueue back and reports [`PeerSendInputEnqueueOutcome::PersistFailed`]
    /// so the tool surfaces an error rather than acking a false success.
    ///
    /// `inputs` is the declaration of the files the message's task needs, as
    /// JSON (`octos_core::task_inputs`), or `None`. It is queued and persisted
    /// with the message, so the turn that delivers the message — on this wire
    /// or the one a reopen re-homes it to, before or after a restart — brings
    /// them.
    pub(crate) fn enqueue_peer_send_input_continuation(
        &self,
        target_session: &SessionKey,
        profile_id: &str,
        slug: &str,
        occurrence_id: &str,
        message: &str,
        inputs: Option<String>,
    ) -> PeerSendInputEnqueueOutcome {
        let mut request = external_request(
            PEER_SEND_INPUT_GROUP,
            target_session.to_string(),
            profile_id.to_owned(),
            PEER_SEND_INPUT_EXTERNAL_KIND,
        )
        .with_metadata(PEER_SEND_INPUT_META_MESSAGE, message.to_owned())
        .with_metadata(PEER_SEND_INPUT_META_SLUG, slug.to_owned())
        .with_metadata(PEER_SEND_INPUT_META_OCCURRENCE, occurrence_id.to_owned())
        .with_dedupe_key(peer_send_input_dedupe_key(target_session, occurrence_id));
        if let Some(inputs) = inputs {
            request = request.with_metadata(PEER_SEND_INPUT_META_INPUTS, inputs);
        }
        let mut state = self.state();
        match state.continuations.enqueue(request) {
            MasterContinuationEnqueueOutcome::Duplicate { .. } => {
                PeerSendInputEnqueueOutcome::Duplicate
            }
            MasterContinuationEnqueueOutcome::Queued(continuation) => {
                if let Err(err) = persist_continuation_queued_checked(&mut state, &continuation) {
                    tracing::error!(
                        ?err,
                        slug,
                        "peer_send_input durable persist failed; rolling back enqueue"
                    );
                    cancel_pending_continuation(&mut state, &continuation.dedupe_key);
                    PeerSendInputEnqueueOutcome::PersistFailed
                } else {
                    PeerSendInputEnqueueOutcome::Queued
                }
            }
        }
    }

    /// Workspace peers use the same durable scheduler and turn admission as
    /// staged peers, with an attributed synthetic prompt rather than a forged
    /// human message. The caller has already checked profile/team membership.
    pub(crate) fn enqueue_workspace_peer_message(
        &self,
        target_session: &SessionKey,
        profile_id: &str,
        occurrence_id: &str,
        envelope: &str,
    ) -> PeerSendInputEnqueueOutcome {
        let kind = crate::peers::workspace_team::MESSAGE_KIND;
        let request = external_request(
            kind,
            target_session.to_string(),
            profile_id.to_owned(),
            kind,
        )
        .with_metadata("envelope", envelope.to_owned())
        .with_dedupe_key(format!(
            "external/{kind}/{profile_id}/{target_session}/{occurrence_id}"
        ));
        self.enqueue_peer_occurrence(request, false, || Ok(()))
    }

    /// Used only for explicitly resuming a peer that returned an incomplete page.
    pub(crate) fn pptx_assignment_completed(
        &self,
        target: &SessionKey,
        occurrence: &str,
    ) -> std::io::Result<bool> {
        let store = self
            .state()
            .supervisor_store
            .clone()
            .ok_or_else(|| std::io::Error::other("peer supervisor store unavailable"))?;
        let key = peer_send_input_dedupe_key(target, occurrence);
        store.has_continuation(PPTX_ASSIGNMENT_GROUP, |r| {
            r.continuation_id == key && r.status == ContinuationStatus::Completed
        })
    }

    pub(crate) fn pptx_review_route_admitted(&self, grant: &str) -> std::io::Result<bool> {
        let store = self
            .state()
            .supervisor_store
            .clone()
            .ok_or_else(|| std::io::Error::other("peer supervisor store unavailable"))?;
        store.has_continuation(PPTX_ASSIGNMENT_GROUP, |r| {
            [
                "payload:pptx_review_route",
                "payload:pptx_confirmation_route",
            ]
            .iter()
            .any(|key| r.metadata.get(*key).and_then(serde_json::Value::as_str) == Some(grant))
        })
    }

    pub(crate) fn subscribe_ready(&self) -> tokio::sync::broadcast::Receiver<(SessionKey, String)> {
        self.shared
            .ready
            .get_or_init(|| tokio::sync::broadcast::channel(1024).0)
            .subscribe()
    }

    fn signal_ready(&self, session: &SessionKey, profile: &str) {
        if let Some(sender) = self.shared.ready.get() {
            let _ = sender.send((session.clone(), profile.to_owned()));
        }
    }

    /// A ready edge may arrive while this session is occupied. Re-arm it
    /// after releasing the execution slot if another delivery is still queued.
    pub(crate) fn signal_pending(&self, session: &SessionKey, profile: &str) {
        if self
            .state()
            .continuations
            .pending_items()
            .any(|i| i.session_id.as_str() == session.0 && i.profile_id.as_str() == profile)
        {
            self.signal_ready(session, profile);
        }
    }

    /// Native workflow adapters admit a scoped assignment once per stage and revision.
    pub(crate) fn enqueue_peer_assignment(
        &self,
        assignment: PeerAssignment<'_>,
        admission_metadata: impl IntoIterator<Item = (&'static str, String)>,
        activity: Option<String>,
        before_queue: impl FnOnce() -> std::io::Result<()>,
    ) -> PeerSendInputEnqueueOutcome {
        let mut request = external_request(
            assignment.group,
            assignment.target.to_string(),
            assignment.profile.to_owned(),
            PEER_SEND_INPUT_EXTERNAL_KIND,
        )
        .with_metadata(PEER_SEND_INPUT_META_MESSAGE, assignment.message.to_owned())
        .with_metadata(PEER_SEND_INPUT_META_SLUG, assignment.slug.to_owned())
        .with_metadata(
            PEER_SEND_INPUT_META_OCCURRENCE,
            assignment.occurrence.to_owned(),
        )
        .with_dedupe_key(peer_send_input_dedupe_key(
            assignment.target,
            assignment.occurrence,
        ));
        for (key, value) in admission_metadata {
            request = request.with_metadata(key, value);
        }
        let request = match activity {
            Some(value) => request.with_metadata(WORKFLOW_ACTIVITY_META, value),
            None => request,
        };
        self.enqueue_peer_occurrence(request, true, before_queue)
    }

    /// A successor inherits the original target and group. Only the original
    /// admission may mint application-specific authority.
    pub(crate) fn peer_occurrence_recorded(&self, target: &SessionKey, occurrence: &str) -> bool {
        self.state()
            .accepted_peer_occurrences
            .contains(&peer_send_input_dedupe_key(target, occurrence))
    }

    pub(crate) fn enqueue_activity_successor(
        &self,
        previous: &QueuedMasterContinuation,
        occurrence: &str,
        contract: String,
        exit: Option<String>,
        before_queue: impl FnOnce() -> std::io::Result<()>,
    ) -> PeerSendInputEnqueueOutcome {
        let target = SessionKey(previous.session_id.as_str().to_owned());
        let request = MasterContinuationRequest::new(
            previous.group_id.as_str(),
            target.to_string(),
            previous.profile_id.as_str(),
            previous.reason.clone(),
            SystemTime::now(),
        )
        .with_metadata(
            PEER_SEND_INPUT_META_MESSAGE,
            previous.metadata[PEER_SEND_INPUT_META_MESSAGE].clone(),
        )
        .with_metadata(
            PEER_SEND_INPUT_META_SLUG,
            previous.metadata[PEER_SEND_INPUT_META_SLUG].clone(),
        )
        .with_metadata(PEER_SEND_INPUT_META_OCCURRENCE, occurrence.to_owned())
        .with_metadata(WORKFLOW_ACTIVITY_META, contract)
        .with_dedupe_key(peer_send_input_dedupe_key(&target, occurrence));
        let request = match exit {
            Some(value) => request.with_metadata(WORKFLOW_EXIT_META, value),
            None => request,
        };
        self.enqueue_peer_occurrence(request, true, before_queue)
    }

    /// Publish the checkpoint before admitting the first wake. Retries of an
    /// accepted revision leave the current blackboard and parent queue alone.
    pub(crate) fn enqueue_peer_checkpoint_handoff(
        &self,
        target: &SessionKey,
        profile: &str,
        stage_id: uuid::Uuid,
        handoff_id: &str,
        envelope: String,
        publish: impl FnOnce() -> std::io::Result<()>,
    ) -> PeerSendInputEnqueueOutcome {
        let kind = PEER_CHECKPOINT_HANDOFF_KIND;
        let request = external_request(kind, target.to_string(), profile.to_owned(), kind)
            .with_metadata("envelope", envelope)
            .with_dedupe_key(format!("external/{kind}/{stage_id}/{handoff_id}"));
        self.enqueue_peer_occurrence(request, true, publish)
    }

    /// A supervisor can reconcile a backlog within its current turn. Select by
    /// immutable stage/revision keys, never by age or by the latest blackboard.
    #[cfg(feature = "api")]
    pub(crate) fn peer_checkpoint_inbox(
        &self,
        master: &SessionKey,
        profile: &str,
        workspace: &std::path::Path,
        acknowledge: &[String],
        after: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        use serde_json::{Value, json};
        if !crate::peers::peer_handoff_allowed_for_session(master)
            || master.profile_id() != Some(profile)
        {
            return Err("Only the owning supervisor can acknowledge checkpoints".into());
        }
        let target = self.scoped_goal_key(master);
        let mut state = self.state();
        let mut listed = Vec::new();
        let mut handled = Vec::new();
        for item in state.continuations.pending_items() {
            if item.session_id.as_str() != target.0
                || item.profile_id.as_str() != profile
                || !matches!(&item.reason, MasterContinuationReason::External(kind) if kind == PEER_CHECKPOINT_HANDOFF_KIND)
            {
                continue;
            }
            let Some(envelope) = item
                .metadata
                .get("envelope")
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            else {
                continue;
            };
            let publication = &envelope["publication"];
            if publication["master"].as_str() != Some(&master.0)
                || publication["workspace"].as_str().map(std::path::Path::new) != Some(workspace)
            {
                continue;
            }
            let id = item.dedupe_key.as_str();
            if acknowledge.iter().any(|receipt| receipt == id) {
                handled.push(item.dedupe_key.clone());
            } else {
                listed.push((id.to_owned(), json!({"receipt":id, "peer":publication["slug"],
                    "handoff_id":envelope["checkpoint"]["handoff_id"], "message":envelope["checkpoint"]["message"]})));
            }
        }
        if !handled.is_empty() {
            let now = now_ms_u64();
            let entries: Vec<_> = handled
                .iter()
                .map(|id| CoalescedTombstoneEntry {
                    group_id: PEER_CHECKPOINT_HANDOFF_KIND.to_owned(),
                    continuation_id: id.as_str().to_owned(),
                    completed_at_ms: now,
                    result: "acknowledged_by_owning_supervisor".to_owned(),
                    attempt: 0,
                })
                .collect();
            let store = state
                .supervisor_store
                .as_ref()
                .ok_or("Checkpoint store unavailable")?;
            store
                .record_continuations_coalesced(&entries)
                .map_err(|e| e.to_string())?;
            for id in &handled {
                cancel_pending_continuation(&mut state, id);
            }
        }
        listed.sort_by(|a, b| a.0.cmp(&b.0));
        let pending = listed.len();
        let mut remaining = listed
            .into_iter()
            .filter(|(id, _)| after.is_none_or(|cursor| id.as_str() > cursor));
        let page: Vec<_> = remaining.by_ref().take(4).map(|(_, row)| row).collect();
        let next_after = remaining
            .next()
            .and_then(|_| page.last())
            .and_then(|row| row["receipt"].as_str());
        Ok(
            json!({"acknowledged":handled.len(),"pending":pending,"checkpoints":page,"next_after":next_after}),
        )
    }

    fn enqueue_peer_occurrence(
        &self,
        request: MasterContinuationRequest,
        requires_store: bool,
        publish: impl FnOnce() -> std::io::Result<()>,
    ) -> PeerSendInputEnqueueOutcome {
        let mut state = self.state();
        let occurrence_key = request.stable_dedupe_key().as_str().to_owned();
        if state.accepted_peer_occurrences.contains(&occurrence_key) {
            return PeerSendInputEnqueueOutcome::Duplicate;
        }
        if (requires_store && state.supervisor_store.is_none()) || publish().is_err() {
            return PeerSendInputEnqueueOutcome::PersistFailed;
        }
        match state.continuations.enqueue(request) {
            MasterContinuationEnqueueOutcome::Duplicate { .. } => {
                PeerSendInputEnqueueOutcome::Duplicate
            }
            MasterContinuationEnqueueOutcome::Queued(continuation) => {
                if persist_continuation_queued_checked(&mut state, &continuation).is_err() {
                    cancel_pending_continuation(&mut state, &continuation.dedupe_key);
                    PeerSendInputEnqueueOutcome::PersistFailed
                } else {
                    state.accepted_peer_occurrences.insert(occurrence_key);
                    self.signal_ready(
                        &SessionKey(continuation.session_id.as_str().to_owned()),
                        continuation.profile_id.as_str(),
                    );
                    PeerSendInputEnqueueOutcome::Queued
                }
            }
        }
    }

    /// Peer-fleet auto-synthesis — enqueue ONE autonomous synthesis turn on the
    /// master (originator) session when its whole peer fleet has completed. The
    /// fire decision (every owned peer has a `result.md`, none is mid-turn, the
    /// master is idle, and the fleet has not already been synthesized) is made
    /// by the caller in `ui_protocol.rs`; this method only performs the enqueue.
    ///
    /// The dedupe key is PER-MASTER, so a second enqueue for the same master
    /// (concurrent terminals, or any stray re-evaluation) collapses onto the
    /// first — one synthesis per fleet. `owned_slugs` scopes the prompt's
    /// `peer_gather` to this master's fleet only.
    ///
    /// In-memory enqueue (no durable persist): losing a synthesis TRIGGER across
    /// a restart is benign — the master's next real turn still picks up the
    /// passive `peer_results_ready_note` nudge — so, unlike a user's
    /// `peer_send_input` message, it need not survive a crash.
    pub(crate) fn enqueue_peer_fleet_synthesis_continuation(
        &self,
        master_session: &SessionKey,
        profile_id: &str,
        owned_slugs: &[String],
        peer_count: usize,
    ) -> MasterContinuationEnqueueOutcome {
        let request = external_request(
            PEER_FLEET_SYNTHESIS_GROUP,
            master_session.to_string(),
            profile_id.to_owned(),
            PEER_FLEET_SYNTHESIS_EXTERNAL_KIND,
        )
        .with_metadata(PEER_FLEET_SYNTHESIS_META_PEER_COUNT, peer_count.to_string())
        // Carry the OWNED slugs so the prompt scopes `peer_gather` to this
        // master's fleet only. The explicit `with_dedupe_key` below is
        // authoritative, so this metadata never widens the key.
        .with_metadata(PEER_FLEET_SYNTHESIS_META_SLUGS, owned_slugs.join(","))
        .with_dedupe_key(peer_fleet_synthesis_dedupe_key(master_session));
        let mut state = self.state();
        state.continuations.enqueue(request)
    }

    /// Peer-fleet auto-synthesis RESET — clear the scheduler's recent-claim
    /// guard entry for a master's (stable, per-master) synthesis dedupe key, so
    /// a fresh fleet completing within `RECENT_CLAIM_GUARD_WINDOW` after a reset
    /// is not wrongly deduped against the just-claimed prior synthesis. Called
    /// when the fleet RESET removes the `.synthesized` marker.
    pub(crate) fn clear_peer_fleet_synthesis_claim(&self, master_session: &SessionKey) {
        let key =
            MasterContinuationDedupeKey::from(peer_fleet_synthesis_dedupe_key(master_session));
        self.state().continuations.clear_recent_external_claim(&key);
    }

    /// Peer awaiting-input WAKE — enqueue ONE autonomous continuation on the
    /// master (originator) session so an IDLE master is notified to answer a
    /// peer that just PARKED on an approval/question. The park decision (a REAL
    /// park past the auto-resolve short-circuit, a peer session, an originator
    /// that resolves) is made by the caller in `ui_protocol.rs`; this method
    /// only performs the enqueue.
    ///
    /// The dedupe key is PER-PENDING-ID ([`peer_awaiting_input_dedupe_key`]), so
    /// distinct parks each wake the master while the SAME park dedupes; the
    /// unique pending id satisfies the `External`-producer occurrence invariant,
    /// so there is no re-arm hazard.
    ///
    /// In-memory enqueue (no durable persist): losing a wake TRIGGER across a
    /// restart is benign — the peer re-parks on its next turn and the master can
    /// always `peer_list` — so, like fleet-synthesis and unlike a user's
    /// `peer_send_input` message, it need not survive a crash. The scheduler's
    /// `is_idle_eligible` gate (checked at drain) means the wake never fires
    /// while the MASTER itself is mid-turn or blocked on its own input/approval.
    pub(crate) fn enqueue_peer_awaiting_input_continuation(
        &self,
        master_session: &SessionKey,
        profile_id: &str,
        slug: &str,
        pending_id: &str,
        park_kind: &str,
        prompt_summary: &str,
    ) -> MasterContinuationEnqueueOutcome {
        let request = external_request(
            PEER_AWAITING_INPUT_GROUP,
            master_session.to_string(),
            profile_id.to_owned(),
            PEER_AWAITING_INPUT_EXTERNAL_KIND,
        )
        .with_metadata(PEER_AWAITING_INPUT_META_SLUG, slug.to_owned())
        .with_metadata(PEER_AWAITING_INPUT_META_KIND, park_kind.to_owned())
        .with_metadata(PEER_AWAITING_INPUT_META_PROMPT, prompt_summary.to_owned())
        // The explicit per-pending-id key below is authoritative; the metadata
        // above never widens it (a same-park retry with a re-summarized prompt
        // still dedupes on the pending id).
        .with_dedupe_key(peer_awaiting_input_dedupe_key(master_session, pending_id));
        let mut state = self.state();
        state.continuations.enqueue(request)
    }

    /// Peer-agent-based goal: enqueue a MASTER continuation when a goal-scoped
    /// peer completes a turn. This is the "real wake" codex PR review #2
    /// flagged — `enqueue_goal_progress_wake` previously only appended a
    /// file, which the master reads on its NEXT turn (not a true wake). This
    /// continuation fires the master's actor loop immediately (subject to
    /// the scheduler's dedupe/rate-limit), so the master sees the finding
    /// without waiting for its next scheduled goal turn.
    ///
    /// Dedupes on `(master_session, goal_id, peer_slug, turn_count)` so a
    /// peer completing multiple turns in quick succession doesn't spam the
    /// master (each turn gets its own wake, but a retry of the SAME turn
    /// dedupes).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enqueue_goal_progress_continuation(
        &self,
        master_session: &SessionKey,
        profile_id: &str,
        goal_id: &str,
        peer_slug: &str,
        turn_count: u32,
        outcome: &str,
        content_summary: &str,
    ) -> MasterContinuationEnqueueOutcome {
        let request = external_request(
            PEER_AWAITING_INPUT_GROUP,
            master_session.to_string(),
            profile_id.to_owned(),
            GOAL_PROGRESS_EXTERNAL_KIND,
        )
        .with_metadata("goal_id".to_owned(), goal_id.to_owned())
        .with_metadata("peer_slug".to_owned(), peer_slug.to_owned())
        .with_metadata("outcome".to_owned(), outcome.to_owned())
        .with_metadata("content_summary".to_owned(), content_summary.to_owned())
        .with_dedupe_key(format!(
            "goal-progress:{master_session}:{goal_id}:{peer_slug}:{turn_count}"
        ));
        let mut state = self.state();
        state.continuations.enqueue(request)
    }

    /// OLP-CTRL 首航第二回合 整改 (cross-process steer wake): the drain
    /// loop calls this every tick with the instance data dir. For every
    /// unconsumed `inbox/*.reviewer-notes` sidecar whose companion
    /// `<hash>.reviewer-session` marker names a session, enqueue an
    /// `External("steer")` continuation so the steered session is
    /// scheduled — the CLI only ever WRITES files (its in-process
    /// continuation enqueue never reaches a running serve), so this sweep
    /// is what makes the cross-process wake real. Idempotent: the dedupe
    /// key pins the notes file's (session, mtime), so an already-queued
    /// batch is not re-enqueued every tick, and a NEW append (mtime
    /// bumps) re-arms exactly once. The notes file itself is consumed
    /// (read+cleared) by the turn-start injection, which also removes the
    /// marker — so a consumed batch stops matching here.
    pub(crate) fn steer_inbox_sweep(&self, data_dir: &std::path::Path, profile_id: &str) {
        let inbox = data_dir.join("inbox");
        let entries = match std::fs::read_dir(&inbox) {
            Ok(entries) => entries,
            Err(error) => {
                // 回合 4 整改: a failed inbox read MUST be loud — a
                // silent return here was the r4 5-minute blind spot.
                tracing::warn!(
                    ?error,
                    inbox = %inbox.display(),
                    "steer inbox sweep: failed to read inbox dir"
                );
                return;
            }
        };
        let mut sidecars = 0usize;
        let mut enqueued = 0usize;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".reviewer-notes") {
                continue;
            }
            sidecars += 1;
            let notes_path = entry.path();
            let marker_path = notes_path.with_extension("reviewer-session");
            let Ok(session_id) = std::fs::read_to_string(&marker_path) else {
                continue; // legacy steer without a marker: no way to address it
            };
            let session_id = session_id.trim();
            if session_id.is_empty() {
                continue;
            }
            // Skip empty files (already drained but not yet unlinked).
            let is_nonempty = std::fs::metadata(&notes_path)
                .map(|m| m.len() > 0)
                .unwrap_or(false);
            if !is_nonempty {
                continue;
            }
            // #8c ② — exactly-once delivery: enqueue ONE continuation PER
            // STEER LINE (not one per file), deduped by a content hash of
            // (session, enqueued_ts, text). The mtime-keyed per-file
            // dedupe both SWALLOWED a same-millisecond second append and
            // RE-EXECUTED stale lines on a later append (the file's full
            // text rode every continuation). Per-line enqueue with a
            // content hash gives each steer its own exactly-once identity.
            let body = std::fs::read_to_string(&notes_path).unwrap_or_default();
            for line in body.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let (ts_str, text) = match line.split_once(' ') {
                    Some((ts, text)) => (ts, text),
                    None => ("0", line),
                };
                let steer_text = text.to_owned();
                // Content hash over the full line identity (ts + text):
                // two appends of the same text at different times are two
                // steers; the SAME line re-swept (file unchanged) hashes
                // identically and dedupes.
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                session_id.hash(&mut hasher);
                ts_str.hash(&mut hasher);
                steer_text.hash(&mut hasher);
                let content_hash = format!("{:016x}", hasher.finish());
                let request = external_request(
                    PEER_AWAITING_INPUT_GROUP,
                    session_id.to_owned(),
                    profile_id.to_owned(),
                    STEER_EXTERNAL_KIND,
                )
                .with_metadata(STEER_META_TEXT.to_owned(), steer_text)
                .with_metadata(STEER_META_ENQUEUED_TS.to_owned(), ts_str.to_owned())
                .with_metadata(STEER_META_LINE_HASH.to_owned(), content_hash.clone())
                .with_dedupe_key(format!("steer-line:{session_id}:{content_hash}"));
                let mut state = self.state();
                if matches!(
                    state.continuations.enqueue(request),
                    MasterContinuationEnqueueOutcome::Queued(_)
                ) {
                    enqueued += 1;
                }
            }
        }
        // 回合 4 整改: sweep MUST leave a trace — a throttled (once per
        // minute) line even for 0 sidecars, so a silent drift between the
        // CLI's inbox root and this sweep's root can never again hide for
        // minutes. Cheap: a process-global last-log timestamp.
        {
            use std::sync::atomic::{AtomicI64, Ordering};
            static LAST_LOG_MS: AtomicI64 = AtomicI64::new(0);
            let now = now_ms();
            let last = LAST_LOG_MS.load(Ordering::Relaxed);
            if now.saturating_sub(last) >= 60_000 {
                LAST_LOG_MS.store(now, Ordering::Relaxed);
                tracing::info!(
                    inbox = %inbox.display(),
                    sidecars,
                    enqueued,
                    "steer inbox sweep tick"
                );
            } else if enqueued > 0 {
                tracing::info!(
                    sidecars,
                    enqueued,
                    "steer inbox sweep enqueued continuation(s)"
                );
            }
        }
    }

    /// OLP-CTRL (slice 2): wake a steered session. Enqueues an
    /// `External("steer")` continuation for the target session — the SAME
    /// mechanism `enqueue_goal_progress_continuation` uses, so a steered
    /// idle master is scheduled exactly like a goal-progress wake. The
    /// steer text itself is NOT carried here (it lives in the
    /// `.reviewer-notes` sidecar the prompt renderer injects); this is
    /// purely the doorbell + scheduling trigger.
    pub fn enqueue_steer_continuation(
        &self,
        target_session: &SessionKey,
        profile_id: &str,
    ) -> MasterContinuationEnqueueOutcome {
        let request = external_request(
            PEER_AWAITING_INPUT_GROUP,
            target_session.to_string(),
            profile_id.to_owned(),
            STEER_EXTERNAL_KIND,
        )
        .with_dedupe_key(format!("steer:{target_session}"));
        let mut state = self.state();
        state.continuations.enqueue(request)
    }

    /// codex #1 — true when peer `slug` (under `profile_id`) has a
    /// `peer_send_input` injection still QUEUED (a follow-up turn that has not
    /// run yet). Such a peer is NOT settled: the fleet-synthesis gate must not
    /// count it as done, or it would synthesize a stale result before the
    /// queued turn produces a fresher one. Mirrors the pending-item scan in
    /// [`Self::cancel_peer_send_input_continuations_for_peer`].
    pub(crate) fn has_pending_peer_send_input_for_peer(
        &self,
        profile_id: &str,
        slug: &str,
    ) -> bool {
        self.state().continuations.pending_items().any(|item| {
            matches!(&item.reason, MasterContinuationReason::External(kind)
                if kind == PEER_SEND_INPUT_EXTERNAL_KIND)
                && item.profile_id.as_str() == profile_id
                && item
                    .metadata
                    .get(PEER_SEND_INPUT_META_SLUG)
                    .map(String::as_str)
                    == Some(slug)
        })
    }

    /// codex #1 (residual, TOCTOU) — true when peer `slug` has a
    /// `peer_send_input` injection that is either QUEUED or was just CLAIMED
    /// (popped by the drain for its wire session `target_session`, turn not yet
    /// active) within the scheduler's recent-claim window. Blocks the
    /// fleet-synthesis gate so a peer whose injection is IN-FLIGHT — pending OR
    /// popped-but-not-yet-active — is never treated as settled.
    ///
    /// Race-free by ORDER, not by a single lock: `pop_ready` removes the item
    /// from `pending_by_key` AND records its claim in `recently_claimed_external`
    /// in ONE critical section. So if the pending check (taken FIRST) finds
    /// nothing, the pop must already have completed and recorded its claim,
    /// which the second check then observes. A concurrent drain can therefore
    /// never leave the injection invisible to BOTH checks.
    pub(crate) fn peer_has_inflight_send_input(
        &self,
        profile_id: &str,
        slug: &str,
        target_session: Option<&SessionKey>,
    ) -> bool {
        // Check pending FIRST: a still-queued injection short-circuits, and a
        // `false` here means any concurrent pop already recorded its claim.
        if self.has_pending_peer_send_input_for_peer(profile_id, slug) {
            return true;
        }
        let Some(session) = target_session else {
            return false;
        };
        // The just-claimed (popped, dispatch in-flight) case: match the
        // per-session key stem `peer_send_input_dedupe_key` builds.
        let prefix = format!("external/{PEER_SEND_INPUT_EXTERNAL_KIND}/{session}/");
        self.state()
            .continuations
            .has_recent_external_claim_with_prefix(&prefix, SystemTime::now())
    }

    /// #436 P1 (#1/#5) — re-home any PENDING `peer_send_input` injections for
    /// `slug` onto the peer's CURRENT wire key when the peer reopens as a fresh
    /// client-chosen session. Without this, a queued injection stays bound to
    /// the closed session and is lost. Called from `session/open`. Returns the
    /// number of injections re-homed. The occurrence id is preserved so a true
    /// retry still dedups after the re-home.
    pub(crate) fn retarget_peer_send_input_continuations(
        &self,
        profile_id: &str,
        slug: &str,
        new_session: &SessionKey,
    ) -> usize {
        let new_session_str = new_session.to_string();
        let mut state = self.state();
        // Snapshot stranded items (immutable borrow) before mutating the queue.
        // Receipt-bound jobs belong to the original stage and cannot become
        // ordinary unguarded chat messages when a slug is reopened.
        let retired: Vec<_> = state
            .continuations
            .pending_items()
            .filter(|item| {
                item.metadata.contains_key(WORKFLOW_ACTIVITY_META)
                    && item.profile_id.as_str() == profile_id
                    && item
                        .metadata
                        .get(PEER_SEND_INPUT_META_SLUG)
                        .is_some_and(|s| s == slug)
                    && item.session_id.as_str() != new_session_str
            })
            .map(|item| item.dedupe_key.clone())
            .collect();
        for key in retired {
            retire_old_peer_injection(&mut state, &key, "workflow_activity_superseded");
        }
        let stranded: Vec<(MasterContinuationDedupeKey, String, String, Option<String>)> = state
            .continuations
            .pending_items()
            .filter(|item| {
                matches!(&item.reason, MasterContinuationReason::External(kind)
                    if kind == PEER_SEND_INPUT_EXTERNAL_KIND)
                    && !item.metadata.contains_key(WORKFLOW_ACTIVITY_META)
                    && item.profile_id.as_str() == profile_id
                    && item
                        .metadata
                        .get(PEER_SEND_INPUT_META_SLUG)
                        .map(String::as_str)
                        == Some(slug)
                    && item.session_id.as_str() != new_session_str
            })
            .map(|item| {
                (
                    item.dedupe_key.clone(),
                    item.metadata
                        .get(PEER_SEND_INPUT_META_OCCURRENCE)
                        .cloned()
                        .unwrap_or_default(),
                    item.metadata
                        .get(PEER_SEND_INPUT_META_MESSAGE)
                        .cloned()
                        .unwrap_or_default(),
                    item.metadata.get(PEER_SEND_INPUT_META_INPUTS).cloned(),
                )
            })
            .collect();
        let mut rehomed = 0;
        for (old_key, occurrence_id, message, inputs) in stranded {
            // #436 P1 #1 — CRASH-ORDER SAFETY. The re-home is three writes
            // (persist-new / tombstone-old-durable / cancel-old-in-mem) with no
            // transaction. Order them so no crash window can lose the injection:
            // persist the NEW record FIRST, and only AFTER it is durable retire
            // the OLD one. A crash between the two leaves BOTH durable — never
            // "neither" — and the redundant old is handled by the freshness gate
            // (+ dedup) on the next drain. `restore`'s completed-only skip means
            // the tombstone is what prevents a restart re-delivering the old.
            let mut request = external_request(
                PEER_SEND_INPUT_GROUP,
                new_session_str.clone(),
                profile_id.to_owned(),
                PEER_SEND_INPUT_EXTERNAL_KIND,
            )
            .with_metadata(PEER_SEND_INPUT_META_MESSAGE, message)
            .with_metadata(PEER_SEND_INPUT_META_SLUG, slug.to_owned())
            .with_metadata(PEER_SEND_INPUT_META_OCCURRENCE, occurrence_id.clone())
            .with_dedupe_key(peer_send_input_dedupe_key(new_session, &occurrence_id));
            // The files the message's task declared move with the message.
            if let Some(inputs) = inputs {
                request = request.with_metadata(PEER_SEND_INPUT_META_INPUTS, inputs);
            }
            let new_cont = match state.continuations.enqueue(request) {
                MasterContinuationEnqueueOutcome::Queued(cont) => cont,
                // Already re-homed (e.g. a prior retarget for the same reopen);
                // fall through to retire the stale old record.
                MasterContinuationEnqueueOutcome::Duplicate { .. } => {
                    retire_old_peer_injection(
                        &mut state,
                        &old_key,
                        "retargeted_to_reopened_peer_wire",
                    );
                    rehomed += 1;
                    continue;
                }
            };
            // Persist the NEW record before touching the old. On a durable-write
            // failure, propagate it: roll back the in-mem new and LEAVE the old
            // intact (still deliverable + durable) rather than risk losing both.
            if let Err(err) = persist_continuation_queued_checked(&mut state, &new_cont) {
                tracing::error!(
                    ?err,
                    slug,
                    "peer_send_input re-home persist failed; leaving the old record \
                     intact (not re-homed this pass)"
                );
                cancel_pending_continuation(&mut state, &new_cont.dedupe_key);
                continue;
            }
            // New is durable — NOW retire the old (cancel in-mem + tombstone).
            retire_old_peer_injection(&mut state, &old_key, "retargeted_to_reopened_peer_wire");
            rehomed += 1;
        }
        rehomed
    }

    /// #436 leak fix — CANCEL + tombstone every PENDING `peer_send_input`
    /// injection targeting `slug` (any wire session) under `profile_id`. Called
    /// by `peer_close`: without it, an injection queued just before the close
    /// is skipped by the closed-target drain gate before it is ever popped, so
    /// it is never reinserted/capped/tombstoned and lingers in the durable queue
    /// forever. Mirrors [`retarget_peer_send_input_continuations`]'s pending-item
    /// scan, but retires each match instead of re-homing it. Returns the count.
    pub(crate) fn cancel_peer_send_input_continuations_for_peer(
        &self,
        profile_id: &str,
        slug: &str,
    ) -> usize {
        let mut state = self.state();
        // Snapshot matching keys (immutable borrow) before mutating the queue.
        let keys: Vec<MasterContinuationDedupeKey> = state
            .continuations
            .pending_items()
            .filter(|item| {
                matches!(&item.reason, MasterContinuationReason::External(kind)
                    if kind == PEER_SEND_INPUT_EXTERNAL_KIND)
                    && item.profile_id.as_str() == profile_id
                    && item
                        .metadata
                        .get(PEER_SEND_INPUT_META_SLUG)
                        .map(String::as_str)
                        == Some(slug)
            })
            .map(|item| item.dedupe_key.clone())
            .collect();
        let cancelled = keys.len();
        for key in &keys {
            retire_old_peer_injection(&mut state, key, "retired_peer_closed");
        }
        cancelled
    }

    /// #436 P1 #2/#4 — re-insert a popped-but-UNDELIVERED peer injection so it
    /// is retried live on the next tick (and re-homed by a reopen's retarget),
    /// instead of waiting for a server restart's durable replay. The durable
    /// record is still `Queued` (an undelivered turn is never tombstoned), so
    /// this only restores the in-memory queue entry.
    ///
    /// #436 follow-up — re-delivery is bounded ([`MAX_REDELIVERY_ATTEMPTS`]) so
    /// a permanently-undeliverable injection cannot starve newer work. When the
    /// bound is hit the item is dropped from the live queue; log it so a dropped
    /// peer message is never silent. In durable-store mode its record is still
    /// `Queued` and replays on the next restart (a natural point to re-evaluate
    /// whether the target is back); in pure in-memory serve there is no record,
    /// so the capped drop is final — which is why the drop is logged.
    pub(crate) fn reinsert_peer_continuation(&self, continuation: QueuedMasterContinuation) {
        let slug = continuation
            .metadata
            .get(PEER_SEND_INPUT_META_SLUG)
            .cloned()
            .unwrap_or_default();
        let session = continuation.session_id.as_str().to_owned();
        let mut state = self.state();
        if state.continuations.reinsert(continuation) == ReinsertOutcome::Dropped {
            tracing::warn!(
                slug = %slug,
                session = %session,
                max_attempts = MAX_REDELIVERY_ATTEMPTS,
                "peer_send_input injection undeliverable after repeated live retries; \
                 dropped from the in-memory queue (its durable record, if a supervisor \
                 store is configured, replays on the next restart; in pure in-memory \
                 serve the drop is final)"
            );
        }
    }

    /// #977 Bullet 4 — self-paced "model selects next delay".
    ///
    /// After a self-paced loop fires, the session actor passes the
    /// model's response back through this entry point. The parser
    /// extracts the `<<loop-next-in: …>>` sentinel and reschedules the
    /// loop's `next_run_at_ms`. Returns the applied delay so callers can
    /// log / surface it; returns `Ok(None)` when the sentinel is
    /// absent — the caller decides whether to apply
    /// [`SELF_PACED_DEFAULT_DELAY_SECONDS`] or to wait for an explicit
    /// fire_now.
    pub(crate) fn apply_self_paced_response(
        &self,
        loop_id: &str,
        profile_id: &str,
        response: &str,
    ) -> Result<Option<Duration>, RpcError> {
        let mut state = self.state();
        let supervisor_store = state.supervisor_store.clone();
        let Some(loop_record) = state.loops.get_mut(loop_id) else {
            return Err(autonomy_error(
                kinds::LOOP_NOT_FOUND,
                "loop not found",
                None,
                Some(profile_id),
                Some(("loop_id", loop_id)),
            ));
        };
        if loop_record.profile_id != profile_id {
            return Err(autonomy_error(
                kinds::LOOP_POLICY_DENIED,
                "loop is outside the requested profile scope",
                Some(&loop_record.session_id),
                Some(profile_id),
                Some(("loop_id", loop_id)),
            ));
        }
        if loop_record.mode != "self_paced" && loop_record.mode != "maintenance" {
            return Ok(None);
        }
        let parsed = parse_self_paced_next_delay(response);
        let delay = parsed.unwrap_or_else(|| Duration::from_secs(SELF_PACED_DEFAULT_DELAY_SECONDS));
        let now = now_ms();
        let delay_ms = i64::try_from(delay.as_millis().min(i64::MAX as u128))
            .unwrap_or(LOOP_MAX_INTERVAL_SECONDS as i64 * 1_000);
        loop_record.next_run_at_ms = now.checked_add(delay_ms);
        loop_record.updated_at_ms = now;
        persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);
        Ok(parsed)
    }
}

/// Gap-1 unification: the SINGLE sink that routes terminal background
/// transitions through the master continuation queue. Wired via
/// `TaskSupervisor::set_on_terminal` in every runtime mode (gateway, WS,
/// headless drain).
///
/// - **Success** (`TerminalOutcome::Completed`) → mirror the agent record
///   under the resolved runtime profile via [`upsert_background_task_agent`];
///   its terminal transition enqueues a `ChildCompleted` (and, when at least
///   two non-peer siblings are all terminal, a `ScatterJoinComplete`). This is
///   exactly the success path the legacy `on_change` callback already
///   drives — the explicit `child/...` dedupe key (step 3) keeps the
///   strangler double-delivery collapsed to one continuation.
/// - **Failure** (`TerminalOutcome::Failed`) → enqueue an
///   `External("spawn_only_failure")` recovery continuation under the SAME
///   profile-resolving rule (killing `_main` stranding for failures by
///   construction). The synth-ack gate moves to PROMPT SELECTION here: a
///   failure whose synth-ack was never emitted (sibling-error / pre-flight
///   short-circuit) is SUPPRESSED — matching the documented skip cases —
///   while the recovery body is rendered only when the LLM was previously
///   told the work started. The failure dedupe key
///   (`external/<kind>/<session>/<task_id>`) is shared with
///   [`InProcessAgentOrchestrator::enqueue_spawn_only_failure_continuation`],
///   which the deferred synth-ack stash still fires through `on_failure`, so
///   the two producers collapse to one continuation.
///
/// #2020 (Gap-1 step 4): failure now routes here for EVERY runtime mode.
/// The gateway used to opt out (its `ActorMessage::RecoveryHint` inbox was a
/// second, parallel re-entry channel that owned the recovery caps); that
/// inbox is retired and the caps moved onto the queue drain, so there is one
/// re-entry path for both outcomes.
///
/// `runtime_profile_id` is the turn's resolved profile (mirrors the
/// `active_profile_id.or(routed_profile_id)` resolution the call sites use);
/// `None` falls back to the session-key-derived profile inside
/// `upsert_background_task_agent` / `background_task_session_id`.
pub(crate) fn route_terminal_event_to_continuation_queue(
    event: &octos_agent::TerminalEvent,
    runtime_profile_id: Option<&str>,
) {
    default_agent_orchestrator()
        .route_terminal_event_to_continuation_queue(event, runtime_profile_id);
}

impl InProcessAgentOrchestrator {
    pub(crate) fn route_terminal_event_to_continuation_queue(
        &self,
        event: &octos_agent::TerminalEvent,
        runtime_profile_id: Option<&str>,
    ) {
        // #2054 settling does NOT live here (review round 2): this sink never
        // fires for `cancel` (which emits only `notify_change`) and its
        // once-per-task dedupe would swallow the owner's failed→complete
        // correction. The goal-ledger settle rides the change feed instead —
        // see `install_goal_task_row_settle_listener`.
        match &event.outcome {
            octos_agent::TerminalOutcome::Completed => {
                // Mirror the terminal agent record; the upsert's terminal
                // transition enqueues the autonomous ChildCompleted re-entry
                // under the resolved profile.
                if let Err(error) =
                    self.upsert_background_task_agent(&event.task, runtime_profile_id)
                {
                    tracing::warn!(task_id = %event.task.id, error = %error.message,
                    "terminal task mirror admission failed");
                }
            }
            octos_agent::TerminalOutcome::Failed(signal) => {
                // Synth-ack-as-prompt-selection: only the ack-emitted failures
                // get a recovery turn. The non-ack cases (the LLM already saw a
                // sibling error or a `[VALIDATION FAILED]` synchronous result)
                // are suppressed so we don't double-signal the model.
                if !event.synth_ack_emitted {
                    tracing::debug!(
                        task_id = %signal.task_id,
                        tool = %signal.tool_name,
                        "spawn_only failure terminal event suppressed (synth-ack never emitted; prompt selection)"
                    );
                    return;
                }
                let Some(session_id) = background_task_session_id(&event.task) else {
                    tracing::debug!(
                        task_id = %signal.task_id,
                        "spawn_only failure terminal event has no resolvable session; skipping recovery enqueue"
                    );
                    return;
                };
                // Resolve the profile the SAME way the success side does (the
                // threaded runtime profile, then the key-derived profile),
                // never the `_main` fallback for a profile-bearing session.
                let profile_id = runtime_profile_id
                    .filter(|profile| !profile.is_empty())
                    .or_else(|| session_id.profile_id())
                    .unwrap_or(MAIN_PROFILE_ID)
                    .to_owned();
                let outcome =
                    self.enqueue_spawn_only_failure_continuation(&session_id, &profile_id, signal);
                if outcome.is_duplicate() {
                    tracing::debug!(
                        session = %session_id,
                        task_id = %signal.task_id,
                        tool = %signal.tool_name,
                        "spawn_only failure recovery continuation suppressed (duplicate dedupe key)"
                    );
                } else {
                    tracing::info!(
                        session = %session_id,
                        task_id = %signal.task_id,
                        tool = %signal.tool_name,
                        profile = %profile_id,
                        "spawn_only failure recovery continuation queued (unified terminal sink)"
                    );
                }
            }
        }
    }
}

// "Workspace is known in-memory" predicate accepted by
// `due_loop_targets_with_filter` — aliased because the bare trait-object
// type trips `clippy::type_complexity`.
pub(super) type LoopRunnableFilter<'a> = dyn Fn(&SessionKey, &str) -> bool + 'a;

impl InProcessAgentOrchestrator {
    /// #1707 round 5 (board item #7, sink side B; round 3 = outer-loop 08:48
    /// rejection fix) — the idempotency gate the SHARED background-task sink
    /// ([`upsert_background_task_agent`]) calls before mirroring a terminal
    /// task into this runtime. Returns `true` (skip the upsert) when the
    /// child delivery mark derived with the SAME key the enqueue path would
    /// use (`child/<group>/<session>/<agent>`, group =
    /// `agent-group:<profile>:<session>:master` — the "master" parent default
    /// of the upsert path) carries the SAME status AND was SEEDED FROM THE
    /// STORE at boot — the durable proof a PREVIOUS runtime already delivered
    /// this exact verdict.
    ///
    /// The gate is provenance+status ONLY: no timestamp comparison (round 3
    /// removed the `terminal_ms` existence clause per outer-loop 08:48).
    /// Everything else passes through: non-terminal callers never reach here;
    /// marks created IN THIS PROCESS (first delivery, correction, /stop
    /// purge) never gate a later upsert — an idempotent same-status
    /// re-forward (e.g. the final_output mirror's re-upsert) still mirrors,
    /// because the gate exists to kill CROSS-RESTART replays, not
    /// same-lifetime refreshes; and status CORRECTIONS (mark carries a
    /// different status, #1707 round 3) still upsert.
    pub(crate) fn should_skip_stale_terminal_upsert(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        agent_id: &str,
        status: &str,
    ) -> bool {
        let state = self.state();
        let group_id = format!("agent-group:{profile_id}:{session_id}:master");
        let child_key = child_completed_dedupe_key(&group_id, &session_id.0, agent_id);
        state
            .delivered_child_marks
            .get(&child_key)
            .is_some_and(|mark| mark.seeded_from_store && mark.status == status)
    }

    /// #1707 round 7 (board item #12) — RECONCILIATION half of the stale-
    /// terminal gate's two-step split. When the gate suppresses the agent
    /// RECORD re-admission (a delivered mark from a previous runtime already
    /// covers this verdict), the group's scatter join is still re-evaluated:
    /// a crash window where the last child's `ChildCompleted` persisted but
    /// the paired `ScatterJoinComplete` did NOT (round-7 B4 residue) must be
    /// repaired here — the gate is exactly the path such a re-forward takes.
    ///
    /// Runs the same all-terminal sibling scan, join-key derivation, and
    /// `already_joined` check as the tail of
    /// [`enqueue_agent_terminal_continuations`], then enqueues through the
    /// SAME checked-persist helper. Without an existing roster record for
    /// this group (or with a non-terminal member) it is a no-op: the live
    /// upsert path owns first-time joins.
    ///
    /// #15 R12-2 — the parent is hard-wired to `master`: the ONLY caller is
    /// the background-task mirror's gated re-forward branch
    /// (`upsert_background_task_agent`), whose mirrored children all hang off
    /// the master agent. A future non-master scope must widen this signature
    /// AND the cohort filter together.
    pub(crate) fn reconcile_scatter_for_existing_group(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        workspace_scope: Option<&WorkspaceScope>,
    ) {
        let mut state = self.state();
        // #27 (round-4, #18 SF3) — retry site 2 (gated re-forward reconcile):
        // re-attempt any previously-failed scatter persist before deriving
        // this cohort's join, so a recovered store durably records it.
        retry_pending_unpersisted_scatters(&mut state);
        let group_id = format!("agent-group:{}:{}:master", profile_id, session_id);
        let siblings = state
            .agents
            .values()
            .filter(|candidate| {
                candidate.session_id == *session_id
                    && candidate.backend_kind != PEER_HANDOFF_BACKEND_KIND
                    && candidate.profile_id == profile_id
                    && candidate.parent_agent_id.as_deref() == Some("master")
                    && candidate.workspace_scope.as_ref() == workspace_scope
            })
            .cloned()
            .collect::<Vec<_>>();
        if siblings.len() < 2
            || !siblings
                .iter()
                .all(|candidate| is_agent_terminal_status(&candidate.status))
        {
            return;
        }
        let Some(agent) = siblings.first().cloned() else {
            return;
        };
        // #19 (round-4 B1) — cohort-scoped join state.
        join_scatter_cohort(&mut state, &agent, group_id, siblings.len());
    }

    /// #1707 round 5 (board item #7, /stop side A) — purge every PENDING
    /// `ChildCompleted` / `ScatterJoinComplete` continuation of a session
    /// whose owning turn was interrupted (Esc / `/stop` /
    /// `turn/interrupt`), tombstone them durably, and stamp the delivered
    /// marks so a same-process re-forward of the underlying terminal task
    /// does not re-enqueue them. Returns the number of items purged.
    ///
    /// Scope is DELIBERATELY narrow: `GoalContinue` / `GoalWrapUp` /
    /// `LoopFire` / `External(_)` have their own lifecycle (goal pausing,
    /// loop deletion, fleet outbox) and are NEVER touched here.
    ///
    /// Durable direction: the tombstone batch is checked and warned on
    /// failure — a restart replaying the purged items (duplicate
    /// notification) is the safe failure, silently dropping them is not.
    /// The in-memory purge + marks happen regardless so THIS process stops
    /// re-entering immediately.
    ///
    /// Selection is scoped to the FULL `(session, profile, workspace)`
    /// triple (#1707 round 5 codex round 2, board item #13): AppUI permits
    /// BARE wire session keys, so a same-named session under a DIFFERENT
    /// profile — or (with `appui.sessions_in_cwd`) the same profile+session
    /// rebound to a different project folder — leaves its own pending
    /// terminal items behind, and a bare-session-id purge would wipe those
    /// OTHER scope's undelivered child verdicts. `workspace` is normalized
    /// exactly like [`item_workspace`] (empty → `None`) so an unstamped
    /// item only matches a `None` purge and vice versa.
    ///
    /// #15 RA-2 — which registration paths intentionally remain UNSTAMPED
    /// (cwd derived from `output_files[0]`, usually `None`): the GATEWAY
    /// session-actor registration (`session_actor` keeps
    /// `bind_peer_supervised_task` — no workspace root is in scope there;
    /// RA-1) and rows persisted BEFORE #13r2 (the durable task store has no
    /// retroactive stamp). The WS per-turn `emit_staged` path is the only
    /// stamped producer.
    pub(crate) fn clear_pending_terminal_continuations_for_session(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        workspace: Option<&str>,
        reason: &str,
    ) -> usize {
        self.clear_terminal_continuations(session_id, profile_id, workspace, reason, false)
    }

    /// A revoked ingress grant is bound to the profile/session, not a cwd.
    /// Retire its terminal work in every workspace, including failure re-entry.
    pub(crate) fn clear_revoked_ingress_continuations(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
    ) -> usize {
        self.clear_terminal_continuations(
            session_id,
            profile_id,
            None,
            "session_ingress_revoked",
            true,
        )
    }

    fn clear_terminal_continuations(
        &self,
        session_id: &SessionKey,
        profile_id: &str,
        workspace: Option<&str>,
        reason: &str,
        all_workspaces: bool,
    ) -> usize {
        let mut state = self.state();
        let scope = match workspace.map(WorkspaceScope::from_argument).transpose() {
            Ok(scope) => scope.flatten(),
            Err(error) => {
                tracing::warn!(%error, "invalid workspace purge argument; nothing cleared");
                return 0;
            }
        };
        let workspace = scope.as_ref().map(WorkspaceScope::key);
        let targets: Vec<QueuedMasterContinuation> = state
            .continuations
            .pending_items()
            .chain(state.pending_unpersisted_scatters.values().filter(|retry| {
                state
                    .continuations
                    .pending_item(&retry.dedupe_key)
                    .is_none()
            }))
            .filter(|item| {
                item.session_id.as_str() == session_id.0
                    && item.profile_id.as_str() == profile_id
                    && (all_workspaces || item_workspace(item) == workspace)
                    && (matches!(
                        item.reason,
                        MasterContinuationReason::ChildCompleted
                            | MasterContinuationReason::ScatterJoinComplete
                    ) || (all_workspaces
                        && matches!(
                            &item.reason, MasterContinuationReason::External(kind)
                                if kind == "spawn_only_failure"
                        )))
            })
            .map(|item| (item.dedupe_key.clone(), item.clone()))
            .collect::<std::collections::HashMap<_, _>>()
            .into_values()
            .collect();
        // A stale retry may name a replaced item in another scope. Purge its
        // marker here, but only authoritative pending items (or true orphans)
        // above can nominate a scheduler item or durable key for cancellation.
        state.pending_unpersisted_scatters.retain(|_, item| {
            !(item.session_id.as_str() == session_id.0
                && item.profile_id.as_str() == profile_id
                && (all_workspaces || item_workspace(item) == workspace))
        });
        if targets.is_empty() {
            return 0;
        }
        let now = now_ms_u64();
        let mut entries: Vec<CoalescedTombstoneEntry> = Vec::with_capacity(targets.len());
        let mut purged = 0usize;
        for item in &targets {
            cancel_pending_continuation(&mut state, &item.dedupe_key);
            purged += 1;
            entries.push(CoalescedTombstoneEntry {
                group_id: item.group_id.as_str().to_owned(),
                continuation_id: item.dedupe_key.as_str().to_owned(),
                completed_at_ms: now,
                result: format!("discarded: {reason}"),
                // #26: legacy shape — the purge tombstones whatever revision
                // sits on the key, unconditionally (unchanged behavior).
                attempt: 0,
            });
            // Stamp the delivered mark so a same-process re-forward of the
            // terminal task (the idempotency gate aside, the enqueue path
            // itself consults these marks) does not re-enqueue what the user
            // just asked to stop.
            match &item.reason {
                MasterContinuationReason::ChildCompleted => {
                    if let Some(status) = item
                        .metadata
                        .get("status")
                        .filter(|status| !status.is_empty())
                    {
                        // #1707 round 6 (board item #11): NEVER regress an
                        // existing mark's revision — resetting it to 1 let a
                        // post-purge correction allocate a LOWER attempt than
                        // the unified `continuation_revisions` history, and a
                        // low-attempt write landing behind a higher-attempt
                        // tombstone is dropped by the upsert's rank gate while
                        // the in-memory mark advanced. `entry().or_insert*`
                        // preserves an existing revision; a key with no mark
                        // yet starts from the unified counter (or 1). The
                        // purge itself writes Completed TOMBSTONES, not queued
                        // re-persists, so `continuation_revisions` is left
                        // as-is.
                        let fallback_revision = state
                            .continuation_revisions
                            .get(item.dedupe_key.as_str())
                            .copied()
                            .unwrap_or(1);
                        let mark = state
                            .delivered_child_marks
                            .entry(item.dedupe_key.as_str().to_owned())
                            .or_insert_with(|| DeliveredChildMark {
                                status: status.clone(),
                                revision: fallback_revision,
                                // A /stop purge is THIS process's verdict —
                                // it must not gate later upserts like a
                                // store-seeded (pre-boot) mark would.
                                seeded_from_store: false,
                            });
                        mark.status = status.clone();
                        mark.seeded_from_store = false;
                    }
                }
                MasterContinuationReason::ScatterJoinComplete => {
                    let hash = scatter_cwd_hash(&item_workspace(item).map(str::to_owned));
                    let proof_key = scatter_proof_key(item.dedupe_key.as_str(), hash);
                    state
                        .delivered_scatter_marks
                        .insert(proof_key.clone(), "joined".to_owned());
                    state
                        .scatter_join_state
                        .entry(scatter_cohort_key(item.group_id.as_str(), hash))
                        .or_default()
                        .last_joined_key = Some(proof_key);
                }
                // Unreachable per the filter above; keep the match total so
                // a future reason variant compiles loudly here instead of
                // silently inheriting the purge.
                _ => {}
            }
        }
        if entries.is_empty() {
            return 0;
        }
        if let Some(store) = state.supervisor_store.as_ref() {
            // A failed batch is safe: a restart replays the purged items from
            // their still-Queued durable records (duplicate, not loss).
            if let Err(err) = store.record_continuations_coalesced(&entries) {
                tracing::warn!(
                    ?err,
                    session_key = %session_id.0,
                    count = entries.len(),
                    reason,
                    "/stop purge tombstone batch failed; the purged continuations may \
                     re-appear after a restart (safe direction — duplicate, not loss)"
                );
            }
        }
        if purged > 0 {
            tracing::info!(
                session_key = %session_id.0,
                profile_id,
                workspace = workspace.unwrap_or("none"),
                count = purged,
                reason,
                "/stop purged pending terminal continuations (tombstoned + marks stamped)"
            );
        }
        purged
    }
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct ScatterJoinState {
    pub(super) join_epoch: u64,
    pub(super) last_joined_key: Option<String>,
}

/// Persisted join keys and in-memory cohort keys must hash the same
/// optional workspace spelling.
pub(super) fn scatter_cwd_hash(cwd: &Option<String>) -> u64 {
    let mut cwd_hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(cwd, &mut cwd_hasher);
    std::hash::Hasher::finish(&cwd_hasher)
}

pub(super) fn scatter_scope_hash(scope: Option<&WorkspaceScope>) -> u64 {
    scatter_cwd_hash(&scope.map(|scope| scope.key().to_owned()))
}

// Only the hash in the runtime proof key changes. Parse from the right
// because group and session IDs may contain slashes.
pub(super) fn scatter_proof_key(key: &str, hash: u64) -> String {
    let Some((prefix, epoch)) = key.rsplit_once('/') else {
        return key.to_owned();
    };
    let Some((prefix, _)) = prefix.rsplit_once('/') else {
        return key.to_owned();
    };
    format!("{prefix}/{hash}/{epoch}")
}

// A peer can carry a child-session backend stamp. Its server-assigned
// role and tool label identify the peer.
pub(super) fn legacy_peer_workspace_provenance(child: &ChildAgentRecord) -> bool {
    match supervisor_metadata_str(&child.metadata, "backend_kind") {
        Some("task_supervisor:peer_handoff") => true,
        Some("spawn_child_session")
            if supervisor_metadata_str(&child.metadata, "role") == Some("background_task") =>
        {
            [
                child.label.as_deref(),
                supervisor_metadata_str(&child.metadata, "nickname"),
            ]
            .into_iter()
            .flatten()
            .any(|label| label == "peer_handoff" || label.starts_with("peer_handoff "))
        }
        _ => false,
    }
}

pub(super) fn persisted_child_scope(
    child: &ChildAgentRecord,
) -> std::io::Result<Option<WorkspaceScope>> {
    supervisor_metadata_str(&child.metadata, "workspace_scope")
        .map_or(Ok(None), WorkspaceScope::from_key)
}

pub(super) fn persisted_request_scope(
    record: &PendingContinuationRecord,
) -> std::io::Result<Option<WorkspaceScope>> {
    match supervisor_metadata_str(&record.metadata, "payload:workspace_scope") {
        Some(key) => WorkspaceScope::from_key(key),
        None => Ok(WorkspaceScope::from_raw(supervisor_metadata_str(
            &record.metadata,
            "payload:workspace",
        ))),
    }
}

/// Each workspace in a group advances its own join epoch.
pub(super) fn scatter_cohort_key(group_id: &str, cwd_hash: u64) -> String {
    format!("{group_id}#{cwd_hash}")
}

/// Only the final hash and epoch have fixed positions. An unreadable
/// hash falls back to the unscoped cohort.
pub(super) fn cwd_hash_from_join_key(join_key: &str) -> u64 {
    join_key
        .rsplit('/')
        .nth(1)
        .and_then(|segment| segment.parse::<u64>().ok())
        .unwrap_or_else(|| scatter_cwd_hash(&None))
}

pub(super) fn enqueue_due_loop_continuations(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    profile_id: &str,
    runtime_state: MasterContinuationRuntimeState,
    now: i64,
) -> usize {
    if !runtime_state.is_idle_eligible() {
        return 0;
    }

    let mut due = Vec::new();
    let mut updated_loops = Vec::new();
    for loop_record in state.loops.values_mut() {
        // A persisted due time can wake any active loop mode.
        if loop_record.status != "active"
            || loop_record.profile_id != profile_id
            || !session_controls_target(session_id, &loop_record.session_id)
            || loop_record.expires_at_ms <= now
        {
            continue;
        }
        let Some(next_run_at_ms) = loop_record.next_run_at_ms else {
            continue;
        };
        if next_run_at_ms > now {
            continue;
        }
        // Response-driven modes can omit an interval because the reply
        // supplies the next delay.
        if loop_record.mode == "fixed_interval" && loop_record.interval_seconds.is_none() {
            continue;
        }
        // A scheduled tick carries only creation-time authorization. Slash
        // commands may require a new user gesture.
        let runtime = loop_runtime_view(loop_record);
        let fire_context = LoopFireContext::idle()
            .with_slash_authorization(SlashCommandAuthorization::authorized_at_creation_only());
        match runtime.decide_fire(
            SystemTime::now(),
            LoopFireTrigger::ScheduledDue,
            fire_context,
        ) {
            LoopFireDecision::Fire(_plan) => {}
            LoopFireDecision::Denied(_)
            | LoopFireDecision::Exhausted { .. }
            | LoopFireDecision::WaitUntil(_) => {
                continue;
            }
        }
        // Resolve maintenance prompts at fire time so edits apply on the next tick.
        let (fire_prompt, fire_prompt_source) = if loop_record.mode == "maintenance" {
            let resolution = resolve_maintenance_prompt_at_fire_time();
            (resolution.prompt, Some(resolution.source))
        } else {
            (loop_record.prompt.clone(), None)
        };
        due.push(DueLoopFire {
            session_id: loop_record.session_id.clone(),
            profile_id: loop_record.profile_id.clone(),
            loop_id: loop_record.loop_id.clone(),
            prompt: fire_prompt,
            scheduled_for_ms: next_run_at_ms,
            prompt_source: fire_prompt_source,
        });
        loop_record.last_run_at_ms = Some(now);
        // Response-driven loops clear their due time until the reply supplies
        // a delay. Otherwise another tick could enqueue the same fire.
        if loop_record.mode == "fixed_interval" {
            if let Some(interval_seconds) = loop_record.interval_seconds {
                loop_record.next_run_at_ms = next_loop_run_at(now, interval_seconds);
            }
        } else {
            loop_record.next_run_at_ms = None;
        }
        loop_record.updated_at_ms = now;
        updated_loops.push(loop_record.clone());
    }

    for loop_record in &updated_loops {
        persist_loop_state(state, loop_record);
    }

    let mut queued = 0;
    for fire in due {
        let prompt_source_label = fire
            .prompt_source
            .map(maintenance_prompt_source_label)
            .unwrap_or("record");
        let loop_id_for_increment = fire.loop_id.clone();
        let continuation = MasterContinuationRequest::new(
            "coding-autonomy",
            fire.session_id.to_string(),
            fire.profile_id.clone(),
            MasterContinuationReason::LoopFire,
            SystemTime::now(),
        )
        // Manual and scheduled fires share a pending key. Including the
        // timestamp would let both enqueue for the same due moment.
        .with_dedupe_key(loop_fire_dedupe_key(
            "coding-autonomy",
            &fire.profile_id,
            &fire.loop_id,
        ))
        .with_loop_id(fire.loop_id)
        .with_metadata("prompt", fire.prompt)
        .with_metadata("prompt_source", prompt_source_label)
        .with_metadata("scheduled_for_ms", fire.scheduled_for_ms.to_string());
        let outcome = enqueue_and_persist_continuation(state, continuation);
        // A duplicate consumes no budget because it leaves the existing fire
        // pending without scheduling another turn.
        if outcome.queued().is_some() {
            let snapshot = state
                .loops
                .get_mut(&loop_id_for_increment)
                .map(|loop_record| {
                    loop_record.fires_used = loop_record.fires_used.saturating_add(1);
                    loop_record.clone()
                });
            if let Some(snapshot) = snapshot {
                persist_loop_state(state, &snapshot);
            }
            queued += 1;
        }
    }
    queued
}

pub(super) fn next_loop_run_at(now: i64, interval_seconds: u64) -> Option<i64> {
    i64::try_from(interval_seconds)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1_000))
        .and_then(|delay_ms| now.checked_add(delay_ms))
}

pub(super) fn ensure_loop_scope(
    loop_record: &AutonomyLoopRecord,
    requested_session_id: Option<&SessionKey>,
    profile_id: &str,
) -> Result<(), RpcError> {
    ensure_entity_scope(
        kinds::LOOP_POLICY_DENIED,
        "loop",
        ("loop_id", &loop_record.loop_id),
        &loop_record.profile_id,
        &loop_record.session_id,
        requested_session_id,
        profile_id,
    )
}

pub(super) fn cron_fire_request(
    target_session: &SessionKey,
    profile_id: &str,
    job_id: &str,
    scheduled_fire_at_ms: i64,
    message: &str,
    late: bool,
) -> MasterContinuationRequest {
    external_request(
        CRON_FIRE_GROUP,
        target_session.to_string(),
        profile_id.to_owned(),
        CRON_FIRE_EXTERNAL_KIND,
    )
    .with_metadata(CRON_FIRE_META_JOB_ID, job_id.to_owned())
    .with_metadata(CRON_FIRE_META_MESSAGE, message.to_owned())
    .with_metadata(CRON_FIRE_META_LATE, late.to_string())
    .with_dedupe_key(format!(
        "external/{CRON_FIRE_EXTERNAL_KIND}/{target_session}/{job_id}/{scheduled_fire_at_ms}"
    ))
}

pub(super) fn enqueue_and_persist_continuation(
    state: &mut AutonomyRuntimeState,
    request: MasterContinuationRequest,
) -> MasterContinuationEnqueueOutcome {
    let outcome = state.continuations.enqueue(request);
    if let MasterContinuationEnqueueOutcome::Queued(continuation) = &outcome {
        persist_continuation_queued(state, continuation);
    }
    outcome
}

/// Recheck the owner at drain time because its status can change while
/// work is queued.
pub(super) fn pending_continuation_is_schedulable(
    state: &AutonomyRuntimeState,
    item: &QueuedMasterContinuation,
) -> bool {
    match &item.reason {
        MasterContinuationReason::LoopFire => {
            let Some(loop_id) = item.loop_id.as_ref() else {
                return true;
            };
            let Some(loop_record) = state.loops.get(loop_id.as_str()) else {
                return false;
            };
            matches!(loop_record.status.as_str(), "active")
        }
        MasterContinuationReason::GoalContinue => {
            let session_key = SessionKey(item.session_id.as_str().to_owned());
            let Some(goal) = state.goals.get(&session_key) else {
                return false;
            };
            // Check identity before admitting wrap-ups. A replacement goal can
            // occupy the same session slot.
            if let Some(item_goal_id) = item.goal_id.as_ref() {
                if item_goal_id.as_str() != goal.goal_id {
                    return false;
                }
            }
            // Persisted GoalContinue entries with wrap-up metadata follow the
            // terminal-turn policy.
            if item.metadata.contains_key("wrap_up_prompt") || item.metadata.contains_key("wrap_up")
            {
                return matches!(goal.status.as_str(), "active" | "budget_limited");
            }
            matches!(goal.status.as_str(), "active")
        }
        MasterContinuationReason::GoalWrapUp => {
            let session_key = SessionKey(item.session_id.as_str().to_owned());
            let Some(goal) = state.goals.get(&session_key) else {
                return false;
            };
            if let Some(item_goal_id) = item.goal_id.as_ref() {
                if item_goal_id.as_str() != goal.goal_id {
                    return false;
                }
            }
            // Budget exhaustion still permits the final turn. A goal that has
            // since stopped must stay quiet.
            matches!(goal.status.as_str(), "active" | "budget_limited")
        }
        // A monitor can expire or be silenced between enqueue and drain.
        MasterContinuationReason::External(kind) if kind == MONITOR_FIRED_EXTERNAL_KIND => {
            match item.metadata.get(MONITOR_META_ID) {
                Some(monitor_id) => state
                    .monitors
                    .get(monitor_id)
                    .is_some_and(|record| record.status == "active"),
                None => true,
            }
        }
        _ => true,
    }
}

/// Completed outranks Queued on replay. A tombstone for paused
/// recurring work would also suppress its next enqueue after resume.
pub(super) fn stale_drop_should_tombstone(
    state: &AutonomyRuntimeState,
    item: &QueuedMasterContinuation,
) -> bool {
    match &item.reason {
        MasterContinuationReason::LoopFire => {
            let Some(loop_id) = item.loop_id.as_ref() else {
                return false;
            };
            // Deleted loops can retain a record in the loop map.
            match state.loops.get(loop_id.as_str()) {
                None => true,
                Some(loop_record) => loop_record.status == "deleted",
            }
        }
        MasterContinuationReason::GoalContinue | MasterContinuationReason::GoalWrapUp => {
            let session_key = SessionKey(item.session_id.as_str().to_owned());
            let Some(goal) = state.goals.get(&session_key) else {
                return true;
            };
            if let Some(item_goal_id) = item.goal_id.as_ref() {
                if item_goal_id.as_str() != goal.goal_id {
                    return true;
                }
            }
            // Admission and disposal share the state lock. Tombstone the refused
            // wrap-up so resuming the goal cannot revive it after restart.
            let is_wrap_up = matches!(item.reason, MasterContinuationReason::GoalWrapUp)
                || item.metadata.contains_key("wrap_up_prompt")
                || item.metadata.contains_key("wrap_up");
            if is_wrap_up {
                return !matches!(goal.status.as_str(), "active" | "budget_limited");
            }
            // Resuming this goal can reuse the same continuation key.
            false
        }
        _ => false,
    }
}

pub(super) fn enqueue_due_goal_continuations(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    profile_id: &str,
    runtime_state: MasterContinuationRuntimeState,
    now: i64,
) -> usize {
    if !runtime_state.is_idle_eligible() {
        return 0;
    }
    // A loop tick can also drain goal work for this session. Every enqueue
    // path must honor the in-flight goal marker.
    if in_flight_marker_is_held(state, session_id) {
        return 0;
    }
    let Some(goal) = state.goals.get(session_id).cloned() else {
        return 0;
    };
    if goal.profile_id != profile_id {
        return 0;
    }
    // The session actor reaches this drain only when no turn is active.
    let idle_state = GoalRuntimeIdleState::idle();
    let now_system = system_time_from_ms(now).unwrap_or_else(SystemTime::now);
    if !goal_policy_allows_fire(&goal, idle_state, now_system, now) {
        return 0;
    }
    match enqueue_goal_continuation_with_idle(state, session_id, profile_id, &goal, idle_state) {
        Some(MasterContinuationEnqueueOutcome::Queued(_)) => 1,
        _ => 0,
    }
}

pub(super) fn enqueue_goal_continuation(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    profile_id: &str,
    goal: &AutonomyGoalRecord,
) -> Option<MasterContinuationEnqueueOutcome> {
    enqueue_goal_continuation_with_idle(
        state,
        session_id,
        profile_id,
        goal,
        GoalRuntimeIdleState::idle(),
    )
}

/// All goal enqueue paths share the runtime's idle policy and the
/// orchestrator's hourly cap.
pub(super) fn enqueue_goal_continuation_with_idle(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    profile_id: &str,
    goal: &AutonomyGoalRecord,
    idle_state: GoalRuntimeIdleState,
) -> Option<MasterContinuationEnqueueOutcome> {
    let now_system = SystemTime::now();
    let now = now_ms();
    if !goal_policy_allows_fire(goal, idle_state, now_system, now) {
        return None;
    }
    let continuation = MasterContinuationRequest::new(
        "coding-autonomy-goal",
        session_id.to_string(),
        profile_id.to_owned(),
        MasterContinuationReason::GoalContinue,
        now_system,
    )
    .with_goal_id(goal.goal_id.clone())
    .with_metadata("objective", goal.objective.clone())
    .with_metadata("status", goal.status.clone());
    Some(enqueue_and_persist_continuation(state, continuation))
}

/// Estimate a turn allowance from the token budget for the runtime's
/// continuation-count limit.
pub(super) fn goal_total_continuation_budget(goal: &AutonomyGoalRecord) -> u32 {
    const TOKENS_PER_TURN_ESTIMATE: u64 = 2_500;
    if goal.token_budget == 0 {
        return 0;
    }
    goal.token_budget
        .div_ceil(TOKENS_PER_TURN_ESTIMATE)
        .min(u32::MAX as u64) as u32
}

/// A stop tombstone may lack payload after a failed first write. Match
/// its reserved key against a child in the same group.
pub(super) fn is_bare_completed_scatter(
    record: &PendingContinuationRecord,
    snapshot: &SupervisorState,
) -> bool {
    if record.status != ContinuationStatus::Completed
        || !record.group_id.starts_with("agent-group:")
    {
        return false;
    }
    snapshot.children.values().any(|child| {
        if child.group_id != record.group_id {
            return false;
        }
        let Some(session) = supervisor_metadata_str(&child.metadata, "session_id") else {
            return false;
        };
        let Some(profile) =
            supervisor_metadata_str(&child.metadata, "profile_id").or(child.profile_id.as_deref())
        else {
            return false;
        };
        let prefix = format!("scatter_join/{}/{session}/{profile}/", record.group_id);
        let Some((hash, epoch)) = record
            .continuation_id
            .strip_prefix(&prefix)
            .and_then(|suffix| suffix.split_once('/'))
        else {
            return false;
        };
        [hash, epoch].iter().all(|part| {
            part.bytes().all(|byte| byte.is_ascii_digit()) && part.parse::<u64>().is_ok()
        })
    })
}

/// Claimed carriers may still own folded reports. Completed carriers
/// have already delivered theirs.
pub(super) fn durable_correction_carrier_metadata(
    snapshot: &SupervisorState,
    agent: &AutonomyAgentRecord,
    group_id: &str,
    child_key: &str,
) -> std::io::Result<Option<std::collections::BTreeMap<String, String>>> {
    for record in snapshot.continuations.values() {
        if record.status == ContinuationStatus::Completed || record.continuation_id != child_key {
            continue;
        }
        let Some(request) = master_continuation_request_from_persisted(record) else {
            continue;
        };
        if request.session_id.as_str() != agent.session_id.0
            || request.profile_id.as_str() != agent.profile_id
            || request.group_id.as_str() != group_id
            || !matches!(
                request.reason,
                MasterContinuationReason::ChildCompleted
                    | MasterContinuationReason::ScatterJoinComplete
            )
            || !request.metadata.contains_key("coalesced_child_ids")
            || persisted_request_scope(record)? != agent.workspace_scope
        {
            continue;
        }
        return Ok(Some(request.metadata));
    }
    Ok(None)
}

pub(super) fn is_terminal_kind_continuation(item: &QueuedMasterContinuation) -> bool {
    matches!(
        item.reason,
        MasterContinuationReason::ChildCompleted | MasterContinuationReason::ScatterJoinComplete
    )
}

/// Fold terminal reports into one delivery for the carrier's session,
/// profile, group and workspace. Other scopes drain separately.
pub(super) fn coalesce_terminal_continuations(
    state: &mut AutonomyRuntimeState,
    session_id: &SessionKey,
    profile_id: &str,
    kept: &mut Vec<QueuedMasterContinuation>,
) {
    if !kept.iter().any(is_terminal_kind_continuation) {
        return;
    }
    let carrier_pos = kept
        .iter()
        .position(|item| item.reason == MasterContinuationReason::ScatterJoinComplete)
        .or_else(|| kept.iter().position(is_terminal_kind_continuation))
        .expect("terminal item present");
    let carrier_group = kept[carrier_pos].group_id.as_str().to_owned();
    let carrier_workspace = item_workspace(&kept[carrier_pos]).map(str::to_owned);
    let same_scope = |item: &QueuedMasterContinuation| {
        is_terminal_kind_continuation(item)
            && item.group_id.as_str() == carrier_group.as_str()
            && item_workspace(item) == carrier_workspace.as_deref()
    };
    // Keep a single child's completion and scatter as two deliveries.
    // Folding starts with multiple child reports.
    let child_reports = kept
        .iter()
        .filter(|item| item.reason == MasterContinuationReason::ChildCompleted && same_scope(item))
        .count()
        + state.continuations.pending_child_completed_count_for_scope(
            &session_id.to_string(),
            profile_id,
            carrier_group.as_str(),
            carrier_workspace.as_deref(),
        );
    if child_reports < 2 {
        return;
    }
    let extras = state.continuations.take_pending_terminal_for_scope(
        &session_id.to_string(),
        profile_id,
        carrier_group.as_str(),
        carrier_workspace.as_deref(),
        |item| {
            !state
                .pending_unpersisted_scatters
                .contains_key(item.dedupe_key.as_str())
        },
    );
    // Taking extras removes them from the scheduler. An aborted fold must
    // restore them without spending a redelivery attempt.
    let requeue_taken = |state: &mut AutonomyRuntimeState, items: Vec<QueuedMasterContinuation>| {
        for item in items {
            state.continuations.requeue_taken(item);
        }
    };
    let mut batch: Vec<QueuedMasterContinuation> = Vec::new();
    let mut others: Vec<QueuedMasterContinuation> = Vec::new();
    let mut primary_slot: Option<usize> = None;
    for item in kept.drain(..) {
        if same_scope(&item) {
            if primary_slot.is_none() {
                primary_slot = Some(others.len());
            }
            batch.push(item);
        } else {
            others.push(item);
        }
    }
    batch.extend(extras);
    let slot = primary_slot.unwrap_or(0);
    if batch.len() < 2 {
        let mut rest = batch;
        if let Some(only) = rest.pop() {
            others.insert(slot, only);
        }
        requeue_taken(state, rest);
        *kept = others;
        return;
    }
    // The latest scatter carries the current terminal roster. An older
    // carrier would present a superseded epoch to the master.
    let primary_idx = batch
        .iter()
        .enumerate()
        .filter(|(_, item)| item.reason == MasterContinuationReason::ScatterJoinComplete)
        .max_by_key(|(_, item)| item.sequence)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let mut primary = batch.remove(primary_idx);
    let now = now_ms_u64();
    // Persist the fold generation with its payload. The event ID uses the
    // revision shared with status corrections.
    let generation: u64 = primary
        .metadata
        .get("coalesce_generation")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_add(1);
    let original_metadata = primary.metadata.clone();
    // Preserve the latest correction separately because the bounded
    // display can omit both its control row and its child report.
    let correction_note = std::iter::once(&primary)
        .chain(batch.iter())
        .filter_map(|item| {
            item.metadata
                .get("coalesced_correction_note")
                .map(|note| (item.sequence, note))
        })
        .max_by_key(|(sequence, _)| *sequence)
        .map(|(_, note)| note.clone());
    if let Some(note) = correction_note {
        primary
            .metadata
            .insert("coalesced_correction_note".into(), note);
    }
    let mut lines = Vec::<CoalescedRow>::new();
    let mut inherited_lines = std::collections::HashMap::new();
    let mut counted_children = std::collections::HashSet::new();
    let mut omitted_children = 0usize;
    let mut omitted = 0usize;
    // Merge overlapping carriers by maximum row multiplicity so repeated
    // observations survive. Omitted rows have no identity left to match.
    let mut ids_truncated = false;
    let mut children_truncated = false;
    for item in std::iter::once(&primary).chain(batch.iter()) {
        let mut carrier_lines = std::collections::HashMap::new();
        for row in coalesced_rows(&item.metadata) {
            let key = (row.text.clone(), row.child);
            let count = carrier_lines.entry(key.clone()).or_insert(0usize);
            *count += 1;
            let inherited = inherited_lines.entry(key).or_insert(0usize);
            if *count > *inherited {
                *inherited = *count;
                lines.push(row);
            }
        }
        if let Some(ids) = item.metadata.get("coalesced_child_ids") {
            counted_children.extend(
                ids.split(',')
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned),
            );
        }
        omitted_children =
            omitted_children.saturating_add(coalesced_omitted_children(&item.metadata));
        omitted = omitted.saturating_add(
            item.metadata
                .get("omitted_summary_count")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0),
        );
        ids_truncated |= item
            .metadata
            .get("coalesced_child_ids_truncated")
            .is_some_and(|v| v == "true");
        children_truncated |= item
            .metadata
            .get("coalesced_children_truncated")
            .is_some_and(|v| v == "true");
    }
    let mut rendered: usize = lines.iter().map(|row| row.text.len()).sum();
    let mut folded_keys = Vec::new();
    for item in &batch {
        match item.reason {
            MasterContinuationReason::ScatterJoinComplete => {
                let join_key = item.dedupe_key.as_str();
                let join_key_short = join_key.strip_prefix("scatter_join/").unwrap_or(join_key);
                lines.push(CoalescedRow {
                    text: format!("{join_key_short} [scatter_join joined] [group {group}] [workspace {workspace}]",
                        group = item.group_id.as_str(), workspace = item_workspace(item).unwrap_or("none")),
                    child: false,
                });
            }
            MasterContinuationReason::ChildCompleted => {
                let child = item
                    .child_agent_id
                    .as_ref()
                    .map(|id| id.as_str())
                    .unwrap_or_else(|| item.group_id.as_str());
                counted_children.insert(child.to_owned());
                let status = item
                    .metadata
                    .get("status")
                    .map(String::as_str)
                    .unwrap_or_default();
                let skeleton = format!(
                    "{child} [{reason} {status}] [group {group}] [workspace {workspace}]",
                    reason = master_continuation_reason_wire_name(&item.reason),
                    group = item.group_id.as_str(),
                    workspace = item_workspace(item).unwrap_or("none")
                );
                let summary: String = item
                    .metadata
                    .get("summary")
                    .map(|text| text.chars().take(COALESCED_CHILD_SUMMARY_CHARS).collect())
                    .unwrap_or_default();
                let text = if summary.is_empty() {
                    skeleton
                } else if rendered + skeleton.len() + 1 + summary.len()
                    <= COALESCED_CHILDREN_MAX_CHARS
                {
                    rendered += skeleton.len() + 1 + summary.len();
                    format!("{skeleton} {summary}")
                } else {
                    omitted += 1;
                    skeleton
                };
                lines.push(CoalescedRow { text, child: true });
            }
            _ => {}
        }
        folded_keys.push(item.dedupe_key.as_str().to_owned());
    }
    if ids_truncated {
        primary
            .metadata
            .insert("coalesced_child_ids_truncated".into(), "true".into());
    }
    if children_truncated {
        primary
            .metadata
            .insert("coalesced_children_truncated".into(), "true".into());
    }
    store_coalesced_rows(&mut primary.metadata, lines, omitted_children);
    store_coalesced_ids(&mut primary.metadata, counted_children);
    let folded = primary.metadata["coalesced_count"].clone();
    primary
        .metadata
        .insert("coalesce_generation".into(), generation.to_string());
    if omitted > 0 {
        primary
            .metadata
            .insert("omitted_summary_count".into(), omitted.to_string());
    } else {
        primary.metadata.remove("omitted_summary_count");
    }
    // Persist the merged carrier before tombstoning extras. If the write fails,
    // restore the original items while each still has its own durable record.
    if state.supervisor_store.is_some()
        && let Err(err) = persist_continuation_coalesced_checked(state, &primary)
    {
        tracing::warn!(
            ?err,
            session_key = %session_id.0,
            profile_id = %profile_id,
            carrier = %primary.dedupe_key.as_str(),
            folded,
            "coalesced-carrier persist failed; aborting the fold and delivering \
             the batch as-is (no extras were tombstoned)"
        );
        primary.metadata = original_metadata;
        others.insert(slot, primary);
        requeue_taken(state, batch);
        *kept = others;
        return;
    }
    for item in &batch {
        retire_scatter_retry(state, item);
    }
    retire_scatter_retry(state, &primary);
    if let Some(store) = state.supervisor_store.as_ref() {
        let result = format!("coalesced into {}", primary.dedupe_key.as_str());
        let entries: Vec<CoalescedTombstoneEntry> = folded_keys
            .iter()
            .map(|key| CoalescedTombstoneEntry {
                group_id: carrier_group.clone(),
                continuation_id: key.clone(),
                completed_at_ms: now,
                result: result.clone(),
                // Attempt zero retires the folded key across revisions once the
                // carrier owns its payload.
                attempt: 0,
            })
            .collect();
        if let Err(err) = store.record_continuations_coalesced(&entries) {
            tracing::warn!(
                ?err,
                session_key = %session_id.0,
                profile_id = %profile_id,
                carrier = %primary.dedupe_key.as_str(),
                count = entries.len(),
                "folded-extra tombstone batch failed; the extras may re-appear \
                 after a restart (safe direction — duplicate, not loss)"
            );
        }
    }
    tracing::info!(
        session_key = %session_id.0,
        profile_id = %profile_id,
        carrier = %primary.dedupe_key.as_str(),
        folded,
        "coalesced terminal child continuations into one master re-entry"
    );
    // The carrier has left the queue. Stamp the delivered copy so its
    // lifecycle events match the revision now in storage.
    primary.persisted_attempt = primary.persisted_attempt.max(
        u32::try_from(
            state
                .continuation_revisions
                .get(primary.dedupe_key.as_str())
                .copied()
                .unwrap_or(0),
        )
        .unwrap_or(u32::MAX),
    );
    others.insert(slot, primary);
    *kept = others;
}

/// Persist a queued child-terminal record at `attempt` and, once it is
/// durable, publish the delivered mark. A failed persist or a duplicate leaves
/// the mark unchanged so a later re-forward retries.
pub(super) fn commit_child_terminal(
    state: &mut AutonomyRuntimeState,
    agent: &AutonomyAgentRecord,
    child_key: &str,
    outcome: &MasterContinuationEnqueueOutcome,
    attempt: u32,
    correction: bool,
) {
    let MasterContinuationEnqueueOutcome::Queued(continuation) = outcome else {
        if correction {
            tracing::warn!(
                agent_id = %agent.agent_id,
                status = %agent.status,
                attempt,
                "terminal-status correction collapsed as Duplicate after \
                 payload replacement; the mark stays at the old status"
            );
        }
        return;
    };
    if let Err(err) = persist_continuation_queued_with_attempt(state, continuation, attempt) {
        tracing::warn!(
            ?err,
            agent_id = %agent.agent_id,
            status = %agent.status,
            attempt,
            correction,
            "child terminal persist failed; the mark stays unchanged so a \
             later re-forward retries"
        );
        return;
    }
    state
        .continuation_revisions
        .insert(child_key.to_owned(), u64::from(attempt));
    state.delivered_child_marks.insert(
        child_key.to_owned(),
        DeliveredChildMark {
            status: agent.status.clone(),
            revision: u64::from(attempt),
            seeded_from_store: false,
        },
    );
}

pub(super) fn enqueue_agent_terminal_continuations(
    state: &mut AutonomyRuntimeState,
    agent: &AutonomyAgentRecord,
) {
    // A pending duplicate cannot recreate a missing durable write. Retry
    // outstanding writes when another child reports.
    retry_pending_unpersisted_scatters(state);
    // Closing a peer ends its lifetime. Its per-turn results already
    // reached the master through the peer round gate.
    let is_peer = agent.backend_kind == PEER_HANDOFF_BACKEND_KIND;
    if is_peer && matches!(agent.status.as_str(), "completed" | "closed") {
        persist_agent_terminal(state, agent);
        return;
    }
    let group_id = agent_continuation_group_id(agent);
    let child_key = child_completed_dedupe_key(&group_id, &agent.session_id.0, &agent.agent_id);
    let prior_mark = state.delivered_child_marks.get(&child_key).cloned();
    match &prior_mark {
        Some(mark) if mark.status == agent.status => {
            // The child and scatter persist independently. A delivered child
            // can still trigger recovery of a missing join.
            tracing::debug!(
                agent_id = %agent.agent_id,
                status = %agent.status,
                "child terminal mark already delivered; skipping only the \
                 ChildCompleted re-enqueue (scatter join still evaluated)"
            );
        }
        Some(_mark) => {
            // Corrections and folds share one event-ID namespace. Advance the mark
            // after enqueue and persistence so a failed correction remains retryable.
            let revision = next_continuation_attempt(state, &child_key);
            let mut child = build_child_terminal_request(agent, &group_id, &child_key);
            // A claimed carrier has left the queue. Recover its undelivered folded
            // siblings from the durable record for the same scope.
            let carrier_scope = |pending: &QueuedMasterContinuation| {
                pending.session_id.as_str() == agent.session_id.0.as_str()
                    && pending.profile_id.as_str() == agent.profile_id.as_str()
                    && matches!(
                        pending.reason,
                        MasterContinuationReason::ChildCompleted
                            | MasterContinuationReason::ScatterJoinComplete
                    )
                    && pending.group_id.as_str() == group_id.as_str()
                    && item_workspace(pending)
                        == agent.workspace_scope.as_ref().map(WorkspaceScope::key)
            };
            let mut carried_coalesced = state
                .continuations
                .pending_items()
                .find(|pending| {
                    pending.dedupe_key.as_str() == child_key
                        && carrier_scope(pending)
                        && pending.metadata.contains_key("coalesced_child_ids")
                })
                .map(|pending| pending.metadata.clone());
            if carried_coalesced.is_none()
                && let Some(store) = state.supervisor_store.as_ref()
            {
                let snapshot = store.load_state();
                match snapshot.and_then(|snapshot| {
                    durable_correction_carrier_metadata(&snapshot, agent, &group_id, &child_key)
                }) {
                    Ok(metadata) => carried_coalesced = metadata,
                    Err(err) => {
                        tracing::warn!(?err, agent_id = %agent.agent_id,
                                "deferring correction until its executing carrier metadata can be recovered");
                        return;
                    }
                }
            }
            if let Some(carried) = carried_coalesced {
                for key in COALESCED_METADATA_KEYS {
                    if let Some(value) = carried.get(*key) {
                        child = child.with_metadata(*key, value.clone());
                    }
                }
                let note = format!(
                    "carrier child {child_key} verdict corrected: {}",
                    agent.status
                );
                let mut rows = coalesced_rows(&carried);
                rows.push(CoalescedRow {
                    text: note.clone(),
                    child: false,
                });
                store_coalesced_rows(
                    &mut child.metadata,
                    rows,
                    coalesced_omitted_children(&carried),
                );
                let ids = carried
                    .get("coalesced_child_ids")
                    .into_iter()
                    .flat_map(|ids| {
                        ids.split(',')
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned)
                    })
                    .collect();
                store_coalesced_ids(&mut child.metadata, ids);
                // A correction must remain visible even when its row does not fit.
                child = child.with_metadata("coalesced_correction_note", note);
            }
            let outcome = state.continuations.replace_pending_payload(child);
            commit_child_terminal(state, agent, &child_key, &outcome, revision, true);
            persist_agent_terminal(state, agent);
        }
        None => {
            // First delivery establishes the revision floor for later corrections.
            // Publish the mark only once its record is durable.
            let attempt = next_continuation_attempt(state, &child_key);
            let child = build_child_terminal_request(agent, &group_id, &child_key);
            let outcome = state.continuations.enqueue(child);
            commit_child_terminal(state, agent, &child_key, &outcome, attempt, false);
            persist_agent_terminal(state, agent);
        }
    }
    // Abnormal peer closure can produce a child diagnostic but never
    // counts toward a spawn join.
    if is_peer {
        return;
    }

    // The same wire session can serve different workspaces. Only members
    // of this roster count toward its join.
    let siblings = state
        .agents
        .values()
        .filter(|candidate| {
            candidate.session_id == agent.session_id
                && candidate.backend_kind != PEER_HANDOFF_BACKEND_KIND
                && candidate.profile_id == agent.profile_id
                && candidate.parent_agent_id == agent.parent_agent_id
                && candidate.workspace_scope == agent.workspace_scope
        })
        .collect::<Vec<_>>();
    // A singleton already delivers its result through its child notification.
    if siblings.len() < 2
        || !siblings
            .iter()
            .all(|candidate| is_agent_terminal_status(&candidate.status))
    {
        return;
    }
    // Identify a join by its admission epoch. Changes to summary metadata
    // or the reported count must not trigger another delivery.
    let group_id = agent_continuation_group_id(agent);
    // Live delivery and restore use the same checked write so both
    // establish the same durable proof.
    join_scatter_cohort(state, agent, group_id, siblings.len());
}

/// Join a terminal sibling cohort unless the join for its current admission
/// epoch was already delivered. The join key is identified by that epoch, so
/// changes to summary metadata or the reported count never re-deliver.
pub(super) fn join_scatter_cohort(
    state: &mut AutonomyRuntimeState,
    agent: &AutonomyAgentRecord,
    group_id: String,
    terminal_children: usize,
) {
    let cwd_hash = scatter_scope_hash(agent.workspace_scope.as_ref());
    let join_group_key = scatter_cohort_key(group_id.as_str(), cwd_hash);
    let join_epoch = state
        .scatter_join_state
        .get(&join_group_key)
        .map(|join_state| join_state.join_epoch)
        .unwrap_or(0);
    let join_key = format!(
        "scatter_join/{group}/{session}/{profile}/{cwd_hash}/{epoch}",
        group = group_id.as_str(),
        session = agent.session_id.0,
        profile = agent.profile_id,
        cwd_hash = cwd_hash,
        epoch = join_epoch,
    );
    let already_joined = state
        .scatter_join_state
        .get(&join_group_key)
        .is_some_and(|join_state| join_state.last_joined_key.as_deref() == Some(join_key.as_str()))
        || state.delivered_scatter_marks.contains_key(&join_key);
    if already_joined {
        return;
    }
    // Publish join marks only after the scatter is durable. A failed write
    // must remain eligible for retry or restart reconciliation.
    let scatter = MasterContinuationRequest::new(
        group_id,
        agent.session_id.to_string(),
        agent.profile_id.clone(),
        MasterContinuationReason::ScatterJoinComplete,
        SystemTime::now(),
    )
    .with_dedupe_key(join_key.clone())
    .with_metadata(
        "parent_agent_id",
        agent
            .parent_agent_id
            .clone()
            .unwrap_or_else(|| "master".to_owned()),
    )
    .with_metadata("terminal_children", terminal_children.to_string());
    let scatter = match agent.cwd.as_deref().filter(|value| !value.is_empty()) {
        Some(cwd) => scatter.with_metadata("workspace", cwd.to_owned()),
        None => scatter,
    };
    let scatter = match agent.workspace_scope.as_ref() {
        Some(scope) => scatter.with_metadata("workspace_scope", scope.key().to_owned()),
        None => scatter,
    };
    let scatter_outcome = state.continuations.enqueue(scatter);
    let continuation = match &scatter_outcome {
        MasterContinuationEnqueueOutcome::Queued(continuation) => continuation.clone(),
        MasterContinuationEnqueueOutcome::Duplicate { .. } => {
            persist_pending_scatter(state, &join_key, true);
            return;
        }
    };
    if state.supervisor_store.is_some() {
        // A stop can tombstone a key after its first write fails. Rebuilding
        // that key must still honor the tombstone.
        state
            .pending_unpersisted_scatters
            .insert(join_key.clone(), continuation);
        persist_pending_scatter(state, &join_key, false);
    } else {
        let attempt = next_continuation_attempt(state, &join_key);
        advance_scatter_marks_after_persist(state, &join_group_key, &join_key, join_epoch, attempt);
    }
}

pub(super) fn advance_scatter_marks_after_persist(
    state: &mut AutonomyRuntimeState,
    join_group_key: &str,
    join_key: &str,
    join_epoch: u64,
    attempt: u32,
) {
    state
        .continuation_revisions
        .insert(join_key.to_owned(), u64::from(attempt));
    let proof_key = scatter_proof_key(
        join_key,
        join_group_key
            .rsplit_once('#')
            .and_then(|(_, hash)| hash.parse().ok())
            .unwrap_or_else(|| cwd_hash_from_join_key(join_key)),
    );
    let join_state = state
        .scatter_join_state
        .entry(join_group_key.to_owned())
        .or_default();
    // An older pending write can finish after the cohort advances. Keep
    // the newest epoch paired with its own proof key.
    if join_epoch >= join_state.join_epoch {
        join_state.join_epoch = join_epoch;
        join_state.last_joined_key = Some(proof_key.clone());
    }
    // A durable child notification alone cannot establish that its scatter
    // was written.
    state
        .delivered_scatter_marks
        .insert(proof_key, "joined".to_owned());
}

/// Reconcile after restoring the roster, delivery marks and pending
/// queue so replayed joins deduplicate against rebuilt ones.
pub(super) fn reconcile_missing_scatters_on_restore(state: &mut AutonomyRuntimeState) {
    if state.supervisor_store.is_none() {
        return;
    }
    // Match the live sibling scope and visit cohorts in sorted order so
    // repeated boots reproduce delivery order.
    type ScatterCohortKey = (String, String, String, Option<String>, Option<String>);
    let mut cohorts: std::collections::BTreeMap<ScatterCohortKey, Vec<AutonomyAgentRecord>> =
        std::collections::BTreeMap::new();
    for agent in state.agents.values() {
        let group_id = agent_continuation_group_id(agent);
        if !group_id.starts_with("agent-group:") || agent.backend_kind == PEER_HANDOFF_BACKEND_KIND
        {
            continue;
        }
        cohorts
            .entry((
                group_id,
                agent.session_id.0.clone(),
                agent.profile_id.clone(),
                agent
                    .workspace_scope
                    .as_ref()
                    .map(|scope| scope.key().to_owned()),
                agent.parent_agent_id.clone(),
            ))
            .or_default()
            .push(agent.clone());
    }
    for ((group_id, _session, _profile, _cwd, _parent), siblings) in cohorts {
        if siblings.len() < 2
            || !siblings
                .iter()
                .all(|candidate| is_agent_terminal_status(&candidate.status))
        {
            continue;
        }
        let Some(agent) = siblings.first().cloned() else {
            continue;
        };
        // Each workspace in a shared group must rebuild with its own epoch.
        join_scatter_cohort(state, &agent, group_id, siblings.len());
    }
}

/// The scheduler owns delivery. A failed-write entry applies only to
/// the same queued item.
pub(super) fn retire_scatter_retry(
    state: &mut AutonomyRuntimeState,
    item: &QueuedMasterContinuation,
) {
    if state
        .pending_unpersisted_scatters
        .get(item.dedupe_key.as_str())
        .is_some_and(|retry| retry.id == item.id)
    {
        state
            .pending_unpersisted_scatters
            .remove(item.dedupe_key.as_str());
    }
}

pub(super) fn cancel_pending_continuation(
    state: &mut AutonomyRuntimeState,
    key: &MasterContinuationDedupeKey,
) -> Option<QueuedMasterContinuation> {
    state.pending_unpersisted_scatters.remove(key.as_str());
    state.continuations.cancel(key)
}

pub(super) fn retry_pending_unpersisted_scatters(state: &mut AutonomyRuntimeState) {
    let mut keys: Vec<_> = state.pending_unpersisted_scatters.keys().cloned().collect();
    keys.sort();
    for key in keys {
        persist_pending_scatter(state, &key, true);
    }
}

pub(super) fn persist_pending_scatter(
    state: &mut AutonomyRuntimeState,
    join_key: &str,
    _is_retry: bool,
) {
    let Some(retry) = state.pending_unpersisted_scatters.get(join_key) else {
        return;
    };
    let key = retry.dedupe_key.clone();
    let Some(item) = state
        .continuations
        .pending_item(&key)
        .filter(|item| {
            item.id == retry.id && item.reason == MasterContinuationReason::ScatterJoinComplete
        })
        .cloned()
    else {
        state.pending_unpersisted_scatters.remove(join_key);
        return;
    };
    let Some(store) = state.supervisor_store.as_ref() else {
        return;
    };
    let attempt = next_continuation_attempt(state, join_key);
    let outcome = store
        .record_continuation_queued_if_not_completed(queued_continuation_record(&item, attempt));
    let hash = scatter_cwd_hash(&item_workspace(&item).map(str::to_owned));
    let cohort = scatter_cohort_key(item.group_id.as_str(), hash);
    let epoch = join_key
        .rsplit('/')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    match outcome {
        Ok(ContinuationQueueOutcome::Written(_)) => {
            state.continuations.stamp_persisted_attempt(&key, attempt);
            advance_scatter_marks_after_persist(state, &cohort, join_key, epoch, attempt);
            retire_scatter_retry(state, &item);
        }
        Ok(ContinuationQueueOutcome::AlreadyCompleted(record)) => {
            cancel_pending_continuation(state, &key);
            let revision = state
                .continuation_revisions
                .entry(join_key.to_owned())
                .or_default();
            *revision = (*revision).max(u64::from(record.attempt));
            let proof = scatter_proof_key(join_key, hash);
            state
                .delivered_scatter_marks
                .insert(proof.clone(), "joined".into());
            let joined = state.scatter_join_state.entry(cohort).or_default();
            if epoch >= joined.join_epoch {
                joined.join_epoch = epoch;
                joined.last_joined_key = Some(proof);
            }
        }
        Err(error) => {
            tracing::warn!(%error, join_key, "scatter retry failed; retaining pending ownership until storage recovers");
        }
    }
}

/// Folds and status corrections share a continuation's event-ID
/// namespace and must allocate attempts from one revision counter.
pub(super) fn next_continuation_attempt(state: &AutonomyRuntimeState, dedupe_key: &str) -> u32 {
    state
        .continuation_revisions
        .get(dedupe_key)
        .copied()
        .unwrap_or(0)
        .saturating_add(1)
        .min(u64::from(u32::MAX)) as u32
}

pub(super) fn persist_continuation_queued(
    state: &mut AutonomyRuntimeState,
    continuation: &QueuedMasterContinuation,
) {
    let _ = persist_continuation_queued_checked(state, continuation);
}

/// Replay of a first enqueue must reproduce attempt one so its event
/// deduplicates. Only a superseding payload takes a new attempt.
pub(super) fn persist_continuation_queued_checked(
    state: &mut AutonomyRuntimeState,
    continuation: &QueuedMasterContinuation,
) -> std::io::Result<()> {
    let result = persist_continuation_queued_with_attempt(state, continuation, 1);
    if result.is_ok() {
        let revision = state
            .continuation_revisions
            .entry(continuation.dedupe_key.as_str().to_owned())
            .or_insert(0);
        *revision = (*revision).max(1);
    }
    result
}

/// Persist the merged carrier before retiring its extras. Each fold
/// needs a fresh attempt so replay retains the newest payload.
pub(super) fn persist_continuation_coalesced_checked(
    state: &mut AutonomyRuntimeState,
    carrier: &QueuedMasterContinuation,
) -> std::io::Result<()> {
    let attempt = next_continuation_attempt(state, carrier.dedupe_key.as_str());
    let result = persist_continuation_queued_with_attempt(state, carrier, attempt);
    if result.is_ok() {
        // The carrier has already left the queue. Its caller needs this
        // revision to stamp the local copy before delivery.
        state
            .continuation_revisions
            .insert(carrier.dedupe_key.as_str().to_owned(), u64::from(attempt));
    }
    result
}

pub(super) fn persist_continuation_queued_with_attempt(
    state: &mut AutonomyRuntimeState,
    continuation: &QueuedMasterContinuation,
    attempt: u32,
) -> std::io::Result<()> {
    let Some(store) = state.supervisor_store.as_ref() else {
        return Ok(());
    };
    // Lifecycle events for superseded attempts are ignored. Carry the
    // store attempt on the queued item through drain.
    if attempt > 0 {
        state
            .continuations
            .stamp_persisted_attempt(&continuation.dedupe_key, attempt);
    }
    store
        .record_continuation_queued(queued_continuation_record(continuation, attempt))
        .map(|_| ())
}

pub(super) fn queued_continuation_record(
    continuation: &QueuedMasterContinuation,
    attempt: u32,
) -> PendingContinuationRecord {
    let mut metadata = SupervisorMetadata::new();
    meta!(
        metadata,
        "session_id" => continuation.session_id.as_str(),
        "profile_id" => continuation.profile_id.as_str(),
        "reason" => master_continuation_reason_wire_name(&continuation.reason),
        "dedupe_key" => continuation.dedupe_key.as_str(),
        "priority" => continuation.priority.rank(),
    );
    if let Some(goal_id) = continuation.goal_id.as_ref() {
        metadata.insert("goal_id".into(), json!(goal_id.as_str()));
    }
    if let Some(loop_id) = continuation.loop_id.as_ref() {
        metadata.insert("loop_id".into(), json!(loop_id.as_str()));
    }
    for (key, value) in &continuation.metadata {
        metadata.insert(format!("payload:{key}"), json!(value));
    }
    PendingContinuationRecord {
        group_id: continuation.group_id.as_str().to_owned(),
        continuation_id: continuation.dedupe_key.as_str().to_owned(),
        child_id: continuation
            .child_agent_id
            .as_ref()
            .map(|child_id| child_id.as_str().to_owned()),
        prompt: None,
        status: ContinuationStatus::Queued,
        queued_at_ms: now_ms_u64(),
        started_at_ms: None,
        completed_at_ms: None,
        result: None,
        attempt,
        metadata,
    }
}

/// Tombstone the old wire's injection when moving it. A failed tombstone
/// leaves a replayable entry subject to the wire freshness check.
pub(super) fn retire_old_peer_injection(
    state: &mut AutonomyRuntimeState,
    old_key: &MasterContinuationDedupeKey,
    reason: &str,
) {
    let group = state
        .continuations
        .pending_items()
        .find(|i| &i.dedupe_key == old_key)
        .map(|i| i.group_id.as_str().to_owned())
        .unwrap_or_else(|| PEER_SEND_INPUT_GROUP.to_owned());
    if let Some(store) = state.supervisor_store.as_ref() {
        if let Err(err) = store.record_continuation_completed(
            &group,
            old_key.as_str(),
            now_ms_u64(),
            Some(reason.to_owned()),
            0,
        ) {
            tracing::error!(
                ?err,
                key = old_key.as_str(),
                "peer_send_input old-record tombstone write failed"
            );
            return;
        }
    }
    cancel_pending_continuation(state, old_key);
}

/// Order restored scatters by admission epoch. A missing or unreadable
/// epoch sorts with the oldest records.
pub(super) fn restart_reenqueue_join_epoch(continuation: &PendingContinuationRecord) -> u64 {
    if supervisor_metadata_str(&continuation.metadata, "reason") != Some("scatter_join_complete") {
        return 0;
    }
    continuation
        .continuation_id
        .rsplit('/')
        .next()
        .and_then(|segment| segment.parse::<u64>().ok())
        .unwrap_or(0)
}

pub(super) fn master_continuation_request_from_persisted(
    continuation: &PendingContinuationRecord,
) -> Option<MasterContinuationRequest> {
    let session_id = supervisor_metadata_str(&continuation.metadata, "session_id")?;
    let profile_id = supervisor_metadata_str(&continuation.metadata, "profile_id")?;
    let reason = master_continuation_reason_from_wire_name(supervisor_metadata_str(
        &continuation.metadata,
        "reason",
    )?)?;
    let dedupe_key = supervisor_metadata_str(&continuation.metadata, "dedupe_key")
        .unwrap_or(&continuation.continuation_id);
    // Bind goals using the original enqueue time. On overflow, the epoch
    // keeps an old item from binding to a newer goal.
    let restored_created_at = SystemTime::UNIX_EPOCH
        .checked_add(std::time::Duration::from_millis(continuation.queued_at_ms))
        .unwrap_or_else(|| {
            tracing::debug!(
                queued_at_ms = continuation.queued_at_ms,
                "restored continuation timestamp overflows SystemTime; clamping \
                 to UNIX_EPOCH (item will classify stale)"
            );
            SystemTime::UNIX_EPOCH
        });
    let mut request = MasterContinuationRequest::new(
        continuation.group_id.clone(),
        session_id.to_owned(),
        profile_id.to_owned(),
        reason,
        restored_created_at,
    )
    .with_dedupe_key(dedupe_key.to_owned());
    if let Some(child_id) = continuation.child_id.clone() {
        request = request.with_child_agent_id(child_id);
    }
    if let Some(goal_id) = supervisor_metadata_str(&continuation.metadata, "goal_id") {
        request = request.with_goal_id(goal_id.to_owned());
    }
    if let Some(loop_id) = supervisor_metadata_str(&continuation.metadata, "loop_id") {
        request = request.with_loop_id(loop_id.to_owned());
    }
    for (key, value) in &continuation.metadata {
        let Some(payload_key) = key.strip_prefix("payload:") else {
            continue;
        };
        if let Some(value) = value.as_str() {
            request = request.with_metadata(payload_key.to_owned(), value.to_owned());
        }
    }
    Some(request)
}

pub(super) fn restore_loop_from_group(
    state: &mut AutonomyRuntimeState,
    group: &SupervisedGroupRecord,
) {
    let md = MetaReader(&group.metadata);
    let (Some(session_id), Some(profile_id), Some(loop_id)) = (
        md.str("session_id"),
        md.str("profile_id"),
        md.str("loop_id"),
    ) else {
        return;
    };
    let loop_record = AutonomyLoopRecord {
        loop_id: loop_id.to_owned(),
        session_id: SessionKey(session_id.to_owned()),
        profile_id: profile_id.to_owned(),
        prompt: md.string_or("prompt", ""),
        mode: md.string_or("mode", "self_paced"),
        interval_seconds: md.u64("interval_seconds"),
        status: md.string_or("status", "paused"),
        next_run_at_ms: md.i64("next_run_at_ms"),
        last_run_at_ms: md.i64("last_run_at_ms"),
        expires_at_ms: md.ms_or("expires_at_ms", group.updated_at_ms),
        created_at_ms: md.ms_or("created_at_ms", group.created_at_ms),
        updated_at_ms: md.ms_or("updated_at_ms", group.updated_at_ms),
        fires_used: md.u32_or("fires_used", 0),
    };
    state.next_loop_seq = state
        .next_loop_seq
        .max(sequence_suffix(&loop_record.loop_id));
    state.loops.insert(loop_record.loop_id.clone(), loop_record);
}

pub(super) fn persist_loop_state(state: &AutonomyRuntimeState, loop_record: &AutonomyLoopRecord) {
    persist_loop_state_with_store(state.supervisor_store.as_ref(), loop_record);
}

pub(super) fn persist_loop_state_with_store(
    store: Option<&SupervisorStore>,
    loop_record: &AutonomyLoopRecord,
) {
    let Some(store) = store else {
        return;
    };
    let now = now_ms_u64();
    let mut group = SupervisedGroupRecord::new(autonomy_loop_group_id(loop_record), now);
    group.parent_session_id = Some(loop_record.session_id.to_string());
    group.objective = Some(loop_record.prompt.clone());
    group.status = if loop_record.status == "deleted" {
        GroupStatus::Completed
    } else {
        GroupStatus::Running
    };
    group.updated_at_ms = now;
    meta!(
        group.metadata,
        AUTONOMY_RECORD_KIND => AUTONOMY_RECORD_LOOP,
        "session_id" => loop_record.session_id.to_string(),
        "profile_id" => loop_record.profile_id,
        "loop_id" => loop_record.loop_id,
        "prompt" => loop_record.prompt,
        "mode" => loop_record.mode,
        "interval_seconds" => loop_record.interval_seconds,
        "status" => loop_record.status,
        "next_run_at_ms" => loop_record.next_run_at_ms,
        "last_run_at_ms" => loop_record.last_run_at_ms,
        "expires_at_ms" => loop_record.expires_at_ms,
        "created_at_ms" => loop_record.created_at_ms,
        "updated_at_ms" => loop_record.updated_at_ms,
    );
    // Persist lifetime usage with the schedule so a daemon restart cannot
    // renew the loop's fire allowance.
    group
        .metadata
        .insert("fires_used".into(), json!(loop_record.fires_used as u64));
    let event_id = format!(
        "autonomy_loop_state:{}:{}",
        group.group_id,
        unique_event_suffix()
    );
    store.spawn_best_effort(move |store| {
        let _ = store.append_event(event_id, SupervisorEvent::GroupRegistered { group });
    });
}

pub(super) fn autonomy_loop_json(loop_record: &AutonomyLoopRecord) -> Value {
    json!({
        "loop_id": loop_record.loop_id,
        "session_id": loop_record.session_id,
        "profile_id": loop_record.profile_id,
        "prompt": loop_record.prompt,
        "mode": loop_record.mode,
        "interval_seconds": loop_record.interval_seconds,
        "status": loop_record.status,
        "next_run_at_ms": loop_record.next_run_at_ms,
        "last_run_at_ms": loop_record.last_run_at_ms,
        "expires_at_ms": loop_record.expires_at_ms,
        "created_at_ms": loop_record.created_at_ms,
        "updated_at_ms": loop_record.updated_at_ms,
    })
}

pub(super) fn master_continuation_enqueue_json(outcome: MasterContinuationEnqueueOutcome) -> Value {
    match outcome {
        MasterContinuationEnqueueOutcome::Queued(continuation) => json!({
            "queued": true,
            "duplicate": false,
            "continuation_id": continuation.id.as_u64(),
            "dedupe_key": continuation.dedupe_key.as_str(),
            "reason": format!("{:?}", continuation.reason),
            "priority": continuation.priority.rank(),
        }),
        MasterContinuationEnqueueOutcome::Duplicate {
            dedupe_key,
            existing_id,
        } => json!({
            "queued": true,
            "duplicate": true,
            "continuation_id": existing_id.as_u64(),
            "dedupe_key": dedupe_key.as_str(),
        }),
    }
}

pub(super) fn parse_duration_seconds(token: &str) -> Option<u64> {
    let split_at = token
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_digit())
        .map(|(index, _)| index)?;
    if split_at == 0 {
        return None;
    }
    let (digits, unit) = token.split_at(split_at);
    if digits.is_empty() || unit.is_empty() || !digits.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let value = digits.parse::<u64>().ok()?;
    let multiplier = match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 60 * 60,
        "d" | "day" | "days" => 24 * 60 * 60,
        _ => return None,
    };
    value.checked_mul(multiplier)
}

pub(super) fn parse_loop_command_text(
    text: &str,
    session_id: &SessionKey,
    profile_id: &str,
) -> Result<(Option<String>, Option<u64>), RpcError> {
    let trimmed = text.trim();
    let Some(rest) = trimmed
        .strip_prefix("/loop ")
        .or_else(|| (trimmed == "/loop").then_some(""))
    else {
        return Ok((nonempty(Some(trimmed.to_owned())), None));
    };
    let tokens = rest.split_whitespace().collect::<Vec<_>>();
    if tokens.is_empty() {
        return Ok((None, None));
    }
    let leading_interval = parse_duration_seconds(tokens[0]);
    let trailing_interval = if tokens.len() >= 2 && tokens[tokens.len() - 2] == "every" {
        parse_duration_seconds(tokens[tokens.len() - 1])
    } else {
        None
    };
    if leading_interval.is_some() && trailing_interval.is_some() {
        return Err(scoped_error(
            kinds::LOOP_INVALID_INTERVAL,
            "loop command may not contain both leading and trailing intervals",
            session_id,
            profile_id,
        ));
    }
    let start = usize::from(leading_interval.is_some());
    let end = if trailing_interval.is_some() {
        tokens.len().saturating_sub(2)
    } else {
        tokens.len()
    };
    let prompt = (start < end).then(|| tokens[start..end].join(" "));
    Ok((
        prompt.and_then(|prompt| nonempty(Some(prompt))),
        leading_interval.or(trailing_interval),
    ))
}

pub(super) fn parse_loop_create(request: &LoopCreateRequest) -> Result<ParsedLoopCreate, RpcError> {
    let command_parse = match nonempty(request.command.clone()) {
        Some(command) => {
            parse_loop_command_text(&command, &request.session_id, &request.profile_id)?
        }
        None => (None, None),
    };
    if request.interval_seconds.is_some()
        && command_parse.1.is_some()
        && request.interval_seconds != command_parse.1
    {
        return Err(scoped_error(
            kinds::LOOP_INVALID_INTERVAL,
            "loop interval was specified more than once",
            &request.session_id,
            &request.profile_id,
        ));
    }
    let interval_seconds = request.interval_seconds.or(command_parse.1);
    if let Some(interval_seconds) = interval_seconds {
        if !(LOOP_MIN_INTERVAL_SECONDS..=LOOP_MAX_INTERVAL_SECONDS).contains(&interval_seconds) {
            return Err(scoped_error(
                kinds::LOOP_INVALID_INTERVAL,
                "loop interval is outside backend policy bounds",
                &request.session_id,
                &request.profile_id,
            ));
        }
    }

    let mut prompt = nonempty(request.prompt.clone())
        .or(command_parse.0)
        .unwrap_or_default();
    let mode = match nonempty(request.mode.clone()).as_deref() {
        Some("fixed_interval") => {
            if interval_seconds.is_none() {
                return Err(scoped_error(
                    kinds::LOOP_INVALID_INTERVAL,
                    "fixed interval loop requires interval_seconds",
                    &request.session_id,
                    &request.profile_id,
                ));
            }
            "fixed_interval"
        }
        Some("self_paced") => "self_paced",
        Some("maintenance") => "maintenance",
        Some(_) => {
            return Err(scoped_error(
                kinds::LOOP_POLICY_DENIED,
                "unsupported loop mode",
                &request.session_id,
                &request.profile_id,
            ));
        }
        None if interval_seconds.is_some() => "fixed_interval",
        None if prompt.is_empty() => "maintenance",
        None => "self_paced",
    }
    .to_owned();

    if mode == "fixed_interval" && prompt.is_empty() {
        return Err(scoped_error(
            kinds::LOOP_PROMPT_EMPTY,
            "fixed interval loop requires a prompt",
            &request.session_id,
            &request.profile_id,
        ));
    }
    if mode == "self_paced" && prompt.is_empty() {
        return Err(scoped_error(
            kinds::LOOP_PROMPT_EMPTY,
            "self-paced loop requires a prompt",
            &request.session_id,
            &request.profile_id,
        ));
    }
    if mode == "maintenance" && prompt.is_empty() {
        prompt = "run maintenance checks".to_owned();
    }
    if prompt.len() > MAX_LOOP_PROMPT_BYTES {
        return Err(scoped_error(
            kinds::AUTONOMY_QUOTA_EXCEEDED,
            "loop prompt exceeds backend policy limit",
            &request.session_id,
            &request.profile_id,
        ));
    }

    Ok(ParsedLoopCreate {
        prompt,
        mode,
        interval_seconds,
    })
}

/// The daemon runs from the project root, which anchors the relative
/// maintenance path.
pub(super) const PROJECT_MAINTENANCE_PROMPT_PATH: &str = ".octos/loop.md";
pub(super) const USER_MAINTENANCE_PROMPT_PATH: &str = "~/.octos/loop.md";

pub(super) fn loop_runtime_view(record: &AutonomyLoopRecord) -> LoopRuntime {
    let invocation = if record.mode == "maintenance" {
        LoopInvocation::maintenance_prompt()
    } else if record.prompt.trim_start().starts_with('/') {
        LoopInvocation::slash_command(record.prompt.clone())
    } else {
        LoopInvocation::prompt(record.prompt.clone())
    };
    let policy = match record.mode.as_str() {
        "fixed_interval" => LoopRuntimePolicy::fixed_interval(
            Duration::from_secs(record.interval_seconds.unwrap_or(LOOP_MIN_INTERVAL_SECONDS)),
            LOOP_DEFAULT_MAX_FIRES,
        ),
        "maintenance" => LoopRuntimePolicy::maintenance(LOOP_DEFAULT_MAX_FIRES),
        _ => LoopRuntimePolicy::self_paced(LOOP_DEFAULT_MAX_FIRES),
    };
    // Each decision builds a fresh runtime. Seed lifetime usage from the
    // record so the fire cap spans ticks and restarts.
    let mut runtime = LoopRuntime::new(record.loop_id.clone(), invocation, policy)
        .with_fires_used(record.fires_used);
    match record.status.as_str() {
        "paused" => runtime.pause(),
        "deleted" => runtime.delete(),
        _ => {}
    }
    runtime
}

/// Clients use runtime_reason to distinguish policy denials from
/// request validation errors.
pub(super) fn loop_runtime_denied_error(
    record: &AutonomyLoopRecord,
    reason: &DenyReason,
) -> RpcError {
    let kind = match reason {
        DenyReason::SlashCommandDenied => kinds::LOOP_SLASH_DENIED,
        DenyReason::Paused | DenyReason::Deleted | DenyReason::ExhaustedBudget => {
            kinds::LOOP_POLICY_DENIED
        }
        DenyReason::RuntimeBusy => kinds::LOOP_BUSY,
        DenyReason::InvalidInterval | DenyReason::MissingPolicy => kinds::LOOP_INVALID_INTERVAL,
        DenyReason::PromptResolutionFailed => kinds::LOOP_PROMPT_EMPTY,
    };
    let mut error = autonomy_error(
        kind,
        format!("loop fire denied by runtime policy: {reason}"),
        Some(&record.session_id),
        Some(&record.profile_id),
        Some(("loop_id", record.loop_id.as_str())),
    );
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("runtime_reason".into(), json!(reason.to_string()));
    }
    error
}

pub(super) fn loop_runtime_wait_error(record: &AutonomyLoopRecord, wait: &WaitUntil) -> RpcError {
    let detail = match wait {
        WaitUntil::At(_) => "loop is not yet due",
        WaitUntil::RuntimeIdle(_) => "runtime is not idle",
    };
    let mut error = autonomy_error(
        kinds::LOOP_BUSY,
        format!("loop fire deferred: {detail}"),
        Some(&record.session_id),
        Some(&record.profile_id),
        Some(("loop_id", record.loop_id.as_str())),
    );
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("runtime_reason".into(), json!(detail));
    }
    error
}

/// Read project and user overrides on each fire so running loops pick
/// up maintenance edits.
pub(super) fn resolve_maintenance_prompt_at_fire_time() -> MaintenancePromptResolution {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_maintenance_prompt_at_fire_time_in(&cwd)
}

pub(super) fn resolve_maintenance_prompt_at_fire_time_in(
    cwd: &Path,
) -> MaintenancePromptResolution {
    let project = std::fs::read_to_string(cwd.join(PROJECT_MAINTENANCE_PROMPT_PATH)).ok();
    let user = expand_home_path(USER_MAINTENANCE_PROMPT_PATH)
        .and_then(|path| std::fs::read_to_string(path).ok());
    resolve_maintenance_prompt(
        project.as_deref(),
        user.as_deref(),
        BUILT_IN_MAINTENANCE_PROMPT,
    )
    .unwrap_or_else(|_| MaintenancePromptResolution {
        source: MaintenancePromptSource::BuiltIn,
        prompt: BUILT_IN_MAINTENANCE_PROMPT.to_owned(),
    })
}

pub(super) fn expand_home_path(input: &str) -> Option<PathBuf> {
    let suffix = input.strip_prefix("~/")?;
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(suffix))
}

pub(super) fn maintenance_prompt_source_label(source: MaintenancePromptSource) -> &'static str {
    match source {
        MaintenancePromptSource::Project => "project",
        MaintenancePromptSource::User => "user",
        MaintenancePromptSource::BuiltIn => "built_in",
    }
}

/// Interpret the reply's loop-next-in directive as the next delay. A
/// missing or malformed value leaves the default to the caller.
pub(crate) fn parse_self_paced_next_delay(text: &str) -> Option<Duration> {
    let start = text.find("<<loop-next-in:")?;
    let after = &text[start + "<<loop-next-in:".len()..];
    let end = after.find(">>")?;
    let value = after[..end].trim();
    let (num, unit) = match value.chars().last()? {
        's' => (&value[..value.len() - 1], 1),
        'm' => (&value[..value.len() - 1], 60),
        'h' => (&value[..value.len() - 1], 3_600),
        digit if digit.is_ascii_digit() => (value, 1),
        _ => return None,
    };
    let seconds: u64 = num.trim().parse().ok()?;
    if seconds == 0 {
        return None;
    }
    Some(Duration::from_secs(seconds.saturating_mul(unit)))
}
