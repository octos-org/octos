//! Goal accounting at the end of an OUP turn (`run_standalone_turn`): the
//! interactive goal charge and completion sentinel, the autonomous goal-turn
//! accountant, and the goal chip repaint.

use super::*;

/// Push a `session/goal/updated` JSON payload to `ws` (ephemeral, owning
/// connection only); a payload that does not parse is logged with `what`.
fn send_goal_updated_event(
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    event: Value,
    what: &'static str,
) {
    match serde_json::from_value::<octos_ui_protocol::ui_protocol::SessionGoalUpdatedEvent>(event) {
        Ok(event) => {
            let _ =
                send_notification_ephemeral(ws, ledger, UiNotification::SessionGoalUpdated(event));
        }
        Err(err) => tracing::warn!(error = %err, session_id = %session_id, "{what}"),
    }
}

/// What the end-of-turn goal steps read from the finished turn.
#[derive(Clone, Copy)]
pub(super) struct GoalTurnEnd<'a> {
    pub(super) ws: &'a dyn TurnConnection,
    pub(super) ledger: &'a UiProtocolLedger,
    pub(super) session_id: &'a SessionKey,
    pub(super) session_runtime: &'a crate::runtime::SessionRuntime,
    pub(super) llm_provider: &'a Arc<dyn octos_llm::LlmProvider>,
    pub(super) turn_state: &'a Arc<TokioMutex<TurnState>>,
    /// The current turn's committed final answer, if any.
    pub(super) final_goal_reply: Option<&'a str>,
    pub(super) final_tokens_consumed: u64,
}

