//! The task a standalone turn runs its agent on: store the prompt, run the
//! agent under the turn's scopes, and hand the result to the finishing step.

use super::*;

/// Everything the task owns. The turn keeps its own clones of what it still
/// needs after the task is spawned.
pub(super) struct AgentTask {
    pub(super) agent_finished_tx: mpsc::Sender<()>,
    pub(super) live_video: bool,
    pub(super) skip_internal_user_persist: bool,
    pub(super) had_audio_input: bool,
    pub(super) prompt: String,
    pub(super) voice_user_content_for_persist: Option<String>,
    pub(super) prompt_attribution_for_agent: Option<postturn_context_batch::PromptAttribution>,
    pub(super) turn_media_paths: Vec<String>,
    pub(super) history: Vec<Message>,
    pub(super) request_agent: octos_agent::Agent,
    pub(super) token_tracker_task: Arc<octos_agent::TokenTracker>,
    pub(super) router_ctx: octos_llm::RouterContext,
    pub(super) lane_ctx: octos_llm::LaneContext,
    pub(super) approval_requester: Arc<dyn octos_agent::ToolApprovalRequester>,
    pub(super) group_inline_approval: Option<crate::runtime::InlineToolApproval>,
    pub(super) billing: Arc<dyn octos_llm::openai::OpenAiBilling>,
    pub(super) connect_timeout: u64,
    pub(super) browser_effect_bridge: Option<Arc<dyn octos_agent::BrowserEffectBridge>>,
    pub(super) user_question_requester: Option<Arc<dyn octos_agent::UserQuestionRequester>>,
    pub(super) progress_delivery: progress_delivery::ProgressDelivery,
    pub(super) auto_escalation_router: Option<Arc<octos_llm::AdaptiveRouter>>,
    pub(super) auto_escalation_session_id: String,
    pub(super) agent_server_runtime: Arc<server_runtime::ServerRuntime>,
    pub(super) agent_session_id: SessionKey,
    pub(super) context_data_dir_for_result: PathBuf,
    pub(super) context_manager_for_result: Arc<StdMutex<ContextManager>>,
    pub(super) exit_directive_tx: tokio::sync::oneshot::Sender<bool>,
    pub(super) final_reply_tx: tokio::sync::oneshot::Sender<Option<String>>,
    pub(super) progress_dropped_for_agent: Arc<AtomicU64>,
    pub(super) progress_tx_for_result: tokio::sync::mpsc::Sender<String>,
    pub(super) run_model_task: Option<String>,
    pub(super) run_provider_task: Option<String>,
    pub(super) run_usage_recorded_task: Arc<std::sync::atomic::AtomicBool>,
    pub(super) sessions: Arc<TokioMutex<octos_bus::SessionManager>>,
    pub(super) state_for_team_usage: Arc<AppState>,
    pub(super) turn_thread_id_for_done: String,
    pub(super) turn_thread_id_for_persist: String,
    pub(super) usage_ledger_for_result:
        Option<Arc<octos_store::usage_ledger::PersistentUsageLedger>>,
    pub(super) usage_profile_id_for_result: String,
    pub(super) usage_run_id_for_result: String,
    pub(super) usage_session_id_for_result: String,
    pub(super) visual_directive_tx:
        tokio::sync::oneshot::Sender<Option<crate::api::voice_turn::VisualDirective>>,
    pub(super) ws_for_team_usage: Arc<dyn TurnConnection>,
}

impl AgentTask {
    pub(super) async fn run(self) {
        let Self {
            agent_finished_tx,
            live_video,
            skip_internal_user_persist,
            had_audio_input,
            prompt,
            voice_user_content_for_persist,
            prompt_attribution_for_agent,
            turn_media_paths,
            history,
            request_agent,
            token_tracker_task,
            router_ctx,
            lane_ctx,
            approval_requester,
            group_inline_approval,
            billing,
            connect_timeout,
            browser_effect_bridge,
            user_question_requester,
            progress_delivery,
            auto_escalation_router,
            auto_escalation_session_id,
            agent_server_runtime,
            agent_session_id,
            context_data_dir_for_result,
            context_manager_for_result,
            exit_directive_tx,
            final_reply_tx,
            progress_dropped_for_agent,
            progress_tx_for_result,
            run_model_task,
            run_provider_task,
            run_usage_recorded_task,
            sessions,
            state_for_team_usage,
            turn_thread_id_for_done,
            turn_thread_id_for_persist,
            usage_ledger_for_result,
            usage_profile_id_for_result,
            usage_run_id_for_result,
            usage_session_id_for_result,
            visual_directive_tx,
            ws_for_team_usage,
        } = self;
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
            live_video,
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
            let mut user = postturn_context_batch::prompt_row(
                voice_user_content_for_persist.as_deref().unwrap_or(&prompt),
                prompt_attribution_for_agent.as_ref(),
            );
            user.media = turn_media_paths.clone();
            postturn_context_batch::persist_turn_prompt(
                &agent_server_runtime,
                &sessions,
                &agent_session_id,
                &turn_thread_id_for_persist,
                user,
                &context_data_dir_for_result,
                &context_manager_for_result,
                false,
            )
            .await
        };
        let initial_user_persisted = !skip_internal_user_persist && prompt_commit.is_ok();
        let message_future = request_agent.process_message_tracked_with_attachments(
            &prompt,
            &history,
            turn_media_paths,
            turn_attachments,
            token_tracker_task,
        );
        // Voice fail-fast: the call policy wraps the whole provider stack so
        // every wrapper + the leaf provider short-circuit retry/failover/hedge
        // no matter how deep the agent loop recurses into `chat()`. Text turns
        // run Normal (full retry ladder), unchanged.
        let call_policy = if had_audio_input {
            octos_llm::LlmCallPolicy::FailFast
        } else {
            octos_llm::LlmCallPolicy::Normal
        };
        let scopes = crate::runtime::TurnScopes {
            call_policy: Some(call_policy),
            router: Some(router_ctx),
            lane: Some(lane_ctx),
            approval: Some(approval_requester),
            inline_approval: group_inline_approval,
            billing: Some((billing, connect_timeout)),
            browser_effect: browser_effect_bridge,
            user_question: user_question_requester,
        };
        let result = match prompt_commit {
            Err(error) => Err(error.wrap_err("cannot persist turn prompt; reconnect and resend")),
            Ok(_) => scopes.run(message_future).await,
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

        turn_finish::AgentRunEnd {
            agent_server_runtime,
            agent_session_id,
            context_data_dir_for_result,
            context_manager_for_result,
            exit_directive_tx,
            final_reply_tx,
            had_audio_input,
            initial_user_persisted,
            progress_dropped_for_agent,
            progress_tx_for_result,
            run_model_task,
            run_provider_task,
            run_usage_recorded_task,
            sessions,
            skip_internal_user_persist,
            state_for_team_usage,
            turn_thread_id_for_done,
            turn_thread_id_for_persist,
            usage_ledger_for_result,
            usage_profile_id_for_result,
            usage_run_id_for_result,
            usage_session_id_for_result,
            visual_directive_tx,
            voice_user_content_for_persist,
            ws_for_team_usage,
        }
        .finish(&request_agent, result)
        .await;
    }
}
