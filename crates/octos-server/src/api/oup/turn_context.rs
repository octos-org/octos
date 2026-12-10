//! The context side of a standalone turn's agent: the prompt cache epoch
//! the turn runs under, and the bridge the agent prepares its prompts with.

use super::*;

/// Reconciles the session's prompt cache epoch with this turn's lane, system
/// prompt and tools, stores it, and returns its id.
pub(super) fn prompt_cache_epoch(
    state: &Arc<AppState>,
    session_runtime: &Arc<crate::runtime::SessionRuntime>,
    session_id: &SessionKey,
    tool_registry: &octos_agent::ToolRegistry,
    llm_provider: &Arc<dyn octos_llm::LlmProvider>,
    context_manager: &Arc<StdMutex<ContextManager>>,
    stable_system_prompt: &str,
) -> String {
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
            stable_system_prompt,
            &ordered_tools,
        )
        .clone();
    publish_appui_context_status(state.server_runtime(), session_id, &manager);
    if let Err(error) = persist_appui_context_snapshot(
        state.server_runtime(),
        &session_runtime.sessions_root,
        session_id,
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
}

/// What the prompt context bridge of one turn is built from.
pub(super) struct PromptBridge<'a> {
    pub(super) ws: &'a Arc<dyn TurnConnection>,
    pub(super) state: &'a Arc<AppState>,
    pub(super) ledger: &'a Arc<UiProtocolLedger>,
    pub(super) features: ConnectionUiFeatures,
    pub(super) session_runtime: &'a Arc<crate::runtime::SessionRuntime>,
    pub(super) session_id: &'a SessionKey,
    pub(super) tool_registry: &'a octos_agent::ToolRegistry,
    pub(super) llm_provider: &'a Arc<dyn octos_llm::LlmProvider>,
    pub(super) context_manager: &'a Arc<StdMutex<ContextManager>>,
    pub(super) voice_turn_hint: bool,
    pub(super) app_context_allowed: bool,
    pub(super) shared_history_block: Option<Message>,
    pub(super) episode_handoff: crate::conversation_episode::BridgeMemoryContext,
}

impl PromptBridge<'_> {
    pub(super) fn build(self) -> Arc<dyn PromptContextManager> {
        let Self {
            ws,
            state,
            ledger,
            features,
            session_runtime,
            session_id,
            tool_registry,
            llm_provider,
            context_manager,
            voice_turn_hint,
            app_context_allowed,
            shared_history_block,
            episode_handoff,
        } = self;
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
        if session_compaction_llm_enabled(&session_runtime.profile.profile_id, session_id, state) {
            prompt_context_bridge_inner =
                prompt_context_bridge_inner.with_llm_compaction_provider(llm_provider.clone());
        }
        Arc::new(prompt_context_bridge_inner)
    }
}
