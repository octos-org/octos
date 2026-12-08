//! Per-turn tool wiring for an OUP turn (`run_standalone_turn`): background
//! task result delivery, spawn and peer tools, file delivery and the browser
//! effect bridge are registered on the turn's tool registry here.

use super::*;

/// What the per-turn tool wiring reads from the turn being set up.
pub(super) struct TurnToolsCtx<'a> {
    pub(super) session_runtime: &'a Arc<crate::runtime::SessionRuntime>,
    pub(super) session_id: &'a SessionKey,
    pub(super) state: &'a Arc<AppState>,
    pub(super) ws: &'a Arc<dyn TurnConnection>,
    pub(super) turn_id: &'a TurnId,
    pub(super) ledger: &'a Arc<UiProtocolLedger>,
    pub(super) routed_profile_id: &'a Option<String>,
    pub(super) contracts: &'a Arc<UiProtocolContractStores>,
    pub(super) background_work: &'a Arc<crate::ui_stores::background_work::BackgroundWork>,
    pub(super) active_profile_id: &'a Option<String>,
    pub(super) workspace_root: &'a Option<PathBuf>,
    pub(super) context_manager: &'a Arc<StdMutex<ContextManager>>,
    pub(super) sessions: &'a Arc<TokioMutex<octos_bus::SessionManager>>,
    pub(super) plugin_root_dir: &'a PathBuf,
    pub(super) goal_context: &'a Option<GoalContinuationContext>,
    pub(super) progress_tx: &'a tokio::sync::mpsc::Sender<String>,
    pub(super) progress_dropped: &'a Arc<AtomicU64>,
    pub(super) memory_store: &'a Arc<octos_memory::EpisodeStore>,
    pub(super) llm_provider: &'a Arc<dyn octos_llm::LlmProvider>,
    pub(super) interactive_goal_id: &'a Option<String>,
    pub(super) goal_charge_profile: &'a String,
    pub(super) gathered_peer_results: &'a GatheredPeerResults,
    pub(super) agent_config: &'a octos_agent::AgentConfig,
}

/// What the wiring hands back to the turn.
pub(super) struct TurnTools {
    /// Present when the turn has a workspace root.
    pub(super) browser_effect_bridge: Option<Arc<dyn octos_agent::BrowserEffectBridge>>,
    /// The turn runs as a managed pptx peer.
    pub(super) managed_pptx_peer: bool,
}

