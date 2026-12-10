//! What a standalone turn does after its terminal: the rest of a voice
//! reply, the next run of a self-paced loop, and progress of background work
//! that outlives the turn.

use super::*;

/// The progress events of background work a turn started and left running.
pub(super) struct ProgressDrain {
    pub(super) drain_ws: Arc<dyn TurnConnection>,
    pub(super) drain_ledger: Arc<UiProtocolLedger>,
    pub(super) drain_session_id: SessionKey,
    pub(super) drain_progress_context: ProgressMappingContext,
    pub(super) drain_contracts: Arc<UiProtocolContractStores>,
    pub(super) drain_workspace_root: Option<PathBuf>,
    pub(super) task_output_delta_tracker: TaskOutputDeltaTracker,
    pub(super) progress_rx: mpsc::Receiver<String>,
}

impl ProgressDrain {
    /// Forwards the events on a detached task until every sender is gone.
    pub(super) fn spawn(self) {
        let Self {
            drain_ws,
            drain_ledger,
            drain_session_id,
            drain_progress_context,
            drain_contracts,
            drain_workspace_root,
            task_output_delta_tracker,
            mut progress_rx,
        } = self;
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
}

/// What is left of a voice turn once the reply text is known.
pub(super) struct VoiceWrapUp<'a> {
    pub(super) ledger: &'a Arc<UiProtocolLedger>,
    pub(super) session_runtime: &'a Arc<crate::runtime::SessionRuntime>,
    pub(super) session_id: &'a SessionKey,
    pub(super) turn_id: &'a TurnId,
    pub(super) tool_registry: &'a Arc<octos_agent::ToolRegistry>,
    pub(super) llm_provider: &'a Arc<dyn octos_llm::LlmProvider>,
    pub(super) voice_reply: &'a Option<turn_voice::VoiceReply>,
    pub(super) asr_media: &'a [String],
    pub(super) voice_transcripts: &'a [String],
    pub(super) final_response_content: &'a Option<String>,
    pub(super) visual_directive: Option<crate::api::voice_turn::VisualDirective>,
    pub(super) live_video: bool,
    pub(super) had_audio_input: bool,
    pub(super) interrupt_observed: bool,
    pub(super) exit_requested: bool,
}

impl VoiceWrapUp<'_> {
    /// Dispatches the visual, speaks a reply that was not streamed, and tells
    /// the client to leave when the user asked to.
    pub(super) async fn finish(self) {
        let Self {
            ledger,
            session_runtime,
            session_id,
            turn_id,
            tool_registry,
            llm_provider,
            voice_reply,
            asr_media,
            voice_transcripts,
            final_response_content,
            visual_directive,
            live_video,
            had_audio_input,
            interrupt_observed,
            exit_requested,
        } = self;
        // Voice rich output: dispatch the in-band [[VISUAL]] directive (fire-and-forget).
        if had_audio_input && !interrupt_observed {
            if let Some(directive) = visual_directive {
                // This turn's camera frame(s) → forwarded to the Illustrated path as
                // reference images so the generated illustration depicts the real
                // subject in front of the camera. Gated on the EXPLICIT live-video
                // signal (#1478), consistent with the loop_runner video-call note —
                // never inferred from "there's an image attached" (a voice note +
                // uploaded image is not a live camera frame).
                let ref_images: Vec<String> = if live_video {
                    asr_media
                        .iter()
                        .filter(|p| octos_bus::media::is_image(p))
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                turn_voice::dispatch_visual(
                    directive,
                    ledger,
                    session_id,
                    turn_id,
                    session_runtime,
                    tool_registry,
                    llm_provider.clone(),
                    voice_transcripts.join("\n"),
                    final_response_content.clone().unwrap_or_default(),
                    ref_images,
                    live_video,
                );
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
        if voice_reply
            .as_ref()
            .is_some_and(|voice| voice.streamed_count() == 0)
        {
            if let Some(reply) = final_response_content.as_deref() {
                turn_voice::synthesize_whole_reply(
                    reply,
                    session_runtime,
                    ledger,
                    session_id,
                    turn_id,
                )
                .await;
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
            crate::api::ui_protocol_lifecycle_emitters::emit_voice_exit_from_background(
                ledger, session_id, turn_id,
            );
        }
    }
}

/// Schedules the next run of the self-paced loop this turn belongs to, from
/// the delay the reply asked for.
pub(super) async fn reschedule_self_paced(
    loop_id_for_self_paced: Option<&String>,
    pre_assistant_count_for_post_turn: Option<usize>,
    final_response_content: &Option<String>,
    sessions: &Arc<tokio::sync::Mutex<octos_bus::SessionManager>>,
    session_id: &SessionKey,
    routed_profile_id: &Option<String>,
) {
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
    if let (Some(loop_id), Some(pre)) = (loop_id_for_self_paced, pre_assistant_count_for_post_turn)
    {
        // Only walk the session history when the oneshot didn't fire
        // — the common path (agent reached EndTurn) reads
        // `final_response_content` directly and avoids the lock
        // altogether.
        let history_fallback: Option<String> = if final_response_content.is_some() {
            None
        } else {
            let mut guard = sessions.lock().await;
            let session = guard.get_or_create(session_id).await;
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
}
