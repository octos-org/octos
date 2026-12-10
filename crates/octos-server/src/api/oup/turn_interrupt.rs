//! What a standalone turn does once the client has interrupted it: stop the
//! agent and everything it started, settle what was pending, and emit the
//! one `interrupted` terminal.

use super::*;

/// The parts of a running turn the interrupt path works on.
pub(super) struct InterruptedTurn<'a> {
    pub(super) peer_lifetime_turn: &'a Option<PeerLifetimeTurn>,
    pub(super) turn_cancel: &'a tokio_util::sync::CancellationToken,
    pub(super) session_id: &'a SessionKey,
    pub(super) turn_id: &'a TurnId,
    pub(super) dispatched_prompt: &'a Option<Arc<DispatchedTurnPrompt>>,
    pub(super) agent_finished: &'a futures::future::Shared<futures::future::BoxFuture<'static, ()>>,
    pub(super) agent_abort: &'a tokio::task::AbortHandle,
    pub(super) state: &'a Arc<AppState>,
    pub(super) tool_registry: &'a Arc<octos_agent::ToolRegistry>,
    pub(super) session_runtime: &'a Arc<crate::runtime::SessionRuntime>,
    pub(super) ws: Arc<dyn TurnConnection>,
    pub(super) ledger: &'a Arc<UiProtocolLedger>,
    pub(super) progress_dropped: &'a Arc<AtomicU64>,
    pub(super) contracts: &'a Arc<UiProtocolContractStores>,
    pub(super) token_tracker: &'a Arc<octos_agent::TokenTracker>,
    pub(super) usage_ledger: &'a Option<Arc<PersistentUsageLedger>>,
    pub(super) run_usage_recorded: &'a Arc<std::sync::atomic::AtomicBool>,
    pub(super) usage_profile_id: &'a String,
    pub(super) run_provider: &'a Option<String>,
    pub(super) run_model: &'a Option<String>,
    pub(super) turn_state: &'a Arc<TokioMutex<TurnState>>,
    pub(super) steer_buffer: &'a Option<octos_agent::SharedSteerBuffer>,
    pub(super) peers_root: &'a Option<std::path::PathBuf>,
    pub(super) turn_end_hooks: &'a Option<Arc<octos_agent::HookExecutor>>,
    pub(super) turn_end_summary: &'a String,
    pub(super) turn_end_hook_ctx: &'a octos_agent::HookContext,
}