/// Register the per-turn tools on `tool_registry`.
pub(super) async fn wire_turn_tools(
    ctx: TurnToolsCtx<'_>,
    tool_registry: &mut octos_agent::ToolRegistry,
) -> TurnTools {
    let TurnToolsCtx {
        session_runtime,
        session_id,
        state,
        ws,
        turn_id,
        ledger,
        routed_profile_id,
        contracts,
        background_work,
        active_profile_id,
        workspace_root,
        context_manager,
        sessions,
        plugin_root_dir,
        goal_context,
        progress_tx,
        progress_dropped,
        memory_store,
        llm_provider,
        interactive_goal_id,
        goal_charge_profile,
        gathered_peer_results,
        agent_config,
    } = ctx;
    let mut managed_pptx_peer = false;
    let background_work = background_work.clone();
    let mut browser_effect_bridge: Option<Arc<dyn octos_agent::BrowserEffectBridge>> = None;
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
                crate::api::ui_protocol_lifecycle_emitters::effective_envelope_media(&payload);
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
            let originating_tool_call_id = payload.tool_call_id.clone().filter(|s| !s.is_empty());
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
        if *plugin_root_dir != bg_data_dir {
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
        spawn_tool = spawn_tool.with_child_stream_callback(move |agent_id, cursor_offset, text| {
            // Reporter-thread side: a non-blocking push only.
            // Unbounded is safe here — the pump drains continuously
            // and flushes at 4KB boundaries, so steady-state
            // occupancy is one ~16ms window of fragments.
            let _ = child_stream_tx.send((agent_id.to_string(), cursor_offset, text.to_string()));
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
            publish_appui_context_status(&child_context_runtime, &child_session_id, &child_manager);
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
        let master = session_id.clone();
        let profile = session_runtime.profile.profile_id.clone();
        let workspace = session_runtime.workspace_root.clone();
        let inbox_runtime = state.server_runtime().clone();
        tool_registry.register(octos_ext_peers::PeerCheckpointInboxTool::new(
            move |ids, after| {
                if session_workspace_root_for_profile(&inbox_runtime, Some(&profile), &master)
                    .as_ref()
                    != Some(&workspace)
                {
                    return Err("Supervisor workspace binding changed".into());
                }
                default_agent_orchestrator().peer_checkpoint_inbox(
                    &master,
                    &profile,
                    &workspace,
                    &ids,
                    after.as_deref(),
                )
            },
        ));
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
        let peer_task_scope = crate::peers::workspace_scope_encode(&session_runtime.workspace_root);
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
        let wrap = |gather: octos_agent::PeerGatherCallback| -> octos_agent::PeerGatherCallback {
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
        let handoff = PeerCheckpointHandoff::capture(
            &root,
            &profile,
            &caller,
            &session_runtime.workspace_root,
        );
        let publish_root = root.clone();
        let publish_profile = profile.clone();
        let publish_caller = caller.clone();
        let turn = turn.0.to_string();
        let publish_turn = turn.clone();
        let mut tool = octos_agent::PeerPublishTool::new(Arc::new(move |message| {
            publish_peer_checkpoint(
                &publish_root,
                &publish_profile,
                &publish_caller,
                &publish_turn,
                &message,
            )
        }));
        if let Some(binding) = handoff {
            let router = pptx_dispatch::PublicationRouter {
                runtime: state.server_runtime().clone(),
                root: root.clone(),
                profile: profile.clone(),
                caller: caller.clone(),
                stage: binding.clone(),
                turn: turn.clone(),
            };
            managed_pptx_peer = match router.skill_run() {
                Ok(run) => run.is_some(),
                Err(error) => {
                    tracing::warn!(%error, "could not read peer workflow ownership");
                    true // Keep process-launching tools closed on a control-store error.
                }
            };
            if let Some(plugin) = tool_registry
                .get("pptx_tool")
                .and_then(|t| {
                    t.as_any()
                        .downcast_ref::<octos_agent::plugins::PluginTool>()
                })
                .filter(|t| t.plugin_name() == "pptx-runtime")
            {
                let receipts = router.receipts_dir();
                let mut hooked = plugin.with_result_handler(move |owner, args, result| {
                    router.observe(default_agent_orchestrator(), owner, args, result)
                });
                if managed_pptx_peer {
                    hooked = hooked.with_workflow_receipts_dir(receipts);
                }
                if let Some(origin) = tool_registry.origin("pptx_tool") {
                    tool_registry.register_with_origin(hooked, origin);
                }
            }
            let publish_runtime = state.server_runtime().clone();
            tool = tool.with_handoff(move |message, id| {
                binding.publish(
                    &publish_runtime,
                    default_agent_orchestrator(),
                    &root,
                    &caller,
                    &turn,
                    &message,
                    &id,
                )
            });
        }
        tool_registry.register(tool);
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
            .is_some_and(|member| member.session_id == *session_id)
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
        // Issue #3494: the authenticated connection that owns this turn —
        // a host-owned peer accepts peer/input only from its CURRENT
        // host connection, not from a spoofed originator string.
        let caller_connection_id = ws.connection_id().0;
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
                let input_scope =
                    peer_send_input_scope(&team_state, &team_runtime, &send_peers_root, &req.slug);
                deliver_peer_send_input(
                    team_state.server_runtime(),
                    &send_profile_id,
                    &send_peers_root,
                    &send_origin_session,
                    &send_turn_id,
                    req,
                    input_scope,
                    caller_connection_id,
                )
            });
        let answer = peer_send_input_answer_callback(
            session_id.to_string(),
            turn_id.clone(),
            crate::peers::host_tools::PEER_INPUT_ANSWER_WAIT,
        );
        let dispatch_root = session_runtime.profile.data_dir.join("peers");
        let dispatch_profile = session_runtime.profile.profile_id.clone();
        let dispatch_workspace = session_runtime.workspace_root.clone();
        let dispatch_master = session_id.clone();
        tool_registry.register(
            octos_agent::PeerSendInputTool::new(send_input)
                .with_answer(answer)
                .with_page_batch(move |digest| {
                    pptx_dispatch::deliver(
                        default_agent_orchestrator(),
                        &dispatch_workspace,
                        &dispatch_root,
                        &dispatch_profile,
                        &dispatch_master,
                        digest,
                    )
                    .map_err(|e| e.to_string())
                }),
        );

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
                crate::peers::reopen_closed_peer(&reopen_peers_root, &ident, &reopen_origin_session)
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
                        .map_err(|error| format!("durable approval append failed: {error:?}"))?;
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
    if let Some(root) = workspace_root.as_ref() {
        browser_effect_bridge = Some(Arc::new(
            browser_view::effects::TurnBrowserEffectBridge::new(
                root.clone(),
                session_runtime.permissions.file_access.allows_write(),
                turn_send_file_tool(
                    out_tx.clone(),
                    &send_file_base,
                    &send_file_extras,
                    send_file_chat.clone(),
                    &session_runtime.chat_records_dir,
                    &send_file_context_session,
                ),
            ),
        ));
    }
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
    let consumer_cron = session_runtime.profile.cron_service.clone();
    let consumer_cwd = workspace_root.clone();
    tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let persisted = persist_send_file_delivery(
                &consumer_sessions,
                &consumer_download_root,
                &consumer_session_id,
                &consumer_thread_id,
                consumer_retention,
                consumer_cron.as_deref(),
                consumer_cwd.as_deref(),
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
    TurnTools {
        browser_effect_bridge,
        managed_pptx_peer,
    }
}
