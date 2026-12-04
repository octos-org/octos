//! Standalone OUP turn execution loop (`run_standalone_turn`) and live turn probes.

use super::*;

/// UPCR-2026-035: the whole system prompt of a turn on an app peer's session
/// that is not driven by the peer's host connection. It carries none of the
/// app's context and none of the profile's (no memory, persona, skills,
/// instructions or workspace).
pub(super) const WITHHELD_APP_CONTEXT_PROMPT: &str = "You are an assistant. This session belongs \
    to an app, and this connection is not the app's host, so no app context, memory or \
    tools are available here.";

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_standalone_turn(
    ws: Arc<dyn TurnConnection>,
    state: Arc<AppState>,
    ledger: Arc<UiProtocolLedger>,
    contracts: Arc<UiProtocolContractStores>,
    background_work: Arc<crate::contracts::background_work::BackgroundWork>,
    features: ConnectionUiFeatures,
    params: TurnStartParams,
    // Voice (语音轮): made `mut` so the serve/WS turn/start path can merge
    // transcribed audio media into the prompt text before the agent runs.
    mut prompt: String,
    // Present only after `voice/admit` returned Speech and the matching,
    // scoped single-use admission was consumed by `voice/commit_admission`.
    // This prevents the committed turn from running ASR twice.
    pre_admitted_voice: Option<PreAdmittedVoice>,
    routed_profile_id: Option<String>,
    turn_state: Arc<TokioMutex<TurnState>>,
    mut interrupt_rx: mpsc::Receiver<()>,
    // `turn/steer` pending-input buffer for THIS turn (codex
    // `TurnState.pending_input`). The RPC pushes into it under the
    // active-turns registry lock; here it is threaded onto the per-turn
    // agent, whose loop drains it at each iteration boundary. The drained
    // callback registered below persists each steer row through the
    // canonical session path (same commit-observer emit the `turn/start`
    // prompt row gets) the moment it is folded into the conversation.
    // `None` for non-steerable turns.
    steer_buffer: Option<octos_agent::SharedSteerBuffer>,
    internal_master_continuation: bool,
    // #1128 codex P1 re-review #2 — when this turn is draining a
    // self-paced or maintenance LoopFire continuation, pass the loop
    // id here so `run_standalone_turn` can re-schedule it from the
    // model's `<<loop-next-in: ...>>` reply hint AFTER the assistant
    // message has been persisted into the per-session
    // `SessionRuntime.sessions` manager (which is the source of truth
    // for the persisted turn). Earlier shapes captured `pre_assistant_count`
    // off `state.sessions` (AppState's legacy manager) and never saw
    // the just-written reply.
    loop_id_for_self_paced: Option<String>,
    // #1133 — when this turn is draining a `GoalContinue` master
    // continuation, pass the goal context here so the post-turn
    // accountant (`record_goal_turn` + `maybe_complete_goal_from_model`)
    // can fold real `tokens_consumed` + elapsed seconds into the goal
    // record AND detect the `<goal:complete>` sentinel — parity with the
    // `SessionActor::maybe_advance_goal_runtime_after_turn` chat path.
    goal_context: Option<GoalContinuationContext>,
    // #1650 — for an INTERACTIVE turn, the goal binding
    // `(charge_profile, goal_id)` snapshotted by the turn-start handler
    // at DISPATCH time — before this task is woken via `start_rx` — so a
    // `session/goal/set` racing in after `turn/start` can't bind this
    // already-submitted turn to a goal created after the fact (codex
    // P2). `None` for a turn with no active goal at dispatch, and always
    // `None` for master continuations (`goal_context` carries their
    // accounting instead).
    interactive_goal_binding: Option<(String, String)>,
    // #436 — when a master continuation's prompt IS a user turn that must land
    // in the transcript + durable history (a `peer_send_input` injection),
    // persist the internal user message instead of skipping it. `false` for
    // system-internal continuations (goal/loop/child/recovery), whose
    // `[system-internal]` prompt is intentionally not shown as a user row.
    persist_continuation_prompt_as_user: bool,
    // UPCR-2026-RF506E103 — provenance for a persisted prompt that records
    // another agent's input (a workspace peer message). `None` for a prompt
    // the session's own user or operator supplied.
    prompt_attribution: Option<postturn_context_batch::PromptAttribution>,
    // #436 P1 #2 — set to `true` right before the agent is dispatched, so the
    // caller can tell whether the turn ACTUALLY processed the prompt. A turn
    // that aborts before dispatch (e.g. a failed `TurnStarted` delivery) leaves
    // it `false`, and the continuation runner then keeps a peer_send_input
    // injection durable for retry/replay instead of marking it completed.
    // `None` for the regular `turn/start` path, which doesn't need the signal.
    turn_dispatched: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    // OLP-CTRL 回合 4 (消费权归一): `true` ONLY when this turn drains a
    // STEER continuation — the sole turn allowed to read-and-clear the
    // reviewer-notes sidecar and emit the steer_consumed receipt. Every
    // other turn (interactive, loop, goal) must NOT swallow a steer
    // (round-2's coincidental consume was exactly that leak).
    is_steer_continuation_turn: bool,
    // OLP-CTRL #8c ② — when this is a steer continuation turn, the exact
    // steer LINE it must consume (enqueue_ts, text) from the sidecar, so
    // consumption is per-line (exactly-once), never a whole-file clear
    // that would drop sibling steers enqueued but not yet run.
    steer_line_to_consume: Option<(String, String)>,
    // UPCR-2026-R4946304A (T-0241): the turn's cancellation token, created
    // by the caller and ALSO stored on the ActiveTurn entry so every abort
    // path (interrupt capture, connection close, revocation) fires the same
    // signal the tool workers watch.
    turn_cancel: tokio_util::sync::CancellationToken,
    // UPCR-2026-RBC0874AA — the declaration queued with the `peer_send_input`
    // message this turn delivers (`peers::first_inputs::check_for_message`).
    // `None` for every other turn.
    message_inputs: Option<String>,
) {
    let session_id = params.session_id.clone();
    let turn_id = params.turn_id.clone();
    let started = UiNotification::TurnStarted(octos_ui_protocol::ui_protocol::TurnStartedEvent {
        session_id: session_id.clone(),
        turn_id: turn_id.clone(),
        timestamp: Utc::now(),
        // UPCR-2026-014 (M9-α-9): legacy WS turn-start path; topic is
        // not in scope here (the SSE bridge surfaces it via α-9).
        topic: None,
    });
    // An accepted WebSocket turn keeps running even if its initial lifecycle
    // delivery races a disconnect. The ledger already contains turn/started.
    // Connection-bound transports keep their existing fail-closed behavior.
    if send_notification_lifecycle(&ws, &ledger, started).is_err() && !ws.server_owns_turns() {
        let _ = transition_to_terminal_settling_steers(
            &turn_state,
            TerminalReason::Errored,
            steer_buffer.as_ref(),
            SteerReturnSink::Live {
                ws: &ws,
                ledger: &ledger,
            },
            &session_id,
            &turn_id,
        )
        .await;
        contracts.scopes.evict_turn(&session_id, &turn_id);
        return;
    }

    // M11-F: resolve the per-session view through the
    // `ProfileRuntime` + `SessionRuntimeCache` path only. The legacy
    // single-agent fallback (`state.agent` / `validate_runtime`) was
    // deleted — `octos serve` bootstraps every profile in
    // `ProfileStore::list()` at startup, so an unregistered profile
    // here is a configuration bug, not a runtime fallback. Fail closed
    // with a typed `runtime_unavailable` terminal so the client sees
    // the same error shape it would for a SessionRuntime::bootstrap
    // failure.
    let active_profile_id = session_id
        .profile_id()
        .map(ToOwned::to_owned)
        .or(routed_profile_id.clone());
    // #1650 — the interactive goal binding `(charge_profile, goal_id)`
    // was snapshotted by the turn-start handler at DISPATCH time (before
    // this task was woken), so a `session/goal/set` racing in after
    // `turn/start` can't retroactively bind this already-submitted turn
    // to a goal created after the fact (codex P2). Split it into the
    // pieces the post-loop accountant reads. Binding to the captured
    // goal_id also means a mid-turn clear+recreate can't mischarge the
    // replacement — the charge re-checks the id inside the helper. No
    // in-flight marker is claimed: the charge runs right after the turn
    // loop, BEFORE the voice-TTS / spawn_only tail, closing the
    // scheduler/cancel window without a guard whose non-refcounted
    // marker could collide with a concurrent SessionActor continuation.
    let (goal_charge_profile, interactive_goal_id) = match interactive_goal_binding {
        Some((profile, goal_id)) => (profile, Some(goal_id)),
        None => (MAIN_PROFILE_ID.to_owned(), None),
    };
    // #1650 (codex P1) — when this interactive turn will charge an active
    // goal, keep that goal NON-RUNNABLE from now until the post-loop
    // charge commits by claiming its in-flight marker. `drain_and_claim`
    // then defers any queued `GoalContinue` for the whole turn, so on the
    // multi-threaded serve runtime a scheduler tick on another thread
    // can't drain one in the gap between `try_emit_terminal` and the
    // charge and run it past a just-crossed budget. The claim is
    // owner-aware (returns `None` if a concurrent `SessionActor`
    // continuation already holds the marker), so it never wipes another
    // dispatcher's marker. The guard is dropped right after the charge
    // block (before the voice-TTS tail) so a rapid follow-up turn can
    // re-claim; it also drops via RAII on any early return / cancellation.
    let interactive_goal_guard = interactive_goal_id
        .is_some()
        .then(|| default_agent_orchestrator().try_claim_goal_in_flight(&session_id))
        .flatten();
    let Some(profile_runtime) =
        resolve_session_profile_runtime(&state, active_profile_id.as_deref())
    else {
        let error = profile_runtime_unavailable_message(
            &state,
            active_profile_id.as_deref().unwrap_or("<unset>"),
        );
        try_emit_terminal(
            &turn_state,
            TerminalReason::Errored,
            &ws,
            &ledger,
            &session_id,
            &turn_id,
            Some(("runtime_unavailable", error.as_str())),
            None,
            steer_buffer.as_ref(),
            None,
            // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
        )
        .await
        .unwrap_or_else(report_terminal_delivery_error);
        contracts.scopes.evict_turn(&session_id, &turn_id);
        return;
    };

    let workspace_profile_id = workspace_profile_scope(active_profile_id.as_deref(), &session_id);
    // Keep two meanings separate: every opened session has an effective
    // workspace root for tools/goals/UI, but only a Tier-1 client cwd or Tier-2
    // operator default is a runtime hint that may relocate transcript storage.
    // A derived Tier-3 workspace therefore yields `hint == None`.
    let workspace_binding = state
        .server_runtime()
        .session_workspaces
        .snapshot(&workspace_profile_id, &session_id);
    let hint = workspace_binding
        .as_ref()
        .and_then(|binding| binding.runtime_hint.clone());
    // The optional OUP launch budget belongs to the peer slug, so reconnects
    // cannot reset it by opening a different session id. A turn may overshoot
    // the limit; its spend is charged at the terminal boundary below.
    // UPCR-2026-035: a request context's turns spend the OWNING peer's budget.
    if let Some(slug) = crate::peers::budget_peer_slug(&session_id) {
        let peer_budget_root = profile_runtime.data_dir.join("peers");
        match peer_token_budget_status(&peer_budget_root, slug) {
            Ok(Some(status)) if status.used >= status.limit => {
                let message = format!(
                    "peer '{slug}' token budget exhausted ({} used / {} limit)",
                    status.used, status.limit
                );
                try_emit_terminal(
                    &turn_state,
                    TerminalReason::Errored,
                    &ws,
                    &ledger,
                    &session_id,
                    &turn_id,
                    Some(("peer_token_budget_exceeded", message.as_str())),
                    None,
                    steer_buffer.as_ref(),
                    Some(&peer_budget_root),
                )
                .await
                .unwrap_or_else(report_terminal_delivery_error);
                contracts.scopes.evict_turn(&session_id, &turn_id);
                return;
            }
            Err(message) => {
                try_emit_terminal(
                    &turn_state,
                    TerminalReason::Errored,
                    &ws,
                    &ledger,
                    &session_id,
                    &turn_id,
                    Some(("peer_token_budget_unavailable", message.as_str())),
                    None,
                    steer_buffer.as_ref(),
                    Some(&peer_budget_root),
                )
                .await
                .unwrap_or_else(report_terminal_delivery_error);
                contracts.scopes.evict_turn(&session_id, &turn_id);
                return;
            }
            Ok(_) => {}
        }
    }
    // #1857 PR 5a — THE LOAD-BEARING SEAM: on a goal turn, stash the resolved
    // controller workspace root on the goal record (keyed by the SCOPED
    // `goal_session_key`) BEFORE the keeper's `goal_plan` can run mid-turn. It
    // MUST equal the effective tool workspace (including the derived Tier-3
    // root), so `Fleet::create` stamps the EXACT root a later `ChildDone` wake
    // rehydrates a headless keeper with (PR 4b) — a fabricated root would
    // silently execute against the wrong repo after a restart. A headless
    // pre-fleet `GoalContinue` with no established binding still passes `None`,
    // which leaves any previously captured root intact.
    if let Some(goal_ctx) = goal_context.as_ref() {
        default_agent_orchestrator().set_goal_workspace_binding(
            &goal_ctx.goal_session_key,
            workspace_binding.as_ref().map(|binding| {
                (
                    binding.root.to_string_lossy().into_owned(),
                    binding.runtime_hint.is_some(),
                )
            }),
        );
    }
    let permissions_epoch = state.session_cache.session_generation(&session_id);
    let permissions =
        match effective_permissions_for_session(&state, &session_id, active_profile_id.as_deref())
            .await
        {
            Ok(permissions) => permissions,
            Err(error) => {
                let message = error.message.clone();
                try_emit_terminal(
                    &turn_state,
                    TerminalReason::Errored,
                    &ws,
                    &ledger,
                    &session_id,
                    &turn_id,
                    Some(("permission_denied", message.as_str())),
                    None,
                    steer_buffer.as_ref(),
                    None,
                    // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
                )
                .await
                .unwrap_or_else(report_terminal_delivery_error);
                contracts.scopes.evict_turn(&session_id, &turn_id);
                return;
            }
        };
    let session_runtime = match state
        .session_cache
        .get_or_init_with_permissions(
            &profile_runtime,
            session_id.clone(),
            hint,
            permissions,
            permissions_epoch,
        )
        .await
    {
        Ok(rt) => rt,
        Err(error) => {
            try_emit_terminal(
                &turn_state,
                TerminalReason::Errored,
                &ws,
                &ledger,
                &session_id,
                &turn_id,
                Some(("runtime_unavailable", &error.to_string())),
                None,
                steer_buffer.as_ref(),
                None,
                // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
            )
            .await
            .unwrap_or_else(report_terminal_delivery_error);
            contracts.scopes.evict_turn(&session_id, &turn_id);
            return;
        }
    };
    #[cfg(unix)]
    let _chat_writer = if let Some(root) = session_runtime.chat_root.as_deref() {
        match delivered_text::admit_chat_writer(&state, &session_runtime, root).await {
            Ok(writer) => Some(writer),
            Err(error) => {
                let kind = error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("kind"))
                    .and_then(Value::as_str)
                    .unwrap_or("runtime_unavailable");
                try_emit_terminal(
                    &turn_state,
                    TerminalReason::Errored,
                    &ws,
                    &ledger,
                    &session_id,
                    &turn_id,
                    Some((kind, &error.message)),
                    None,
                    steer_buffer.as_ref(),
                    None,
                )
                .await
                .unwrap_or_else(report_terminal_delivery_error);
                contracts.scopes.evict_turn(&session_id, &turn_id);
                return;
            }
        }
    } else {
        None
    };
    // #2244 — `on_turn_end` fires at this turn's terminal below (completed,
    // errored, or interrupted). On the done/error arms it fires BEFORE the
    // terminal frame is emitted, so a client that observes the turn's end —
    // including a one-shot `octos chat -m` whose process exits right after —
    // can rely on the hook having run; the interrupt arm fires right after
    // its frame instead, to stay inside the 5s interrupt-ack deadline.
    // Resolved once here from the same profile the turn's agent hooks come
    // from; `None` (no hooks configured) makes each fire a no-op.
    // UPCR-2026-034 — a cached runtime outlives its binding: re-check it at
    // every turn start so a closed app peer or request context never runs
    // again, even when its runtime is still cached.
    if let crate::peers::app_binding::SessionAppBinding::Refused(reason) =
        crate::peers::app_binding::resolve_session_app_binding(
            &session_runtime.profile.data_dir.join("peers"),
            &session_id,
        )
    {
        try_emit_terminal(
            &turn_state,
            TerminalReason::Errored,
            &ws,
            &ledger,
            &session_id,
            &turn_id,
            Some(("session_binding_closed", &reason)),
            None,
            steer_buffer.as_ref(),
            None,
        )
        .await
        .unwrap_or_else(report_terminal_delivery_error);
        contracts.scopes.evict_turn(&session_id, &turn_id);
        return;
    }
    // T-0653: the runtime was just built from the live chat record. A
    // connection that may drive only chats does not run in a session that is
    // no longer one, as a chat deleted after its turn was admitted is.
    if ws.chats_only() && session_runtime.chat_root.is_none() {
        try_emit_terminal(
            &turn_state,
            TerminalReason::Errored,
            &ws,
            &ledger,
            &session_id,
            &turn_id,
            Some(("runtime_unavailable", "the session is no longer a chat")),
            None,
            steer_buffer.as_ref(),
            None,
        )
        .await
        .unwrap_or_else(report_terminal_delivery_error);
        contracts.scopes.evict_turn(&session_id, &turn_id);
        return;
    }
    let turn_end_hooks = session_runtime.profile.hook_executor.clone();
    let turn_end_hook_ctx = octos_agent::HookContext {
        session_id: Some(session_id.to_string()),
        profile_id: Some(session_runtime.profile.profile_id.clone()),
    };
    // Outer-loop #4 (§4.2): this turn's peers root — `Some` ONLY when this
    // session is a peer (topic `peer-<slug>`) running under the profile's
    // data dir. The interrupted-terminal release below keys the slot registry
    // by exactly this root + slug; `None` keeps every master turn off the
    // registry entirely.
    let peers_root: Option<std::path::PathBuf> =
        peer_slug_and_profile(&session_id).map(|_| session_runtime.profile.data_dir.join("peers"));
    // Per-project ledger isolation (#1666): every event this turn appends
    // must land under the session's per-cwd storage identity. `session/open`
    // registered it already for the normal flow; re-registering here is an
    // idempotent no-op that also covers turns whose runtime re-materialized
    // (e.g. after cache eviction) without a fresh open.
    register_session_ledger_scope(&state, &ledger, &session_runtime);
    // Peer-goal soak fix (codex High #3): PIN this turn's cwd-scoped goal store
    // key now, right after the scope was (re-)registered above, instead of
    // re-resolving it at turn completion. `goal_scopes` is a process-global
    // last-writer-wins map keyed by the plain wire id (`set_goal_scope`), so a
    // second folder sharing this wire id that opens/activates mid-turn would
    // overwrite it — and a turn-end re-resolve would then read that OTHER
    // folder's goal and repaint it onto THIS connection's chip. Capturing here
    // mirrors how the autonomous path pins `goal_ctx.goal_session_key` at
    // dispatch.
    let turn_pinned_goal_key = default_agent_orchestrator().scoped_goal_key(&session_id);
    let usage_profile_id = active_profile_id
        .clone()
        .or_else(|| session_id.profile_id().map(ToOwned::to_owned))
        .unwrap_or_else(|| profile_runtime.profile_id.clone());
    let usage_ledger = match PersistentUsageLedger::open(&session_runtime.profile.data_dir).await {
        Ok(ledger) => Some(Arc::new(ledger)),
        Err(error) => {
            warn!(
                session = %session_id.0,
                profile_id = %usage_profile_id,
                path = %session_runtime.profile.data_dir.join(USAGE_LEDGER_FILE).display(),
                error = %error,
                "usage ledger unavailable; continuing turn without durable usage record"
            );
            None
        }
    };
    // Session-cumulative usage base for cost emissions (codex #1632 P1):
    // this path builds a FRESH agent per turn, so without a seeded base
    // every `cost_update` reported turn-only "session" figures. Hydrate
    // from the ledger this same path writes each completed run to —
    // making the emitted `session_*` figures cover the whole session
    // across turns, reconnects, and the per-turn agent rebuild. The
    // completed-run write below lands before the client can start the
    // next turn on this session, so the next hydration includes it.
    let session_usage_base = octos_agent::SharedSessionUsage::default();
    if let Some(ledger) = usage_ledger.as_ref() {
        match ledger.session_totals(&session_id.to_string()).await {
            Ok(totals) if totals.run_count > 0 => {
                session_usage_base.seed(octos_agent::SessionUsageSnapshot {
                    input_tokens: totals.input_tokens,
                    output_tokens: totals.output_tokens,
                    spend_usd: totals.estimated_cost_usd,
                    priced_runs: if totals.estimated_cost_usd > 0.0 {
                        totals.run_count
                    } else {
                        0
                    },
                });
            }
            Ok(_) => {}
            Err(error) => {
                warn!(
                    session = %session_id.0,
                    error = %error,
                    "failed to hydrate session usage base from ledger"
                );
            }
        }
    }

    // Source the per-session primitives from the SessionRuntime.
    //
    // `tool_registry` is an OWNED `ToolRegistry` we mutate per-turn
    // (`set_background_result_sender`, `register(send_file_tool)`,
    // `supervisor().set_on_change`). We snapshot from the shared
    // `Arc<ToolRegistry>` so per-turn mutation does not race with the
    // cached SessionRuntime.
    let sessions = session_runtime.sessions.clone();
    let gathered_peer_results = GatheredPeerResults::default();
    // #1128 codex P1 re-review #2 — pre-turn assistant-message count
    // snapshot off the SessionRuntime's session manager (the source
    // of truth for persisted turns). Used at end-of-turn to find the
    // model's reply and re-schedule self-paced / maintenance loops.
    //
    // Goal completion uses only the committed final-answer event; it must
    // not use this legacy history fallback, which may contain partial or
    // background assistant rows.
    let needs_pre_assistant_count = loop_id_for_self_paced.is_some();
    let pre_assistant_count_for_post_turn: Option<usize> = if needs_pre_assistant_count {
        let mut guard = sessions.lock().await;
        let session = guard.get_or_create(&session_id).await;
        Some(
            session
                .get_history(usize::MAX)
                .iter()
                .filter(|message| matches!(message.role, MessageRole::Assistant))
                .count(),
        )
    } else {
        None
    };
    // #1133 — wall-clock start for the goal-turn elapsed accountant.
    // Captured outside the agent_task spawn so we measure end-to-end
    // turn wall-clock (LLM + tool roundtrips + persistence), matching
    // the chat path's `maybe_advance_goal_runtime_after_turn(goal_turn_start)`
    // pattern in `SessionActor`.
    let goal_turn_start = goal_context.as_ref().map(|_| std::time::Instant::now());
    // #1650 — wall-clock for the *interactive* (non-goal_context) path.
    // An interactive turn can still be charged against the session's
    // active goal (the counter must climb while the user drives), so
    // capture its start here symmetrically to `goal_turn_start`.
    let interactive_turn_start = goal_context.is_none().then(std::time::Instant::now);
    // Voice-turn lean-prompt signal. Derived cheaply from the turn's media
    // (an audio attachment) WITHOUT waiting for STT — a safe over-approximation
    // of `had_audio_input` that is available before the tool registry and the
    // prompt-context bridge are built. When set we (1) defer all non-essential
    // tools so the spoken turn's first LLM call carries a lean tool set, and
    // (2) cap the projected history the context bridge sends to the model.
    // Both shrink the prompt prefill, which dominates voice-turn latency.
    let voice_turn_hint = params
        .media
        .iter()
        .any(|file_ref| octos_bus::media::is_audio(&file_ref.path));
    let mut tool_registry = session_runtime.tools.snapshot_excluding(&[]);
    tool_registry.set_active_context(normalize_tool_context(params.tool_context.as_deref()));
    // Stamp the per-turn snapshot with this session's key so
    // `spawn::register_with_lineage` writes `session_key:
    // Some(<session_id.0>)` onto every `BackgroundTask` it tracks
    // (`spawn.rs:2672`). Without this, `snapshot_excluding` clears
    // `session_key` to `None` and the
    // `TaskSupervisor::get_tasks_for_session` filter
    // (`task_supervisor.rs:2237`) drops every task — `session/tasks.list`
    // returns `[]` even after the live supervisor is registered with
    // `SessionTaskQueryStore` below. Mirrors `session_actor.rs:2671`
    // for the WS path.
    tool_registry.set_session_key(session_id.to_string());
    // RFC-0 (#1289): the `activate_tools` meta-tool was removed — no per-turn
    // re-registration/rewiring needed.
    // RFC-1 fixup (codex P2): apply the SAME freshness pattern to the
    // `mofa_make` / `mofa_describe_content_type` dispatcher pair.
    // `snapshot_excluding` clones `Arc<dyn Tool>` instances, so the
    // dispatcher in the per-turn registry is the SAME object as the
    // SessionRuntime's cached dispatcher. Calling
    // `wire_mofa_make_registry_back_ref` further down (via
    // `Agent::new_shared`'s central wire, see Fix #1) would mutate
    // that shared dispatcher's `Mutex<Weak<ToolRegistry>>` to point
    // at THIS turn's registry — and overlapping turns/background
    // `mofa_make` runs on the cached session registry would then
    // resolve through the WRONG registry (or, once the per-turn
    // registry drops, an empty Weak → DISPATCHER_ERROR).
    //
    // Mint fresh `MofaMakeTool` + `MofaDescribeContentTypeTool`
    // instances seeded from the existing dispatcher's catalog so the
    // per-turn registry has its own dispatcher object whose Weak is
    // safe to rewire. The SessionRuntime's cached dispatcher keeps
    // its original Weak (set at SessionRuntime bootstrap), so other
    // turns are unaffected.
    if let Some(existing) = tool_registry.get("mofa_make").cloned() {
        if let Some(dispatcher) = existing
            .as_any()
            .downcast_ref::<octos_agent::MofaMakeTool>()
        {
            let entries = dispatcher.entries();
            let fresh_dispatcher = octos_agent::MofaMakeTool::new();
            for entry in &entries {
                fresh_dispatcher.register_or_replace(entry.clone());
            }
            tool_registry.register(fresh_dispatcher);

            if tool_registry.get("mofa_describe_content_type").is_some() {
                let fresh_describe = octos_agent::MofaDescribeContentTypeTool::new();
                for entry in &entries {
                    fresh_describe.register_or_replace(entry.clone());
                }
                tool_registry.register(fresh_describe);
            }
        }
    }

    // Slides session structural guardrail — PR #1265 follow-up.
    //
    // The gateway path applies the same activate-media + mofa_* retain in
    // `session_actor.rs` (search for `keep_tool_in_slides_session`). The
    // WS turn handler was missing the equivalent, so slides topics opened
    // through the web dashboard kept the full `mofa_*` plugin surface —
    // weaker fallback models could and did misroute the workflow to
    // `mofa_list_styles`, `mofa_site`, `mofa_youtube`, etc. instead of
    // following the prompt's `glob("styles/*.toml")` + `mofa_slides`
    // discipline (see `prompts/slides_default.txt`). Mirror the gateway
    // pattern: retain only `mofa_slides` among the `mofa_*` skills.
    // Non-`mofa_*` tools (file ops, web, shell, send_file, contract
    // checks) are untouched. RFC-0 (#1289): no `activate("group:media")`
    // step — deferral was removed, so all enabled tools are already visible.
    let is_slides_session = session_id
        .topic()
        .is_some_and(|topic| topic.starts_with("slides"));
    if is_slides_session {
        tool_registry.retain(octos_agent::keep_tool_in_slides_session);
    }

    let workspace_root: Option<PathBuf> = Some(session_runtime.workspace_root.clone());
    // #peer-model — a peer session whose staging recorded a valid model LANE
    // (`peers/<slug>/model`) runs its turns on that `sub_provider` instead of
    // the profile's primary; every other session (and any missing/unmatched/
    // unbuildable lane) falls back to the profile's primary provider.
    let llm_provider = session_llm_provider_for(&session_id, &session_runtime);
    let memory_store: Arc<octos_memory::EpisodeStore> = session_runtime.memory.episodes.clone();
    let mut agent_config = session_runtime.agent.agent_config();
    // A human-driven turn does not become unattended merely because it
    // arrived over OUP. Local chat/ACP and remote interactive clients share
    // this policy; explicit profile caps still win for either intent.
    agent_config.max_iterations = crate::runtime::turn_policy::max_iterations(
        session_runtime.profile.max_iterations,
        if internal_master_continuation {
            crate::runtime::turn_policy::TurnIntent::Autonomous
        } else {
            crate::runtime::turn_policy::TurnIntent::Interactive
        },
    );
    // Per-session reasoning/thinking effort (TUI `/thinking`), persisted
    // server-side so it survives a full serve/TUI restart (in `--stdio` mode a
    // TUI restart respawns the serve; only the disk-backed value reloads).
    //
    // Precedence:
    //   1. A turn that CARRIES `reasoning_effort` wins — apply it AND persist it
    //      for this session so a later restart (or a turn that omits it) sees
    //      the same value.
    //   2. A turn that OMITS it falls back to the persisted stored value, so the
    //      stored choice is authoritative across a restart even before the
    //      client re-sends it.
    //   3. No turn-param and nothing stored → the gateway/profile default is
    //      left untouched (no override).
    // Providers translate the chosen effort per model (no-op for models without
    // a reasoning style).
    let effort_data_dir = sessions.lock().await.data_dir();
    let resolved_effort =
        crate::api::ui_protocol_reasoning_effort::resolve_and_persist_reasoning_effort(
            &effort_data_dir,
            &session_id,
            params.reasoning_effort,
            // A user turn is authoritative: when it omits the effort the user
            // chose "default", so clear the stored override. Server-initiated
            // continuations keep falling back to the stored value.
            !internal_master_continuation,
        )
        .await;
    if let Some(level) = resolved_effort {
        agent_config.reasoning_effort = Some(reasoning_effort_from_wire(level));
    }
    // Per-session system prompt override. Gateway path reads
    // `data_dir/session_prompts/<topic>.md` for structured-template
    // sessions (`/new slides X`, `/new site X`) and CONCATENATES the
    // session prompt onto its base prompt (see
    // `gateway_runtime.rs:1864-1878` — `format!("{base}\n\n{session_prompt}")`).
    // The AppUI/WS turn path never had any wiring for the session
    // prompt, so slides/site sessions on the web UI fell back to the
    // generic agent prompt and lost their workflow guidance.
    //
    // Mirror the gateway pattern: append the session prompt onto the
    // profile snapshot rather than replacing it. The snapshot carries
    // the profile's memory bank, skills index, persona, and other
    // dynamic context — none of which the session prompt should
    // supplant. The session prompt is workflow-specific guidance that
    // augments rather than replaces.
    // Same refresh-before-snapshot rule as the review path: the cached
    // agent's memory segment must be current before the per-turn agent
    // clones its prompt.
    // The turn's prompt lets the memory segment rank bank pages for it.
    // UPCR-2026-035: the app's private context (its memory namespace, its
    // workspace, instructions and session prompt) reaches the model only on
    // turns driven by the peer's host connection. A foreign connection's
    // turn, and any kernel-internal continuation, on an app peer's session
    // gets neither the app's context nor the profile's.
    let app_context_allowed = crate::peers::host_tools::app_context_allowed(
        &session_runtime.profile.data_dir.join("peers"),
        &session_id,
        host_tools_turn_connection(&ws, internal_master_continuation),
    );
    session_runtime
        .agent
        .refresh_prompt_segments_for(Some(prompt.as_str()))
        .await;
    let combined_memory_segment = session_runtime
        .agent
        .prompt_segment_snapshot(octos_agent::MEMORY_SEGMENT_NAME)
        .unwrap_or_default();
    let volatile_memory_context = if app_context_allowed {
        octos_agent::volatile_memory_content(
            &combined_memory_segment,
            session_runtime.memory.refresh_enabled,
        )
    } else {
        String::new()
    };
    let stable_memory_policy =
        octos_agent::stable_memory_instructions(session_runtime.memory.refresh_enabled);
    let agent_snapshot = session_runtime
        .agent
        .system_prompt_snapshot_replacing_segment(
            octos_agent::MEMORY_SEGMENT_NAME,
            &stable_memory_policy,
        );
    let system_prompt_base = if !app_context_allowed {
        WITHHELD_APP_CONTEXT_PROMPT.to_owned()
    } else {
        match session_id.topic().and_then(|topic| {
            crate::project_templates::read_session_prompt(&session_runtime.profile.data_dir, topic)
        }) {
            Some(session_prompt) => format!("{agent_snapshot}\n\n{session_prompt}"),
            None => agent_snapshot,
        }
    };

    // Wave4-A: emit an initial `router/status` snapshot adjacent to
    // `turn/started` so clients can render the routing pill before the
    // first token. No-op when this profile has no `AdaptiveRouter`
    // attached (single-provider or `enabled = false`).
    let adaptive_router_ref = session_runtime.profile.adaptive_router.clone();
    emit_router_status_durable(&ws, &ledger, &session_id, adaptive_router_ref.as_ref()).await;

    // Wave4-A: subscribe to the AdaptiveRouter's broadcast channel and
    // forward `FailoverEvent`s as `router/failover` notifications for
    // the duration of this turn. The abort handle ends the forwarder
    // when the turn ends — see the `.abort()` call near
    // `try_emit_terminal(, steer_buffer.as_ref())` below.
    let failover_forwarder = spawn_router_failover_forwarder(
        ws.clone(),
        ledger.clone(),
        session_id.clone(),
        adaptive_router_ref.clone(),
    );
    let _failover_abort = failover_forwarder.as_ref().map(|handle| AbortOnDrop {
        abort: handle.abort_handle(),
    });

    let slash_ctx = ws_slash::SlashCommandContext {
        sessions: sessions.clone(),
        session_id: session_id.clone(),
        data_dir: session_runtime.profile.data_dir.clone(),
        profile_id: session_id
            .profile_id()
            .map(ToOwned::to_owned)
            .or_else(|| routed_profile_id.clone()),
        workspace_root: Some(session_runtime.workspace_root.clone()),
    };
    if let Some(reply) = ws_slash::try_dispatch_slash_command(&prompt, &slash_ctx).await {
        // #436 P1 #3 — a `/`-prefixed injected message is CONSUMED here (the
        // command runs + is persisted) and returns before the agent-dispatch
        // flag point below. Mark it dispatched so the continuation runner
        // COMPLETES it rather than keeping it durable — otherwise a slash-shaped
        // peer_send_input injection would be re-delivered after a restart.
        if let Some(flag) = turn_dispatched.as_ref() {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
        let user_turn_id = turn_id.0.to_string();
        let user_message = pre_stamp_turn_thread_id(Message::user(prompt.clone()), &user_turn_id);
        let assistant_message = pre_stamp_turn_thread_id(Message::assistant(reply), &user_turn_id);
        {
            let mut mgr = sessions.lock().await;
            let _ = mgr.add_message_with_seq(&session_id, user_message).await;
            let _ = mgr
                .add_message_with_seq(&session_id, assistant_message)
                .await;
        }
        stop_failover_forwarder(failover_forwarder).await;
        try_emit_terminal(
            &turn_state,
            TerminalReason::Completed,
            &ws,
            &ledger,
            &session_id,
            &turn_id,
            None,
            // Slash-command shortcut bypasses the LLM entirely; the
            // reply is canned and no token meter ran.
            None,
            steer_buffer.as_ref(),
            peers_root.as_deref(),
            // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
        )
        .await
        .unwrap_or_else(report_terminal_delivery_error);
        contracts.scopes.evict_turn(&session_id, &turn_id);
        return;
    }

    let raw_history: Vec<Message> = {
        let mut sessions = sessions.lock().await;
        let session = sessions.get_or_create(&session_id).await;
        // Validate the ledger against the canonical source head, not a bounded
        // prompt tail. A compacted snapshot can have source_seq values far
        // above 50; comparing that watermark with `get_history(50).len()` can
        // misclassify a stale snapshot and hide rows appended afterward.
        // Prompt bounding remains ContextManager's projection responsibility.
        session.messages.clone()
    };
    // The conversation has no message yet: this turn's is its first.
    let opens_the_conversation = raw_history.is_empty();
    // Resolve a lazily-probed context window before threshold compaction.
    llm_provider.ensure_ready().await;
    let episode_handoff = crate::conversation_episode::BridgeMemoryContext {
        profile_id: session_runtime.profile.profile_id.clone(),
        workspace_root: session_runtime.workspace_root.clone(),
        memory: session_runtime.memory.episodes.clone(),
        memory_enabled: session_runtime.agent.agent_config().save_episodes,
        embedder: session_runtime.profile.embedder.clone(),
        recall: Some(session_runtime.memory.recall.clone()),
    };
    let (
        mut history,
        context_manager,
        context_lifecycle_notifications,
        _appui_context_registration,
    ) = appui_context_history_for_agent(
        state.server_runtime(),
        // Root the context ledger at the session's TRANSCRIPT root, not the
        // profile-global data dir: with `appui.sessions_in_cwd` the
        // transcript relocates to `<cwd>/.octos/<profile>` and a
        // profile-rooted context ledger is SHARED across projects that
        // reuse the same session key — project B's snapshot would beat
        // project A's raw history on rebuild and leak B's conversation
        // into A's LLM context (#1666). Flag-OFF: `sessions_root ==
        // profile.data_dir`, byte-identical.
        &session_runtime.sessions_root,
        &session_id,
        &raw_history,
        &llm_provider,
        session_compaction_llm_enabled(&session_runtime.profile.profile_id, &session_id, &state),
        "appui_pre_turn",
        Some(&episode_handoff),
    );
    for notification in context_lifecycle_notifications {
        if features.context_lifecycle_available() {
            let _ = send_notification_durable(&ws, &ledger, notification);
        } else if let Err(error) =
            ledger.try_append_notification_from(notification, ws.connection_id())
        {
            warn_ledger_failure("pre-turn context lifecycle", &error);
        }
    }

    // For hosted multi-tenant standalone serve, the file API resolves
    // `/api/files/...` against the per-profile data dir (`<server_data>/
    // profiles/<profile>/data`), not the server-wide one. Plugin output
    // must land under the SAME root the file API will check, otherwise
    // `resolve_legacy_file_request` rejects it.
    //
    // The active profile id can come from three places, in order:
    //   1. `session_id.profile_id()` — when the SPA encodes it via
    //      `SessionKey::with_profile`. Bare-channel session ids
    //      (`web-…`) skip this.
    //   2. `routed_profile_id` — derived from the connection's `Host`
    //      header during WS handshake. Hosted admin-token requests land
    //      here; the SPA at `dspfac.crew.ominix.io` matches.
    //   3. The registered `ProfileRuntime`'s `data_dir` when M11-E
    //      materialized the SessionRuntime.
    // Falls back to the server-wide data dir for local sessions / dev.
    let plugin_root_dir = session_runtime.profile.data_dir.clone();

    // C1 fix: create the progress channel + drop counter UP HERE — BEFORE
    // the `enable_persistence` block below — so the supervisor `on_change`
    // callback (which captures clones of these) can be installed BEFORE
    // `enable_persistence`. The orphan-task sweep that runs inside
    // `enable_persistence` fires terminal `mark_failed("orphaned across
    // restart")` transitions; if `on_change` is installed AFTER persistence
    // (the pre-C1 ordering) the sweep's `notify_change` hits
    // `on_change == None` and the `task_updated` event is silently dropped,
    // leaving the TUI task count stuck at "N running". The channel itself is
    // consumed (`progress_rx` drained) much later in the function — only its
    // sender clone needs to exist this early.
    let (progress_tx, mut progress_rx) =
        tokio::sync::mpsc::channel::<String>(PROGRESS_CHANNEL_CAPACITY);
    let progress_dropped = Arc::new(AtomicU64::new(0));

    // Wire `BackgroundResultSender` + `SendFileTool` so spawn_only tool
    // completions and explicit `send_file` calls persist as assistant
    // messages on the session and reach connected clients through the
    // post-commit canonical v2 envelope path. Without this, the api/serve
    // path drops spawn_only file deliveries on the floor — gateway wires the
    // equivalent in `session_actor.rs::deliver_background_notification`.
    //
    // The canonical persist
    // (`octos_bus::session::persist_message_through_canonical_path`)
    // serialises with other writers via a per-key Tokio mutex, so this is
    // safe to invoke from a `tokio::spawn`-driven background task that may
    // complete after the originating turn has ended. After each persist we
    // invalidate the cached `SessionManager` so `session/hydrate` and
    // `/api/sessions/:id/messages` reads pick up the new row instead of
    // the pre-persist snapshot (matches `ApiChannel::persist_to_session`'s
    // post-write invalidate at `api_channel.rs:1503`).
    //
    // A background commit carries task context through the task-local observer
    // override, which emits exactly one `background_child_completed` payload
    // after the canonical session write succeeds.
    {
        let bg_data_dir = sessions.lock().await.data_dir().to_path_buf();
        let bg_sessions = sessions.clone();
        let bg_session_id = session_id.clone();
        let bg_thread_id = turn_id.0.to_string();
        let bg_turn_id = turn_id.clone();
        let task_state_path = ui_protocol_task_output::task_state_path(&bg_data_dir, &session_id);
        let task_supervisor = tool_registry.supervisor();
        background_work.attach(&task_supervisor);
        // PR #1324 follow-up (L3 WS coverage gap): wire the spawn_only
        // post-spawn failure signal BEFORE `enable_persistence` so the
        // orphan-task sweep at `task_supervisor.rs:1164-1166` —
        // which can `mark_failed` resurrected tasks — does NOT
        // silently drop the recovery turn. We re-inject the failure
        // into the global master continuation queue (drained on every
        // `appui_continuation_tick`). `default_agent_orchestrator()`
        // is a process-wide singleton, so the callback survives both
        // the per-turn `tool_registry` drop AND a closed WS
        // connection — on next subscribe, the queued
        // `External("spawn_only_failure")` continuation fires and
        // `master_continuation_prompt` renders the recovery body.
        //
        // #2020: the gateway now enqueues onto this same queue from its own
        // `set_on_failure_signal` (it used to own a separate
        // `ActorMessage::RecoveryHint` inbox), so both runtime modes
        // re-enter through one transport.
        //
        // The per-connection drain filter
        // (`maybe_spawn_appui_master_continuation_runner`) takes
        // exactly one continuation per session per tick, so the
        // dedupe key on the request collapses repeated `mark_failed`
        // calls onto one recovery turn even if `notify_failure`
        // re-fires through a sibling path.
        let failure_session_id = session_id.clone();
        let failure_profile_id = active_profile_id
            .clone()
            .or_else(|| routed_profile_id.clone())
            .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned());
        let failure_work = background_work.clone();
        task_supervisor.set_on_failure_signal(move |signal| {
            failure_work.while_authorized(|| {
                let outcome = default_agent_orchestrator().enqueue_spawn_only_failure_continuation(
                    &failure_session_id,
                    &failure_profile_id,
                    signal,
                );
                if outcome.is_duplicate() {
                    debug!(
                        session = %failure_session_id,
                        task_id = %signal.task_id,
                        tool = %signal.tool_name,
                        "spawn_only failure recovery continuation suppressed (duplicate dedupe key)"
                    );
                } else {
                    info!(
                        session = %failure_session_id,
                        task_id = %signal.task_id,
                        tool = %signal.tool_name,
                        "spawn_only failure recovery continuation queued (WS path)"
                    );
                }
            });
        });
        // C1 fix: wire the supervisor `on_change` callback BEFORE
        // `enable_persistence` — same ordering rule as `set_on_failure_signal`
        // above. The orphan-task sweep that runs inside `enable_persistence`
        // fires terminal `mark_failed("orphaned across restart")`
        // transitions; if `on_change` is installed AFTER persistence (the
        // pre-C1 ordering, where it lived next to the per-turn agent build)
        // the sweep's `notify_change` hits `on_change == None` and the
        // `task_updated` WS event is silently dropped, leaving the TUI task
        // count stuck at "N running" / chip "Orchestrating".
        // M9-06: terminal updates (completed/failed/cancelled) must not be
        // dropped under WebSocket backpressure either — see
        // `forward_task_progress_to_channel`.
        let progress_tx_for_tasks = progress_tx.clone();
        let task_progress_dropped = progress_dropped.clone();
        // mini5 soak fix: thread the turn's resolved runtime profile into the
        // agent-record mirror so the terminal-agent continuation inherits the
        // profile the turn actually runs under (mirrors `failure_profile_id`
        // above) instead of the bare-session-key "_main" fallback that left
        // the task-completion re-entry stranded (`runtime_unavailable` /
        // profile-scoped drain skip).
        let change_profile_id = active_profile_id
            .clone()
            .or_else(|| routed_profile_id.clone())
            .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned());
        // Stuck-chip fix: a spawn_only background task that goes TERMINAL after
        // its spawning turn ended has no live `progress_tx_for_tasks` receiver
        // (it was torn down at end-of-turn), so the terminal `task_progress` +
        // `agent_updated` frames are silently dropped and the chip stays on
        // "Orchestrating…". In addition to the best-effort per-turn channel
        // forward below, mirror the TERMINAL agent record onto the DURABLE,
        // connection-independent ledger (`send_notification_durable` →
        // `ledger.append`) so a reconnecting / sibling client still observes the
        // terminal flip via cursor replay + the live broadcast forwarder. See
        // `forward_terminal_agent_update_durable` for the durability contract.
        let change_ws = ws.clone();
        let change_ledger = ledger.clone();
        let progress_work = background_work.clone();
        task_supervisor.set_on_change(move |task| {
            progress_work.while_authorized(|| {
                forward_task_progress_to_channel(
                    &progress_tx_for_tasks,
                    &task_progress_dropped,
                    task,
                    Some(change_profile_id.as_str()),
                );
                forward_terminal_agent_update_durable(
                    &change_ws,
                    change_ledger.as_ref(),
                    task,
                    Some(change_profile_id.as_str()),
                );
            });
        });
        // #2055 — create the goal-ledger task row at registration time,
        // wired next to the unified terminal sink below (whose settle half,
        // #2054, flips the row at terminal). The turn's goal binding is
        // snapshotted HERE at wiring time, mirroring the #1650
        // dispatch-time `interactive_goal_binding` semantics: an autonomous
        // continuation carries `goal_context` (its goal resolves under the
        // already-scoped store key it was enqueued with, family-2 — never
        // re-scoped), an interactive turn uses the #1935
        // `interactive_goal_id` snapshot. This wiring is REPLACED every
        // turn, so a goal-less turn overwrites a prior goal turn's closure
        // with the no-op rather than leaking a stale binding. No binding ⇒
        // no rows — correct behavior, not an error. The recorder swallows
        // every ledger error (registration must never fail, block, or
        // panic on ledger I/O). The ledger lives under the PROFILE data
        // dir (#1957 rule — never the relocatable sessions root).
        let register_goal_binding: Option<(String, String)> = goal_context
            .as_ref()
            .and_then(|goal_ctx| {
                default_agent_orchestrator()
                    .active_goal_id_under_goal_key(&goal_ctx.goal_session_key, &goal_ctx.profile_id)
                    .map(|goal_id| (goal_id, goal_ctx.profile_id.clone()))
            })
            .or_else(|| {
                interactive_goal_id
                    .clone()
                    .map(|goal_id| (goal_id, goal_charge_profile.clone()))
            });
        // #14 (codex round 2, item A) — the per-turn WS supervisor's restore
        // observer is now the COMPOSED variant (goal resolvers + parked-peer
        // adoption), identical to the gateway actor's
        // `session_actor.rs` wiring. This is the supervisor `peer_handoff`
        // ACTUALLY registers against: `emit_staged` below binds the peer task
        // via `tool_registry.supervisor()` — i.e. THIS fresh per-turn
        // supervisor from `snapshot_excluding` — so the goal-only install
        // here previously left the WS restart-recovery path parking peer
        // rows without ever adopting them. The extra restore consumer in
        // `install_peer_restore_observers_composed` REPLACES the single
        // `on_restore` slot, so the turn-scoped reconcile resolver below
        // would be silently dropped if we installed it first — hence the
        // hand-built restore callback that adopts first, then reconciles
        // through this turn's resolver chain (goal-context key preferred,
        // wire-key fallback — the #2056 round-2 H2b semantics preserved
        // verbatim), both halves over the POST-adoption table.
        let restore_goal_key = goal_context.as_ref().map(|goal_ctx| {
            (
                goal_ctx.goal_session_key.clone(),
                goal_ctx.profile_id.clone(),
            )
        });
        let restore_wire_key = session_id.clone();
        let restore_wire_profile = active_profile_id
            .clone()
            .or_else(|| routed_profile_id.clone())
            .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned());
        let peer_adopt_profile = session_runtime.profile.profile_id.clone();
        let peer_adopt_data_dir = session_runtime.profile.data_dir.clone();
        // #2353 — capture a `Weak`, not strong clones: the composed callback
        // is stored back into THIS supervisor's own `on_restore` slot, so a
        // strong `Arc` clone would cycle (slot → closure → clone → the same
        // allocation) and pin the whole per-turn supervisor until process
        // shutdown. The upgrade can only fail once the turn's registry is
        // gone, when there is nothing left to adopt or reconcile for.
        let restore_supervisor = Arc::downgrade(&task_supervisor);
        let peer_adopt_master = session_id.to_string();
        crate::autonomy::agent_orchestrator::install_peer_restore_observers_composed(
            &task_supervisor,
            &session_runtime.profile.data_dir,
            move || register_goal_binding.clone(),
            move |_restored| {
                let Some(supervisor) = restore_supervisor.upgrade() else {
                    return;
                };
                // B — adopt FIRST (its `mark_completed` re-stashes the
                // task→goal binding from the staged dir's `goal` file), then
                // reconcile the POST-adoption table so the adopted row's
                // terminal verdict reaches the goal ledger.
                crate::peers::adopt_parked_peer_tasks_with_results(
                    &supervisor,
                    &peer_adopt_profile,
                    &peer_adopt_master,
                    &peer_adopt_data_dir,
                    &supervisor.get_all_tasks(),
                );
                let orchestrator = default_agent_orchestrator();
                let binding = if let Some((goal_key, profile)) = restore_goal_key.as_ref() {
                    orchestrator
                        .bound_goal_id_under_goal_key(goal_key, profile)
                        .map(|goal_id| (goal_id, profile.clone()))
                } else {
                    None
                }
                .or_else(|| {
                    orchestrator
                        .bound_goal_id(&restore_wire_key, &restore_wire_profile)
                        .map(|goal_id| (goal_id, restore_wire_profile.clone()))
                });
                if let Some((goal_id, profile)) = binding {
                    orchestrator.reconcile_goal_task_rows_after_restore(
                        &peer_adopt_data_dir,
                        &profile,
                        &goal_id,
                        &supervisor.get_all_tasks(),
                    );
                }
            },
        );
        // Gap-1 unification: the single terminal sink. Routes BOTH success
        // (ChildCompleted) AND failure (recovery) re-entry through ONE
        // profile-resolving call into the master continuation queue. Runs
        // alongside the legacy `set_on_change` (success) and
        // `set_on_failure_signal` (failure, which still owns the deferred
        // fail-before-ack re-emit) wiring — shared dedupe keys collapse the
        // double delivery to one continuation. The threaded
        // `terminal_profile_id` (mirrors `change_profile_id` /
        // `failure_profile_id`) kills the `_main` failure-stranding by
        // construction.
        let terminal_profile_id = active_profile_id
            .clone()
            .or_else(|| routed_profile_id.clone())
            .unwrap_or_else(|| MAIN_PROFILE_ID.to_owned());
        task_supervisor.set_on_terminal(move |event| {
            background_work.while_authorized(|| {
                crate::autonomy::agent_orchestrator::route_terminal_event_to_continuation_queue(
                    event,
                    Some(terminal_profile_id.as_str()),
                );
            });
        });
        if let Err(error) = enable_peer_task_persistence(
            &task_supervisor,
            task_state_path.clone(),
            &session_runtime.profile.data_dir.join("peers"),
            &session_runtime.profile.profile_id,
            &session_id.0,
        ) {
            warn!(
                session_id = %session_id.0,
                error = %error,
                "failed to enable AppUI turn task-supervisor persistence"
            );
        }
        // Register the per-turn supervisor with `SessionTaskQueryStore`
        // so `session/tasks.list` and `session/status.get` can see live
        // spawn_only tasks after the SPA closes + reopens the chat
        // tab mid-flight. The gateway path does this at
        // `session_actor.rs:2668-2669`; the WS turn handler used to
        // skip it, so `query_json` returned `[]` on reopen, the
        // session-task tracker rendered empty, and the runtime tore
        // down its `watchSession` subscriber when `has_bg_tasks=false`.
        //
        // The store holds a `Weak<TaskSupervisor>` so dropping the
        // per-turn `tool_registry` at end of turn lets the entry get
        // pruned naturally by `lookup_live_supervisor`. `register` is
        // safe to call even when `task_query_store` was wired into
        // `AppState` (production); in tests with `None`, the WS path
        // simply skips the registration without erroring.
        if let Some(store) = state.task_query_store.as_ref() {
            store.register(&session_id, &task_supervisor, &bg_data_dir);
        }
        tool_registry.register(octos_agent::CheckBackgroundTasksTool::new(
            task_supervisor.clone(),
            session_id.to_string(),
        ));
        tool_registry.register(octos_agent::ReadTaskOutputTool::new(
            task_supervisor.clone(),
            session_id.to_string(),
            session_runtime.agent.subagent_output_router().cloned(),
            session_runtime.workspace_root.clone(),
        ));

        // Wire spawn_only contract-satisfied path.
        let payload_sessions = bg_sessions.clone();
        let payload_data_dir = bg_data_dir.clone();
        let payload_session_id = bg_session_id.clone();
        let payload_thread_id = bg_thread_id.clone();
        let payload_turn_id = bg_turn_id.clone();
        let payload_context_manager = context_manager.clone();
        let payload_context_dir = session_runtime.sessions_root.clone();
        let payload_server_runtime = state.server_runtime().clone();
        let payload_download_root = session_runtime.profile.data_dir.clone();
        let payload_retention = session_runtime.profile.artifact_retention;
        let background_result_sender: octos_agent::tools::spawn::BackgroundResultSender =
            std::sync::Arc::new(move |payload: BackgroundResultPayload| {
                let sessions = payload_sessions.clone();
                let data_dir = payload_data_dir.clone();
                let download_root = payload_download_root.clone();
                let server_runtime = payload_server_runtime.clone();
                let session_id = payload_session_id.clone();
                let originating_thread_id = payload
                    .originating_thread_id
                    .clone()
                    .filter(|tid| !tid.is_empty());
                let thread_id = originating_thread_id
                    .clone()
                    .unwrap_or_else(|| payload_thread_id.clone());
                let task_label = payload.task_label.clone();
                // `effective_envelope_media` carries the artifact list on
                // the background-child payload. The `NotConfigured`
                // `send_file` fallback contributes its sent-file paths;
                // contract-satisfied payloads use their direct media list.
                // OUP persists the SAME media on its canonical completion:
                // replay/hydration verifies the exact durable row against
                // that envelope. Empty per-file companions remain durable
                // but are not visible answer rows. Other channel consumers
                // retain the producer's separate media fields unchanged.
                let media =
                    crate::api::ui_protocol_alpha9_bridge::effective_envelope_media(&payload);
                let kind = payload.kind;
                let raw_content = payload.content.clone();
                let task_id = payload.task_id.clone();
                // Pull the originating user cmid out before the async block
                // so `background_child_completed` can set
                // `response_to_client_message_id`. Empty strings collapse
                // to `None` so the reducer never sees an unusable id.
                let originating_client_message_id = payload
                    .originating_client_message_id
                    .clone()
                    .filter(|s| !s.is_empty());
                let originating_tool_call_id =
                    payload.tool_call_id.clone().filter(|s| !s.is_empty());
                let turn_id = payload_turn_id.clone();
                let context_manager = payload_context_manager.clone();
                let context_dir = payload_context_dir.clone();
                Box::pin(async move {
                    // `trim().is_empty()` so a whitespace-only `raw_content`
                    // (e.g. an emitter that printed just "\n") gets the
                    // friendly "delivered/completed" fallback bubble instead
                    // of a chat row containing just a newline.
                    let content_text = match kind {
                        BackgroundResultKind::Notification => {
                            if raw_content.trim().is_empty() && !media.is_empty() {
                                format!("✅ {} delivered.", task_label)
                            } else {
                                raw_content
                            }
                        }
                        BackgroundResultKind::Report => {
                            if raw_content.trim().is_empty() && !media.is_empty() {
                                format!("✅ {} completed.", task_label)
                            } else {
                                // Mini4 re-review forensic: the old
                                // `take(300) + "…"` preview (no pointer, no
                                // recovery path) starved the parent of a
                                // child's multi-KB report — combined with the
                                // then-empty `read_task_output`, models
                                // concluded the result "was lost" and re-did
                                // or overwrote the child's work.
                                format_spawn_report_announcement(
                                    &task_label,
                                    &raw_content,
                                    task_id.as_deref(),
                                )
                            }
                        }
                    };
                    let task_id_clean = task_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let projection =
                        MessageProjectionOverride::BackgroundChild(BackgroundChildProjection {
                            parent_turn_id: turn_id.0.to_string(),
                            response_to_client_message_id: originating_client_message_id.clone(),
                            task_id: task_id_clean,
                            tool_call_id: originating_tool_call_id.clone(),
                            media: media.clone(),
                        });
                    let mut message = Message::assistant_with_thread(
                        content_text,
                        octos_core::ThreadId::new(thread_id),
                    );
                    message.media = media;
                    store_delivered_media_copies(
                        &download_root,
                        &session_id,
                        &mut message,
                        payload_retention,
                    )
                    .await;
                    let persisted = MESSAGE_PROJECTION_OVERRIDE
                        .scope(
                            Some(projection),
                            persist_assistant_with_media(
                                &sessions,
                                &data_dir,
                                &session_id,
                                message,
                                &task_label,
                            ),
                        )
                        .await;
                    match persisted.as_ref() {
                        Ok((message, seq)) => {
                            record_appui_context_manager_background_message(
                                &server_runtime,
                                &context_dir,
                                &context_manager,
                                &session_id,
                                message,
                                *seq,
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                session_id = %session_id.0,
                                task_label,
                                %error,
                                "background result persist failed; no canonical child envelope emitted"
                            );
                        }
                    }
                    persisted.is_ok()
                })
            });
        tool_registry.set_background_result_sender(background_result_sender.clone());

        // Build the SendFile channel + path config UP HERE (before
        // SpawnTool construction) so we can hand the same `out_tx` and
        // base-dir set to BOTH the parent SendFileTool registration
        // AND the spawn-child SendFileTool factory. Pre-fix the child
        // registry only inherited builtins + plugins + pipeline_factory
        // — `send_file` was missing, and spawn preflight failed with
        // "required tool(s) not available on this host: send_file"
        // whenever a workspace-contract subagent declared `send_file`
        // among allowed_tools (e.g. mofa_slides post-completion
        // delivery). Live reproducer on mini3 dspfac session
        // slides-1779207239761-u8pt1j.
        let (out_tx, mut out_rx) =
            mpsc::channel::<octos_core::OutboundMessage>(SEND_FILE_CHANNEL_CAPACITY);
        let send_file_base = workspace_root
            .clone()
            .unwrap_or_else(|| bg_data_dir.clone());
        // A chat delivers only from its own folder (UPCR-2026-R1EFC56A3), as
        // it was when the runtime was admitted.
        let chat_root = session_runtime.chat_root.clone();
        let chat_turn = chat_root.is_some() || is_chat_session(&state, &session_id);
        let send_file_extras: Vec<PathBuf> = if chat_turn {
            Vec::new()
        } else {
            let mut v = vec![bg_data_dir.clone()];
            if plugin_root_dir != bg_data_dir {
                v.push(plugin_root_dir.clone());
            }
            v
        };
        // A runtime admitted before its session became a chat has no folder:
        // the empty pin matches none, and nothing is delivered.
        let send_file_chat = chat_turn.then(|| chat_root.clone().unwrap_or_default());
        let send_file_context_session = bg_session_id.0.clone();

        let (spawn_inbound_tx, _spawn_inbound_rx) = mpsc::channel::<InboundMessage>(32);
        let mut spawn_tool = octos_agent::SpawnTool::with_context(
            llm_provider.clone(),
            memory_store.clone(),
            session_runtime.workspace_root.clone(),
            spawn_inbound_tx,
            "api",
            session_id.to_string(),
        )
        .with_provider_policy(tool_registry.provider_policy().cloned())
        // #1607 (codex-review follow-up): inherit the session's effective
        // sandbox (the same `SandboxConfig` the parent `tool_registry` was
        // built from) so the spawn/agent_mcp child completion path confines
        // workspace-declared `Command` validators rather than running them on
        // the host.
        .with_sandbox(session_runtime.sandbox.clone())
        .with_agent_config(agent_config.clone())
        .with_task_supervisor(
            task_supervisor.clone(),
            session_id.to_string(),
            task_state_path.clone(),
        )
        // Embed-on-save + recall parity: spawn workers save episodes by
        // default; without the profile's embedder those episodes are
        // stored vectorless and worker episodic recall silently skips.
        .with_optional_embedder(session_runtime.profile.embedder.clone())
        .with_plugin_dirs(
            session_runtime.profile.plugin_dirs.clone(),
            session_runtime.profile.plugin_env_template.clone(),
        )
        .with_hook_context(octos_agent::HookContext {
            session_id: Some(session_id.to_string()),
            profile_id: Some(session_runtime.profile.profile_id.clone()),
        })
        .with_background_result_sender(background_result_sender);
        if let Some(hooks) = session_runtime.profile.hook_executor.clone() {
            spawn_tool = spawn_tool.with_hooks(hooks);
        }
        if let Some(cache) = session_runtime.agent.file_state_cache().cloned() {
            spawn_tool = spawn_tool.with_parent_file_state_cache(cache);
        }
        if let Some(router) = session_runtime.agent.subagent_output_router().cloned() {
            spawn_tool = spawn_tool.with_parent_subagent_output_router(router);
        }
        if let Some(generator) = session_runtime.agent.subagent_summary_generator().cloned() {
            spawn_tool = spawn_tool.with_parent_subagent_summary_generator(generator);
        }
        // Wire the child stream-chunk callback so live `StreamChunk` deltas
        // from a running spawn child are emitted as `agent/output/delta`
        // directly — bypassing the per-token `on_change` persistence path
        // (codex plan review: per-token persistence is too heavy). The
        // callback receives `(agent_id, cursor_offset, text)` where
        // `agent_id` is the spawn's `task_id` (the same id surfaced via
        // `TurnSpawnCompleteEvent` and the agent dock) and `cursor_offset`
        // (`u64`, matching `OutputCursor::offset` end to end) is the
        // cumulative byte offset BEFORE this chunk — the START of the
        // delta's window, the same convention as every other cursor
        // producer (`TaskOutputDeltaTracker`, the read RPCs). Monotonic —
        // lets clients detect gaps / reorder on reconnect. Ephemeral send:
        // deltas are explicitly non-durable (mirrors `message/delta`).
        //
        // #1799 follow-up — coalescing debounce. The raw callback can fire
        // 100+ times/sec per child; each fire used to clone one
        // notification and try-enqueue it onto the bounded WS writer
        // channel (lossy drop-on-full), so bursts bought
        // `BackpressureDrop`s. The callback now only pushes the fragment
        // onto an unbounded channel; the per-turn pump below merges
        // CONSECUTIVE fragments of the same child and flushes a merged
        // frame on a ~16ms deadline armed at the window's FIRST buffered
        // fragment (throttle, not trailing-edge debounce: a steady trickle
        // cannot postpone the flush past one window), or immediately when
        // the merged buffer reaches `CHILD_STREAM_COALESCE_MAX_BYTES` or
        // another child's fragment interleaves. Merged-frame cursor
        // semantics are unchanged: `cursor.offset` = the FIRST fragment's
        // start offset, and fragments are contiguous by construction
        // (`SpawnChildTranscriptReporter.stream_offset` increments by
        // exactly the text length), so a merged frame spans
        // `offset..offset + text.len()` just like an unmerged one.
        //
        // Lifetime: the pump owns the receiver and exits when every sender
        // is gone. The only senders live inside the callback `Arc`, held by
        // this turn's registry (dropped at turn end) and by each spawned
        // child's `SpawnChildTranscriptReporter` (dropped when that child
        // finishes) — so post-turn background children keep streaming (the
        // point of #1799) and the pump always terminates after the last
        // child. The flush still goes through
        // `send_notification_ephemeral`: the ephemeral/lossy contract
        // (drop-on-full, never ledgered) is unchanged.
        {
            let ws_for_stream = ws.clone();
            let ledger_for_stream = ledger.clone();
            let session_id_for_stream = session_id.clone();
            let (child_stream_tx, mut child_stream_rx) =
                mpsc::unbounded_channel::<(String, u64, String)>();
            tokio::spawn(async move {
                let mut coalescer = ChildStreamCoalescer::default();
                let mut flush_deadline: Option<tokio::time::Instant> = None;
                let flush = |frame: ChildStreamFrame| {
                    let event = AgentOutputDeltaEvent {
                        session_id: session_id_for_stream.clone(),
                        agent_id: frame.agent_id,
                        cursor: OutputCursor {
                            offset: frame.first_offset,
                        },
                        text: frame.text,
                    };
                    // Ephemeral: deltas must NOT be appended to the ledger
                    // (per-token persistence is the overhead codex flagged).
                    // The durable transcript is the reporter's
                    // Response-arm append to the SubAgentOutputRouter file
                    // (the StreamChunk arm deliberately does NOT write the
                    // router file — doing both doubled every child message
                    // in `<task_id>.out`).
                    let _ = send_notification_ephemeral(
                        &ws_for_stream,
                        &ledger_for_stream,
                        UiNotification::AgentOutputDelta(event),
                    );
                };
                loop {
                    let fragment = match flush_deadline {
                        Some(deadline) => tokio::select! {
                            fragment = child_stream_rx.recv() => fragment,
                            _ = tokio::time::sleep_until(deadline) => {
                                if let Some(frame) = coalescer.take_pending() {
                                    flush(frame);
                                }
                                flush_deadline = None;
                                continue;
                            }
                        },
                        // Idle (nothing buffered): park on the channel alone
                        // — no timer wakeups between child bursts.
                        None => child_stream_rx.recv().await,
                    };
                    let Some((agent_id, offset, text)) = fragment else {
                        // Every sender dropped (turn registry gone AND all
                        // child reporters finished): final flush, then exit.
                        if let Some(frame) = coalescer.take_pending() {
                            flush(frame);
                        }
                        break;
                    };
                    let flushed = coalescer.push(&agent_id, offset, &text);
                    let flushed_any = !flushed.is_empty();
                    for frame in flushed {
                        flush(frame);
                    }
                    if !coalescer.has_pending() {
                        flush_deadline = None;
                    } else if flush_deadline.is_none() || flushed_any {
                        // The pending window's FIRST fragment landed just
                        // now (either the buffer was empty, or a task
                        // switch flushed the old window and this fragment
                        // opened a new one): arm the deadline from now.
                        flush_deadline =
                            Some(tokio::time::Instant::now() + CHILD_STREAM_COALESCE_WINDOW);
                    }
                }
            });
            spawn_tool =
                spawn_tool.with_child_stream_callback(move |agent_id, cursor_offset, text| {
                    // Reporter-thread side: a non-blocking push only.
                    // Unbounded is safe here — the pump drains continuously
                    // and flushes at 4KB boundaries, so steady-state
                    // occupancy is one ~16ms window of fragments.
                    let _ = child_stream_tx.send((
                        agent_id.to_string(),
                        cursor_offset,
                        text.to_string(),
                    ));
                });
        }
        let child_context_parent = context_manager.clone();
        let child_context_runtime = state.server_runtime().clone();
        // Child (forked sub-agent) context ledgers belong to the parent's
        // project store: with `appui.sessions_in_cwd` on, `sessions_root` is
        // the per-cwd root; profile-rooting them would leak child context
        // across projects sharing a child key (#1666). Flag-OFF: identical.
        let child_context_data_dir = session_runtime.sessions_root.clone();
        let child_context_parent_session = session_id.clone();
        spawn_tool = spawn_tool.with_child_prompt_context_manager_factory(Arc::new(
            move |request: octos_agent::tools::spawn::ChildPromptContextRequest| {
                let child_key = request.child_session_key.clone().unwrap_or_else(|| {
                    let worker_suffix: String = request
                        .worker_id
                        .chars()
                        .map(|ch| {
                            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                                ch
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    format!(
                        "{}#spawn-{}",
                        child_context_parent_session.base_key(),
                        worker_suffix
                    )
                });
                let child_session_id = SessionKey(child_key);
                let child_manager = {
                    let parent = child_context_parent
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let fork = parent.fork_child_history(&ForkPolicy::default());
                    ContextManager::from_forked_child_context(
                        child_session_id.to_string(),
                        request.task_id.clone(),
                        fork,
                    )
                };
                publish_appui_context_status(
                    &child_context_runtime,
                    &child_session_id,
                    &child_manager,
                );
                if let Err(error) = persist_appui_context_snapshot(
                    &child_context_runtime,
                    &child_context_data_dir,
                    &child_session_id,
                    &child_manager,
                ) {
                    warn!(
                        session = %child_session_id.0,
                        error = %error,
                        "failed to persist forked child context manager snapshot"
                    );
                }
                // NB: no `with_context_lifecycle_notify` here (child bridges
                // stay silent, unlike the parent turn bridge). A child's
                // forked context is SEPARATE from the parent's; emitting its
                // compaction events under the parent key would overwrite the
                // client's per-session context gauge with the child's
                // numbers, and under the child key (`…#spawn-…`) no client
                // ever opens the session. Surfacing child compactions needs
                // a dedicated child-attributed event — follow-up.
                Some(Arc::new(AppUiPromptContextBridge::new(
                    child_context_runtime.clone(),
                    child_session_id,
                    child_context_data_dir.clone(),
                    Arc::new(StdMutex::new(child_manager)),
                    // Spawned subagent: not a spoken turn, never voice-capped.
                    false,
                )))
            },
        ));
        // Child SendFileTool factory: every spawned subagent's registry
        // gets a fresh `SendFileTool` wired to the SAME `out_tx`
        // channel as the parent, so spawn_only `files_to_send`
        // deliveries land via the canonical AppUI persist loop below.
        // Pre-fix (commit 28552bb9d added spawn on AppUI but no child
        // factory) the child registry was missing `send_file`, breaking
        // any subagent that the workspace contract auto-delivered via
        // it.
        {
            let factory_out_tx = out_tx.clone();
            let factory_base = send_file_base.clone();
            let factory_extras = send_file_extras.clone();
            let factory_chat = send_file_chat.clone();
            let factory_records = session_runtime.chat_records_dir.clone();
            let factory_session = send_file_context_session.clone();
            spawn_tool = spawn_tool.with_child_tool_factory(Arc::new(move || {
                Arc::new(turn_send_file_tool(
                    factory_out_tx.clone(),
                    &factory_base,
                    &factory_extras,
                    factory_chat.clone(),
                    &factory_records,
                    &factory_session,
                )) as Arc<dyn octos_agent::tools::Tool>
            }));
        }
        // NEW-07 fix: mirror the gateway path (`session_actor.rs:2744-2748`)
        // and attach the profile-scope `PipelineToolFactory` to the
        // SpawnTool child registry so a child agent declaring
        // `allowed_tools=["run_pipeline"]` clears the spawn preflight
        // (`spawn.rs::ensure_subagent_tools_available`). Round-7 soak
        // (binary `5cfd85f3`) caught mini1 `deep_research` stalling for
        // 900s when the LLM emitted
        // `spawn(allowed_tools=["run_pipeline"])` and preflight failed
        // with `required tool(s) not available on this host: run_pipeline`.
        // Phase 2-A (PR #1203) plumbed scope through `RunPipelineTool`
        // but did not extend child-registry wiring on this path; the
        // `pipeline_factory` field on `ProfileRuntime` is populated by
        // `ProfileRuntime::bootstrap` (see `runtime/profile.rs`), and we
        // clone the `Arc` here for every spawn-tool child closure
        // invocation.
        // UPCR-2026-034: pipelines capture into the PROFILE's memory, so a
        // namespaced (app-bound) session's children do not get them.
        if let Some(pipeline_factory) = session_runtime
            .profile
            .pipeline_factory
            .clone()
            .filter(|_| session_runtime.memory.namespace.is_none())
        {
            // #1607 (codex round 4): bind spawn-child `run_pipeline` instances to
            // the SESSION-effective sandbox (`session_runtime.sandbox`, set by
            // `bootstrap_with_permissions_and_sandbox`), NOT the profile-time
            // default the factory was built with — otherwise a read-only
            // session's spawned pipeline validators regain removed
            // writes/network.
            let child_sandbox = session_runtime.sandbox.clone();
            spawn_tool = spawn_tool
                .with_child_tool_factory(Arc::new(move || pipeline_factory.create(&child_sandbox)));
        }
        tool_registry.register(spawn_tool);
        // RFC-0 (#1289): LRU deferral removed — no base-tool pin needed.

        // #1801 v3 — LLM-initiated peer staging (`peer_handoff`). Mirrors the
        // per-turn spawn-tool wiring above: the tool is constructed fresh for
        // THIS turn with turn-scoped state baked into its callback (profile
        // peers root, session workspace root, originating session key). A
        // turn's handoffs are not counted or capped. Registered ONLY on this
        // serve/WS path — gateway/chat/ACP have no client that can open
        // sessions, the same verdict as the child stream callback above.
        // Depth-1: a peer session (topic `peer-<slug>`) is skipped entirely,
        // so the tool is not even visible to the model there and peers can
        // never hand off recursively. The staged event is sent DURABLE so a
        // briefly-disconnected client still opens the peer on replay.
        if peer_handoff_allowed_for_session(&session_id) {
            let peer_ws = ws.clone();
            let peer_state = state.clone();
            let peer_ledger = ledger.clone();
            let peer_contracts = contracts.clone();
            let peer_runtime_handle = tokio::runtime::Handle::current();
            // #1868 Phase 1 — enroll the peer as SUPERVISED work. Peers were
            // never registered with the `TaskSupervisor` (`goal_tool.rs` had
            // zero supervisor references), so the master's task count never
            // showed a peer, peers had no cancel token, and the in-flight
            // liveness rule (#2014) had to read `state.agents` directly rather
            // than ask the supervisor.
            //
            // The task is registered against the MASTER's session, not the
            // peer's: it represents "this master has a peer working for it",
            // which is exactly the question liveness asks. Retired in the
            // `emit_closed` hook below — NOT on turn terminal, because a peer
            // runs many turns and would otherwise retire after its first.
            let peer_supervisor = tool_registry.supervisor();
            let peer_task_profile = session_runtime.profile.profile_id.clone();
            // #1707 round 5 codex round 2 (board item #13 round 2) — stamp
            // the registered peer task with THIS turn's workspace root, from
            // the SAME `SessionRuntime.workspace_root` instance the
            // interrupt-time `/stop` purge reads (`purge_workspace` below).
            // Both sides then compare ONE value; the pre-#13r2 derivation
            // from `output_files[0]` never matched it in production (close
            // path: empty output files → `cwd=None`; orphan adoption:
            // `cwd=<profile-data>/peers/<slug>`).
            // #21 (round-4, codex #17 B3) — LOSSLESS scope encoding: hex of
            // the path's raw OsStr bytes (never `to_str()`, which collapses
            // every non-UTF-8 root to None and desynced the stamp from the
            // purge argument). The decode side (`/stop` purge) encodes its
            // own `workspace_root` with the SAME helper, so both endpoints
            // compare one representation.
            let peer_task_scope =
                crate::peers::workspace_scope_encode(&session_runtime.workspace_root);
            // #14 (codex round 2, item C) — the peers root for the
            // registration-time task-id binding the restore-time adoption
            // sweep exact-matches against (see
            // `peers::persist_peer_task_id_binding`).
            let peer_binding_peers_root = session_runtime.profile.data_dir.join("peers");
            let emit_staged: Arc<dyn Fn(PeerStagedEvent) + Send + Sync> = Arc::new(
                move |event: PeerStagedEvent| {
                    let registry_key = peer_wire_key(&peer_task_profile, &event.slug);
                    // #22: the staged identity gate and the strict workspace
                    // registration share one helper, also exercised by tests.
                    match crate::peers::bind_staged_peer_supervised_task(
                        &peer_supervisor,
                        registry_key,
                        &event.session_id.0,
                        peer_task_scope.as_deref(),
                        &peer_binding_peers_root,
                        &event.slug,
                    ) {
                        Ok(Some(task_id)) => {
                            if let Err(error) = record_peer_lifetime_binding(
                                &peer_binding_peers_root,
                                &peer_task_profile,
                                &event.slug,
                                &event.session_id.0,
                                &task_id,
                            ) {
                                peer_task_registry().take_if_task(
                                    &peer_wire_key(&peer_task_profile, &event.slug),
                                    &task_id,
                                );
                                peer_supervisor.mark_failed(
                                    &task_id,
                                    format!("failed to persist peer lifetime: {error}"),
                                );
                                tracing::warn!(%error, slug = %event.slug, "peer lifetime persistence failed");
                            }
                        }
                        Ok(None) => {
                            tracing::warn!(
                                slug = %event.slug,
                                master = %event.session_id,
                                "peer task registration refused by the supervisor; \
                                 peer runs UNSUPERVISED (no task row, no cancel token)"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                slug = %event.slug,
                                master = %event.session_id,
                                error = %err,
                                "peer task binding failed (identity gate or workspace \
                                 persistence); peer runs UNSUPERVISED"
                            );
                        }
                    }
                    let peer_session_id = spawn_autonomous_peer_session(
                        &peer_runtime_handle,
                        peer_state.clone(),
                        peer_ledger.clone(),
                        peer_contracts.clone(),
                        peer_ws.clone(),
                        event.session_id.clone(),
                        event.profile_id.clone(),
                        event.slug.clone(),
                        event.topic.clone(),
                        event.brief.clone(),
                        event.brief_path.clone(),
                        PathBuf::from(&event.cwd),
                        event.worktree_branch.clone(),
                    );
                    let mut compat_event = event;
                    compat_event.server_autonomous = Some(true);
                    tracing::debug!(
                        slug = %compat_event.slug,
                        peer_session = %peer_session_id,
                        "started server-autonomous peer session from peer_handoff"
                    );
                    let _ = send_notification_durable(
                        &peer_ws,
                        &peer_ledger,
                        UiNotification::PeerStaged(compat_event),
                    );
                },
            );
            let stage = build_peer_handoff_callback(
                session_runtime.profile.data_dir.join("peers"),
                session_runtime.workspace_root.clone(),
                session_id.clone(),
                session_runtime.profile.profile_id.clone(),
                session_runtime.agent.session_scope().cloned(),
                // #peer-model — the configured `sub_provider` lane keys a
                // `peer_handoff` may name; validated in the callback.
                session_runtime
                    .profile
                    .config
                    .sub_providers
                    .iter()
                    .map(|sp| sp.key.clone())
                    .collect(),
                emit_staged,
            );
            tool_registry.register(octos_agent::PeerHandoffTool::new(stage));
        }

        // #1801 v3 fan-in — `peer_gather`: the read half of the peer loop
        // (`peer_handoff` fans out, this fans results back in). Registered
        // NEXT to `peer_handoff` above but WITHOUT its depth guard: ALL
        // serve sessions get it, INCLUDING peer- topics — peers reading
        // sibling results off the blackboard is collaboration, and the tool
        // is read-only (files under the profile's peers/ root), so there is
        // no recursion hazard for a depth guard to contain.
        if peer_gather_allowed_for_session(&session_id) {
            let gather = build_peer_gather_callback_for_turn(
                session_runtime.profile.data_dir.join("peers"),
                Some((session_id.clone(), gathered_peer_results.clone())),
                session_runtime.profile.profile_id.clone(),
            );
            let probe = build_peer_gather_callback_for_turn(
                session_runtime.profile.data_dir.join("peers"),
                None,
                session_runtime.profile.profile_id.clone(),
            );
            let wrap =
                |gather: octos_agent::PeerGatherCallback| -> octos_agent::PeerGatherCallback {
                    let team_state = state.clone();
                    let team_runtime = session_runtime.profile.clone();
                    let team_workspace = session_runtime.workspace_root.clone();
                    let team_session = session_id.clone();
                    Arc::new(move |ids: Option<Vec<String>>| {
                        let team = team_state
                            .ui_protocol
                            .workspace_teams
                            .get(&team_runtime.data_dir, &team_workspace, &team_session)
                            .ok();
                        let team_text = team
                            .as_ref()
                            .map(|t| t.gather(ids.as_deref()))
                            .unwrap_or_default();
                        let staged_ids = ids.map(|ids| {
                            ids.into_iter()
                                .filter(|id| !id.starts_with("workspace-"))
                                .collect::<Vec<_>>()
                        });
                        let staged_text = if staged_ids.as_ref().is_some_and(Vec::is_empty) {
                            String::new()
                        } else {
                            gather(staged_ids)?
                        };
                        Ok(format!("{staged_text}{team_text}"))
                    })
                };
            tool_registry.register(octos_agent::PeerGatherTool::with_wait_probe(
                wrap(gather),
                wrap(probe),
            ));
        }
        if session_id.topic().is_some_and(|t| t.starts_with("peer-")) {
            let root = session_runtime.profile.data_dir.join("peers");
            let profile = session_runtime.profile.profile_id.clone();
            let caller = session_id.clone();
            let turn = turn_id.clone();
            tool_registry.register(octos_agent::PeerPublishTool::new(Arc::new(
                move |message| {
                    publish_peer_checkpoint(&root, &profile, &caller, &turn.0.to_string(), &message)
                },
            )));
        }

        // `peer_list` — the compact status INDEX companion to `peer_gather`:
        // one line per peer (slug, running/done/closed, last-updated, turn
        // count, worktree?). Read-only, so registered with the SAME policy as
        // gather (ALL serve sessions, including peer- topics). Use peer_list
        // to see what exists / what's finished; peer_gather to read output.
        if peer_list_allowed_for_session(&session_id) {
            // #peer-model — the CURRENT lane keys so the index flags a peer
            // whose recorded lane no longer resolves (unavailable→primary).
            let list = build_peer_list_callback(
                session_runtime.profile.data_dir.join("peers"),
                session_runtime
                    .profile
                    .config
                    .sub_providers
                    .iter()
                    .map(|sp| sp.key.clone())
                    .collect(),
                // #peer-respond — the store authority + profile for the wire join.
                contracts.clone(),
                session_runtime.profile.profile_id.clone(),
            );
            let team_state = state.clone();
            let team_runtime = session_runtime.profile.clone();
            let team_workspace = session_runtime.workspace_root.clone();
            let team_session = session_id.clone();
            let list = Arc::new(move || {
                let team = team_state
                    .ui_protocol
                    .workspace_teams
                    .get(&team_runtime.data_dir, &team_workspace, &team_session)
                    .map(|team| team.index(&team_session))
                    .unwrap_or_default();
                Ok(format!("{team}\n{}", list()?))
            });
            tool_registry.register(octos_agent::PeerListTool::new(list));
        }

        if let Ok(team) = state.ui_protocol.workspace_teams.get(
            &session_runtime.profile.data_dir,
            &session_runtime.workspace_root,
            &session_id,
        ) {
            if team
                .member(&team.leader)
                .is_some_and(|member| member.session_id == session_id)
            {
                let team_state = state.clone();
                let team_runtime = session_runtime.profile.clone();
                let team_workspace = session_runtime.workspace_root.clone();
                let caller = session_id.clone();
                let assignment_turn = turn_id.clone();
                let epoch = team.leadership_epoch;
                let assign = Arc::new(move |req: octos_agent::PeerSendInputRequest| {
                    team_state.ui_protocol.workspace_teams.with_leader(
                        &team_runtime.data_dir,
                        &team_workspace,
                        &caller,
                        epoch,
                        |team| {
                            workspace_team_rpc::deliver_snapshot(
                                team_state.server_runtime(),
                                &team_runtime,
                                &caller,
                                &req.slug,
                                &peer_send_input_occurrence_id(
                                    &caller.0,
                                    &assignment_turn,
                                    &req.occurrence_id,
                                ),
                                &req.message,
                                team,
                                true,
                            )
                        },
                    )
                });
                tool_registry.register(octos_agent::PeerSendInputTool::new(assign).as_assignment());
            }
        }

        // #436 — `peer_send_input`: cross-session input injection into a
        // RUNNING peer session. Same depth-1 guard as peer_handoff: peer
        // sessions cannot send input to other peers (or themselves).
        //
        // Two delivery paths, tried in order:
        //  1. Gateway fast-path — the process-global inbox registry populated
        //     by `ActorRegistry::dispatch`. Delivers directly to a live
        //     session actor's inbox. Always EMPTY in the serve process (serve
        //     spawns `octos gateway` as a separate child and constructs no
        //     `ActorRegistry`), so it normally falls through.
        //  2. Serve continuation-queue path — resolve the peer's wire
        //     `SessionKey` (recorded on `session/open`) and enqueue the
        //     injection as a master continuation the peer drains on its next
        //     `appui_continuation_tick` (or the connection-independent global
        //     drain), rendered verbatim as the peer's next user turn.
        if peer_handoff_allowed_for_session(&session_id) {
            let send_profile_id = session_runtime.profile.profile_id.clone();
            let send_peers_root = session_runtime.profile.data_dir.join("peers");
            // #436 P1 #6 — the ORIGINATOR identity of THIS calling session,
            // captured at wire time. Only the session that staged the peer may
            // inject into it.
            let send_origin_session = session_id.to_string();
            let send_turn_id = turn_id.clone();
            let team_state = state.clone();
            let team_runtime = session_runtime.profile.clone();
            let team_workspace = session_runtime.workspace_root.clone();
            let send_input: octos_agent::PeerSendInputCallback =
                Arc::new(move |req: octos_agent::PeerSendInputRequest| {
                    if req.slug.starts_with("workspace-") {
                        return workspace_team_rpc::deliver(
                            &team_state,
                            &team_runtime,
                            &team_workspace,
                            &SessionKey(send_origin_session.clone()),
                            &req.slug,
                            &peer_send_input_occurrence_id(
                                &send_origin_session,
                                &send_turn_id,
                                &req.occurrence_id,
                            ),
                            &req.message,
                        );
                    }
                    let input_scope = peer_send_input_scope(
                        &team_state,
                        &team_runtime,
                        &send_peers_root,
                        &req.slug,
                    );
                    deliver_peer_send_input(
                        &send_profile_id,
                        &send_peers_root,
                        &send_origin_session,
                        &send_turn_id,
                        req,
                        input_scope,
                    )
                });
            let answer = peer_send_input_answer_callback(
                session_id.to_string(),
                turn_id.clone(),
                crate::peers::host_tools::PEER_INPUT_ANSWER_WAIT,
            );
            tool_registry
                .register(octos_agent::PeerSendInputTool::new(send_input).with_answer(answer));

            // `peer_close` — retire a running peer the caller created (#1842:
            // the close STOPS it — the callback interrupts its in-flight turn).
            // Same depth-1 guard as peer_send_input (originator-authorized,
            // never on peer sessions). Captures the same peers-root /
            // origin-session / profile-id the send_input callback does (fresh
            // values — those bindings moved into the closure above).
            let close_ws = ws.clone();
            let close_ledger = ledger.clone();
            // Durable `peer/closed` — mirrors the `peer/staged` emit so a
            // briefly-disconnected client still tears down the peer on replay.
            let close_supervisor = tool_registry.supervisor();
            let emit_closed: Arc<dyn Fn(PeerClosedEvent) + Send + Sync> =
                Arc::new(move |event: PeerClosedEvent| {
                    // #1868 Phase 1 — retire the supervised task bound at
                    // staging. `take` removes the binding, so a second close is
                    // a no-op rather than re-marking a terminal task (or, worse,
                    // a task id later reused). A peer with no binding either
                    // predates this wiring or was rejected by the task cap.
                    retire_peer_supervised_task(&close_supervisor, &event.profile_id, &event.slug);
                    let _ = send_notification_durable(
                        &close_ws,
                        &close_ledger,
                        UiNotification::PeerClosed(event),
                    );
                });
            // Durable cancellation for every prompt the closed peer was
            // parked on, with the same capability/ownership gates as replay.
            let cancelled_ws = ws.clone();
            let cancelled_ledger = ledger.clone();
            let emit_cancelled: Arc<dyn Fn(UiNotification) + Send + Sync> =
                Arc::new(move |event: UiNotification| {
                    let _ = send_notification_durable(&cancelled_ws, &cancelled_ledger, event);
                });
            let close = build_peer_close_callback(
                state.server_runtime().clone(),
                session_runtime.profile.data_dir.join("peers"),
                session_id.to_string(),
                session_runtime.profile.profile_id.clone(),
                contracts.clone(),
                emit_closed,
                emit_cancelled,
            );
            tool_registry.register(octos_agent::PeerCloseTool::new(close));

            // octos#2026 (T-0411) — native peer REOPEN / FORK. Same depth-1
            // gate as peer_close (this whole block is peer-handoff-gated, so
            // peer sessions never see these tools); the callbacks enforce
            // originator-only authorization and the host-app lifetime fence.
            let reopen_peers_root = session_runtime.profile.data_dir.join("peers");
            let reopen_origin_session = session_id.to_string();
            tool_registry.register(octos_agent::PeerReopenTool::new(Arc::new(
                move |ident: String| {
                    crate::peers::reopen_closed_peer(
                        &reopen_peers_root,
                        &ident,
                        &reopen_origin_session,
                    )
                },
            )));
            let fork_peers_root = session_runtime.profile.data_dir.join("peers");
            let fork_origin_session = session_id.to_string();
            let fork_profile = session_runtime.profile.profile_id.clone();
            tool_registry.register(octos_agent::PeerForkTool::new(Arc::new(
                move |ident: String, name: Option<String>| {
                    crate::peers::fork_staged_peer(
                        &fork_peers_root,
                        &ident,
                        &fork_origin_session,
                        name.as_deref(),
                        Some(&fork_profile),
                    )
                },
            )));

            // #peer-respond — answer a peer BLOCKED on an interactive prompt
            // (tool-approval or clarifying question) so the master acts as its
            // human-in-the-loop. Same depth-1 + originator-auth guards as
            // peer_send_input/peer_close (this whole block is gated on
            // `peer_handoff_allowed_for_session`, so it is NEVER registered on a
            // peer session). The callback resolves the peer's parked oneshot
            // through the SAME process-global contract store the client
            // `approval/respond` / `user_question/respond` RPCs use — the peer's
            // OWN requester registered its pending entry there (contract_stores()
            // is a process-global OnceLock), which is the AUTHORITY for awaiting
            // input (no filesystem marker is involved).
            let respond_peers_root = session_runtime.profile.data_dir.join("peers");
            let respond_origin_session = session_id.to_string();
            let respond_profile_id = session_runtime.profile.profile_id.clone();
            let respond_contracts = contracts.clone();
            let respond_ws = ws.clone();
            let respond_ledger = ledger.clone();
            // #P1-5 — pre-resolve the audit data_dir ONCE (the sink is sync and
            // cannot take the async sessions lock per call), so a master approval
            // records to the SAME durable audit log the RPC handler writes.
            let respond_audit_data_dir = match state.sessions.as_ref() {
                Some(sessions) => Some(sessions.lock().await.data_dir()),
                None => None,
            };
            let respond: octos_agent::PeerRespondCallback =
                Arc::new(move |req: octos_agent::PeerRespondRequest| {
                    // #P1-5 — emit `approval/decided` + audit for a master
                    // approval via the SAME helpers the RPC handler uses,
                    // attributing the master session.
                    let on_approval_decided =
                        |event: &ApprovalDecidedEvent, tool_name: Option<&str>| {
                            deliver_approval_decided(event, tool_name, |decided| {
                                send_notification_durable(&*respond_ws, &respond_ledger, decided)
                            })
                            .map_err(|error| {
                                format!("durable approval append failed: {error:?}")
                            })?;
                            if let Some(dir) = &respond_audit_data_dir {
                                audit_approval_decided(&respond_contracts, dir, event, tool_name);
                            }
                            Ok(())
                        };
                    peer_respond_resolve(
                        &respond_peers_root,
                        &respond_origin_session,
                        &respond_profile_id,
                        &respond_contracts,
                        &on_approval_decided,
                        req,
                    )
                });
            tool_registry.register(octos_agent::PeerRespondTool::new(respond));
        }

        // Wire the PARENT `send_file` for the legacy non-contract
        // `files_to_send` path and any explicit agent calls. The
        // spawn_only auto-background branch falls back to `send_file`
        // when the workspace contract is `NotConfigured`
        // (`execution.rs:549`) — without this registration, tools like
        // `deep_search` (no default api-mode workspace policy) emit
        // `files_to_send` that have nowhere to land.
        //
        // The `out_tx`/`send_file_base`/`send_file_extras`/`send_file_context_session`
        // bindings were created above (before SpawnTool construction)
        // so the SAME deps are used by both the parent tool and the
        // child factory wired into `spawn_tool`.
        tool_registry.register(turn_send_file_tool(
            out_tx,
            &send_file_base,
            &send_file_extras,
            send_file_chat,
            &session_runtime.chat_records_dir,
            &send_file_context_session,
        ));

        // Drain `OutboundMessage`s emitted by `send_file` calls and persist
        // each one as an assistant message + media via the same canonical
        // path used by the spawn_only sender. Drops out when the turn ends
        // (the `out_tx` half is dropped along with the registry / agent
        // when the turn-scoped state is freed).
        //
        // A spawn-only companion is transcript-only: the following linked v2
        // background-child payload owns its media and visible completion.
        let consumer_sessions = bg_sessions.clone();
        let consumer_session_id = bg_session_id.clone();
        let consumer_thread_id = bg_thread_id.clone();
        let consumer_context_manager = context_manager.clone();
        let consumer_context_dir = session_runtime.sessions_root.clone();
        let consumer_server_runtime = state.server_runtime().clone();
        let consumer_download_root = session_runtime.profile.data_dir.clone();
        let consumer_retention = session_runtime.profile.artifact_retention;
        tokio::spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                let persisted = persist_send_file_delivery(
                    &consumer_sessions,
                    &consumer_download_root,
                    &consumer_session_id,
                    &consumer_thread_id,
                    consumer_retention,
                    msg,
                )
                .await;
                if let Some((message, seq)) = persisted {
                    {
                        record_appui_context_manager_background_message(
                            &consumer_server_runtime,
                            &consumer_context_dir,
                            &consumer_context_manager,
                            &consumer_session_id,
                            &message,
                            seq,
                        );
                    }
                }
            }
        });
    }
    let progress_workspace_root = workspace_root
        .clone()
        .or_else(|| tool_registry.workspace_root().map(Path::to_path_buf));
    // RFC-0 (#1289): LRU tool deferral + the `activate_tools` recovery
    // meta-tool were removed. Voice turns now carry the full enabled tool set
    // like every other turn.
    // Re-apply the profile tool_policy AFTER this turn's per-session
    // channel/dispatcher tools were registered (send_file, peer_*, spawn,
    // run_pipeline, …). The snapshot at the top of the turn (31061) inherited
    // the profile-BOOTSTRAP policy, but these tools are added here at
    // turn-build time and would otherwise bypass an allow/deny list — so a
    // profile `tool_policy` only constrained the bootstrap roster, not the
    // per-turn roster the model actually sees. Symptom: octoscode ran a turn
    // with `tools=31` despite an 8-tool allow-list, drowning small local
    // models. Mirrors `session_actor.rs:3748` (the gateway path already does
    // this). No-op when no policy is set, so cloud/default behavior is
    // unchanged.
    if let Some(ref policy) = session_runtime.profile.tool_policy {
        tool_registry.apply_policy(policy);
    }
    // Wrap the per-turn `ToolRegistry` in an `Arc` here so we retain a
    // handle after `Agent::new_shared` consumes its own clone. The
    // post-terminal drain task (issue #961) inspects
    // `spawn_only_was_invoked()` to decide whether to continue forwarding
    // background progress events after the agent's main loop emitted
    // `done`/`error`.
    session_runtime
        .profile
        .apply_tool_envelope(&mut tool_registry);
    // UPCR-2026-035: a host-owned app peer (or one of its request contexts)
    // with a registered tool set: the host's own turns keep the usual tools
    // and gain the host's app tools (routed to the host); any other turn gets
    // none. Re-read every turn, so a registration applies from the next turn.
    apply_turn_host_tool_rosters(
        &mut tool_registry,
        &session_runtime.profile.data_dir,
        &session_id,
        &turn_id.0.to_string(),
        host_tools_turn_connection(&ws, internal_master_continuation),
    );
    // `octos serve --host-managed`: an external client's turn keeps only the
    // external tool allowlist, applied to the FINISHED registry so nothing
    // registered above (spawn, peer_*, send_file, task tools, MCP, plugins)
    // survives, and only compiled-in tools: a plugin or MCP tool with an
    // allowlisted name is dropped too (UPCR-2026-036).
    if ws.is_external() {
        crate::api::host_managed::confine_external_turn_tools(&mut tool_registry);
    }
    let approval_requester = Arc::new(UiProtocolApprovalRequester {
        ws: ws.clone(),
        ledger: ledger.clone(),
        contracts: contracts.clone(),
        state: state.clone(),
        // #1842(b) — `peers/` of the profile this turn was ADMITTED under,
        // the exact root peer_close/stage_peer use for this profile.
        peers_root: session_runtime.profile.data_dir.join("peers"),
        session_id: session_id.clone(),
        turn_id: turn_id.clone(),
        features,
    });
    // A chat's turn keeps only the chat tools, whatever was registered above.
    let chat_turn = session_runtime.chat_root.is_some() || is_chat_session(&state, &session_id);
    if chat_turn {
        chat_workspace::confine_chat_tools(&mut tool_registry);
        if !internal_master_continuation
            && ws.server_owns_turns()
            && chat_connector::available(&state, features)
            && session_runtime.chat_root.is_some()
        {
            chat_connector::register(
                approval_requester.clone(),
                &session_runtime.profile,
                &mut tool_registry,
            );
            session_runtime
                .profile
                .apply_tool_envelope(&mut tool_registry);
        }
    }
    let approval_requester: Arc<dyn octos_agent::ToolApprovalRequester> = approval_requester;
    let tool_registry = Arc::new(tool_registry);

    // C1 fix: `progress_tx` / `progress_dropped` are now created earlier
    // (before the `enable_persistence` block) so the supervisor `on_change`
    // callback can be wired before the orphan sweep runs. See the note at
    // their construction site.
    // PR F (M8.10 thread-binding chain `#649 → #740`): bind the originating
    // `TurnId` into the reporter so every progress event the agent emits
    // carries `thread_id`. Closes the wire-side leak where standalone-turn
    // SSE events landed unbound and the SPA reducer had to fall back to
    // sticky-map heuristics.
    // M9-α-2 wiring: wrap the channel-bound reporter with
    // `LedgerToolProgressReporter` so `ProgressEvent::ToolProgress` events
    // are mirrored onto the M9 ledger as `tool/progress.v1` notifications.
    // Without this wrap the heartbeat publishes into the channel-only path
    // and the SPA's tool-status bubble never refreshes for long-running
    // spawn_only tools (podcast_generate, mofa_slides, ...).
    let channel_reporter =
        BoundedChannelReporter::new(progress_tx.clone(), progress_dropped.clone())
            .with_thread_id(Some(turn_id.0.to_string()));
    let progress_delivery = channel_reporter.delivery.clone();
    let inner_reporter: Arc<dyn octos_agent::ProgressReporter> =
        Arc::new(MetricsReporter::new(Arc::new(channel_reporter)));
    let turn_writes = if features.session_turn_commit_v1
        && !features.stdio_transport
        && !ws.is_external()
        && !internal_master_continuation
        && turn_commit::writable(&state, &session_id, &session_runtime)
    {
        crate::runtime::chat_workspace::pinned_server_root()
            .ok()
            .and_then(|private| {
                turn_commit::Capture::new(
                    &private,
                    &profile_runtime.profile_id,
                    &session_id,
                    &turn_id,
                    &session_runtime.workspace_root,
                )
            })
    } else {
        None
    };
    let reporter: Arc<dyn octos_agent::ProgressReporter> = Arc::new(
        crate::api::ui_protocol_alpha2_bridge::LedgerToolProgressReporter::new(
            inner_reporter,
            ledger.clone(),
            session_id.clone(),
            turn_id.clone(),
        )
        .with_write_sink(
            turn_writes
                .clone()
                .map(|sink| sink as Arc<dyn octos_agent::progress::TurnWriteSink>),
        ),
    );
    // Rotator: emits `progress/updated{kind:"status_word"}` every 8s
    // for the SPA ThinkingIndicator to swap a creative word in the
    // in-flight bubble. The drop guard ensures the spawned task
    // exits when this function unwinds (success, error, or interrupt).
    let status_word_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    spawn_status_word_rotator(
        progress_tx.clone(),
        &prompt,
        Arc::clone(&status_word_cancel),
    );
    let _status_word_guard = StatusWordRotatorGuard {
        cancel: Arc::clone(&status_word_cancel),
    };

    let progress_tx_for_result = progress_tx.clone();
    // C1 fix: the supervisor `on_change` callback is now wired earlier
    // (before `enable_persistence`, inside the background-result block) so
    // the orphan sweep's terminal `task_updated` events are not dropped. See
    // the note at that wiring site.
    drop(progress_tx);
    // M11-E: the agent is built per-turn (so per-turn callbacks layer in
    // without mutating shared session state), but its LLM, memory,
    // sandbox, and base system prompt come from the SessionRuntime
    // (preferred) or the legacy `state.agent`.
    //
    // M11-F regression fix REG-3: also propagate the profile-scope
    // hook executor (assembled once in `ProfileRuntime::bootstrap`
    // from `config.hooks + plugin_result.hooks`) onto the per-turn
    // rebuilt agent. Without this, every UI Protocol turn would bypass
    // the configured `before_tool_call` / `after_tool_call` /
    // `before_llm_call` / `after_llm_call` hooks because
    // `Agent::new_shared` resets `hooks: None`. We thread it directly
    // off the SessionRuntime's parent profile so the runtime layer
    // remains the single source of truth.
    // Volatile runtime state belongs at the semantic conversation tail. It
    // used to be concatenated into the first System message below, which
    // invalidated the entire provider KV prefix whenever a peer completed, a
    // monitor fired, or a goal token counter advanced.
    let mut stable_system_prompt = append_workspace_root_hint(
        system_prompt_base.clone(),
        workspace_root.as_deref().filter(|_| app_context_allowed),
    );
    if chat_turn {
        let can_deliver_docx = can_deliver_chat_docx(
            session_runtime.permissions.file_access.allows_write(),
            |name| tool_registry.is_tool_model_reachable(name),
        );
        append_chat_delivery_guidance(&mut stable_system_prompt, can_deliver_docx);
    }
    stable_system_prompt.push_str("\n\n");
    stable_system_prompt.push_str(OUP_GOAL_LIFECYCLE_INSTRUCTION);
    if session_runtime.chat_root.is_some() {
        stable_system_prompt.push_str(
            "\n\nFor a download, honor the requested file format. Use send_file on the finished \
             artifact and confirm delivery only after it succeeds. If a table request is ambiguous, \
             provide a file or ask whether the user wants a workbook. A script or inline table \
             does not fulfill a workbook request. This Chat has no verified PDF renderer. For PDF, \
             explain the limitation and ask before creating anything in a different format.",
        );
        if !session_runtime.permissions.file_access.allows_write() {
            stable_system_prompt.push_str(
                " This Chat is read-only. If the request needs a new file, immediately explain \
                 that generation is unavailable. Keep the current permissions and ask whether \
                 the user wants an inline result. Do not search for another writer.",
            );
        } else if tool_registry.get_tool("create_office_file").is_some() {
            stable_system_prompt.push_str(
                " Use create_office_file for native Excel (.xlsx), Word (.docx), and PowerPoint \
                 (.pptx). Use numeric cells and formula objects for calculated values.",
            );
        } else {
            stable_system_prompt.push_str(
                " Native Office generation is unavailable in this Chat. Explain this up front \
                 and ask before offering an alternative. Do not probe for another generator.",
            );
        }
    }

    // Only the dedicated steer continuation consumes its sidecar receipt.
    // Keep this bookkeeping out of the stable system prompt/cache prefix.
    if is_steer_continuation_turn {
        let receipt: Vec<u64> = match &steer_line_to_consume {
            Some((ts, text)) => crate::autonomy::monitor_runtime::consume_reviewer_line(
                &session_runtime.profile.data_dir,
                &session_id.to_string(),
                ts,
                text,
            )
            .into_iter()
            .collect(),
            None => crate::autonomy::monitor_runtime::read_and_clear_reviewer_notes(
                &session_runtime.profile.data_dir,
                &session_id.to_string(),
            )
            .map(|notes| notes.enqueued_at_secs)
            .unwrap_or_default(),
        };
        let session_str = session_id.to_string();
        for ts in receipt {
            crate::obs_events::append_obs_event(
                &session_runtime.profile.data_dir,
                &crate::obs_events::ObsEvent::new(
                    "steer_consumed",
                    &format!("steer enqueued_at={ts} consumed by turn {}", turn_id.0),
                )
                .session(Some(&session_str)),
            );
        }
    }

    let mut tail_context_events: Vec<TailContextEvent> = peer_turn_start_notes(
        &session_runtime.profile.data_dir.join("peers"),
        &session_id,
        ws.is_external(),
    )
    .into_iter()
    .map(Into::into)
    .collect();
    if !ws.is_external() {
        if let Ok(team) = state.ui_protocol.workspace_teams.get(
            &session_runtime.profile.data_dir,
            &session_runtime.workspace_root,
            &session_id,
        ) {
            tail_context_events.push(TailContextEvent {
                kind: ContextEventKind::PeerResultsReady,
                label: "workspace-peer-team",
                content: team.index(&session_id),
                snapshot_is_empty: Some(
                    team.members
                        .iter()
                        .all(|member| member.session_id == session_id),
                ),
            });
        }
    }
    if let Some(notes) = read_and_clear_goal_progress_notes(
        &session_runtime.profile.data_dir,
        &session_id.to_string(),
    ) {
        tail_context_events.push((ContextEventKind::GoalProgress, "goal-progress", notes).into());
    }
    if let Some(notes) = crate::autonomy::monitor_runtime::read_and_clear_monitor_notes(
        &session_runtime.profile.data_dir,
        &session_id.to_string(),
    ) {
        tail_context_events.push((ContextEventKind::MonitorEvent, "monitor-events", notes).into());
    }
    tail_context_events.push(TailContextEvent {
        kind: ContextEventKind::MemoryUpdate,
        label: "memory-snapshot",
        snapshot_is_empty: Some(volatile_memory_context.is_empty()),
        content: if volatile_memory_context.is_empty() {
            "No injected memory is currently available.".to_owned()
        } else {
            volatile_memory_context
        },
    });
    let active_goal_snapshot = default_agent_orchestrator()
        .model_goal_snapshot(&session_id, &session_runtime.profile.profile_id);
    let goal_snapshot_context = if active_goal_snapshot["status"] == "active" {
        let objective = active_goal_snapshot["objective"]
            .as_str()
            .unwrap_or_default();
        let mut clipped: String = objective.chars().take(300).collect();
        if clipped.chars().count() < objective.chars().count() {
            clipped.push('…');
        }
        serde_json::json!({
            "status": "active",
            "goal_id": active_goal_snapshot["goal_id"],
            "objective": clipped,
            "tokens_used": active_goal_snapshot["tokens_used"],
            "token_budget": active_goal_snapshot["token_budget"],
            "tokens_remaining": active_goal_snapshot["tokens_remaining"],
            "time_used_seconds": active_goal_snapshot["time_used_seconds"],
            "continuations_used": active_goal_snapshot["continuations_used"],
        })
    } else {
        serde_json::json!({ "status": "none" })
    };
    tail_context_events.push(TailContextEvent {
        kind: ContextEventKind::GoalSnapshot,
        label: "session-goal-snapshot",
        content: goal_snapshot_context.to_string(),
        snapshot_is_empty: Some(active_goal_snapshot["status"] != "active"),
    });
    appui_append_tail_context_events(
        state.server_runtime(),
        &session_runtime.sessions_root,
        &session_id,
        &llm_provider,
        &context_manager,
        &mut history,
        tail_context_events,
    );
    // UPCR-2026-034, the parallel person context with shared history: the
    // other lane's recent turns, read-only, on THIS turn's prompts only. The
    // prompt bridge below adds it after the context manager projected each
    // prompt, so it never reaches this session's transcript or context
    // ledger. Only a turn with the app's context gets it.
    let shared_history_block = if app_context_allowed {
        shared_history_block_for_turn(&state, &session_runtime.profile, &session_id)
            .await
            .map(crate::peers::shared_history::block_message)
    } else {
        None
    };
    // UPCR-2026-035: memory injected into the host's earlier turns lives in
    // the session's context history; a turn without app context must not
    // replay it.
    if !app_context_allowed {
        redact_memory_context_messages(&mut history);
    }
    let prompt_cache_epoch_id = {
        let ordered_tools = tool_registry.specs();
        let mut manager = context_manager
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Lane identity must match what the serving lane reports after the
        // call (`provider_metadata_for_index`), otherwise a `label@host`
        // router tag on the configured lane reads as `model_route_changed`
        // on every request and the epoch flaps twice per call.
        let (lane_provider, lane_model) = prompt_cache_lane_identity(llm_provider.as_ref());
        let epoch = manager
            .reconcile_prompt_cache_epoch(
                &lane_provider,
                &lane_model,
                &stable_system_prompt,
                &ordered_tools,
            )
            .clone();
        publish_appui_context_status(state.server_runtime(), &session_id, &manager);
        if let Err(error) = persist_appui_context_snapshot(
            state.server_runtime(),
            &session_runtime.sessions_root,
            &session_id,
            &manager,
        ) {
            warn!(
                session = %session_id.0,
                error = %error,
                "failed to persist appui prompt cache epoch"
            );
        }
        tracing::debug!(
            session = %session_id.0,
            epoch_id = %epoch.epoch_id,
            invalidation_reason = %epoch.last_invalidation_reason,
            "appui prompt cache epoch reconciled"
        );
        epoch.epoch_id
    };

    let request_agent = Agent::new_shared(
        AgentId::new(format!("ui-protocol-{}", uuid::Uuid::now_v7())),
        llm_provider.clone(),
        tool_registry.clone(),
        memory_store.clone(),
    )
    .with_interactive_failure_budget(!internal_master_continuation)
    .with_config(agent_config.clone())
    .with_system_prompt(stable_system_prompt)
    .with_prompt_cache_epoch_id(prompt_cache_epoch_id)
    .with_session_usage_base(session_usage_base.clone())
    // #1696 soak fix: thread the session key into every ToolContext this
    // turn builds. Without it the goal tools (and anything else reading
    // `ToolContext::parent_session_key`) see no session on AppUI turns —
    // the live goal continuation failed with "no session context" while
    // the gateway actor path carried it fine.
    .with_parent_session_key(session_id.to_string())
    .with_reporter(reporter)
    // UPCR-2026-R4946304A (T-0241): tool workers built off this agent watch
    // the token (shell kills its process group; batch records cancelled
    // results; the loop ends the turn at the next iteration boundary).
    .with_turn_cancel(turn_cancel.clone());
    // Peer-agent-based goal: when THIS turn runs as a peer session (topic
    // `peer-<slug>`) AND the staged peer dir carries a `goal` file (written
    // by `stage_peer` from the master's `peer_handoff` request), rehydrate
    // the (goal_id, task_id) pair into the agent. This is what makes the
    // peer's `goal_*` tool calls resolve to the goal the master handed off
    // under — without it the tools fall back to the peer's own (non-goal)
    // session and read an empty state. A missing/malformed file is silently
    // treated as goal-less (the peer still runs, just without goal context).
    let mut request_agent = request_agent;
    if let Some(profile) = session_runtime.agent.profile() {
        request_agent = request_agent
            .with_profile(profile)
            .with_agent_definitions(session_runtime.agent.agent_definitions());
    }
    if let Some((_profile_id, slug)) = peer_slug_and_profile(&session_id) {
        let peers_root = session_runtime.profile.data_dir.join("peers");
        if let Some(peer_dir) = staged_peer_dir(&peers_root, slug) {
            if let Some(body) =
                peer_io::read_peer_file(&peer_dir, "goal", peer_io::PEER_FILE_READ_CAP_SMALL)
            {
                let mut lines = body.lines();
                let goal_id = lines.next().map(str::trim).filter(|s| !s.is_empty());
                let task_id = lines.next().map(str::trim).filter(|s| !s.is_empty());
                if let Some(goal_id) = goal_id {
                    request_agent = request_agent.with_goal_id(goal_id.to_owned());
                    if let Some(task_id) = task_id {
                        request_agent = request_agent.with_task_id(task_id.to_owned());
                    }
                }
            }
            // Peer-agent-based goal: capture the originator session ONCE at
            // boot and inject into the Agent. This is the (codex v9 High #2)
            // fix: previously `goal_get` re-read the originator file on
            // every call, which is a mutable, symlink-vulnerable read that
            // could rebind a known goal_id to a different session mid-turn.
            // Capturing it here pins the value for the whole turn.
            if let Some(originator) =
                peer_io::read_peer_file(&peer_dir, "originator", peer_io::PEER_FILE_READ_CAP_SMALL)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            {
                request_agent = request_agent.with_originator_session(originator);
            }

            // Outer-loop #4 (docs/build-cache-pool.md §4.1/§7.4): acquire
            // (or ADOPT) this turn's build-cache slot. Slot lifecycle is ONE
            // TURN: boot acquires, the turn terminal releases.
            //
            // The registry keeps the original lock and usage tracker during
            // adoption. An Active claim owned by another session/turn is
            // rejected before eligibility cleanup or any new allocation.
            let held_slot = match build_cache_peer::slot_for_owned_turn(
                &peers_root,
                &session_runtime.workspace_root,
                slug,
                &build_cache_turn_owner(&session_id, &turn_id, &turn_state),
            ) {
                Ok(slot) => slot,
                Err(error) => {
                    // Eligible peers must not escape the bounded pool by
                    // falling back to a private, unbounded target directory.
                    try_emit_terminal(
                        &turn_state,
                        TerminalReason::Errored,
                        &ws,
                        &ledger,
                        &session_id,
                        &turn_id,
                        Some(("build_cache_unavailable", &error.message)),
                        None,
                        steer_buffer.as_ref(),
                        Some(&peers_root),
                    )
                    .await
                    .unwrap_or_else(report_terminal_delivery_error);
                    contracts.scopes.evict_turn(&session_id, &turn_id);
                    return;
                }
            };
            if let Some(slot) = held_slot {
                request_agent = request_agent
                    .with_build_cache_slot(slot.path)
                    .with_build_cache_usage(slot.usage);
            }
        }
    }
    // In-loop compaction delivery (UPCR-2026-026 follow-up): mirror the
    // pre-turn lifecycle delivery — durable direct send for clients that
    // negotiated `context.lifecycle.v1`, ledger-only otherwise — so the
    // MID-TURN compaction pass (the one that actually fires when context
    // fills during a long turn) is visible to the client, not silent.
    let context_lifecycle_notify: ContextLifecycleNotify = {
        let ws = ws.clone();
        let ledger = ledger.clone();
        // `features` is Copy — the move closure captures its own copy.
        Arc::new(move |notification: UiNotification| {
            if features.context_lifecycle_available() {
                let _ = send_notification_durable(&ws, &ledger, notification);
            } else if let Err(error) =
                ledger.try_append_notification_from(notification, ws.connection_id())
            {
                warn_ledger_failure("in-loop context lifecycle", &error);
            }
        })
    };
    let mut prompt_context_bridge_inner = AppUiPromptContextBridge::new(
        state.server_runtime().clone(),
        session_id.clone(),
        // Mid-turn (compaction-bridge) context persists share the transcript
        // root — per-cwd under `appui.sessions_in_cwd` — for the same
        // cross-project isolation as the pre/post-turn sites above (#1666).
        session_runtime.sessions_root.clone(),
        context_manager.clone(),
        voice_turn_hint,
    )
    .with_context_lifecycle_notify(context_lifecycle_notify)
    .with_redacted_memory_events(!app_context_allowed)
    .with_ephemeral_block(shared_history_block)
    .with_context_state_updates(features.context_state_available())
    .with_token_estimation_provider(llm_provider.clone(), tool_registry.specs())
    .with_episode_handoff(episode_handoff);
    // Only wire the provider when `--llm-compaction` is on; a present provider
    // is what flips the in-loop bridge to the LLM-summarization path.
    if session_compaction_llm_enabled(&session_runtime.profile.profile_id, &session_id, &state) {
        prompt_context_bridge_inner =
            prompt_context_bridge_inner.with_llm_compaction_provider(llm_provider.clone());
    }
    let prompt_context_bridge: Arc<dyn PromptContextManager> =
        Arc::new(prompt_context_bridge_inner);
    request_agent = request_agent.with_prompt_context_manager(prompt_context_bridge);
    if let Some(hooks) = session_runtime.profile.hook_executor.clone() {
        request_agent = request_agent.with_hooks(hooks);
    }
    // #2246 — the per-turn rebuild starts from `Agent::new_shared`, so the
    // bootstrap agent's hook context does not carry over; re-apply it here
    // (same ids the session's spawn tool receives above).
    request_agent = request_agent.with_hook_context(octos_agent::HookContext {
        session_id: Some(session_id.to_string()),
        profile_id: Some(session_runtime.profile.profile_id.clone()),
    });
    // #1768 serve-path fix + T-0346 turn undo: the per-turn rebuild from
    // `Agent::new_shared` used to drop the bootstrap agent's snapshot
    // manager, so `snapshots.enabled` produced zero undo points on every
    // WS turn (the #1768 wiring only reached the chat/gateway agents).
    // Re-attach it so the per-batch pre-mutation hook fires here too, and
    // record ONE turn-level undo point before the agent runs — a single
    // `snapshot/restore` then reverts everything the round changed, no
    // matter how many tool batches it contained. Snapshot failure (git
    // missing, index contention) is logged and never blocks the turn.
    if let Some(snapshot_manager) = session_runtime.agent.snapshot_manager() {
        request_agent = request_agent.with_snapshot_manager(snapshot_manager.clone());
        if let Err(error) = snapshot_manager
            .take_snapshot_async(format!("pre-turn {}", turn_id.0))
            .await
        {
            tracing::warn!(session = %session_id.0, turn = %turn_id.0, error = %error,
                "pre-turn workspace snapshot failed; turn runs without a round-level undo point");
        }
    }
    // Phase 3-A plumbing follow-up (Phase 1 gap): propagate the
    // `SessionScope` the cached `SessionRuntime` constructed at
    // `runtime/session.rs::bootstrap` onto this per-turn rebuilt agent.
    // Without this, every WS turn served by `Agent::new_shared` here
    // would observe `session_scope: None` and the Phase-2-A/B/C/D
    // consumers (run_pipeline working dir, plugin work_dir + path
    // validation, file tools' base_dir + path classification, shell +
    // spawn child CWD) would silently fall through to legacy paths —
    // re-introducing the mini5 NEW-06 contamination class on the WS
    // chat transport.
    //
    // Phase 3-A codex round-2 P1: when the cached scope's workspace
    // does NOT match `session_runtime.workspace_root` (i.e. a
    // coding-agent UI session opened with an explicit `cwd` hint via
    // `SessionOpenParams.cwd` or `appui.default_session_cwd` —
    // `resolve_workspace_root` honoured the hint while
    // `SessionRuntime::bootstrap` still built the cached
    // `SessionScope` from the canonical
    // `<data>/users/<id>/workspace` layout), build a fresh
    // **solo** scope rooted at the effective `workspace_root` and
    // propagate THAT.
    //
    // Round-1 of this PR tried to fix the mismatch by SKIPPING
    // propagation in this case, but codex correctly pointed out that
    // leaves hint sessions on the legacy unread-scope path — which
    // means `plugins::tool::PluginTool` falls back to its legacy
    // absolute-path rewrite branch (no workspace-boundary validation),
    // re-opening the path-escape class for hinted AppUI turns that
    // invoke a plugin with `audio_path=/etc/passwd` and friends.
    // A workspace-rooted solo scope keeps the Phase-2 consumers happy
    // (they see a valid scope, file tools / shell / pipeline workers
    // bind to the user-selected repo, and the plugin tool's
    // scope-aware path validation kicks in) without depending on the
    // pending bootstrap-side reconciliation.
    if let Some(scope) = session_runtime.agent.session_scope() {
        if scope.workspace() == session_runtime.workspace_root.as_path() {
            request_agent = request_agent.with_session_scope(scope.clone());
        } else {
            // #1377 Phase-3-B: this branch is now a DEFENSIVE FALLBACK
            // that should be unreachable. `SessionRuntime::bootstrap`
            // now roots the scope at the session's REAL `workspace_root`
            // for every shape — channel-prefixed (`:`) ids via the
            // encoded-path workspace, and coding-agent `workspace_hint`
            // sessions via a repo-rooted scope (root == workspace) — so
            // `scope.workspace() == session_runtime.workspace_root`
            // holds by construction and the `if` branch above fires.
            //
            // The earlier rounds deliberately skipped propagation for
            // the workspace-mismatch (hint) case because the scoped
            // resolver misclassified `up/...` handles and absolute
            // upload-tmpdir paths as OutOfScope. That blocker is gone:
            // uploads are now materialized into `<workspace>/uploads/`
            // at turn start and read by their workspace-relative path,
            // so there are no raw `up/` handles left for the scoped
            // resolver to misclassify (a pasted foreign `up/` handle is
            // instead REFUSED by the tenant-ownership gate — the goal).
            //
            // If we ever DO land here (a scope whose workspace does not
            // match the turn's workspace_root), propagating it would
            // misresolve relative paths against the wrong directory, so
            // the safe action is still to skip and fall back to the
            // legacy resolver. Log at warn so the unexpected mismatch is
            // visible rather than silent.
            tracing::warn!(
                session = %session_id.0,
                turn = %turn_id.0,
                scope_workspace = %scope.workspace().display(),
                runtime_workspace = %session_runtime.workspace_root.display(),
                "SessionScope workspace does not match SessionRuntime.workspace_root; \
                 NOT propagating (bootstrap should root every scope at workspace_root — \
                 this branch is expected to be unreachable post-#1377 Phase-3-B)"
            );
        }
    }
    // M11-F regression fix REG-1 follow-up (codex review): wire the
    // `activate_tools` back-reference on the per-turn rebuilt agent.
    // `ProfileRuntime::bootstrap` defers non-core groups + registers
    // the tool; without this wiring call, the LLM sees the tool in
    // `specs()` but `activate_tools` is unable to reach the registry
    // (its internal `Weak<ToolRegistry>` is empty). Gateway does the
    // equivalent at `session_actor.rs:2500`.
    // RFC-1: wire mofa_make.
    request_agent.wire_mofa_make_dispatcher();

    let agent_session_id = session_id.clone();

    // UPCR-2026-023: install the structured-user-question bridge ONLY when the
    // connection negotiated `user_question.v1`. When unset the task-local stays
    // empty, so the agent's `ask_user_question` tool degrades to its
    // structured-metadata fallback and the turn never hard-blocks.
    let user_question_requester: Option<Arc<dyn octos_agent::UserQuestionRequester>> =
        features.user_question_v1.then(|| {
            Arc::new(SessionUserQuestionRequester {
                ws: ws.clone(),
                ledger: ledger.clone(),
                contracts: contracts.clone(),
                state: state.clone(),
                peers_root: session_runtime.profile.data_dir.join("peers"),
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
            }) as Arc<dyn octos_agent::UserQuestionRequester>
        });
    // PR F (M8.10): capture the originating `TurnId` as a string so the
    // tokio::spawn closure (which moves everything it touches) can pre-stamp
    // each persisted Assistant/Tool message with the correct thread_id.
    // Required because Patch 8 fails the persist closed if Assistant/Tool
    // arrives unbound — the previous derive-from-history fallback picked
    // the WRONG sibling user under rapid-fire concurrent turns.
    let turn_thread_id_for_persist = turn_id.0.to_string();
    let turn_thread_id_for_done = turn_thread_id_for_persist.clone();
    let context_manager_for_result = context_manager.clone();
    // Post-turn context persists go to the session's transcript root (per-cwd
    // when `appui.sessions_in_cwd` is on) so the snapshot the NEXT turn's
    // `appui_context_history_for_agent` loads is the same project's (#1666).
    let context_data_dir_for_result = session_runtime.sessions_root.clone();
    // `turn/steer` wiring: hand the per-turn pending-input buffer to the
    // agent loop. A drained steer is NOT persisted at drain time: it lands in
    // the agent's chronological `turn_output_log`, so the end-of-turn persist
    // loop below writes it at its model-visible position (after every row
    // the model had already seen) and stamps its in-flight twin in the
    // context ledger. Persisting at drain time gave the steer a LOWER durable
    // sequence than the turn's own prompt/answer rows, so a context ledger
    // rebuilt from session history (missing, stale or corrupt snapshot)
    // showed the model `steer → prompt → answer` instead of the chronology
    // it actually saw. The live prompt scratch already carries the drained
    // steer as an in-flight row, so the next model call and the next
    // snapshot keep it without a separate merge.
    if let Some(buffer) = steer_buffer.clone() {
        let steer_data_dir = sessions.lock().await.data_dir();
        let steer_session_id = session_id.clone();
        let drained_callback: octos_agent::SteerDrainedCallback = Arc::new(move |texts| {
            let data_dir = steer_data_dir.clone();
            let session_id = steer_session_id.clone();
            Box::pin(async move {
                // Canonical turn logging owns persistence; retain only the
                // upstream consumption receipt here, never a second write.
                if !texts.is_empty() {
                    crate::obs_events::append_obs_event(
                        &data_dir,
                        &crate::obs_events::ObsEvent::new(
                            "steer_consumed",
                            &format!("{} steer(s) drained into turn", texts.len()),
                        )
                        .session(Some(session_id.0.as_str())),
                    );
                }
            })
        });
        request_agent = request_agent
            .with_steer_buffer(buffer)
            .with_steer_drained_callback(drained_callback);
    }
    let usage_ledger_for_result = usage_ledger.clone();
    let usage_profile_id_for_result = usage_profile_id.clone();
    let usage_session_id_for_result = session_id.to_string();
    let usage_run_id_for_result = turn_id.0.to_string();
    // UPCR-2026-015 (M9-β-1): pull the pre-uploaded media paths off
    // the params and feed them to the agent loop. `process_message`
    // already accepts a `Vec<String>` of paths (used by the
    // `octos chat` CLI and gateway-mode message handler) — wiring it
    // here restores the legacy SSE chat handler's media delivery on
    // the WS transport. The legacy `rewrite_for` field is logged at
    // debug level for now; durable in-place rewrites land in a
    // follow-up that touches the per-session ledger replace path.
    // #1377: materialize non-image uploads into `<workspace>/uploads/` so the
    // agent reads them as ordinary workspace files (read_file/grep/list_dir/glob
    // all work) and global `up/` resolution can be refused for tenant isolation.
    // Images pass through unchanged (vision reads them directly). The persisted
    // user-row media (set from this list inside the agent loop) therefore stores
    // `uploads/<name>` so the `up/` handle never resurfaces in later turns; the
    // client-facing `UserMessage` envelope keeps the original handle for display.
    let raw_media: Vec<String> = params
        .media
        .iter()
        .map(|file_ref| file_ref.path.clone())
        .collect();
    let mut turn_media_paths: Vec<String> = octos_bus::file_handle::materialize_turn_uploads(
        &session_runtime.workspace_root,
        // #1377: bind to the session's OWNING TENANT so the materializer only
        // copies uploads owned by this tenant (cross-tenant handles dropped).
        // Use the runtime's profile id — NOT `scope.tenant_id()` — because
        // profile-qualified AppUI sessions (`:`-keyed) run under a profile but
        // may have no attached `SessionScope`; deriving the tenant only from the
        // scope would skip the ownership check for them (codex round-5 P1).
        Some(session_runtime.profile.profile_id.as_str()),
        &raw_media,
    );
    // ── 语音轮 STT（serve 路径）────────────────────────────────────
    // 若 turn 媒体含音频，转写并并入 prompt；并记录"本轮含音频输入"，
    // 供下方决定是否合成语音回复。
    // `materialize_turn_uploads` returns workspace-RELATIVE paths
    // ("uploads/<name>"). That works for the agent's own tools (cwd =
    // workspace_root), but ominix-api is a SEPARATE process that reads
    // `audio_path` off disk under ITS own cwd — a relative path 404s there.
    // Resolve to absolute against workspace_root before transcription.
    let asr_media: Vec<String> = turn_media_paths
        .iter()
        .map(|p| {
            let pb = std::path::Path::new(p);
            if pb.is_absolute() {
                p.clone()
            } else {
                session_runtime
                    .workspace_root
                    .join(pb)
                    .to_string_lossy()
                    .into_owned()
            }
        })
        .collect();
    let had_audio_media = asr_media.iter().any(|p| octos_bus::media::is_audio(p));
    // Read the profile override for every voice turn instead of freezing it in
    // the cached SessionRuntime. A Settings save therefore affects the very
    // next utterance without restarting `octos serve`. Do not touch the store
    // for text-only turns; a malformed voice setting must not break chat.
    let asr_language = if had_audio_media && pre_admitted_voice.is_none() {
        match crate::profiles::effective_profile_asr_language(
            state.profile_store.as_deref(),
            Some(&session_runtime.profile.profile_id),
            session_runtime.profile.voice.asr_language.as_deref(),
        ) {
            Ok(language) => language,
            Err(error) => {
                tracing::error!(
                    profile_id = %session_runtime.profile.profile_id,
                    %error,
                    "voice_turn: failed to resolve profile ASR language"
                );
                try_emit_terminal(
                    &turn_state,
                    TerminalReason::Errored,
                    &ws,
                    &ledger,
                    &session_id,
                    &turn_id,
                    Some(("profile_config_unavailable", &error.to_string())),
                    None,
                    steer_buffer.as_ref(),
                    peers_root.as_deref(),
                    // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
                )
                .await
                .unwrap_or_else(report_terminal_delivery_error);
                contracts.scopes.evict_turn(&session_id, &turn_id);
                return;
            }
        }
    } else {
        None
    };
    tracing::debug!(media_count = asr_media.len(), "voice_turn: STT input media");
    let voice_asr = if let Some(admitted) = pre_admitted_voice {
        crate::api::voice_turn::VoiceAsrOutcome {
            audio_count: asr_media
                .iter()
                .filter(|path| octos_bus::media::is_audio(path))
                .count(),
            accepted_transcripts: vec![admitted.transcript],
            rejected_count: 0,
            failed_count: 0,
            reject_reasons: Vec::new(),
        }
    } else {
        crate::api::voice_turn::transcribe_audio_media(&asr_media, asr_language.as_deref()).await
    };
    let asr_status = voice_asr.status();
    tracing::debug!(
        transcripts = voice_asr.accepted_transcripts.len(),
        rejected = voice_asr.rejected_count,
        failed = voice_asr.failed_count,
        ?asr_status,
        "voice_turn: STT result"
    );
    let had_non_audio_media = asr_media
        .iter()
        .any(|path| !octos_bus::media::is_audio(path));
    if should_short_circuit_no_speech(
        had_audio_media,
        had_non_audio_media,
        !voice_asr.accepted_transcripts.is_empty(),
        prompt.trim().is_empty(),
    ) {
        let mut no_speech_metadata = UiProgressMetadata::new("voice_no_speech");
        no_speech_metadata.message = Some("no speech detected".to_owned());
        no_speech_metadata.extra.insert(
            "client_message_id".to_owned(),
            Value::String(turn_id.0.to_string()),
        );
        let _ = send_notification_durable(
            &ws,
            &ledger,
            UiNotification::ProgressUpdated(UiProgressEvent::new(
                session_id.clone(),
                Some(turn_id.clone()),
                no_speech_metadata,
            )),
        );
        try_emit_terminal(
            &turn_state,
            TerminalReason::Completed,
            &ws,
            &ledger,
            &session_id,
            &turn_id,
            None,
            None,
            steer_buffer.as_ref(),
            peers_root.as_deref(),
            // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
        )
        .await
        .unwrap_or_else(report_terminal_delivery_error);
        contracts.scopes.evict_turn(&session_id, &turn_id);
        return;
    }
    if had_audio_media && asr_status == VoiceAsrStatus::Failed {
        let error_message = "语音识别暂时不可用，请重试";
        let mut error_metadata = UiProgressMetadata::new("voice_asr_error");
        error_metadata.message = Some(error_message.to_owned());
        error_metadata.extra.insert(
            "client_message_id".to_owned(),
            Value::String(turn_id.0.to_string()),
        );
        let _ = send_notification_durable(
            &ws,
            &ledger,
            UiNotification::ProgressUpdated(UiProgressEvent::new(
                session_id.clone(),
                Some(turn_id.clone()),
                error_metadata,
            )),
        );
        try_emit_terminal(
            &turn_state,
            TerminalReason::Errored,
            &ws,
            &ledger,
            &session_id,
            &turn_id,
            Some(("voice_asr_unavailable", error_message)),
            None,
            None,
            peers_root.as_deref(),
            // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
        )
        .await
        .unwrap_or_else(report_terminal_delivery_error);
        contracts.scopes.evict_turn(&session_id, &turn_id);
        return;
    }
    let voice_transcripts = voice_asr.accepted_transcripts;
    let had_audio_input = !voice_transcripts.is_empty();
    // #1555 review finding 2: content persisted as the voice turn's user
    // message. Captured below as the COMBINED user-visible content (typed
    // prompt + transcript, exactly as merged into the LLM prompt) BEFORE the
    // `[语音模式:…]` scaffolding is appended, so a mixed typed+voice turn
    // keeps its typed text in history. `None` for non-voice turns leaves the
    // persisted message untouched.
    let mut voice_user_content_for_persist: Option<String> = None;
    if had_audio_input {
        let joined = voice_transcripts.join("\n");
        let mut transcript_metadata = UiProgressMetadata::new("voice_transcript");
        transcript_metadata.message = Some(joined.clone());
        transcript_metadata
            .extra
            .insert("transcript".to_owned(), Value::String(joined.clone()));
        transcript_metadata.extra.insert(
            "client_message_id".to_owned(),
            Value::String(turn_id.0.to_string()),
        );
        let _ = send_notification_durable(
            &ws,
            &ledger,
            UiNotification::ProgressUpdated(UiProgressEvent::new(
                session_id.clone(),
                Some(turn_id.clone()),
                transcript_metadata,
            )),
        );
        prompt = combine_typed_prompt_with_transcript(&prompt, &joined);
        voice_user_content_for_persist = Some(prompt.clone());
        // Voice-turn only (had_audio_input): replies are spoken aloud by TTS, so
        // ask for short, speakable answers. Text chat (had_audio_input == false)
        // keeps its normal detailed/formatted persona — this branch never runs there.
        prompt = format!(
            "{prompt}\n\n[语音模式:用口语化中文、一两句话简短回答;不要使用 Markdown、列表、代码块或 emoji。\
             \n若(且仅若)可视化更能帮助用户理解——例如他想『看到/画出/演示/直观理解』某个结构性、空间性或图示性的东西(电路、波形、数学曲线、流程、UI 草图等)——\
             在口播正文之后【另起一行】追加一个标记:[[VISUAL:kind|brief]]。\
             按【用户的认知需求】选 kind:\
             html=纯动态/可调交互、靠动手玩参数理解、不需要看实物的样子(电路、波形、数学曲线、流程、算法);\
             illustrated=既要看清实物真实样子、又要交互讲解/标注的结构性内容(细胞、器官、动植物、解剖、天体、机械构造等)——系统会先生成写实插图再叠加交互标注;\
             image=只要一张写实或艺术单图(某物长什么样、画作);\
             infographic=多段并列要点/步骤的信息图。\
             brief 是给生成器的一句话简述。\
             普通问答/闲聊/事实回答【不要】加标记。\
             示例1:用户说『我想直观看到负反馈电路如何负反馈』→ 口播『我给你画一个可调增益的负反馈电路,你可以拖滑块看输出怎么被拉回来。』,然后另起一行:[[VISUAL:html|可调增益的负反馈电路交互演示,滑块调增益,实时显示反馈如何稳定输出]]\
             示例2:用户说『能结合图片讲讲人类细胞的结构吗』→ 口播『我给你画一张细胞结构图,点各个部分能看它们的作用。』,然后另起一行:[[VISUAL:illustrated|人类动物细胞结构写实插图,标注细胞核、线粒体、细胞膜、细胞质、内质网]]\
             \n退出意图:当用户明确想结束对话/离开/不聊了/再见/拜拜/静音/退出语音助手时——先用一句简短自然的话告别(如『好的,再见啦!』),然后【另起一行】只追加一个标记:[[EXIT]]。\
             仅在用户确实想退出时才加;普通问答/闲聊/继续提问【绝对不要】加。\
             示例:用户说『再见』或『退出吧』→ 口播『好的,再见!』,然后另起一行:[[EXIT]]]"
        );
        // The audio is now in the prompt as text. Drop it from the
        // agent-visible media so the model answers the transcript directly
        // instead of re-transcribing the workspace audio file — with the
        // always-on voice skill present, an audio attachment otherwise lures
        // the agent into calling `voice_transcribe` / exploring the workspace.
        turn_media_paths.retain(|p| !octos_bus::media::is_audio(p));
    }
    // Voice fail-fast activation: `had_audio_input` (ASR produced spoken text)
    // is the authoritative voice flag. Run the agent under the FailFast LLM
    // call policy (single attempt — no retry/failover/hedge, so a 429/quota
    // stall releases the session lock fast instead of retrying for ~30s+) and
    // capture one classified `TurnFailure` so the error path can speak a short
    // apology. Text turns leave the sink unset and keep the default Normal
    // policy (full retry ladder), byte-for-byte unchanged.
    let mut voice_failure_rx = if had_audio_input {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<octos_agent::TurnFailure>();
        request_agent.set_voice_failure_sink(tx);
        Some(rx)
    } else {
        None
    };
    if let Some(rewrite_for) = params.rewrite_for.as_deref() {
        tracing::debug!(
            session = %session_id.0,
            turn = %turn_id.0,
            rewrite_for,
            "turn/start carries rewrite_for; current build forwards the prompt without in-place ledger rewrite (β-1 advisory)"
        );
    }
    // Wave4-A (Codex P1): stamp the originating session/turn id into a
    // tokio task_local so the AdaptiveRouter's failover publisher can
    // attribute events to the right session. Without this, sessions
    // sharing a profile-scoped router would re-emit one another's
    // failovers (the router fans out to all subscribers).
    let router_ctx = octos_llm::RouterContext {
        session_id: Some(session_id.0.clone()),
        turn_id: Some(turn_id.0.to_string()),
    };
    // RFC-3 (#1292): resolve the session's topic to a capability lane
    // and stamp it onto a task-local so the AdaptiveRouter narrows
    // candidate-selection to the lane's `(provider, model)` list. The
    // gateway/SessionActor side does the same — both turn paths need
    // identical plumbing for slides/code/research topics to land on
    // the right model regardless of which transport opened the
    // session. Built-in defaults apply when the profile has no
    // `lane_routing` block, so fleet profiles see no behavior change
    // unless they opt in via config.
    let lane_ctx = octos_llm::LaneContext::for_topic(
        session_id.topic(),
        session_runtime.profile.lane_routing.as_ref(),
    );
    // Wave-4c (#945): feed turn-end latency into the AdaptiveRouter's
    // per-session auto-escalation state machine so the web/serve path
    // benefits from the same Lane → Hedge auto-flip the gateway has had
    // since FA-11.
    let auto_escalation_router = session_runtime.profile.adaptive_router.clone();
    let auto_escalation_session_id = session_id.0.clone();
    // #436 — a `peer_send_input` continuation carries a real user turn: keep
    // its prompt (persist it as a `UserMessage`) so it reaches the peer's
    // transcript + durable history via the canonical `MessageCommitObserver`.
    let skip_internal_user_persist =
        internal_master_continuation && !persist_continuation_prompt_as_user;
    // #1128 codex P1 re-review #2 — clone the session manager Arc
    // before the agent_task spawn moves the original. We need the
    // clone alive in this outer scope for the post-turn self-paced
    // reschedule read below.
    let sessions_for_reschedule = sessions.clone();
    // #1134 — capture the turn's final `response.content` (the agent's
    // actual EndTurn payload) directly out of `agent_task` so the
    // post-turn self-paced reschedule block can parse the
    // `<<loop-next-in: ...>>` hint from the LLM reply without scanning
    // the session history. The session-history walk picks the LAST
    // assistant-row, which is wrong when a spawn_only / send_file path
    // persists a background assistant message AFTER the model's final
    // reply: `.last()` selects the background row (often with no
    // hint) and `apply_self_paced_response` falls back to the default
    // delay. A oneshot is the right shape because the spawn emits at
    // most one final response and we only need it once in the post-turn
    // block.
    let (final_reply_tx, final_reply_rx) = tokio::sync::oneshot::channel::<Option<String>>();
    // Voice rich output (#1477): the agent task lifts the trailing in-band
    // `[[VISUAL:...]]` directive out of `response.content` (and strips it from
    // every authoritative surface) and hands it here for the post-turn
    // background dispatch. `None` for text turns or replies without a marker.
    let (visual_directive_tx, visual_directive_rx) =
        tokio::sync::oneshot::channel::<Option<crate::api::voice_turn::VisualDirective>>();
    // Voice exit intent (UPCR-2026-025): the agent task lifts the trailing
    // in-band `[[EXIT]]` marker out of `response.content` (stripping it from
    // every authoritative surface) and signals here whether the user asked to
    // leave. The post-turn block emits the typed `voice/exit` event so the
    // client returns home after the farewell audio. `false` for text turns or
    // replies without the marker.
    let (exit_directive_tx, exit_directive_rx) = tokio::sync::oneshot::channel::<bool>();
    // #436 P1 #2 — we are past every pre-dispatch early-return (failed
    // `TurnStarted`, runtime-unavailable, etc.); the agent is about to process
    // the prompt. Record that so the continuation runner knows the injection
    // was actually consumed and may be marked completed.
    let peer_lifetime_turn = match begin_peer_lifetime_turn(
        &session_runtime.profile.data_dir.join("peers"),
        &session_id,
        &turn_id.0.to_string(),
    ) {
        Ok(token) => token,
        Err(error) => {
            let message = format!("cannot persist peer turn lifetime: {error}");
            try_emit_terminal(
                &turn_state,
                TerminalReason::Errored,
                &ws,
                &ledger,
                &session_id,
                &turn_id,
                Some(("peer_lifetime_unavailable", &message)),
                None,
                steer_buffer.as_ref(),
                Some(&session_runtime.profile.data_dir.join("peers")),
            )
            .await
            .unwrap_or_else(report_terminal_delivery_error);
            contracts.scopes.evict_turn(&session_id, &turn_id);
            return;
        }
    };
    if let Some(flag) = turn_dispatched.as_ref() {
        flag.store(true, std::sync::atomic::Ordering::Release);
    }
    // #1969 — shared token tracker: `token_tracker_task` is moved into the
    // spawned agent task below; the original `token_tracker` stays in THIS scope
    // so the drain loop can read an interrupted turn's partial spend after the
    // task future is dropped.
    let token_tracker = std::sync::Arc::new(octos_agent::TokenTracker::new());
    let token_tracker_task = std::sync::Arc::clone(&token_tracker);
    // #2066 round 4 (codex fix 2) — the AppUI twin of the session actor's
    // #2003 in-flight heartbeat: keep this goal turn's dispatch marker fresh
    // WHILE the turn is genuinely producing. AppUI had NO refresh at all, so
    // a legitimately long (>30min) goal turn's marker read stale — its settle
    // tombstone purged before the late charge arrived, and a concurrent
    // `/goal clear` could claim the "free" slot without parking a tombstone.
    // Progress-gated exactly like the actor's: the refresh fires only when
    // the shared TokenTracker has ADVANCED since the last tick, so a wedged
    // turn stops being refreshed and ages out normally (#2003's contract).
    // Touches the SCOPED goal store key — the key the drain claimed the
    // marker under — not the wire session id. #2066 round 5 (codex fix 1):
    // GENERATION-MATCHED — the refresh names the marker incarnation THIS
    // turn's drain-and-claim took, so a stale predecessor that resumes
    // producing after eviction can never keep a replacement turn's marker
    // alive (no generation ⇒ no claim was taken ⇒ no heartbeat). Aborted on
    // every exit with the turn (AbortOnDrop).
    let _in_flight_heartbeat = goal_context.as_ref().and_then(|ctx| {
        let claim_generation = ctx.claim_generation?;
        let tracker = std::sync::Arc::clone(&token_tracker);
        let marker_key = ctx.goal_session_key.clone();
        let heartbeat = tokio::spawn(async move {
            use std::sync::atomic::Ordering as AtomicOrdering;
            let mut last = 0_u64;
            loop {
                tokio::time::sleep(APPUI_IN_FLIGHT_HEARTBEAT_INTERVAL).await;
                let seen = u64::from(tracker.input_tokens.load(AtomicOrdering::Relaxed))
                    + u64::from(tracker.output_tokens.load(AtomicOrdering::Relaxed));
                if seen > last {
                    last = seen;
                    default_agent_orchestrator()
                        .touch_goal_dispatch_in_flight_generation(&marker_key, claim_generation);
                }
            }
        });
        Some(AbortOnDrop {
            abort: heartbeat.abort_handle(),
        })
    });
    // UPCR-2026-RBC0874AA — declared task inputs: a peer staged with inputs
    // gets them in the first message of its conversation, and a
    // `peer_send_input` message that declared inputs brings them with it.
    // They are read under this session's own reach and before the message is
    // committed, so the first model request of the task carries them and
    // every later one replays them.
    // Where the prompt as asked ends and attached inputs begin, when any are.
    let mut asked_len = None;
    if !skip_internal_user_persist && (opens_the_conversation || message_inputs.is_some()) {
        let authority = match request_agent.session_scope() {
            Some(scope) => crate::peers::first_inputs::PeerReadAuthority::Session(scope.clone()),
            None => crate::peers::first_inputs::PeerReadAuthority::Filesystem {
                base_dir: session_runtime.workspace_root.clone(),
                scope: session_runtime.permissions.filesystem_scope,
            },
        };
        let mut first = Message::user(std::mem::take(&mut prompt));
        first.media = std::mem::take(&mut turn_media_paths);
        let typed_len = first.content.len();
        crate::peers::first_inputs::attach_to_message(
            &session_runtime.profile.data_dir.join("peers"),
            &session_id,
            &turn_id.0.to_string(),
            crate::peers::first_inputs::Due {
                staged: opens_the_conversation,
                with_message: message_inputs,
            },
            authority,
            &request_agent.llm_provider(),
            &mut first,
        )
        .await;
        if let Some(persisted) = voice_user_content_for_persist.as_mut() {
            persisted.push_str(&first.content[typed_len..]);
        }
        prompt = first.content;
        turn_media_paths = first.media;
        asked_len = Some(typed_len);
    }
    // task-turn-interrupt-steer-correlation-logs: every agent-side log line
    // (LLM calls, tool batches, steer drains, EndTurn rounds) inherits
    // `session`/`turn` from this span (postfix `.instrument` keeps the block
    // itself untouched).
    let turn_span = crate::turn_trace::turn_span(&session_id, &turn_id);
    // #2244 — snapshot the turn summary now that every prompt rewrite above
    // (STT transcription merge, voice-mode suffix) has landed; `prompt`
    // itself moves into the agent task below.
    // It is of what the turn was asked: the declared inputs attached above
    // are files, and their text is not handed to a turn-end hook as a summary.
    let turn_end_summary =
        crate::session_actor::git_turn_summary(&prompt[..asked_len.unwrap_or(prompt.len())]);
    // UPCR-2026-034, the parallel person context with shared history: until
    // this turn's response reaches the transcript (at its end), the other
    // lane sees the text streamed so far and what it waits on. The request
    // is committed before execution and deduplicated against this projection.
    // Dropped with this scope, whichever way the turn ends. No-op outside lanes.
    let _running_turn = crate::peers::shared_history::begin_running_turn(
        &session_id,
        &turn_id.0.to_string(),
        (!skip_internal_user_persist)
            .then(|| voice_user_content_for_persist.as_deref().unwrap_or(&prompt)),
        running_turn_probe(state.server_runtime(), &contracts, &session_id, &turn_id),
    );
    // #2807 — agent-completion signal for the drain loop: the agent task
    // owns the sender, so it drops (and the loop's AgentFinished arm fires)
    // the moment the body ends, whichever exit it takes — including a panic
    // or an abort. Closed alone cannot do this: the rotator, the delivery
    // worker, and the task supervisor keep their progress-sender clones
    // alive past this task.
    let (agent_finished_tx, mut agent_finished_rx) = tokio::sync::mpsc::channel::<()>(1);
    let progress_dropped_for_agent = Arc::clone(&progress_dropped);
    // Keep the finalized prompt and persistence handles outside the agent
    // task for abnormal exits. Internal continuations retain their existing
    // do-not-persist semantics (#2831, #2881).
    let interrupted_turn_prompt = (!skip_internal_user_persist).then(|| {
        voice_user_content_for_persist
            .clone()
            .unwrap_or_else(|| prompt.clone())
    });
    let interrupt_persist_sessions = sessions.clone();
    let interrupt_persist_attribution = prompt_attribution.clone();
    let prompt_attribution_for_agent = prompt_attribution;
    let interrupt_persist_thread = turn_thread_id_for_persist.clone();
    let interrupt_persist_context_manager = context_manager_for_result.clone();
    let interrupt_persist_context_data_dir = context_data_dir_for_result.clone();
    // A turn's usage reaches the usage ledger once: written by the agent task
    // when it ends with its own figures (completed or failed), else by the
    // interrupt arm below, from the live tracker once the task is stopped.
    let run_usage_recorded = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let run_usage_recorded_task = Arc::clone(&run_usage_recorded);
    let run_provider = {
        let provider = request_agent.provider_name();
        (!provider.is_empty()).then(|| provider.to_string())
    };
    let run_model = {
        let model = request_agent.model_id();
        (!model.is_empty()).then(|| model.to_string())
    };
    let run_provider_task = run_provider.clone();
    let run_model_task = run_model.clone();
    // Publish the prompt and child-task handles atomically with dispatch.
    // Connection cleanup holds this registry lock while aborting the turn.
    let agent_server_runtime = state.server_runtime().clone();
    let registry = Arc::clone(&state.server_runtime().active_turns);
    let mut active = registry.lock().await;
    let agent_task = tokio::spawn(async move {
        // Held for the whole body; dropped on every exit path.
        let _agent_finished_tx = agent_finished_tx;
        let start = std::time::Instant::now();
        // RFC-3 (#1292): wrap the agent.process_message future in the
        // lane scope FIRST (innermost task-local), then router
        // context, so the AdaptiveRouter sees both when chat()
        // recurses through the agent loop. Lane and router contexts
        // are orthogonal — lane filters slot eligibility, router
        // context attributes failover events.
        // UPCR-2026-023: nest the user-question task-local INSIDE the approval
        // scope, mirroring how `TOOL_APPROVAL_CTX` wraps the turn. The two are
        // orthogonal blocking bridges. The scope is installed only when the
        // connection negotiated `user_question.v1` (`user_question_requester`
        // is `Some`); otherwise the agent's `ask_user_question` tool sees no
        // requester and degrades to its structured-metadata fallback.
        // #1478: thread the explicit live-video signal into the turn so the
        // agent loop's video-call note (and the rich-output camera-frame
        // grounding) fire only when the client says this is a live camera turn
        // — never inferred from attachment types. Other attachment-context
        // fields stay at their serve-path defaults.
        let turn_attachments = octos_agent::TurnAttachmentContext {
            live_video: params.live_video,
            ..Default::default()
        };
        // #1969 — feed the shared token tracker (its clone `token_tracker_task`
        // was moved into this spawned agent task; the original stays in the
        // outer scope) so an INTERRUPTED turn's partial spend is readable after
        // the drain loop. Mirrors the pattern `session_actor` already uses.
        // Commit before calling the provider so a refresh during execution
        // hydrates the original prompt, including materialized attachments.
        // This child owns the session lock through the append; abnormal-exit
        // cleanup already waits for that lock before cancelling it (#2881).
        let prompt_commit = if skip_internal_user_persist {
            Ok(None)
        } else {
            // A client can reuse a terminal turn's id. Persistence cursors
            // guard re-entry of one dispatch, never a later accepted request.
            agent_server_runtime.turn_persist_cursors.lock().await.remove(&(
                agent_session_id.0.clone(), turn_thread_id_for_persist.clone(),
            ));
            let mut user = postturn_context_batch::prompt_row(
                voice_user_content_for_persist.as_deref().unwrap_or(&prompt),
                prompt_attribution_for_agent.as_ref(),
            );
            user.media = turn_media_paths.clone();
            postturn_context_batch::persist_turn_prompt(
                &agent_server_runtime,
                &sessions, &agent_session_id, &turn_thread_id_for_persist, user,
                &context_data_dir_for_result, &context_manager_for_result, false,
            ).await
        };
        let initial_user_persisted = !skip_internal_user_persist && prompt_commit.is_ok();
        let message_future = request_agent.process_message_tracked_with_attachments(
            &prompt,
            &history,
            turn_media_paths,
            turn_attachments,
            token_tracker_task,
        );
        let scoped_message_future: std::pin::Pin<
            Box<
                dyn std::future::Future<Output = eyre::Result<octos_agent::ConversationResponse>>
                    + Send,
            >,
        > = match user_question_requester {
            Some(requester) => {
                Box::pin(octos_agent::tools::USER_QUESTION_CTX.scope(requester, message_future))
            }
            None => Box::pin(message_future),
        };
        // Voice fail-fast: wrap the whole provider stack outermost so every
        // wrapper + the leaf provider short-circuit retry/failover/hedge no
        // matter how deep the agent loop recurses into `chat()`. Text turns run
        // Normal (full retry ladder), unchanged.
        let call_policy = if had_audio_input {
            octos_llm::LlmCallPolicy::FailFast
        } else {
            octos_llm::LlmCallPolicy::Normal
        };
        let result = match prompt_commit {
            Err(error) => Err(error.wrap_err("cannot persist turn prompt; reconnect and resend")),
            Ok(_) => {
                octos_llm::with_llm_call_policy(
            call_policy,
            octos_llm::with_router_context(
                router_ctx,
                octos_llm::with_lane_context(
                    lane_ctx,
                    octos_agent::tools::TOOL_APPROVAL_CTX
                        .scope(approval_requester, scoped_message_future),
                ),
            ),
        )
        .await
            }
        };
        let llm_latency = start.elapsed();
        // Drain the ordered reporter before the directly-sent terminal event.
        progress_delivery.flush().await;


        // Drive the router's auto-escalation. We pass the raw session id
        // (with `api:` prefix preserved) so concurrent gateway + serve
        // accesses on the same router are namespaced separately and do
        // not collide on the per-session window.
        if let Some(router) = auto_escalation_router.as_ref() {
            router.record_turn_latency(&auto_escalation_session_id, llm_latency);
        }

        // Reuse the canonical persistence path for actual truncated output,
        // without turning an incomplete model response into a successful turn.
        let rate_limit_exhausted = result
            .as_ref()
            .err()
            .is_some_and(octos_llm::LlmError::rate_limit_retries_exhausted);
        let terminal_error_code = if result.as_ref().err().is_some_and(|error|
            error.downcast_ref::<octos_agent::IncompleteResponseError>().is_some()) {
            "output_truncated"
        } else if rate_limit_exhausted {
            "rate_limited"
        } else {
            "turn_failed"
        };
        let incomplete_message = result.as_ref().err().and_then(|error| {
            if error.downcast_ref::<octos_agent::IncompleteResponseError>().is_some()
                || error.downcast_ref::<octos_agent::FailedConversationProgress>().is_some()
            {
                Some(classify_runtime_error_message(error))
            } else {
                None
            }
        });
        let result = match result {
            Err(error) if incomplete_message.is_some() => {
                let partial = error.downcast_ref::<octos_agent::IncompleteResponseError>()
                    .map(|carrier| carrier.partial.clone())
                    .or_else(|| error.downcast_ref::<octos_agent::FailedConversationProgress>()
                        .map(|carrier| carrier.partial.clone()))
                    .expect("partial conversation carrier checked above");
                Ok(partial)
            }
            result => result,
        };
        match result {
            Ok(mut response) => {
                // Voice control markers: lift the trailing in-band
                // `[[VISUAL:...]]` (#1477) and `[[EXIT]]` (UPCR-2026-025)
                // directives out of the reply and strip them from
                // `response.content` AND every Assistant carrier in
                // `response.messages` BEFORE capture / persist / done, so the
                // internal control protocol never reaches the wire
                // (`message/delta` from `done`, canonical projection envelopes) or storage
                // (session JSONL). Stacked markers in either order are both
                // peeled (review fix). The directives are dispatched post-turn
                // from the oneshots below; the client learns a visual is coming
                // from `visual/generating` and an exit from `voice/exit`. Gated
                // on voice turns. No-op (returns `(None, false)`, mutates
                // nothing) without a real trailing marker.
                let (visual_directive, exit_requested) = prepare_voice_directives(
                    &mut response.content, &mut response.messages, had_audio_input, incomplete_message.is_some(),
                );
                let _ = visual_directive_tx.send(visual_directive);
                let _ = exit_directive_tx.send(exit_requested);
                replace_voice_user_message_content(
                    &mut response.messages,
                    voice_user_content_for_persist.as_deref(),
                );
                // #1134 — capture the LLM reply for the post-turn
                // self-paced reschedule block. The receiver of this
                // oneshot uses the captured content instead of
                // `history.last()`, so background assistant rows
                // (spawn_only / send_file companion writes) that
                // land below the LLM reply cannot mask the model's
                // `<<loop-next-in: ...>>` hint. We CLONE the string
                // so the in-spawn `done` event below can still emit
                // `response.content`.
                //
                // #1158 codex P2 follow-up: send the captured reply
                // ONLY AFTER persistence has committed. If the spawn
                // task is interrupted (or panics) between
                // `process_message` returning and persistence
                // completing, an early send would let the post-turn
                // block call `apply_self_paced_response` from a
                // reply that never made it into session history.
                // Defer the send until below the persist block.
                let mut captured_final_reply = response.content.clone();
                let mut cursor = None;
                // Issue #1332: capture the wire `message_id` for the
                // final assistant row so the `done` event can surface
                // it on `turn/completed.session_result.message_id`.
                // Format mirrors `MessageCommitObserver`:
                // `{session_id}:{committed_seq}:{timestamp_ns}`. Only
                // populated on the success branch of
                // `add_message_with_seq`, so the consumer sees a
                // `Some` only when the durable row actually exists.
                let mut final_assistant_message_id: Option<String> = None;
                // Issue #1337 codex round-2: capture the committed seq
                // for the assistant carrier row at the SAME moment we
                // stamp `final_assistant_message_id`. The loop-wide
                // `cursor` is updated for every persisted row and can
                // therefore advance past the assistant carrier when an
                // assistant row with `tool_calls` is followed by tool
                // rows in the trimmed-dedupe path documented above.
                // Using `cursor.seq` to build `TurnSessionResult` would
                // then surface a tool-row seq alongside the assistant
                // `message_id`, breaking the durable per-row identity
                // contract. This field pins the seq to the carrier
                // exactly like `final_assistant_message_id`.
                let mut final_assistant_committed_seq: Option<u64> = None;
                // #1158 codex P2 rev2 follow-up: `add_message_with_seq`
                // can fail (e.g. a session JSONL I/O error). Track whether
                // the assistant row carrying
                // `response.content` actually persisted. If not, the
                // captured reply must NOT be released to the post-turn
                // reschedule block — that would let it call
                // `apply_self_paced_response` from a reply that never
                // hit session history, which is the exact failure mode
                // this fix is meant to prevent.
                let mut final_assistant_persisted = false;
                let mut first_persistence_error: Option<eyre::Report> = None;
                {
                    let mut sessions = sessions.lock().await;
                    // Journal rows and their cursors remain individually durable.
                    // Derive/hash/serialize the full context once for this batch;
                    // the guard checkpoints completed rows on cancellation too.
                    let mut context_batch = postturn_context_batch::AppUiContextCommitBatch::new(
                        &agent_server_runtime,
                        &context_data_dir_for_result,
                        &context_manager_for_result,
                        &agent_session_id,
                    );
                    let final_assistant = final_assistant_message_for_response(&response);
                    // Fleet-UX soak NEW-03 (mini3/mini5, 2026-05-23):
                    // the #1183 fix hid the synthesised spawn_only ack
                    // from the old wire surface, but the JSONL row was still committed
                    // with `role: assistant`. The page handler at
                    // `handle_session_messages_page` walks JSONL
                    // directly with NO source filter, so any SPA
                    // refresh / replay re-rendered the suppressed
                    // bubble. Soak captured 33 occurrences of the
                    // ack text in messages_page payloads under one
                    // turn — the "ghost ack" bug.
                    //
                    // Post-fix: when `synthesized_from_spawn_only`
                    // is set, skip the ack persist entirely. The
                    // background task's real outcome still flows via
                    // `BackgroundResultSender` (its own persist +
                    // canonical v2 child envelope), so the
                    // legitimate "task finished" signal is unaffected.
                    // Only the foreground synthesised "started" bubble
                    // — which the foreground cannot actually verify
                    // is dropped.
                    let skip_synthesized_spawn_only_ack =
                        should_skip_synthesized_spawn_only_ack_persist(
                            response.synthesized_from_spawn_only,
                            final_assistant.is_some(),
                        );
                    // Codex round-2/3 P2 on this PR: track the LAST
                    // non-empty preamble assistant content that lands.
                    // When we skip the synthesised ack and a preamble
                    // row carried content (e.g. self-paced loop says
                    // "Starting... <<loop-next-in: 60s>>" plus the
                    // spawn_only tool call), we substitute this
                    // captured text for `response.content` on the
                    // oneshot. That makes `apply_self_paced_response`
                    // parse the PREAMBLE's hint directly — bypassing
                    // the history-fallback walk which is unsafe in the
                    // presence of fast background completions (the
                    // walk uses `.last()` on assistant rows, so a
                    // BackgroundResultSender row that lands before the
                    // post-turn reschedule would otherwise win and
                    // drop the preamble's hint).
                    let mut last_persisted_preamble_assistant: Option<String> = None;
                    let mut skipped_internal_user = false;
                    // NEW-16 defense-in-depth: per-turn message-index
                    // cursor. The main fix is the append-only
                    // `turn_output_log` upstream — but if some edge
                    // path re-entered this persist loop for the SAME
                    // `(session, turn)` pair, we MUST NOT double-write
                    // the same indexed row.
                    //
                    // Codex round-3 P1+P2: switched from immediate
                    // end-of-turn GC to TTL-based opportunistic
                    // pruning. The entry stays alive long enough for
                    // any realistic queued re-entry to observe it,
                    // and stale entries (from abort/panic paths
                    // where the outer task was cancelled) get
                    // pruned by subsequent persist activity rather
                    // than relying on cancellation-safe cleanup.
                    let persist_cursors = Arc::clone(&agent_server_runtime.turn_persist_cursors);
                    let cursor_key = (
                        agent_session_id.0.clone(),
                        turn_thread_id_for_persist.clone(),
                    );
                    let cursor_already_advanced = {
                        let mut cursors = persist_cursors.lock().await;
                        prune_stale_turn_persist_cursors(&agent_server_runtime, &mut cursors);
                        cursors.get(&cursor_key).map(|e| e.next_index).unwrap_or(0)
                    };
                    for (message_index, message) in response.messages.iter().cloned().enumerate() {
                        if (skip_internal_user_persist || initial_user_persisted)
                            && !skipped_internal_user
                            && message.role == MessageRole::User
                        {
                            skipped_internal_user = true;
                            continue;
                        }
                        // NEW-16 defense-in-depth: skip indexes already
                        // persisted for this `(session, turn)` pair.
                        // `cursor_already_advanced` reflects the
                        // highest-index-already-written + 1 (i.e. the
                        // NEXT index that needs writing). If the
                        // current index is below that watermark, an
                        // earlier invocation already wrote it.
                        if message_index < cursor_already_advanced {
                            tracing::debug!(
                                session = %agent_session_id.0,
                                turn = %turn_thread_id_for_persist,
                                message_index,
                                cursor_already_advanced,
                                "NEW-16 cursor guard skipped already-persisted message in this turn"
                            );
                            continue;
                        }
                        // Preserve the first failure and its retry cursor. Later
                        // writes are not deterministic retries and cannot repair
                        // a missing tool-call/result pair.
                        if first_persistence_error.is_some() {
                            continue;
                        }
                        // Detect the exact row that carries
                        // `response.content` BEFORE pre-stamp /
                        // persist, so we can flip
                        // `final_assistant_persisted` only on its
                        // Ok branch.
                        //
                        // NEW-10 codex round-1 P2: extended from
                        // byte-exact equality to trimmed-equality
                        // via `is_final_assistant_carrier_under_trimmed_equality`
                        // so the carrier-flip stays in lockstep with
                        // the synth-skip helper
                        // (`final_assistant_content_already_persisted`).
                        // Without that, a trimmed-equal iter-N row
                        // that the synth-skip helper recognised as
                        // the duplicate carrier would land with
                        // `final_assistant_persisted=false`,
                        // `final_send` would resolve to `None`, and
                        // self-paced loops with `<<loop-next-in: ...>>`
                        // hints in the EndTurn text would fall back
                        // to the unsafe `.last()` history scan.
                        let is_final_assistant_carrier =
                            response.assistant_segments.message_iterations.iter().any(|(index, iteration)|
                                *index == message_index && *iteration == response.assistant_segments.final_iteration)
                            && is_final_assistant_carrier_under_trimmed_equality(
                                &message,
                                &response.content,
                            );
                        let preamble_assistant_content = if message.role == MessageRole::Assistant
                            && !message.content.trim().is_empty()
                        {
                            Some(message.content.clone())
                        } else {
                            None
                        };
                        let message_role = message.role;
                        let to_save =
                            pre_stamp_turn_thread_id(message, &turn_thread_id_for_persist);
                        let saved_for_context = to_save.clone();
                        let projection = assistant_message_projection(&response, message_index, &turn_thread_id_for_persist);
                        match MESSAGE_PROJECTION_OVERRIDE.scope(projection, sessions
                            .add_message_with_seq(&agent_session_id, to_save))
                            .await
                        {
                            Ok(seq) => {
                            // NEW-16: advance the per-turn cursor
                            // ONLY after the JSONL write succeeded
                            // (and inside the session lock — note
                            // that `sessions` is the lock guard, so
                            // anyone re-entering the persist loop on
                            // this `(session, turn)` will see the
                            // updated cursor on their next read).
                            //
                            // Codex round-3: timestamp the entry so
                            // the TTL pruner can evict it.
                            {
                                let mut cursors = persist_cursors.lock().await;
                                let now = std::time::Instant::now();
                                let entry = cursors.entry(cursor_key.clone()).or_insert(
                                    TurnPersistCursorEntry {
                                        next_index: 0,
                                        last_touched_at: now,
                                    },
                                );
                                if message_index + 1 > entry.next_index {
                                    entry.next_index = message_index + 1;
                                }
                                entry.last_touched_at = now;
                            }
                            context_batch.record(&saved_for_context, seq);
                            cursor = Some(UiCursor {
                                stream: agent_session_id.0.clone(),
                                seq: seq as u64,
                            });
                            if is_final_assistant_carrier {
                                final_assistant_persisted = true;
                                // Issue #1332: stamp the wire message_id
                                // for the carrier row so `done` can
                                // populate `session_result.message_id`.
                                let ts_ns = saved_for_context
                                    .timestamp
                                    .timestamp_nanos_opt()
                                    .unwrap_or(0);
                                final_assistant_message_id =
                                    Some(format!("{}:{seq}:{ts_ns}", agent_session_id.0,));
                                // Issue #1337 codex round-2: pin the
                                // committed seq to the assistant carrier
                                // row so `session_result.committed_seq`
                                // stays aligned with `message_id`. The
                                // loop's outer `cursor` may advance to a
                                // following tool row when the assistant
                                // emitted `tool_calls`.
                                final_assistant_committed_seq = Some(seq as u64);
                            }
                            if let Some(content) = preamble_assistant_content {
                                last_persisted_preamble_assistant = Some(content);
                            }
                            }
                            Err(error) => {
                                first_persistence_error = Some(error.wrap_err(format!(
                                    "OUP transcript commit failed: operation=transcript_message session={} turn={} message_index={message_index} role={message_role}",
                                    agent_session_id.0, turn_thread_id_for_persist
                                )));
                            }
                        }
                    }
                    let any_preamble_assistant_persisted =
                        last_persisted_preamble_assistant.is_some();
                    if let Some(message) = final_assistant {
                        // Fleet-UX soak NEW-03: when the loop fabricated
                        // the synthesised "Background work started for
                        // `<tool>`." ack, skip the JSONL persist
                        // entirely (see the
                        // `skip_synthesized_spawn_only_ack` comment
                        // above for the full rationale).
                        //
                        // Codex P2 (rounds 1-2) on this PR: a
                        // self-paced / `maintenance` loop firing a
                        // BARE spawn_only call with NO LLM preamble
                        // has only the synthesised ack as its
                        // turn-final assistant content. If we skip
                        // the ack persist AND leave
                        // `final_assistant_persisted=false`,
                        // `final_send` becomes `None`, the
                        // history-fallback scan also finds no
                        // non-empty row (because we skipped the
                        // persist), and `apply_self_paced_response`
                        // never fires. Since fire-time clears
                        // `next_run_at_ms` until
                        // `apply_self_paced_response` stamps a fresh
                        // delay, the loop would stall.
                        //
                        // BUT codex round-2 caught the dual:
                        // unconditionally flipping
                        // `final_assistant_persisted` regresses
                        // turns that DID emit a non-empty preamble
                        // carrying a model-provided
                        // `<<loop-next-in: 60s>>` hint. The post-turn
                        // rescheduler would prefer the captured
                        // (synthesised, hint-less) ack on the
                        // oneshot over the persisted preamble's
                        // hint, falling back to the 15-min default
                        // and dropping the model's requested delay.
                        //
                        // So flip ONLY when no non-empty assistant
                        // row landed during the preamble loop. With
                        // a preamble row present, leave
                        // `final_assistant_persisted` at false here
                        // — the rescheduler walks history, picks the
                        // preamble row, and honours its hint.
                        if skip_synthesized_spawn_only_ack {
                            // Codex rounds 1-3 P2 on this PR: route a
                            // self-paced / `maintenance` loop's
                            // reschedule signal deterministically WITHOUT
                            // touching the unsafe history-fallback walk
                            // (whose `.last()` semantics can race with a
                            // fast `BackgroundResultSender` row landing
                            // before the post-turn block runs).
                            //
                            // Strategy: always flip
                            // `final_assistant_persisted` to true on
                            // the skip path, and substitute the
                            // captured_final_reply with the persisted
                            // preamble's content when present
                            // (round-3 fix) — or fall back to the
                            // synth-ack text for a bare-spawn-only
                            // turn (round-1 fix). See
                            // `captured_final_reply_for_synth_ack_skip`
                            // for the truth table.
                            debug!(
                                session = %agent_session_id,
                                preamble_present = %any_preamble_assistant_persisted,
                                "skipping JSONL persist for synthesised spawn_only ack (NEW-03); \
                                 routing reschedule signal deterministically without the \
                                 history-fallback walk"
                            );
                            captured_final_reply = captured_final_reply_for_synth_ack_skip(
                                captured_final_reply,
                                last_persisted_preamble_assistant.as_deref(),
                            );
                            final_assistant_persisted = true;
                        } else {
                            // The `final_assistant` row is the synthesised
                            // carrier of `response.content`. By
                            // construction this is an Assistant row (so
                            // the skip_internal_user_persist branch does
                            // not apply) and its content equals
                            // `response.content` (so it is the
                            // final-assistant carrier).
                            //
                            // NEW-16 codex review P1: extend the per-turn
                            // cursor guard to cover the synthesised final
                            // assistant row too. Treat it as VIRTUAL
                            // index `response.messages.len()` — the slot
                            // immediately past the last log row. If a
                            // re-entry into this persist block sees the
                            // cursor advanced to `messages.len() + 1`,
                            // the final row has already been written and
                            // the second invocation must skip.
                            let final_virtual_index = response.messages.len();
                            let cursor_already_at_final = {
                                let c = persist_cursors.lock().await;
                                c.get(&cursor_key).map(|e| e.next_index).unwrap_or(0)
                                    > final_virtual_index
                            };
                            if cursor_already_at_final {
                                tracing::debug!(
                                    session = %agent_session_id.0,
                                    turn = %turn_thread_id_for_persist,
                                    final_virtual_index,
                                    "NEW-16 cursor guard skipped already-persisted synthetic \
                                     final assistant row in this turn"
                                );
                                // The final row was committed by an earlier
                                // invocation. Flip `final_assistant_persisted`
                                // so downstream signalling (oneshot send)
                                // sees the same state as the original
                                // successful path.
                                final_assistant_persisted = true;
                            } else if first_persistence_error.is_none() {
                                let to_save =
                                    pre_stamp_turn_thread_id(message, &turn_thread_id_for_persist);
                                let saved_for_context = to_save.clone();
                                let session_id_for_persist = agent_session_id.clone();
                                let projection = MessageProjectionOverride::AssistantSegment(
                                    final_assistant_segment_id(&response, &turn_thread_id_for_persist));
                                let commit = MESSAGE_PROJECTION_OVERRIDE.scope(Some(projection), sessions
                                    .add_message_with_seq(&session_id_for_persist, to_save))
                                    .await;
                                match commit {
                                    Ok(seq) => {
                                    // Advance the cursor past the virtual
                                    // final-row index so a re-entry skips it.
                                    {
                                        let mut c = persist_cursors.lock().await;
                                        let now = std::time::Instant::now();
                                        let entry = c.entry(cursor_key.clone()).or_insert(
                                            TurnPersistCursorEntry {
                                                next_index: 0,
                                                last_touched_at: now,
                                            },
                                        );
                                        if final_virtual_index + 1 > entry.next_index {
                                            entry.next_index = final_virtual_index + 1;
                                        }
                                        entry.last_touched_at = now;
                                    }
                                    context_batch.record(&saved_for_context, seq);
                                    cursor = Some(UiCursor {
                                        stream: agent_session_id.0.clone(),
                                        seq: seq as u64,
                                    });
                                    final_assistant_persisted = true;
                                    // Issue #1332: stamp message_id for
                                    // the synthesised final-assistant
                                    // row too (parity with the carrier
                                    // branch above so `done`'s
                                    // `session_result` is populated
                                    // whichever branch wrote the row).
                                    let ts_ns = saved_for_context
                                        .timestamp
                                        .timestamp_nanos_opt()
                                        .unwrap_or(0);
                                    final_assistant_message_id =
                                        Some(format!("{}:{seq}:{ts_ns}", agent_session_id.0,));
                                    // Issue #1337 codex round-2: parity
                                    // with the carrier branch — pin the
                                    // committed seq to this synthesised
                                    // assistant row so the consumer can
                                    // build `TurnSessionResult` from a
                                    // seq that actually points at the
                                    // assistant row (not whatever last
                                    // touched `cursor`).
                                    final_assistant_committed_seq = Some(seq as u64);
                                    }
                                    Err(error) => {
                                        first_persistence_error = Some(error.wrap_err(format!(
                                            "OUP transcript commit failed: operation=final_assistant session={} turn={}",
                                            agent_session_id.0, turn_thread_id_for_persist
                                        )));
                                    }
                                }
                            }
                        }
                    }
                    // Both successful and failed/truncated-response carriers use
                    // this path. Complete the checkpoint before any terminal or
                    // self-paced continuation can observe this batch as finished.
                    if let Err(error) = context_batch.finish() {
                        warn!(session = %agent_session_id.0, %error, "failed to persist post-turn context batch snapshot");
                    }
                    // NEW-16 codex round-3 P1+P2: do NOT GC the
                    // cursor here AND do NOT GC at the bottom of
                    // `run_standalone_turn`. The TTL pruner
                    // (`prune_stale_turn_persist_cursors`) handles
                    // eviction opportunistically on subsequent
                    // persist activity. That covers:
                    //   - queued same-`(session, turn)` re-entry
                    //     (entry stays alive until TTL expires)
                    //   - abort/panic paths (outer GC would be
                    //     skipped on cancellation; TTL evicts
                    //     anyway)
                    //   - long-running server map bound (TTL
                    //     caps memory at "entries created within
                    //     the last 5 minutes")
                }
                // #1158 codex P2 rev3 follow-up: distinguish two
                // shapes of "empty captured reply":
                //
                //   * `response.content.is_empty()` — the model
                //     explicitly EndTurn'd with no text. The picker
                //     contract treats `Some("")` as an authoritative
                //     blank signal and suppresses the history
                //     fallback. We must NOT downgrade to `None`
                //     here, otherwise an earlier non-empty assistant
                //     row that landed in history would be picked up
                //     as the loop's "last reply" and reschedule from
                //     stale content.
                //
                //   * `response.content` non-empty BUT the
                //     assistant-row persist failed — the captured
                //     reply was never committed to history, so we
                //     send `None` and let the post-turn block fall
                //     back to the history scan (matches pre-#1134
                //     aborted-turn behaviour).
                let final_send = if incomplete_message.is_some() || first_persistence_error.is_some() {
                    // An incomplete fragment must not trigger self-paced work
                    // or fall back to a previous turn's answer.
                    Some(String::new())
                } else if response.content.is_empty() || final_assistant_persisted {
                    Some(captured_final_reply)
                } else {
                    None
                };
                let _ = final_reply_tx.send(final_send);
                run_usage_recorded_task.store(true, std::sync::atomic::Ordering::Release);
                if let Some(usage_ledger) = usage_ledger_for_result.as_ref() {
                    let provider_metadata = response.provider_metadata.clone();
                    let provider = provider_metadata
                        .as_ref()
                        .map(|meta| meta.provider.clone())
                        .or_else(|| {
                            let provider = request_agent.provider_name();
                            (!provider.is_empty()).then(|| provider.to_string())
                        });
                    let model = provider_metadata
                        .as_ref()
                        .map(|meta| meta.model.clone())
                        .or_else(|| {
                            let model = request_agent.model_id();
                            (!model.is_empty()).then(|| model.to_string())
                        });
                    // Attributed by the agent loop: each response priced at
                    // the model that produced it. Re-pricing the turn total
                    // at the final model mispriced cross-model turns (codex
                    // #1632 P1); the reprice fallback covers legacy paths.
                    let estimated_cost_usd = response.estimated_spend_usd.or_else(|| {
                        model.as_deref().and_then(model_pricing).map(|pricing| {
                            pricing.cost_with_cache_for_provider(
                                provider.as_deref().unwrap_or(""),
                                model.as_deref().unwrap_or(""),
                                response.token_usage.input_tokens,
                                response.token_usage.output_tokens,
                                response.token_usage.cache_read_tokens,
                                response.token_usage.cache_write_tokens,
                            )
                        })
                    });
                    let cost_source = if estimated_cost_usd.is_some() {
                        UsageCostSource::CatalogEstimate
                    } else {
                        UsageCostSource::Unavailable
                    };
                    let event = UsageEvent::completed_run(
                        usage_profile_id_for_result.clone(),
                        usage_session_id_for_result.clone(),
                        usage_run_id_for_result.clone(),
                        provider,
                        model,
                        provider_metadata
                            .as_ref()
                            .and_then(|meta| meta.endpoint.clone()),
                        u64::from(response.token_usage.input_tokens),
                        u64::from(response.token_usage.output_tokens),
                        estimated_cost_usd,
                        cost_source,
                        "appui",
                        None,
                    )
                    .with_cache_read_tokens(u64::from(response.token_usage.cache_read_tokens))
                    .with_cache_write_tokens(u64::from(response.token_usage.cache_write_tokens));
                    if let Err(error) = usage_ledger.record(event).await {
                        warn!(
                            session = %usage_session_id_for_result,
                            run = %usage_run_id_for_result,
                            error = %error,
                            "failed to record AppUI usage event"
                        );
                    }
                }
                // Issue #1332: include `message_id` so the consumer
                // can build `TurnSessionResult` for the
                // `turn/completed` lifecycle envelope. Absent when no
                // final-assistant row persisted (no synthesis +
                // skipped carrier + JSONL write failures).
                //
                // Issue #1337 codex round-2: also include
                // `final_assistant_committed_seq` so the consumer can
                // build `TurnSessionResult.committed_seq` from the
                // assistant carrier's seq instead of the loop's last
                // `cursor.seq` (which may point at a tool row when the
                // assistant emitted `tool_calls`).
                if let Some(error) = first_persistence_error {
                    let message = format!(
                        "OUP transcript persistence failed; streamed text is partial/degraded and the turn is not durably complete: {error:#}"
                    );
                    let error = json!({
                        "type": "error", "code": "persistence_failed", "message": message,
                        "partial_result": TurnErrorPartialResult { session_result: None },
                        "tokens_in": response.token_usage.input_tokens,
                        "tokens_out": response.token_usage.output_tokens,
                        "tokens_cache": u64::from(response.token_usage.cache_read_tokens)
                            + u64::from(response.token_usage.cache_write_tokens),
                        "token_usage": EnvelopeTokenUsage {
                            input_tokens: u64::from(response.token_usage.input_tokens),
                            output_tokens: u64::from(response.token_usage.output_tokens),
                            reasoning_tokens: u64::from(response.token_usage.reasoning_tokens),
                            cache_read_tokens: u64::from(response.token_usage.cache_read_tokens),
                            cache_write_tokens: u64::from(response.token_usage.cache_write_tokens),
                        },
                    });
                    deliver_terminal_progress_event(
                        &progress_tx_for_result,
                        &progress_dropped_for_agent,
                        error.to_string(),
                    )
                    .await;
                    return;
                }
                if let Some(message) = incomplete_message {
                    let partial_result = TurnErrorPartialResult {
                        session_result: final_assistant_message_id
                            .zip(final_assistant_committed_seq)
                            .map(|(message_id, committed_seq)| TurnSessionResult {
                                message_id, committed_seq, client_message_id: None,
                            }),
                    };
                    let error = json!({
                        "type": "error", "code": terminal_error_code, "message": message,
                        "partial_result": partial_result,
                        "tokens_in": response.token_usage.input_tokens,
                        "tokens_out": response.token_usage.output_tokens,
                        "tokens_cache": u64::from(response.token_usage.cache_read_tokens)
                            + u64::from(response.token_usage.cache_write_tokens),
                        "token_usage": EnvelopeTokenUsage {
                            input_tokens: u64::from(response.token_usage.input_tokens),
                            output_tokens: u64::from(response.token_usage.output_tokens),
                            reasoning_tokens: u64::from(response.token_usage.reasoning_tokens),
                            cache_read_tokens: u64::from(response.token_usage.cache_read_tokens),
                            cache_write_tokens: u64::from(response.token_usage.cache_write_tokens),
                        },
                    });
                    deliver_terminal_progress_event(
                        &progress_tx_for_result,
                        &progress_dropped_for_agent,
                        error.to_string(),
                    )
                    .await;
                    return;
                }
                let done = json!({
                    "type": "done",
                    "content": response.content,
                    "tokens_in": response.token_usage.input_tokens,
                    "tokens_out": response.token_usage.output_tokens,
                    // #1650 — cache reads/writes are DISJOINT from
                    // `input_tokens` (anthropic: prompt = input + cache_read
                    // + cache_creation). They are still real tokens the goal
                    // budget must count, so carry them for the goal
                    // accountant. `tokens_in`/`tokens_out` keep their prior
                    // meaning for every other consumer of this event.
                    "tokens_cache": (response.token_usage.cache_read_tokens as u64)
                        + (response.token_usage.cache_write_tokens as u64),
                    "token_usage": EnvelopeTokenUsage {
                        input_tokens: u64::from(response.token_usage.input_tokens),
                        output_tokens: u64::from(response.token_usage.output_tokens),
                        reasoning_tokens: u64::from(response.token_usage.reasoning_tokens),
                        cache_read_tokens: u64::from(response.token_usage.cache_read_tokens),
                        cache_write_tokens: u64::from(response.token_usage.cache_write_tokens),
                    },
                    "cursor": cursor,
                    "message_id": final_assistant_message_id,
                    "final_assistant_committed_seq": final_assistant_committed_seq,
                    "thread_id": turn_thread_id_for_done,
                });
                deliver_terminal_progress_event(
                    &progress_tx_for_result,
                    &progress_dropped_for_agent,
                    done.to_string(),
                )
                .await;
            }
            Err(error) => {
                // #1134 — signal the post-turn block that no LLM reply
                // is available on the error path. The receiver falls
                // back to the session-history scan, matching the
                // pre-#1134 behaviour.
                let _ = final_reply_tx.send(None);
                // No reply → no rich-output directive to dispatch.
                let _ = visual_directive_tx.send(None);
                // Codex round-2 MAJOR 2: prefer the typed user-actionable
                // message over the raw LLM Display string. The agent
                // loop's classifier (`HarnessError::classify_report` at
                // loop_runner.rs:419) maps a raw `LlmError` to a
                // user-friendly `HarnessError` variant whose
                // `message()` says "top up or switch provider" /
                // "check your API key" — but the loop currently bails
                // with the ORIGINAL `eyre::Report` (still wrapping
                // `LlmError`), so `error.to_string()` here would emit
                // the raw `"API error (lane): provider quota exhausted
                // — HTTP 403 ..."` instead. Downcast and re-classify
                // so the SPA sees the actionable text.
                let wire_message = classify_runtime_error_message(&error);
                // #1969 — the agent loop now attaches the turn's accumulated
                // usage to the bailed error (`PartialTurnUsage`, via
                // `attach_partial_usage`). Surface it on the error event —
                // mirroring the `done` event's `tokens_in`/`tokens_out`/
                // `tokens_cache` — so the drain loop can fold it into
                // `final_tokens_consumed`. Without this an errored/rate-limited
                // peer or goal turn that burned real tokens before failing
                // under-charges the goal by 0. `downcast_ref` still sees the
                // carrier through the `LlmError` classification above (both stay
                // reachable: `wrap_err` layers the carrier without hiding the
                // inner error). Absent carrier (non-loop error) → zeros, the
                // pre-#1969 behaviour.
                let (err_tokens_in, err_tokens_out, err_tokens_cache) = error
                    .downcast_ref::<octos_agent::PartialTurnUsage>()
                    .map(|partial| {
                        let usage = &partial.total;
                        (
                            u64::from(usage.input_tokens),
                            u64::from(usage.output_tokens),
                            u64::from(usage.cache_read_tokens)
                                + u64::from(usage.cache_write_tokens),
                        )
                    })
                    .unwrap_or((0, 0, 0));
                let partial_usage = error
                    .downcast_ref::<octos_agent::PartialTurnUsage>()
                    .map(|partial| partial.total.clone());
                let token_usage = partial_usage.as_ref().map(envelope_token_usage);
                // A failed turn's model calls were spent as surely as a
                // completed one's: the session totals include them.
                if let Some(usage) = partial_usage.as_ref()
                    && let Some(usage_ledger) = usage_ledger_for_result.as_ref()
                    && !run_usage_recorded_task.swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    record_unfinished_run_usage(
                        usage_ledger,
                        &usage_profile_id_for_result,
                        &usage_session_id_for_result,
                        &usage_run_id_for_result,
                        run_provider_task.clone(),
                        run_model_task.clone(),
                        usage,
                    )
                    .await;
                }
                let error = json!({
                    "type": "error",
                    "code": if rate_limit_exhausted { terminal_error_code } else { "runtime_error" },
                    "message": wire_message,
                    "tokens_in": err_tokens_in,
                    "tokens_out": err_tokens_out,
                    "tokens_cache": err_tokens_cache,
                    "token_usage": token_usage,
                });
                deliver_terminal_progress_event(
                    &progress_tx_for_result,
                    &progress_dropped_for_agent,
                    error.to_string(),
                )
                .await;
            }
        }
    }.instrument(turn_span));
    let agent_abort = agent_task.abort_handle();
    let _abort_guard = AbortOnDrop {
        abort: agent_abort.clone(),
    };
    let agent_finished = async move {
        let _ = agent_task.await;
    }
    .boxed()
    .shared();
    let dispatched_prompt = interrupted_turn_prompt.map(|text| {
        Arc::new(DispatchedTurnPrompt {
            server_runtime: state.server_runtime().clone(),
            text,
            attribution: interrupt_persist_attribution,
            sessions: interrupt_persist_sessions,
            thread_id: interrupt_persist_thread,
            data_dir: interrupt_persist_context_data_dir,
            context: interrupt_persist_context_manager,
            agent_abort: agent_abort.clone(),
            agent_finished: agent_finished.clone(),
        })
    });
    if let Some(entry) = active.get_mut(&session_id)
        && Arc::ptr_eq(&entry.state, &turn_state)
    {
        entry.dispatched_prompt = dispatched_prompt.clone();
    }
    drop(active);

    let mut saw_delta = false;
    let mut task_output_delta_tracker = TaskOutputDeltaTracker::default();
    let progress_context = ProgressMappingContext::new(session_id.clone(), turn_id.clone());
    let mut interrupt_observed = false;
    // #1133 — fold the `done` event's `tokens_in + tokens_out` into a
    // running total so the post-turn goal accountant can call
    // `record_goal_turn(..., tokens_consumed, elapsed)` with real
    // numbers. The agent_task only ever emits one `done` per turn (the
    // outer match below breaks immediately), so this is effectively
    // a once-write; using a mutable u64 keeps the wiring narrow and
    // avoids a second pass through `response.token_usage`.
    let mut final_tokens_consumed: u64 = 0;
    // Only the current turn's committed final answer may claim completion.
    // Errored fragments and unrelated history rows are never candidates.
    let mut final_goal_reply: Option<String> = None;

    // ── Voice turn: sentence-streamed TTS ─────────────────────────────
    // For voice turns, synthesize the reply sentence-by-sentence AS the LLM
    // streams `token` events, instead of waiting for the whole reply. A FIFO
    // worker keeps the emitted audio ordered without blocking this loop. All
    // gated on `had_audio_input`, so text chat is untouched.
    // Voice turn: a `VoiceReplySplitter` feeds complete sentences to the TTS
    // worker AS tokens stream, while holding back any trailing in-band
    // `[[VISUAL:kind|brief]]` marker so it never reaches TTS. Sentence-splitting
    // lives in `voice_turn::VoiceReplySplitter` (unit-tested). The rich-output
    // directive is parsed later from the authoritative final reply (not the
    // splitter), so it is robust whether or not the reply was streamed.
    let mut voice_splitter = if had_audio_input {
        Some(crate::api::voice_turn::VoiceReplySplitter::new())
    } else {
        None
    };
    // Voice turn: marker-aware UI delta filter (#1477). Streams the reply to the
    // chat bubble token-by-token while holding back the trailing
    // `[[VISUAL:...]]` marker, so the live `message/delta` wire never carries the
    // internal control protocol (durable surfaces are stripped in the agent task).
    let mut voice_assistant_iteration = None;
    let mut voice_delta_filter = if had_audio_input {
        Some(crate::api::voice_turn::VisibleDeltaFilter::new())
    } else {
        None
    };
    let mut voice_streamed_count: usize = 0;
    let (mut voice_tx, mut voice_handle) = if had_audio_input {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(64);
        let w_ledger = ledger.clone();
        let w_session = session_id.clone();
        let w_turn = turn_id.clone();
        let w_dir = session_runtime.workspace_root.clone();
        // Per-tenant reply voice: live override (set via PUT /api/my/voice) wins,
        // else the profile's bootstrapped default.
        let w_voice = crate::api::voices::resolve_reply_voice(
            &session_runtime.profile.profile_id,
            &session_runtime.profile.voice.default_voice,
        );
        let w_provider = session_runtime.profile.voice.tts_provider.clone();
        let w_cloud = session_runtime.profile.voice.cloud.clone();
        let w_ws = ws.clone();
        let w_voice_audio = features.voice_audio;
        let handle = tokio::spawn(async move {
            use base64::Engine as _;
            let mut n: usize = 0;
            while let Some(sentence) = rx.recv().await {
                // Streaming cloud path: push reply audio as `voice/audio_chunk`
                // frames so a negotiated client plays progressively. Falls
                // through to the whole-file path when the client did not
                // negotiate, the turn is not cloud-routed, or the stream fails.
                if w_voice_audio {
                    let segment_id = uuid::Uuid::now_v7().to_string();
                    let mut seq: u32 = 0;
                    let streamed = crate::api::voice_turn::synthesize_reply_streaming(
                        &sentence,
                        &w_provider,
                        w_cloud.as_ref(),
                        |bytes, last, mime| {
                            let ev = VoiceAudioChunkEvent {
                                session_id: w_session.clone(),
                                topic: None,
                                turn_id: w_turn.clone(),
                                segment_id: segment_id.clone(),
                                seq,
                                mime: mime.to_string(),
                                audio_b64: base64::engine::general_purpose::STANDARD.encode(bytes),
                                last,
                            };
                            let _ = send_notification_ephemeral(
                                &w_ws,
                                &w_ledger,
                                UiNotification::VoiceAudioChunk(ev),
                            );
                            seq += 1;
                        },
                    )
                    .await;
                    if streamed.is_some() {
                        n += 1;
                        continue;
                    }
                }
                if let Some(path) = crate::api::voice_turn::synthesize_reply(
                    &sentence,
                    &w_voice,
                    &w_provider,
                    w_cloud.as_ref(),
                    &w_dir,
                )
                .await
                {
                    let rel = path
                        .file_name()
                        .map(|x| x.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.to_string_lossy().into_owned());
                    crate::api::ui_protocol_alpha9_bridge::emit_files_attached_from_background(
                        &w_ledger,
                        &w_session,
                        &w_turn,
                        std::slice::from_ref(&rel),
                        &[],
                        None,
                    );
                    n += 1;
                }
            }
            n
        });
        (Some(tx), Some(handle))
    } else {
        (None, None)
    };

    loop {
        // Race progress events against the interrupt signal so an interrupt
        // can wake us out of `progress_rx.recv()` even if the agent task is
        // mid-await. The state mutex is the actual race winner; this select
        // is a notification, not a guard.
        //
        // task-interrupt-breaks-progress-wait: on `Interrupted` we BREAK
        // right here. The old shape (`continue`, then a post-select check)
        // re-entered the select with the interrupt arm disabled and waited
        // for the NEXT progress event — a silent long tool (`bash sleep …`)
        // held the terminal back until the ~8 s status_word heartbeat and the
        // client's 5 s turn/interrupt ack timed out.
        let event = match crate::turn_loop::next_turn_loop_step(
            &mut interrupt_rx,
            &mut progress_rx,
            &mut agent_finished_rx,
            interrupt_observed,
        )
        .await
        {
            crate::turn_loop::TurnLoopStep::Interrupted => {
                // The handler transitioned state to `Interrupting`. Drop any
                // remaining progress events on the floor; they are no longer
                // observable to the client.
                interrupt_observed = true;
                break;
            }
            crate::turn_loop::TurnLoopStep::Closed => break,
            crate::turn_loop::TurnLoopStep::AgentFinished => {
                if let Some(prompt) = dispatched_prompt.as_ref() {
                    prompt.persist(&session_id).await;
                }
                // #2807 — the agent body ended but no terminal event made it
                // through the drain (its send was shed past
                // TERMINAL_SEND_BUDGET, or the task panicked). Terminate the
                // turn here instead of parking in recv() forever: the rotator
                // and the delivery worker keep the progress channel open, so
                // `Closed` alone never fires. The shed terminal frame is
                // disclosed by the replay_lossy counter flushed below. The
                // closing work mirrors the error arm minus the event-carried
                // fields (the goal sentinel died with the shed event; the
                // usage below charges the live tracker instead, #2811).
                final_tokens_consumed =
                    final_tokens_consumed.saturating_add(tracker_live_spend(&token_tracker));
                let lost_message =
                    "the agent task ended without producing a deliverable terminal event";
                warn!(
                    session = %session_id.0,
                    turn = %turn_id.0,
                    "agent task ended without a terminal event; emitting terminal_lost"
                );
                if let Err(error) = state.ui_protocol.workspace_teams.record_result(
                    &session_runtime.profile.data_dir,
                    &session_runtime.workspace_root,
                    &session_id,
                    &turn_id.0.to_string(),
                    lost_message,
                ) {
                    tracing::warn!(%error, "failed to persist workspace peer result");
                }
                write_peer_result_if_peer_session(
                    &state,
                    &session_id,
                    &turn_id,
                    TurnTerminalOutcome::Errored,
                    lost_message,
                    final_tokens_consumed,
                    peer_lifetime_turn.as_ref(),
                );
                maybe_enqueue_peer_fleet_synthesis(&state, &session_id).await;
                maybe_enqueue_peer_fleet_synthesis_for_master(
                    &state,
                    &session_id,
                    &session_runtime.profile.profile_id,
                )
                .await;
                flush_replay_lossy(&ws, &ledger, &session_id, &progress_dropped);
                crate::session_actor::emit_lifecycle_hook_payload(
                    turn_end_hooks.as_ref(),
                    &session_id,
                    octos_agent::HookPayload::on_turn_end(
                        turn_end_summary.clone(),
                        Some(&turn_end_hook_ctx),
                    ),
                )
                .await;
                try_emit_terminal(
                    &turn_state,
                    TerminalReason::Errored,
                    &ws,
                    &ledger,
                    &session_id,
                    &turn_id,
                    Some(("terminal_lost", lost_message)),
                    None,
                    steer_buffer.as_ref(),
                    peers_root.as_deref(),
                )
                .await
                .unwrap_or_else(report_terminal_delivery_error);
                break;
            }
            crate::turn_loop::TurnLoopStep::Progress(data) => {
                match serde_json::from_str::<Value>(&data) {
                    Ok(event) => event,
                    Err(_) => continue,
                }
            }
        };
        match event.get("type").and_then(Value::as_str) {
            Some("done") => {
                if !saw_delta {
                    if let Some(content) = event.get("content").and_then(Value::as_str) {
                        if !content.is_empty() {
                            // message/delta is ephemeral per spec § 9 — drops
                            // are silent at DEBUG.
                            let _ = send_notification_ephemeral(
                                &ws,
                                &ledger,
                                UiNotification::MessageDelta(MessageDeltaEvent {
                                    session_id: session_id.clone(),
                                    topic: None,
                                    turn_id: turn_id.clone(),
                                    text: content.to_string(),
                                }),
                            );
                        }
                    }
                }
                // #1133 — capture the agent task's reported token spend
                // for the post-turn goal accountant. The agent_task spawn
                // builds this JSON from `response.token_usage` so we
                // observe the SAME numbers that flow through the cost
                // accountant / supervisor hooks. Saturating add keeps the
                // accumulator total-safe for malformed payloads.
                let tokens_in = event.get("tokens_in").and_then(Value::as_u64).unwrap_or(0);
                let tokens_out = event.get("tokens_out").and_then(Value::as_u64).unwrap_or(0);
                // #1650 — include cache reads/writes (disjoint from
                // `tokens_in`) so a cache-heavy turn charges the goal its
                // TRUE token cost instead of just the uncached suffix +
                // output. Absent on older/malformed payloads → treated as 0.
                let tokens_cache = event
                    .get("tokens_cache")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                final_tokens_consumed = final_tokens_consumed
                    .saturating_add(tokens_in)
                    .saturating_add(tokens_out)
                    .saturating_add(tokens_cache);
                // Issue #1332: thread `done` payload data into the
                // `turn/completed` lifecycle event. Tokens come from the
                // same `response.token_usage` values the cost accountant
                // sees; `session_result` is built from the cursor +
                // message_id the persist block stamped when the final
                // assistant row committed. The SSE bridge that
                // originally fed these fields was removed in
                // M9-α-5/α-6 (PR #855) — without this wiring the
                // capability-gated fields stayed `None` for every
                // WS-driven turn, leaving capability-aware clients
                // unable to tell "no data" from "stub".
                let done_cursor: Option<UiCursor> = event
                    .get("cursor")
                    .filter(|value| !value.is_null())
                    .and_then(|value| serde_json::from_value(value.clone()).ok());
                // Issue #1337 codex round-2: prefer the carrier-pinned
                // committed_seq for `TurnSessionResult`. The
                // assistant-row carrier captures its seq at stamp time;
                // the loop's `cursor` may have advanced past it onto a
                // following tool row in the trimmed-dedupe path (where
                // an assistant row with tool_calls is followed by tool
                // rows). Building `session_result.committed_seq` from
                // `cursor.seq` would break per-row identity because
                // `message_id` still points at the assistant row.
                let session_result = build_turn_session_result_from_done(&event);
                if session_result.is_some() {
                    final_goal_reply = event
                        .get("content")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                let details = TurnCompletionDetails {
                    cursor: done_cursor,
                    tokens_in: Some(u32::try_from(tokens_in).unwrap_or(u32::MAX)),
                    tokens_out: Some(u32::try_from(tokens_out).unwrap_or(u32::MAX)),
                    session_result,
                    token_usage: event
                        .get("token_usage")
                        .and_then(|usage| serde_json::from_value(usage.clone()).ok()),
                    partial_result: None,
                };
                // #1801 v2: a peer session's terminal leaves its result on
                // the blackboard (result.md beside the brief). #1965 — the
                // turn's accumulated spend (folded from this `done` event
                // just above) rides along so a goal-bound peer charges the
                // master goal's budget.
                if let Err(error) = state.ui_protocol.workspace_teams.record_result(
                    &session_runtime.profile.data_dir,
                    &session_runtime.workspace_root,
                    &session_id,
                    &turn_id.0.to_string(),
                    event.get("content").and_then(Value::as_str).unwrap_or(""),
                ) {
                    tracing::warn!(%error, "failed to persist workspace peer result");
                }
                write_peer_result_if_peer_session(
                    &state,
                    &session_id,
                    &turn_id,
                    TurnTerminalOutcome::Completed,
                    event.get("content").and_then(Value::as_str).unwrap_or(""),
                    final_tokens_consumed,
                    peer_lifetime_turn.as_ref(),
                );
                // Peer-fleet auto-synthesis: a peer COMPLETING may be the last
                // of its master's fleet — evaluate the fleet and, when every
                // owned peer is done and the master is idle, fire ONE autonomous
                // synthesis turn on the master (no user prompt). No-op for
                // non-peer sessions and incomplete fleets. Only the Completed
                // arm triggers the evaluation; an errored/interrupted peer's
                // result still counts toward readiness (it does not block) but
                // does not itself kick off a synthesis.
                maybe_enqueue_peer_fleet_synthesis(&state, &session_id).await;
                // #2003 — also evaluate on the MASTER-idle edge. No-ops for a peer
                // session (handled just above) and for a session with no fleet.
                // FIX-04: flush any accumulated drops before the lifecycle
                // terminal so the client knows the cursor is incomplete.
                flush_replay_lossy(&ws, &ledger, &session_id, &progress_dropped);
                // #2244 — the turn reached its outcome; fire `on_turn_end`
                // BEFORE the terminal frame (see the binding above).
                crate::session_actor::emit_lifecycle_hook_payload(
                    turn_end_hooks.as_ref(),
                    &session_id,
                    octos_agent::HookPayload::on_turn_end(
                        turn_end_summary.clone(),
                        Some(&turn_end_hook_ctx),
                    ),
                )
                .await;
                if let Some(capture) = turn_writes.as_ref() {
                    if tool_registry.spawn_only_was_invoked() {
                        octos_agent::progress::TurnWriteSink::invalidate(capture.as_ref());
                    }
                    let capture = capture.clone();
                    if let Err(err) = tokio::task::spawn_blocking(move || capture.save_images())
                        .await
                        .unwrap_or_else(|join| Err(std::io::Error::other(join)))
                    {
                        tracing::warn!(%err, "could not save turn file images");
                    }
                }
                // Keep continuation admission out of the terminal→receipt gap.
                // The dispatcher takes this same registry lock before claiming
                // a queued synthesis. No provider work is awaited under it.
                let active_registry = Arc::clone(&state.server_runtime().active_turns);
                let admission = active_registry.lock().await;
                let terminal_result = try_emit_terminal(
                    &turn_state,
                    TerminalReason::Completed,
                    &ws,
                    &ledger,
                    &session_id,
                    &turn_id,
                    None,
                    Some(details),
                    steer_buffer.as_ref(),
                    peers_root.as_deref(),
                    // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
                )
                .await;
                match terminal_result {
                    Ok(()) => {}
                    Err(error) => {
                        report_terminal_delivery_error(error);
                        break;
                    }
                };
                if let Err(error) = commit_gathered_peer_results(
                    state.server_runtime(),
                    &session_runtime.profile.data_dir.join("peers"),
                    &session_id,
                    &gathered_peer_results,
                    &*turn_state.lock().await,
                    &event,
                ) {
                    tracing::warn!(?error, "failed to commit peer consumption receipts");
                }
                drop(admission);
                maybe_enqueue_peer_fleet_synthesis_for_master(
                    &state,
                    &session_id,
                    &session_runtime.profile.profile_id,
                )
                .await;
                break;
            }
            Some("error") => {
                if let Some(prompt) = dispatched_prompt.as_ref() {
                    prompt.persist(&session_id).await;
                }
                let message = event
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("turn failed")
                    .to_string();
                // #1969 — fold the errored turn's accumulated usage into
                // `final_tokens_consumed` BEFORE the peer-result write and the
                // post-turn `record_goal_turn`, mirroring the `done` arm. The
                // agent loop now attaches the turn total to the bailed error
                // and the agent task surfaces it on this event, so a peer/goal
                // turn that burned tokens before failing charges its real spend
                // instead of under-charging 0. Absent (older/malformed payload,
                // or a non-loop error with no carrier) → 0, as before.
                let tokens_in = event.get("tokens_in").and_then(Value::as_u64).unwrap_or(0);
                let tokens_out = event.get("tokens_out").and_then(Value::as_u64).unwrap_or(0);
                let tokens_cache = event
                    .get("tokens_cache")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                final_tokens_consumed = final_tokens_consumed
                    .saturating_add(tokens_in)
                    .saturating_add(tokens_out)
                    .saturating_add(tokens_cache);
                // Voice fail-fast: a classified `TurnFailure` rode the side
                // channel. Speak a short apology through the SAME TTS worker as
                // a normal reply, and DRAIN the worker before the terminal so
                // the audio is emitted ahead of the terminal frame (a canonical
                // client's post-completion barrier would otherwise drop a
                // file/attached envelope emitted after the terminal). Surface
                // the classified variant as the terminal code + the friendly
                // spoken text as the message. Text turns: unchanged.
                let voice_failure = voice_failure_rx.as_mut().and_then(|rx| rx.try_recv().ok());
                let (code, wire_msg): (&str, String) = match &voice_failure {
                    Some(failure) => {
                        let speech = crate::api::voice_turn::voice_error_speech(failure);
                        if let Some(tx) = voice_tx.as_ref() {
                            let _ = tx.try_send(speech.to_string());
                        }
                        if let Some(tx) = voice_tx.take() {
                            drop(tx);
                        }
                        if let Some(handle) = voice_handle.take() {
                            voice_streamed_count = handle.await.unwrap_or(voice_streamed_count);
                        }
                        let code = match failure {
                            octos_agent::TurnFailure::LlmError { error, .. } => {
                                error.variant_name()
                            }
                            octos_agent::TurnFailure::EmptyResponse => "empty_response",
                        };
                        (code, speech.to_string())
                    }
                    None => (
                        event
                            .get("code")
                            .and_then(Value::as_str)
                            .unwrap_or("runtime_error"),
                        message,
                    ),
                };
                let turn_outcome = if code.contains("rate_limit")
                    || code.contains("rate_limited")
                    || wire_msg.contains("rate_limit")
                    || wire_msg.contains("rate_limited")
                    || code.contains("429")
                    || wire_msg.contains("429")
                {
                    TurnTerminalOutcome::RateLimited
                } else {
                    TurnTerminalOutcome::Errored
                };
                // #1965/#1969 — `final_tokens_consumed` now carries the errored
                // turn's real accumulated spend (folded from this event's token
                // fields just above), so a goal-bound peer that rate-limited
                // mid-run charges the master goal instead of 0.
                if let Err(error) = state.ui_protocol.workspace_teams.record_result(
                    &session_runtime.profile.data_dir,
                    &session_runtime.workspace_root,
                    &session_id,
                    &turn_id.0.to_string(),
                    &wire_msg,
                ) {
                    tracing::warn!(%error, "failed to persist workspace peer result");
                }
                write_peer_result_if_peer_session(
                    &state,
                    &session_id,
                    &turn_id,
                    turn_outcome,
                    &wire_msg,
                    final_tokens_consumed,
                    peer_lifetime_turn.as_ref(),
                );
                // codex #2 — an ERRORED/interrupted/rate-limited peer still
                // wrote a result.md; evaluate the fleet here too so a fleet
                // whose LAST peer errors still triggers synthesis (the error
                // body is part of what the master consolidates). Same fleet
                // gate as the completed arm; no-op for non-peer sessions.
                maybe_enqueue_peer_fleet_synthesis(&state, &session_id).await;
                // #2003 — also evaluate on the MASTER-idle edge. No-ops for a peer
                // session (handled just above) and for a session with no fleet.
                maybe_enqueue_peer_fleet_synthesis_for_master(
                    &state,
                    &session_id,
                    &session_runtime.profile.profile_id,
                )
                .await;
                flush_replay_lossy(&ws, &ledger, &session_id, &progress_dropped);
                // #2244 — the turn reached its outcome; fire `on_turn_end`
                // BEFORE the terminal frame (see the binding above).
                crate::session_actor::emit_lifecycle_hook_payload(
                    turn_end_hooks.as_ref(),
                    &session_id,
                    octos_agent::HookPayload::on_turn_end(
                        turn_end_summary.clone(),
                        Some(&turn_end_hook_ctx),
                    ),
                )
                .await;
                try_emit_terminal(
                    &turn_state,
                    TerminalReason::Errored,
                    &ws,
                    &ledger,
                    &session_id,
                    &turn_id,
                    Some((code, wire_msg.as_str())),
                    Some(TurnCompletionDetails {
                        // Only the structured current-turn result may supply
                        // this total. Progress cost updates are session totals.
                        token_usage: event
                            .get("token_usage")
                            .and_then(|value| serde_json::from_value(value.clone()).ok()),
                        partial_result: event
                            .get("partial_result")
                            .and_then(|value| serde_json::from_value(value.clone()).ok()),
                        ..Default::default()
                    }),
                    steer_buffer.as_ref(),
                    peers_root.as_deref(),
                    // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
                )
                .await
                .unwrap_or_else(report_terminal_delivery_error);
                break;
            }
            _ => {
                // Voice turn: accumulate streamed `token` text and hand off each
                // complete sentence to the FIFO TTS worker for immediate synthesis,
                // AND emit the same text — minus the trailing `[[VISUAL:...]]`
                // marker — as the UI `message/delta`, then SKIP the generic token
                // forward so the raw marker never reaches the wire (#1477).
                if let (Some(tx), Some(sp), Some(uf)) = (
                    voice_tx.as_ref(),
                    voice_splitter.as_mut(),
                    voice_delta_filter.as_mut(),
                ) {
                    if event.get("type").and_then(Value::as_str) == Some("token") {
                        voice_assistant_iteration = progress_assistant_iteration(&event);
                        if let Some(t) = event.get("text").and_then(Value::as_str) {
                            for sentence in sp.push(t) {
                                if tx.try_send(sentence).is_ok() {
                                    voice_streamed_count += 1;
                                }
                            }
                            let visible = uf.push(t);
                            if !visible.is_empty() {
                                // #1477 P2: dual-emit the canonical envelope so
                                // projection.envelope.v1 clients also receive the
                                // voice delta — a bare ephemeral send is filtered
                                // out for them. Mirrors forward_progress_event's
                                // MessageDelta handling (emit envelope, then legacy).
                                let delta = UiNotification::MessageDelta(MessageDeltaEvent {
                                    session_id: session_id.clone(),
                                    topic: None,
                                    turn_id: turn_id.clone(),
                                    text: visible,
                                });
                                emit_progress_envelope(
                                    &ledger,
                                    &session_id,
                                    &delta,
                                    voice_assistant_iteration,
                                );
                                let _ = send_notification_ephemeral(&ws, &ledger, delta);
                                saw_delta = true;
                            }
                        }
                        // Token handled for this voice turn — do NOT forward the
                        // raw token (it may carry the in-band marker).
                        continue;
                    }
                }
                forward_progress_event(
                    &ws,
                    &ledger,
                    &session_id,
                    &progress_context,
                    contracts.as_ref(),
                    progress_workspace_root.as_deref(),
                    &mut task_output_delta_tracker,
                    &mut saw_delta,
                    &event,
                )
                .await;
            }
        }
    }

    // #1969 — an interrupt breaks the drain loop above before the done/error
    // arm folds the turn's token usage, so `final_tokens_consumed` is still 0.
    // Read the live tracker so an INTERRUPTED master/peer goal turn charges its
    // real partial spend via `record_goal_turn` below instead of 0. The
    // interactive accountant below also charges actual consumed work; only
    // completion-sentinel evaluation requires a Completed terminal.
    final_tokens_consumed =
        interrupted_goal_charge(interrupt_observed, final_tokens_consumed, &token_tracker);
    // Completed and errored peer turns charged in the terminal writer above.
    // An interrupted turn never reaches that writer, but the live tracker
    // still gives us its partial spend before the interrupt terminal fires.
    let budget_root = session_runtime.profile.data_dir.join("peers");
    if interrupt_observed
        && let Some(slug) = crate::peers::budget_peer_slug(&session_id)
        && let Err(error) = charge_peer_token_budget(
            &budget_root,
            slug,
            &turn_id.0.to_string(),
            final_tokens_consumed,
        )
    {
        tracing::warn!(slug, %error, "failed to charge interrupted peer token budget");
    }

    // #1650 — interactive goal accountant. Placed HERE — immediately
    // after the turn loop and BEFORE the voice-TTS / spawn_only
    // post-terminal tail — so the (synchronous) charge lands while the
    // window is short: a WebSocket close during the seconds-long TTS
    // wait (`abort_connection_turns`) can't cancel the task before the
    // goal is charged, and the ~2s scheduler tick can't drain a queued
    // `GoalContinue` past a budget-crossing turn during that tail
    // (codex P1). The remaining window — loop exit → this block — has no
    // long awaits, so no in-flight guard (and its non-refcounted marker)
    // is needed.
    //
    // The interactive charge is synchronous before terminal-state inspection.
    // The autonomous accountant below still runs after the post-terminal tail;
    // durable accounting across an abort of that tail is a separate concern.
    //
    // Fires only for a genuine interactive turn that had an active goal
    // at turn start (`interactive_goal_id` is Some ⇒ `goal_context` is
    // None AND not a master continuation): never a `GoalContinue`
    // (charged by the accountant below) nor a `LoopFire` /
    // `ChildCompleted` autonomous turn — loop work is not goal work.
    //
    // Accounting is DECOUPLED from marker ownership (codex P2): charge on
    // `interactive_goal_id`, NOT on holding `_interactive_goal_guard`. The
    // guard is best-effort protection — when we claimed it (the common
    // case) it defers concurrent `GoalContinue` drains for the whole
    // turn, closing the multi-threaded race. When another dispatcher
    // already owned the marker we still charge: skipping would silently
    // drop this completed turn's spend whenever the holder is a
    // `LoopFire` / `ChildCompleted` / `External` continuation (which hold
    // the marker but do NOT invoke the goal accountant). Charging then is
    // still safe from a concurrent GoalContinue — that holder's own
    // marker blocks drains while it runs — and the only residual is the
    // inherent post-turn soft-cap overshoot (≤ one turn) shared with the
    // autonomous path once the holder releases.
    //
    // Charge consumed work even on error/truncation/interruption. Completion
    // claims are separate: they require the winning Completed terminal and
    // the current turn's committed final reply, never a history fallback.
    if let Some(charge_goal_id) = interactive_goal_id.as_deref() {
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
            match serde_json::from_value::<octos_ui_protocol::ui_protocol::SessionGoalUpdatedEvent>(
                goal_event_json,
            ) {
                Ok(event) => {
                    // Deliver to the OWNING connection via an
                    // ephemeral direct-send to `ws` (codex P1): a
                    // durable ledger append is fanned to EVERY
                    // session subscriber by their live forwarder,
                    // which does not filter on `profile_id`, and
                    // would leak this profile's goal state to a
                    // different profile that co-opened the same
                    // unprofiled session id. `ws` is the turn's own
                    // connection, already proven by the charge-side
                    // profile match to belong to the goal's owner.
                    //
                    // A backpressure drop of a token-count update
                    // self-heals: the next interactive turn re-pushes
                    // the fresh count while the goal stays `active`.
                    // The one exception (codex P2, tracked as a
                    // follow-up) is the `budget_limited` TRANSITION
                    // push — once the goal leaves `active`,
                    // `active_goal_id` returns `None` and no later
                    // turn re-pushes, so a dropped transition frame
                    // leaves the chip stale until an explicit
                    // `goal/get`. A durable-but-owning-connection-only
                    // delivery (or a retry of the terminal transition)
                    // would close it without reopening the leak.
                    let _ = send_notification_ephemeral(
                        &ws,
                        &ledger,
                        UiNotification::SessionGoalUpdated(event),
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        session_id = %session_id,
                        "interactive goal charge produced an unparseable update event",
                    );
                }
            }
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
                    &ws,
                    &ledger,
                    goal_verifier_failure_warning(&turn_pinned_goal_key, kind, &line),
                );
            }
        }
    }
    // #1650 — release the in-flight marker now that the charge has
    // committed (goal already flipped `budget_limited` if it crossed) and
    // BEFORE the voice-TTS / spawn_only tail + `evict_turn`, so a rapid
    // follow-up interactive turn on this session can re-claim it. A no-op
    // when the guard is `None` (no goal, or a concurrent SessionActor
    // continuation owned the marker). Early-return / cancellation paths
    // that skip this still drop the guard via RAII.
    drop(interactive_goal_guard);

    // Voice turn: flush the trailing partial sentence (marker already held back
    // by the splitter), close the channel, and wait for the FIFO TTS worker.
    if let Some(tx) = voice_tx.take() {
        if let Some(sp) = voice_splitter.take() {
            let (tail, _directive) = sp.finish();
            if !interrupt_observed {
                if let Some(t) = tail {
                    if tx.try_send(t).is_ok() {
                        voice_streamed_count += 1;
                    }
                }
            }
        }
        // Flush any held UI text the marker-aware filter retained that turned out
        // NOT to be a real trailing marker (rare mid-reply `[[VISUAL:`); a genuine
        // trailing marker yields nothing so it never reaches the wire (#1477).
        if let Some(uf) = voice_delta_filter.take() {
            if !interrupt_observed {
                let recovered = uf.finish();
                if !recovered.is_empty() {
                    // #1477 P2: dual-emit the envelope (see the streaming path
                    // above) so projection.envelope.v1 clients also get the
                    // recovered tail delta.
                    let delta = UiNotification::MessageDelta(MessageDeltaEvent {
                        session_id: session_id.clone(),
                        topic: None,
                        turn_id: turn_id.clone(),
                        text: recovered,
                    });
                    emit_progress_envelope(&ledger, &session_id, &delta, voice_assistant_iteration);
                    let _ = send_notification_ephemeral(&ws, &ledger, delta);
                }
            }
        }
        drop(tx);
        if let Some(handle) = voice_handle.take() {
            voice_streamed_count = handle.await.unwrap_or(voice_streamed_count);
        }
    }

    if interrupt_observed {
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
        crate::peers::host_tools::cancel_host_calls_for_turn(&session_id, &turn_id.0.to_string());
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
            &session_id,
        );
        // #2831: the abort above killed the agent task before its
        // end-of-turn persist loop could run, so the dispatched prompt was
        // never durable and reload discarded its source-less ledger twin.
        // Commit it before the terminal; a dying task that already
        // persisted it (mid-persist interrupt race) is recognized under
        // the session lock and skipped.
        if let Some(prompt) = dispatched_prompt.as_ref() {
            prompt.persist(&session_id).await;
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
            &session_id,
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
        flush_replay_lossy(&ws, &ledger, &session_id, &progress_dropped);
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
            &session_id,
            &turn_id,
            approval_cancelled_reasons::TURN_INTERRUPTED,
        );
        for entry in cancelled {
            let _ = send_notification_durable_offloaded(
                &ws,
                &ledger,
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
        cancel_turn_questions_durable(
            &ws,
            &ledger,
            &contracts.user_questions,
            &session_id,
            &turn_id,
        )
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
                &usage_profile_id,
                &session_id.to_string(),
                &turn_id.0.to_string(),
                run_provider.clone(),
                run_model.clone(),
                &stopped_usage,
            )
            .await;
        }
        // Handler is awaiting our terminal emission + ack. Emit exactly once.
        try_emit_terminal(
            &turn_state,
            TerminalReason::Interrupted,
            &ws,
            &ledger,
            &session_id,
            &turn_id,
            Some((
                "interrupted",
                captured_interrupt_origin(&turn_state).await.message(),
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
            &session_id,
            octos_agent::HookPayload::on_turn_end(
                turn_end_summary.clone(),
                Some(&turn_end_hook_ctx),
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
        maybe_enqueue_peer_fleet_synthesis(&state, &session_id).await;
        // #2003 — also evaluate on the MASTER-idle edge. No-ops for a peer
        // session (handled just above) and for a session with no fleet.
        maybe_enqueue_peer_fleet_synthesis_for_master(
            &state,
            &session_id,
            &session_runtime.profile.profile_id,
        )
        .await;
    }

    agent_finished.await;

    // `turn/steer` turn-end residual: the loop keeps the turn alive for
    // steers that land BEFORE its final EndTurn check, but a steer accepted
    // after that check — or, far more commonly, one accepted while a tool
    // was running when the client then INTERRUPTED the turn (incident
    // 2026-08-17: 32 s between accept and abort) — never drains.
    // task-return-unconsumed-steer-inputs: the terminal gate
    // (`transition_to_terminal_settling_steers`) already returned every
    // leftover BEFORE the terminal frame, and the state lock in
    // `handle_turn_steer` guarantees nothing was accepted after the flip —
    // so this is a safety net that should find an empty buffer. If it ever
    // does not, returning late is still better than dropping the text.
    if let Some(buffer) = steer_buffer.as_ref() {
        let late = settle_leftover_steers(
            buffer,
            SteerReturnSink::Live {
                ws: &ws,
                ledger: &ledger,
            },
            &session_id,
            &turn_id,
            interrupt_observed,
        )
        .await;
        if late > 0 {
            warn!(
                session = %session_id.0,
                turn = %turn_id.0,
                late,
                "turn/steer leftovers found AFTER the terminal gate — ordering invariant violated"
            );
        }
    }

    // NEW-16 codex round-3 P1+P2: GC moved from here to the
    // TTL-based opportunistic pruner inside the persist block.
    // Earlier rounds 1-2 evicted here, but that left two gaps:
    //   1. A queued same-`(session, turn)` re-entry scheduled
    //      AFTER this outer task completed would see a cleaned
    //      cursor and could re-persist (the guard's whole point
    //      was to prevent that).
    //   2. Connection-close abort of the OUTER
    //      `run_standalone_turn` future would skip this GC line
    //      entirely, leaking entries until process restart.
    // The TTL pruner solves both: cursor lives long enough for
    // realistic re-entries, and stale entries get evicted by
    // subsequent persist activity rather than relying on a
    // cancellation-safe cleanup path.

    // Wave4-A: emit a final `router/status` snapshot adjacent to
    // `turn/completed` so clients see the actual provider that ran
    // the turn + any breaker / lane-score deltas. No-op when no
    // AdaptiveRouter is attached.
    emit_router_status_durable(&ws, &ledger, &session_id, adaptive_router_ref.as_ref()).await;

    // Wave4-A (Codex P1): tear down the failover forwarder task AND
    // await its JoinHandle so the detached task cannot outlive the
    // turn — without the await, the forwarder could keep forwarding
    // to a half-torn-down writer.
    stop_failover_forwarder(failover_forwarder).await;

    // Issue #961: when the LLM invoked a `spawn_only` tool (e.g.
    // `run_pipeline`), the agent's main loop emits `done`/`error` and the
    // function would otherwise return — but the spawned background task
    // continues running for minutes, emitting `tool/progress` and
    // `task/updated` events via the supervisor's `set_on_change` hook.
    // Those events would be silently rejected with `Closed(..)` because
    // `progress_rx` is about to drop. Hand the receiver to a detached
    // drain task that keeps forwarding events until every sender clone
    // is released (which happens when the spawn task's `bg_reporter` Arc
    // drops at completion).
    //
    // We intentionally do NOT drain on `interrupt_observed`: the user
    // asked us to stop, so further progress is moot. We also do NOT
    // handle `done`/`error` event types in the drain — those are
    // agent-main-loop terminal signals that have already been emitted
    // above; the drain is strictly post-terminal.
    if !interrupt_observed && tool_registry.spawn_only_was_invoked() {
        let drain_ws = ws.clone();
        let drain_ledger = ledger.clone();
        let drain_session_id = session_id.clone();
        let drain_progress_context = progress_context.clone();
        let drain_contracts = contracts.clone();
        let drain_workspace_root = progress_workspace_root.clone();
        tokio::spawn(async move {
            let mut drain_tracker = task_output_delta_tracker;
            let mut drain_saw_delta = false;
            while let Some(data) = progress_rx.recv().await {
                let event: Value = match serde_json::from_str(&data) {
                    Ok(value) => value,
                    Err(_) => continue,
                };
                // `done`/`error` were already emitted by the agent's
                // main-loop terminal path; `token` would resurrect the
                // now-completed foreground turn on legacy clients (the
                // input-gate wedge). See `drain_should_skip_event`.
                if drain_should_skip_event(event.get("type").and_then(Value::as_str)) {
                    continue;
                }
                forward_progress_event(
                    &drain_ws,
                    &drain_ledger,
                    &drain_session_id,
                    &drain_progress_context,
                    drain_contracts.as_ref(),
                    drain_workspace_root.as_deref(),
                    &mut drain_tracker,
                    &mut drain_saw_delta,
                    &event,
                )
                .await;
            }
            // `drain_saw_delta` only matters when callers want to backfill
            // the terminal `done`'s assistant content; the drain runs
            // post-terminal so the flag is intentionally discarded here.
            let _ = drain_saw_delta;
        });
    }

    // #1134 — await the agent_task's oneshot for the turn's final
    // `response.content`. The receiver resolves to:
    //   * `Ok(Some(content))` — the agent reached EndTurn and sent the
    //     model's actual reply BEFORE persisting any background
    //     assistant rows. The self-paced reschedule below parses
    //     `<<loop-next-in: ...>>` directly off this string.
    //   * `Ok(None)`  — the agent task returned an error.
    //   * `Err(_)`    — the sender dropped (interrupt path or task
    //     panic). The session-history fallback below is the correct
    //     conservative behaviour.
    //
    // `agent_task.await` has already returned above, so the sender
    // half is guaranteed to be either delivered or dropped — this
    // `await` will not block.
    let final_response_content: Option<String> = final_reply_rx.await.ok().flatten();
    // Voice rich output (#1477): the directive was lifted + stripped inside the
    // agent task; receive it here (`None` for text turns / replies with no
    // marker). `final_response_content` is now the clean spoken reply (marker
    // already gone), so it doubles as the HTML author's "spoken_reply" context.
    let visual_directive = visual_directive_rx.await.ok().flatten();

    // Voice exit intent (UPCR-2026-025): the agent task signalled whether the
    // user asked to leave (the `[[EXIT]]` marker was lifted + stripped there).
    // Receive the flag now, but DEFER emitting `voice/exit` until AFTER the
    // farewell reply audio has been attached (the streamed path above, or the
    // whole-reply fallback synth below) — review fix: emitting here would let a
    // no-sentence-boundary reply's `voice/exit` reach the client before its
    // farewell `file/attached`, so the client could navigate away before the
    // goodbye is heard, violating the "farewell first" contract.
    let exit_requested = exit_directive_rx.await.unwrap_or(false);

    // Voice rich output: dispatch the in-band [[VISUAL]] directive.
    // HTML → a focused tool-less LLM call (rich_output); image-class → a
    // backend-orchestrated mofa skill. Fire-and-forget: the artifact arrives
    // async via the same `files_attached` channel as the reply audio, so the
    // turn completes while the client shows a "generating" state. The client is
    // told a visual is coming by the typed `visual/generating` event below (no
    // in-band marker is on the wire). The model emits no tool call, so the
    // Gemini-3 thought_signature path never arises.
    if had_audio_input && !interrupt_observed {
        if let Some(directive) = visual_directive {
            use crate::api::voice_turn::VisualKind;
            // Tell the client a visual is generating (typed signal, replaces the
            // old in-band-marker scrape). The lifecycle terminates on the typed
            // `visual/succeeded` or `visual/failed` (below) — never on
            // `file/attached`, which is a pure artifact-delivery signal.
            crate::api::ui_protocol_alpha9_bridge::emit_visual_generating_from_background(
                &ledger,
                &session_id,
                &turn_id,
                directive.kind.as_str(),
            );
            // #1477 P2: register the visual generation as a SUPERVISED background
            // task (not a bare detached spawn) so it is observable in the admin
            // dashboard, carries terminal status, and is cancelable — both via
            // the session interrupt path (`cancel_session_spawn_only_tasks`) and
            // its own cancel token, which the worker races below.
            let r_supervisor = tool_registry.supervisor();
            let r_task_call_id = format!("voice-visual-{}", uuid::Uuid::now_v7());
            // Register under the FULL session key (incl. any `#topic` /
            // profile dimension), NOT `base_key()`: the interrupt path queries
            // `get_tasks_for_session(&session_id.to_string())` with an EXACT
            // string match (`cancel_session_spawn_only_tasks`). A `base_key()`
            // registration would file the task under `…web-123` while the
            // interrupt of `…web-123#voice` looks for the full key and miss it.
            // Using the full key also means an interrupt cancels only THIS
            // topic's visual task, never a sibling topic's.
            let r_task_id =
                r_supervisor.register("voice_visual", &r_task_call_id, Some(session_id.0.as_str()));
            let r_cancel = r_supervisor.cancel_token(&r_task_id);
            let r_ledger = ledger.clone();
            let r_session = session_id.clone();
            let r_turn = turn_id.clone();
            let r_dir = session_runtime.workspace_root.clone();
            let r_provider = llm_provider.clone();
            let r_registry = tool_registry.clone();
            let r_transcript = voice_transcripts.join("\n");
            let r_spoken = final_response_content.clone().unwrap_or_default();
            // This turn's camera frame(s) → forwarded to the Illustrated path as
            // reference images so the generated illustration depicts the real
            // subject in front of the camera. Gated on the EXPLICIT live-video
            // signal (#1478), consistent with the loop_runner video-call note —
            // never inferred from "there's an image attached" (a voice note +
            // uploaded image is not a live camera frame).
            let r_ref_images: Vec<String> = if params.live_video {
                asr_media
                    .iter()
                    .filter(|p| octos_bus::media::is_image(p))
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            tracing::info!(
                kind = ?directive.kind,
                brief = %directive.brief,
                // Diagnostics for camera-frame grounding: `live_video` is the
                // explicit signal from the client; `ref_images` is how many
                // camera frames are forwarded to the illustration generator.
                // Both 0/false here means the generated image cannot be
                // grounded on the real subject in front of the camera.
                live_video = params.live_video,
                ref_images = r_ref_images.len(),
                "voice rich: dispatching visual directive"
            );
            tokio::spawn(async move {
                r_supervisor.mark_running(&r_task_id);
                // Capture the kind token before `produce` consumes `directive`
                // (its `brief` is moved into the skill calls); needed for the
                // typed `visual/succeeded` on the success branch.
                let r_kind = directive.kind.as_str();
                // #1477 P2: bound the background visual task. Image generation +
                // HTML authoring are network/LLM calls with no other ceiling on
                // this detached path, so cap them so a hung skill / provider
                // cannot leak a task for the process lifetime. On timeout we
                // deliver nothing (observable via the warn below), matching the
                // other failure branches.
                const VISUAL_DISPATCH_TIMEOUT: std::time::Duration =
                    std::time::Duration::from_secs(180);
                let produce = async {
                    let rels: Vec<String> = match directive.kind {
                        VisualKind::Html => {
                            let ctx = octos_agent::rich_output::RichHtmlContext {
                                transcript: r_transcript,
                                spoken_reply: r_spoken,
                                brief: directive.brief,
                                illustration: false,
                            };
                            match octos_agent::rich_output::author_html(r_provider.as_ref(), &ctx)
                                .await
                            {
                                Ok(html) => {
                                    let name = format!("visual-{}.html", uuid::Uuid::now_v7());
                                    match tokio::fs::write(r_dir.join(&name), html).await {
                                        Ok(()) => vec![name],
                                        Err(e) => {
                                            tracing::warn!(error = %e, "voice rich: html write failed");
                                            Vec::new()
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "voice rich: author_html failed");
                                    Vec::new()
                                }
                            }
                        }
                        VisualKind::Illustrated => {
                            // Stage 1: generate a realistic illustration PNG.
                            let png_bytes = match crate::api::voice_turn::run_illustration_image(
                                &r_registry,
                                &directive.brief,
                                &r_dir,
                                &r_ref_images,
                            )
                            .await
                            {
                                Some(p) => tokio::fs::read(&p).await.ok(),
                                None => None,
                            };
                            // Stage 2: author HTML that embeds it (model uses the
                            // placeholder src), then inline the PNG as a data URI so
                            // the artifact is a single self-contained file. If image
                            // gen failed, fall back to a no-illustration document.
                            let ctx = octos_agent::rich_output::RichHtmlContext {
                                transcript: r_transcript,
                                spoken_reply: r_spoken,
                                brief: directive.brief,
                                illustration: png_bytes.is_some(),
                            };
                            match octos_agent::rich_output::author_html(r_provider.as_ref(), &ctx)
                                .await
                            {
                                Ok(html) => {
                                    let html = match png_bytes {
                                        Some(bytes) => {
                                            octos_agent::rich_output::inline_illustration(
                                                &html, &bytes,
                                            )
                                        }
                                        None => html,
                                    };
                                    let name = format!("visual-{}.html", uuid::Uuid::now_v7());
                                    match tokio::fs::write(r_dir.join(&name), html).await {
                                        Ok(()) => vec![name],
                                        Err(e) => {
                                            tracing::warn!(error = %e, "voice rich: html write failed");
                                            Vec::new()
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "voice rich: author_html (illustrated) failed");
                                    Vec::new()
                                }
                            }
                        }
                        VisualKind::Image | VisualKind::Infographic => {
                            crate::api::voice_turn::run_image_skill(&r_registry, &directive, &r_dir)
                                .await
                        }
                    };
                    rels
                };
                // Race the work against the task's cancel token (fired by the
                // session interrupt path) and the timeout. Each terminal branch
                // reports its OWN reason so the supervisor row + `visual/failed`
                // distinguish cancellation, timeout, and a clean-but-empty
                // result (rather than folding all three into one message).
                let rels = tokio::select! {
                    biased;
                    _ = r_cancel.cancelled() => {
                        tracing::info!("voice rich: visual dispatch cancelled");
                        r_supervisor.mark_failed(&r_task_id, "cancelled".to_owned());
                        crate::api::ui_protocol_alpha9_bridge::emit_visual_failed_from_background(
                            &r_ledger,
                            &r_session,
                            &r_turn,
                            Some("cancelled".to_owned()),
                        );
                        return;
                    }
                    res = tokio::time::timeout(VISUAL_DISPATCH_TIMEOUT, produce) => match res {
                        Ok(rels) => rels,
                        Err(_) => {
                            let reason =
                                format!("timed out after {}s", VISUAL_DISPATCH_TIMEOUT.as_secs());
                            tracing::warn!(
                                timeout_s = VISUAL_DISPATCH_TIMEOUT.as_secs(),
                                "voice rich: visual dispatch timed out, delivering nothing"
                            );
                            r_supervisor.mark_failed(&r_task_id, reason.clone());
                            crate::api::ui_protocol_alpha9_bridge::emit_visual_failed_from_background(
                                &r_ledger,
                                &r_session,
                                &r_turn,
                                Some(reason),
                            );
                            return;
                        }
                    }
                };
                if rels.is_empty() {
                    tracing::warn!("voice rich: produced no artifact to deliver");
                    r_supervisor.mark_failed(&r_task_id, "produced no artifact".to_owned());
                    // Clear the client's "generating" placeholder (#1477).
                    crate::api::ui_protocol_alpha9_bridge::emit_visual_failed_from_background(
                        &r_ledger,
                        &r_session,
                        &r_turn,
                        Some("visual generation produced no artifact".to_owned()),
                    );
                } else {
                    tracing::info!(files = ?rels, "voice rich: delivering artifact(s)");
                    r_supervisor.mark_completed(&r_task_id, rels.clone());
                    // Deliver the artifact(s) AND emit the typed success signal.
                    // `file/attached` stays a pure artifact-delivery event; the
                    // visual lifecycle terminates on `visual/succeeded` (#1477),
                    // so the client never has to infer success from a file
                    // extension — and the lifecycle survives a future
                    // `projection.envelope.v1` cutover that supersedes
                    // `file/attached`.
                    crate::api::ui_protocol_alpha9_bridge::emit_files_attached_from_background(
                        &r_ledger,
                        &r_session,
                        &r_turn,
                        &rels,
                        &[],
                        None,
                    );
                    crate::api::ui_protocol_alpha9_bridge::emit_visual_succeeded_from_background(
                        &r_ledger, &r_session, &r_turn, r_kind, &rels,
                    );
                }
            });
        }
    }

    // ── 语音轮 TTS（serve 路径）────────────────────────────────────
    // 仅当本轮有音频输入（语音轮）时，把最终文本回复合成为音频并下发，
    // 客户端据此自动播放。失败静默跳过，不影响文本回复。
    //
    // 下发复用既有 file/attached 机制（spawn_only / send_file 产物走的
    // 同一条通路）：把合成出的 .wav 写到 turn 的 workspace_root 下，
    // 再通过 `emit_files_attached_from_background` 发一个 file/attached
    // 信封。SPA 把它折进当前 assistant 消息的 `files`，并经 buildFileUrl
    // 拉取（workspace_root 即 spawn_only 产物的同一可达目录）。
    // Fallback: only synthesize the whole reply at once if the sentence-streamed
    // path above produced no audio (e.g. a reply with no sentence boundaries).
    if had_audio_input && voice_streamed_count == 0 {
        if let Some(reply) = final_response_content.as_deref() {
            // Strip any in-band [[VISUAL:...]] marker so the fallback synth does
            // not read the marker aloud (the streamed path's splitter already
            // does this; this is the no-sentence-boundary fallback).
            let reply = crate::api::voice_turn::strip_visual_marker(reply);
            // Per-tenant reply voice: live override wins, else profile default.
            let voice = crate::api::voices::resolve_reply_voice(
                &session_runtime.profile.profile_id,
                &session_runtime.profile.voice.default_voice,
            );
            let provider = session_runtime.profile.voice.tts_provider.as_str();
            let cloud = session_runtime.profile.voice.cloud.as_ref();
            let reply_audio_dir = session_runtime.workspace_root.as_path();
            if let Some(audio_path) = crate::api::voice_turn::synthesize_reply(
                reply,
                &voice,
                provider,
                cloud,
                reply_audio_dir,
            )
            .await
            {
                // Deliver via the EXISTING file/attached carrier. Emit the
                // WORKSPACE-RELATIVE filename, NOT the absolute path:
                // `/api/files` (resolve_within_workspace) rejects absolute
                // paths and serves only paths resolved inside the session
                // workspace. The reply wav is written directly under
                // workspace_root, so the relative form is just its file name.
                // No `tool_call_id` (server-initiated attach, not a tool result).
                let audio_rel = audio_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| audio_path.to_string_lossy().into_owned());
                crate::api::ui_protocol_alpha9_bridge::emit_files_attached_from_background(
                    &ledger,
                    &session_id,
                    &turn_id,
                    std::slice::from_ref(&audio_rel),
                    &[],
                    None,
                );
                tracing::info!(audio = %audio_path.display(), "voice_turn: synthesized reply audio");
            }
        }
    }

    // Voice exit intent (UPCR-2026-025): NOW that the farewell reply audio has
    // been attached (streamed sentences awaited above, or the whole-reply
    // fallback synth just above), emit the typed `voice/exit`. Emitting here —
    // strictly AFTER the farewell `file/attached` — guarantees the client has
    // the goodbye audio queued before it sees the exit signal, so it plays the
    // farewell before leaving /voice (the events share the ordered ledger live
    // path). No in-band marker is on the wire.
    if had_audio_input && !interrupt_observed && exit_requested {
        crate::api::ui_protocol_alpha9_bridge::emit_voice_exit_from_background(
            &ledger,
            &session_id,
            &turn_id,
        );
    }

    // #1128 codex P1 re-review #2 — apply self-paced rescheduling
    // AFTER the model reply has been persisted to the per-session
    // session manager. This is the AppUI parity for what
    // `SessionActor::drain_master_continuations` does for the chat
    // path.
    //
    // #1134 — prefer the captured `response.content` from the
    // agent_task spawn. The session-history scan it replaces picks
    // `.last()` of all non-empty assistant rows after `pre`; when a
    // spawn_only / send_file path persists a background row AFTER
    // the model's final reply, `.last()` selects the background row
    // and `apply_self_paced_response` falls back to the default
    // delay. The captured content is the actual EndTurn payload, so
    // the `<<loop-next-in: ...>>` hint always wins. Fall back to the
    // session-history scan ONLY if the oneshot didn't fire (interrupt
    // / agent error path).
    if let (Some(loop_id), Some(pre)) = (
        loop_id_for_self_paced.as_ref(),
        pre_assistant_count_for_post_turn,
    ) {
        // Only walk the session history when the oneshot didn't fire
        // — the common path (agent reached EndTurn) reads
        // `final_response_content` directly and avoids the lock
        // altogether.
        let history_fallback: Option<String> = if final_response_content.is_some() {
            None
        } else {
            let mut guard = sessions_for_reschedule.lock().await;
            let session = guard.get_or_create(&session_id).await;
            let history = session.get_history(usize::MAX);
            appui_history_last_non_empty_assistant_after(history, pre)
        };
        let assistant_reply = appui_loop_assistant_reply_for_self_paced(
            final_response_content.as_deref(),
            history_fallback,
        );
        if let Some(reply) = assistant_reply {
            let profile_for_reschedule = session_id
                .profile_id()
                .map(ToOwned::to_owned)
                .or_else(|| routed_profile_id.clone())
                .unwrap_or_default();
            if let Err(err) = default_agent_orchestrator().apply_self_paced_response(
                loop_id,
                &profile_for_reschedule,
                &reply,
            ) {
                info!(
                    session = %session_id,
                    loop_id = %loop_id,
                    error = %err.message,
                    "apply_self_paced_response skipped (appui path)"
                );
            }
        }
    }

    // #1133 — AppUI goal-turn post-accountant. Mirrors the chat path's
    // `SessionActor::maybe_advance_goal_runtime_after_turn`:
    //   1. Find the LAST non-empty assistant message persisted by THIS
    //      turn (same `enumerate + filter idx >= pre + non-empty + last`
    //      pattern as the self-paced loop case above).
    //   2. Call `record_goal_turn(session_id, profile_id, tokens, elapsed)`
    //      so the goal's `tokens_used` / `continuations_used` /
    //      `rate_window_count` reflect the real turn (instead of the
    //      pre-#1133 dispatch-only stub that bumped only the timestamp).
    //   3. Call `maybe_complete_goal_from_model` so a trailing
    //      `<goal:complete>` sentinel flips the goal to `complete` and
    //      stops recurrence.
    //
    // Token usage comes from `final_tokens_consumed` — populated when the
    // agent_task's `done` OR `error` JSON event traversed the main `select!`
    // loop (`tokens_in + tokens_out + tokens_cache`). #1969: an ERRORED /
    // rate-limited turn now charges its real accumulated spend (the loop
    // attaches the turn total to the bailed error and the `error` arm folds
    // it), closing the under-charge where a goal turn burned tokens then
    // failed. On INTERRUPT the value remains zero: the agent task is aborted
    // before it can report usage and this path holds no shared token tracker
    // to read post-abort — an interrupted turn simply does not exhaust the
    // goal's budget (tracked follow-up).
    if let Some(goal_ctx) = goal_context.as_ref() {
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
                        &ws,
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
            match serde_json::from_value::<octos_ui_protocol::ui_protocol::SessionGoalUpdatedEvent>(
                goal_event_json,
            ) {
                Ok(event) => {
                    let _ = send_notification_ephemeral(
                        &ws,
                        &ledger,
                        UiNotification::SessionGoalUpdated(event),
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        session_id = %session_id,
                        "autonomous goal accountant produced an unparseable update event",
                    );
                }
            }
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

    // Peer-goal soak fix (bug 5): INTERACTIVE turns pass `goal_context = None`,
    // so the post-turn chip repaint above (gated on `Some(goal_ctx)`) never
    // runs. A model-driven `goal_update(complete|blocked)` during an
    // interactive turn therefore left the goal chip stale at `active` while
    // `goal_get` already reported `complete`. Emit the same ephemeral
    // `SessionGoalUpdated` for interactive turns so the chip repaints live.
    // Use the TURN-PINNED scoped key (codex High #3 — do not re-resolve the
    // last-writer-wins scope map at turn end) and `usage_profile_id` (codex
    // Med #4 — the runtime-resolved profile, which is `_main` for a
    // profile-less session, not the `""` a raw `session_id.profile_id()` would
    // yield → the `_main` goal would never match).
    // `session_goal_updated_event_json` emits the wire id in the event for the
    // client, and returns `None` (no emit) when this session has no goal, so a
    // plain chat turn stays silent.
    if goal_context.is_none() {
        if let Some(goal_event_json) = default_agent_orchestrator()
            .session_goal_updated_event_json(&turn_pinned_goal_key, &usage_profile_id)
        {
            match serde_json::from_value::<octos_ui_protocol::ui_protocol::SessionGoalUpdatedEvent>(
                goal_event_json,
            ) {
                Ok(event) => {
                    let _ = send_notification_ephemeral(
                        &ws,
                        &ledger,
                        UiNotification::SessionGoalUpdated(event),
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        session_id = %session_id,
                        "interactive goal chip repaint produced an unparseable update event",
                    );
                }
            }
        }
    }

    // FIX-06: a turn that ends — for any reason — must drop its
    // `approve_for_turn` policy entries so a subsequent turn can't reuse
    // them. The state-machine entry itself is intentionally retained here
    // so a follow-up `turn/interrupt` for this `turn_id` can return
    // `{interrupted: false, terminal_state: "completed"}` instead of
    // `unknown_turn`. The entry is reaped on connection close
    // (`abort_connection_turns`) or when a new `turn/start` replaces it.
    contracts.scopes.evict_turn(&session_id, &turn_id);
}