impl InterruptedTurn<'_> {
    /// Runs the interrupt path to its terminal frame and turn-end hook.
    pub(super) async fn settle(self) {
        let Self {
            peer_lifetime_turn,
            turn_cancel,
            session_id,
            turn_id,
            dispatched_prompt,
            agent_finished,
            agent_abort,
            state,
            tool_registry,
            session_runtime,
            ws,
            ledger,
            progress_dropped,
            contracts,
            token_tracker,
            usage_ledger,
            run_usage_recorded,
            usage_profile_id,
            run_provider,
            run_model,
            turn_state,
            steer_buffer,
            peers_root,
            turn_end_hooks,
            turn_end_summary,
            turn_end_hook_ctx,
        } = self;
        if let Some(token) = peer_lifetime_turn.as_ref()
            && let Err(error) = finish_peer_lifetime_turn(token, "", false, false)
        {
            warn!(%error, "failed to record interrupted peer lifetime");
        }
        // UPCR-2026-R4946304A (T-0241): fire the turn token FIRST so
        // in-flight tool workers self-terminate (shell kills its process
        // group) and record honest cancelled results, then give the agent
        // task a bounded grace to wind down (the loop ends the turn at the
        // next iteration boundary instead of starting another LLM call)
        // BEFORE the hard abort. Without the grace the abort raced the
        // cancelled-result recording and the transcript kept a dangling
        // tool_call.
        turn_cancel.cancel();
        // UPCR-2026-035: host-routed calls run in their own tool tasks, which
        // `agent_abort.abort()` does not reach. End their waits FIRST — before
        // the grace below: the host gets `peer/tool/cancel`, a non-read call
        // is audited as an unknown outcome (not resent), and the call task
        // returns promptly, which is exactly what lets the agent finish
        // INSIDE the grace instead of being hard-aborted. (Firing this only
        // after the grace raced the T-0241 tool-cancel drop: the guard was
        // removed from the pending set first and the cancel — plus its
        // `outcome: "unknown"` audit row — never landed.)
        crate::peers::host_tools::cancel_host_calls_for_turn(session_id, &turn_id.0.to_string());
        // Stop the agent so any in-flight LLM/tool await unblocks promptly.
        if let Some(prompt) = dispatched_prompt.as_ref() {
            let _ =
                tokio::time::timeout(TURN_TOOL_CANCEL_GRACE, prompt.agent_finished.clone()).await;
            prompt.abort_and_wait(None).await;
        } else {
            // No prompt-persist wrapper (internal continuation): grace on the
            // shared agent-finished future directly, then abort.
            let _ = tokio::time::timeout(TURN_TOOL_CANCEL_GRACE, agent_finished.clone()).await;
            agent_abort.abort();
        }
        // Esc/`/stop`/`turn/interrupt` did not used to break a still-running
        // `spawn_only` background task (e.g. `run_pipeline` / `deep_research`):
        // those detach into their OWN `tokio::spawn` whose `JoinHandle` is
        // dropped, not awaited, so `agent_task.abort()` above never touched
        // them and a hung pipeline kept running for minutes after the user
        // asked to stop. Cancel every non-terminal background task this
        // session registered (turns are serialized per session, so the live
        // ones belong to the turn being interrupted). `supervisor.cancel`
        // fires the per-task cancel token the spawn_only worker now races
        // against (`agent/execution.rs`), dropping the in-flight pipeline /
        // LLM / web_search future at its next poll. Idempotent: already-
        // terminal tasks return `AlreadyTerminal` and are skipped.
        cancel_session_spawn_only_tasks(
            state.task_query_store.as_ref(),
            &tool_registry.supervisor(),
            session_id,
        );
        // #2831: the abort above killed the agent task before its
        // end-of-turn persist loop could run, so the dispatched prompt was
        // never durable and reload discarded its source-less ledger twin.
        // Commit it before the terminal; a dying task that already
        // persisted it (mid-persist interrupt race) is recognized under
        // the session lock and skipped.
        if let Some(prompt) = dispatched_prompt.as_ref() {
            prompt.persist(session_id).await;
        }
        // #1707 round 5 (board item #7): a terminal mirror that lands AFTER
        // this interrupt (task-status re-forward, restart replay into a
        // fresh runtime) must not re-enter the session as a
        // ChildCompleted / ScatterJoinComplete continuation — the user just
        // asked for everything to stop. Purge the session's pending
        // terminal continuations under one state lock, tombstone them
        // durably (single batched `record_continuations_coalesced`), and
        // stamp the delivered marks so a same-process re-forward collapses.
        // Scoped to the terminal pair only: GoalContinue/GoalWrapUp/LoopFire/
        // External own their lifecycle (goal pause, loop delete, fleet
        // outbox). Idempotent: a replayed interrupt finds nothing pending
        // and returns 0.
        //
        // #1707 round 5 codex round 2 (board item #13) — the purge is scoped
        // to the full `(session, profile, workspace)` triple, not the bare
        // session id: a same-named session under another profile, or the same
        // profile+session rebound to a different project folder
        // (`sessions_in_cwd`), keeps its own pending terminal items. The
        // profile is THIS turn's resolved runtime profile
        // (`session_runtime.profile.profile_id`) — the same id every agent
        // the turn spawned was registered with. The workspace is THIS turn's
        // effective tool workspace (`session_runtime.workspace_root`), the
        // same root the tool registry was bound to and the canonical cwd the
        // children inherited (the continuations' `payload:workspace` stamps
        // come from `agent.cwd`). An empty root string normalizes to `None`,
        // matching unstamped items only.
        //
        // #21 (round-4, codex #17 B3) — BOTH endpoints now encode the root
        // with `workspace_scope_encode` (hex of the raw OsStr bytes): the
        // stamp side (peer task registration) and this purge side share one
        // lossless representation, so a non-UTF-8 root stamps and purges as
        // the SAME scope instead of one side collapsing to `None` via
        // `to_str()` and silently widening the match.
        let purge_workspace = crate::peers::workspace_scope_encode(&session_runtime.workspace_root);
        let purged = default_agent_orchestrator().clear_pending_terminal_continuations_for_session(
            session_id,
            &session_runtime.profile.profile_id,
            purge_workspace.as_deref(),
            "session_interrupt_stop",
        );
        if purged > 0 {
            tracing::info!(
                session = %session_id,
                purged,
                "interrupt purged pending terminal continuations for the stopped session"
            );
        }
        // FIX-04: also flush any accumulated drops before the lifecycle
        // terminal so the client knows the cursor is incomplete.
        flush_replay_lossy(&ws, ledger, session_id, progress_dropped);
        // FIX-08: drain pending approvals tied to the interrupted turn before
        // emitting the terminal `turn/error code=interrupted`. Ordering on the
        // wire/ledger:
        //   1. agent aborted (above) — no new requests will ever arrive.
        //   2. one `approval/cancelled` per still-pending approval (durable).
        //   3. exactly one `turn/error code=interrupted` (via try_emit_terminal).
        // This matches the FIX-08 spec: cancel events appear in the ledger
        // before the terminal, so reconnect-replay clients see "moot" before
        // they see "turn gone". `cancel_pending_for_turn` is atomic
        // (single write-lock over the per-call store) and idempotent (a
        // replayed interrupt finds nothing pending and returns []).
        //
        // FIX-06 interaction: this only touches per-call pending entries.
        // `approve_for_session` scopes are turn-independent and survive;
        // `approve_for_turn` scopes are evicted by `evict_turn` below.
        //
        // TODO(M9-FIX-07-followup): mirror each cancellation into the audit
        // log (`decision: "cancelled"`, `reason: "turn_interrupted"`). FIX-08
        // intentionally limits scope to the durable ledger path; the audit
        // tap can be added without re-reading the spec.
        let cancelled = contracts.approvals.cancel_pending_for_turn(
            session_id,
            turn_id,
            approval_cancelled_reasons::TURN_INTERRUPTED,
        );
        for entry in cancelled {
            let _ = send_notification_durable_offloaded(
                &ws,
                ledger,
                UiNotification::ApprovalCancelled(ApprovalCancelledEvent::turn_interrupted(
                    session_id.clone(),
                    entry.approval_id,
                    entry.turn_id,
                )),
            )
            .await;
        }
        // UPCR-2026-023: drain pending structured user-questions for the
        // interrupted turn, mirroring the approval drain. Dropping each
        // oneshot resolves the blocked `ask_user_question` tool to a
        // `Cancelled` outcome; the turn then terminates via the
        // `turn/error code=interrupted` emitted below. Each drained question
        // also has its own durable terminal notification.
        cancel_turn_questions_durable(&ws, ledger, &contracts.user_questions, session_id, turn_id)
            .await;
        // The agent task is stopped, so the live tracker holds everything the
        // provider reported for this turn: record it in the usage ledger
        // unless the task already did. The terminal carries it only when it is
        // the exact total; a model call cut off by the stop never reported
        // its figures, and an absent `token_usage` means unknown.
        let stopped_usage = token_tracker.usage();
        let settled_usage = token_tracker.settled_usage();
        if let Some(usage_ledger) = usage_ledger.as_ref()
            && !run_usage_recorded.swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            record_unfinished_run_usage(
                usage_ledger,
                usage_profile_id,
                &session_id.to_string(),
                &turn_id.0.to_string(),
                run_provider.clone(),
                run_model.clone(),
                // The interrupted task stopped before any response metadata
                // existed; the string fallback stands for this legacy row.
                None,
                &stopped_usage,
            )
            .await;
        }
        // Handler is awaiting our terminal emission + ack. Emit exactly once.
        try_emit_terminal(
            turn_state,
            TerminalReason::Interrupted,
            &ws,
            ledger,
            session_id,
            turn_id,
            Some((
                "interrupted",
                captured_interrupt_origin(turn_state).await.message(),
            )),
            Some(TurnCompletionDetails {
                token_usage: settled_usage.as_ref().map(envelope_token_usage),
                ..TurnCompletionDetails::default()
            }),
            steer_buffer.as_ref(),
            peers_root.as_deref(),
            // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
        )
        .await
        .unwrap_or_else(report_terminal_delivery_error);
        // #2244 — the turn reached its outcome; fire `on_turn_end`. Unlike the
        // done/error arms this fires AFTER the terminal frame: the interrupt
        // handler is blocked on that frame within a 5s ack deadline
        // (INTERRUPT_ACK_TIMEOUT), so an up-to-`timeout_ms` hook wait must not
        // sit between the state flip and the ack.
        crate::session_actor::emit_lifecycle_hook_payload(
            turn_end_hooks.as_ref(),
            session_id,
            octos_agent::HookPayload::on_turn_end(
                turn_end_summary.clone(),
                Some(turn_end_hook_ctx),
            ),
        )
        .await;
        // codex #2 residual — a client-interrupted peer takes THIS branch, not
        // the Completed/errored arms, so its fleet was never evaluated: a last
        // interrupted peer could leave the fleet unsynthesized. Evaluate here
        // too. An interrupt writes no fresh result.md, so if this was the peer's
        // only turn the fleet-done check correctly HOLDS (it's not done); a
        // persistent peer with a prior result is synthesized against that. The
        // point is to not SKIP evaluation on the interrupt path. No-op for
        // non-peer sessions.
        maybe_enqueue_peer_fleet_synthesis(state, session_id).await;
    }
}