impl GoalTurnEnd<'_> {
    /// Charge an interactive turn's work to the goal bound at dispatch, then
    /// run the completion sentinel on the turn's final reply.
    pub(super) async fn charge_interactive(
        &self,
        goal_charge_profile: &str,
        charge_goal_id: &str,
        interactive_turn_start: Option<std::time::Instant>,
        turn_pinned_goal_key: &SessionKey,
    ) {
        let Self {
            ws,
            ledger,
            session_id,
            session_runtime,
            llm_provider,
            turn_state,
            final_goal_reply,
            final_tokens_consumed,
        } = *self;
        // Charge on nonzero elapsed OR tokens (codex P2): a
        // successful turn reporting zero token usage but nonzero
        // wall-clock still advances `time_used_seconds` /
        // `updated_at_ms`. `charge_active_goal_tokens` binds to
        // `charge_goal_id` and matches the profile, so a mid-turn
        // goal replacement or a cross-tenant turn is rejected inside
        // the helper. It touches ONLY `tokens_used` /
        // `time_used_seconds` / `updated_at_ms` (plus the
        // budget-limited flip on crossing): no rate-window or
        // completion-sentinel machinery runs for a user-driven turn.
        let elapsed_seconds = interactive_turn_start
            .map(|start| start.elapsed().as_secs())
            .unwrap_or(0);
        if let Some(goal_event_json) = default_agent_orchestrator().charge_active_goal_tokens(
            &session_id,
            &goal_charge_profile,
            charge_goal_id,
            final_tokens_consumed,
            elapsed_seconds,
            // #2083 — the charge settles additively into the durable goal
            // ledger under the (profile-checked) owning profile's data dir.
            Some(session_runtime.profile.data_dir.as_path()),
        ) {
            send_goal_updated_event(
                ws,
                &ledger,
                &session_id,
                goal_event_json,
                "interactive goal charge produced an unparseable update event",
            )
        }
        // #1935 — interactive sentinel detection: a completed
        // interactive turn whose final reply claims `<goal:complete>`
        // runs the INDEPENDENT verifier and, on a Done verdict, flips
        // the bound goal to `complete` — parity with the autonomous
        // `goal_context` accountant below, which was previously the
        // ONLY sentinel path (an interactive completion claim did
        // nothing unless the model used the `goal_update` tool).
        // Detection reads the final answer committed by THIS
        // turn. Runs while the in-flight
        // guard is still held, so a concurrent `GoalContinue` drain
        // stays deferred until the verdict lands. The chip repaint is
        // NOT pushed here — the unconditional interactive
        // `SessionGoalUpdated` push at the end of this function emits
        // the final snapshot (including the completion + the verifier
        // charge) via the same `turn_pinned_goal_key`.
        let interactive_reply =
            goal_completion_reply(&*turn_state.lock().await, final_goal_reply.as_deref());
        if let Some(reply) = interactive_reply {
            // #1935 — grade on the INDEPENDENT verifier lane when the
            // profile configures one (`sub_providers` key
            // `goal_verifier`); otherwise the turn's own provider.
            // Configured construction failures stay fail-closed rather
            // than becoming an unconfigured self-grading fallback.
            let verifier_provider = crate::runtime::profile::select_goal_verifier_provider(
                &session_runtime.profile.goal_verifier_llm,
                llm_provider.clone(),
            );
            let sentinel_outcome = run_interactive_sentinel_completion(
                default_agent_orchestrator(),
                verifier_provider,
                &turn_pinned_goal_key,
                &goal_charge_profile,
                charge_goal_id,
                &reply,
                // #1957 (codex #1) — the goal ledger lives under the
                // PROFILE data dir, not the session store root (see the
                // autonomous accountant's `goal_ledger_data_dir` note).
                Some(session_runtime.profile.data_dir.as_path()),
            )
            .await;
            // evo-goal-verifier M1 (cross A2): surface the structured
            // verifier failure (kind + canonical line) as an ephemeral note
            // on the interactive path — SessionGoalUpdated schema untouched.
            if sentinel_outcome.completed {
                tracing::debug!(
                    session_id = %turn_pinned_goal_key,
                    "interactive sentinel flipped goal to complete"
                );
            }
            if let Some((kind, line)) = sentinel_outcome.failure {
                let _ = send_notification_ephemeral(
                    ws,
                    &ledger,
                    goal_verifier_failure_warning(&turn_pinned_goal_key, kind, &line),
                );
            }
        }
    }

    /// #1133 — AppUI goal-turn post-accountant. Mirrors the chat path's
    /// `SessionActor::maybe_advance_goal_runtime_after_turn`:
    ///   1. Find the LAST non-empty assistant message persisted by THIS
    ///      turn (same `enumerate + filter idx >= pre + non-empty + last`
    ///      pattern as the self-paced loop case above).
    ///   2. Call `record_goal_turn(session_id, profile_id, tokens, elapsed)`
    ///      so the goal's `tokens_used` / `continuations_used` /
    ///      `rate_window_count` reflect the real turn (instead of the
    ///      pre-#1133 dispatch-only stub that bumped only the timestamp).
    ///   3. Call `maybe_complete_goal_from_model` so a trailing
    ///      `<goal:complete>` sentinel flips the goal to `complete` and
    ///      stops recurrence.
    ///
    /// Token usage comes from `final_tokens_consumed` — populated when the
    /// agent_task's `done` OR `error` JSON event traversed the main `select!`
    /// loop (`tokens_in + tokens_out + tokens_cache`). #1969: an ERRORED /
    /// rate-limited turn now charges its real accumulated spend (the loop
    /// attaches the turn total to the bailed error and the `error` arm folds
    /// it), closing the under-charge where a goal turn burned tokens then
    /// failed. On INTERRUPT the value remains zero: the agent task is aborted
    /// before it can report usage and this path holds no shared token tracker
    /// to read post-abort — an interrupted turn simply does not exhaust the
    /// goal's budget (tracked follow-up).
    pub(super) async fn settle_autonomous(
        &self,
        goal_ctx: &GoalContinuationContext,
        goal_turn_start: Option<std::time::Instant>,
    ) {
        let Self {
            ws,
            ledger,
            session_id,
            session_runtime,
            llm_provider,
            turn_state,
            final_goal_reply,
            final_tokens_consumed,
        } = *self;
        // #1140 codex P2 re-review #2: the turn-start dispatch stamp
        // can go stale on long goal turns (model + tool work > 30s
        // exceeds GOAL_MIN_CONTINUATION_INTERVAL_MS). Refresh the
        // timestamp IMMEDIATELY before the post-turn accountant runs
        // so a scheduler tick landing in the gap between turn-terminal
        // emission and `record_goal_turn` can't observe the goal as
        // due. The refresh is a no-op if the goal was already
        // transitioned (paused/complete), so it's safe to call
        // unconditionally for goal_context turns. Note that
        // `record_goal_turn` below also stamps `last_continued_at_ms
        // = now`, but terminal-state inspection below can yield first.
        // #1666 residue — the goal record lives under the cwd-scoped store key
        // (`goal_ctx.goal_session_key`), NOT the plain wire `session_id` the
        // turn runs under. Charge/complete the goal via the scoped key so a
        // folder-A goal turn actually accrues its spend (a wire-keyed lookup
        // would find nothing and the goal would recur past its budget forever).
        let goal_key = &goal_ctx.goal_session_key;
        default_agent_orchestrator()
            .record_goal_dispatch_timestamp_only(goal_key, &goal_ctx.profile_id);
        let assistant_reply =
            goal_completion_reply(&*turn_state.lock().await, final_goal_reply.as_deref());
        // #1957 (codex #1) — the goal ledger lives under the PROFILE data dir
        // (`goal_get`, the peer-finding sync, and `GoalUpdateTool` all key off
        // `profile.data_dir`), NOT the session store root. Under
        // `appui.sessions_in_cwd` the two diverge (`sessions_root` relocates to
        // `<cwd>/.octos`), so resolving the ledger dir from the sessions manager
        // would write a sentinel completion into a SPLIT ledger the master
        // never reads. Pin it to the profile data dir.
        let goal_ledger_data_dir = session_runtime.profile.data_dir.clone();
        let elapsed_seconds = goal_turn_start
            .map(|start| start.elapsed().as_secs())
            .unwrap_or(0);
        let orchestrator = default_agent_orchestrator();
        if let Some(snapshot) = orchestrator.record_goal_turn(
            goal_key,
            &goal_ctx.profile_id,
            // #2066 round 2 (codex R1c) — goal-id-bound charge: a mid-turn
            // clear(+recreate) settles the cleared goal's tombstone, never
            // the replacement goal.
            goal_ctx.bound_goal_id.as_deref(),
            final_tokens_consumed,
            elapsed_seconds,
            // #2083 — the turn's charge settles additively into the durable
            // goal ledger under the owning profile's data dir (the same dir
            // the terminal reconcile below uses).
            Some(goal_ledger_data_dir.as_path()),
        ) {
            // #1982 — a goal completed/blocked mid-turn froze its ledger tokens
            // at the pre-completion total; reconcile the durable record with the
            // full turn's spend now.
            orchestrator.reconcile_terminal_goal_ledger(goal_key, &snapshot, &goal_ledger_data_dir);
        }
        if let Some(reply) = assistant_reply {
            // Loop-engineering completion gate: only spend the INDEPENDENT
            // verifier LLM call when the agent actually CLAIMS completion —
            // and only when a goal snapshot exists to verify against. The
            // verifier judges the objective against the reply evidence and
            // returns Done/NotDone; maybe_complete_goal_from_model then
            // requires the sentinel AND a Done verdict AND a live record
            // still matching the snapshot.
            //
            // #1935 codex round 3 (TOCTOU): goal_id + objective are captured
            // together under ONE state lock (`goal_verification_snapshot`),
            // so a clear/recreate between two separate reads can no longer
            // pair the OLD objective with the NEW goal_id (or a
            // same-objective recreate slip both checks). No goal / wrong
            // profile ⇒ no snapshot ⇒ no verifier spend.
            let verification = if orchestrator.goal_completion_claimed(&reply) {
                orchestrator.goal_verification_snapshot(goal_key, &goal_ctx.profile_id)
            } else {
                None
            };
            if let Some(snapshot) = verification {
                // #1935 — grade on the INDEPENDENT verifier lane when the
                // profile configures one (`sub_providers` key `goal_verifier`);
                // otherwise the turn's own provider, unchanged. Configured
                // construction failures stay fail-closed.
                let verifier_provider = crate::runtime::profile::select_goal_verifier_provider(
                    &session_runtime.profile.goal_verifier_llm,
                    llm_provider.clone(),
                );
                // #1958 (codex #3) — the sentinel verifier runs AFTER the turn's
                // routing scopes ended, so restore originating-session
                // attribution around it (a failover would otherwise publish
                // unattributed / under another session). Autonomous turns are
                // Normal policy, so only the router context needs restoring.
                // evo-goal-verifier: the wrapper owns gate/charge/retry/ledger;
                // per-attempt usage is charged inside it.
                let outcome = octos_llm::with_router_context(
                    octos_llm::RouterContext {
                        session_id: Some(session_id.to_string()),
                        ..Default::default()
                    },
                    orchestrator.verify_goal_completion_bounded(
                        goal_key,
                        &goal_ctx.profile_id,
                        &snapshot,
                        verifier_provider,
                        &reply,
                        Some(goal_ledger_data_dir.as_path()),
                    ),
                )
                .await;
                // `maybe_complete_goal_from_model` is idempotent and only
                // flips when `detect_goal_complete_sentinel` matches the
                // tail of the reply AND the verdict is Done. The return value
                // is intentionally unused — the goal is either complete now or
                // stays active and the next scheduler tick decides whether to
                // re-queue.
                let _ = orchestrator.maybe_complete_goal_from_model(
                    goal_key,
                    &goal_ctx.profile_id,
                    &reply,
                    &outcome.verdict,
                    &snapshot,
                    // #1957 (codex #1) — sync a sentinel completion into the ledger.
                    Some(goal_ledger_data_dir.as_path()),
                );
                // evo-goal-verifier M1 (cross A3): the AUTONOMOUS sentinel
                // station also surfaces the structured failure kind — same
                // canonical Display line, same ephemeral Warning channel,
                // SessionGoalUpdated schema untouched.
                if !outcome.is_done() {
                    tracing::warn!(
                        session_id = %session_id,
                        goal_id = %snapshot.goal_id,
                        "autonomous sentinel completion not verified: {outcome}"
                    );
                    let _ = send_notification_ephemeral(
                        ws,
                        &ledger,
                        goal_verifier_warning_event(&session_id.clone(), &outcome),
                    );
                }
            }
        }
        // #1696/#1698 — push the post-turn goal snapshot to the OWNING
        // connection so autonomous transitions repaint the chip live:
        // complete (goal_update tool or sentinel), blocked (circuit
        // breaker), budget_limited, and plain token-count growth. Same
        // ephemeral owning-connection delivery as the interactive charge
        // above — a durable append would fan the goal to every subscriber
        // of an unprofiled shared session id regardless of profile.
        if let Some(goal_event_json) =
            orchestrator.session_goal_updated_event_json(goal_key, &goal_ctx.profile_id)
        {
            send_goal_updated_event(
                ws,
                &ledger,
                &session_id,
                goal_event_json,
                "autonomous goal accountant produced an unparseable update event",
            )
        }
        // #1140 codex P2 re-review #5: do NOT call
        // `clear_goal_dispatch_in_flight` explicitly here. The RAII
        // `GoalDispatchInFlightGuard` in the AppUI spawn closure
        // clears the marker on Drop AFTER `run_standalone_turn`
        // returns, which is the single canonical clear-point.
        // Calling `clear_goal_dispatch_in_flight` here AND letting
        // the guard fire on Drop opens a tiny race: between the
        // explicit clear and the closure's actual return, a new
        // AppUI tick can mark the session in-flight (mark/clear is
        // not generation-scoped), and then the old guard's Drop
        // wipes the NEW marker. Single-source-of-truth via the
        // guard avoids that.
    }

    /// Peer-goal soak fix (bug 5): INTERACTIVE turns pass `goal_context = None`,
    /// so the post-turn chip repaint above (gated on `Some(goal_ctx)`) never
    /// runs. A model-driven `goal_update(complete|blocked)` during an
    /// interactive turn therefore left the goal chip stale at `active` while
    /// `goal_get` already reported `complete`. Emit the same ephemeral
    /// `SessionGoalUpdated` for interactive turns so the chip repaints live.
    /// Use the TURN-PINNED scoped key (codex High #3 — do not re-resolve the
    /// last-writer-wins scope map at turn end) and `usage_profile_id` (codex
    /// Med #4 — the runtime-resolved profile, which is `_main` for a
    /// profile-less session, not the `""` a raw `session_id.profile_id()` would
    /// yield → the `_main` goal would never match).
    /// `session_goal_updated_event_json` emits the wire id in the event for the
    /// client, and returns `None` (no emit) when this session has no goal, so a
    /// plain chat turn stays silent.
    pub(super) fn repaint_interactive_chip(
        &self,
        turn_pinned_goal_key: &SessionKey,
        usage_profile_id: &str,
    ) {
        let Self {
            ws,
            ledger,
            session_id,
            ..
        } = *self;
        if let Some(goal_event_json) = default_agent_orchestrator()
            .session_goal_updated_event_json(&turn_pinned_goal_key, &usage_profile_id)
        {
            send_goal_updated_event(
                ws,
                &ledger,
                &session_id,
                goal_event_json,
                "interactive goal chip repaint produced an unparseable update event",
            )
        }
    }
}
