//! The media and voice input of a standalone turn: uploads are placed in
//! the workspace, audio is transcribed and merged into the prompt.

use super::*;

/// What the input of the turn is read from.
pub(super) struct VoiceInput<'a> {
    pub(super) ws: &'a Arc<dyn TurnConnection>,
    pub(super) state: &'a Arc<AppState>,
    pub(super) ledger: &'a Arc<UiProtocolLedger>,
    pub(super) contracts: &'a Arc<UiProtocolContractStores>,
    pub(super) session_runtime: &'a Arc<crate::runtime::SessionRuntime>,
    pub(super) session_id: &'a SessionKey,
    pub(super) turn_id: &'a TurnId,
    pub(super) turn_state: &'a Arc<TokioMutex<TurnState>>,
    pub(super) params: &'a TurnStartParams,
    pub(super) pre_admitted_voice: Option<PreAdmittedVoice>,
    pub(super) steer_buffer: &'a Option<octos_agent::SharedSteerBuffer>,
    pub(super) peers_root: &'a Option<std::path::PathBuf>,
}

/// The input once it is ready for the agent.
pub(super) struct TurnInput {
    /// Media the agent sees; audio that was transcribed is not among them.
    pub(super) turn_media_paths: Vec<String>,
    /// Every medium of the turn with an absolute path.
    pub(super) asr_media: Vec<String>,
    pub(super) voice_transcripts: Vec<String>,
    pub(super) had_audio_input: bool,
    /// The typed prompt and the transcript together, as stored for the user.
    pub(super) voice_user_content_for_persist: Option<String>,
}

/// The turn cannot start; the caller ends it with this error.
pub(super) struct VoiceInputFailure {
    pub(super) code: &'static str,
    pub(super) message: String,
    /// Whether the terminal also releases the steer buffer.
    pub(super) release_steer: bool,
}

impl VoiceInput<'_> {
    /// Merges what was said into `prompt`. `Err(None)` means the turn has
    /// already ended here, because nothing was said.
    pub(super) async fn take(
        self,
        prompt: &mut String,
    ) -> Result<TurnInput, Option<VoiceInputFailure>> {
        let Self {
            ws,
            state,
            ledger,
            contracts,
            session_runtime,
            session_id,
            turn_id,
            turn_state,
            params,
            pre_admitted_voice,
            steer_buffer,
            peers_root,
        } = self;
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
                    return Err(Some(VoiceInputFailure {
                        code: "profile_config_unavailable",
                        message: error.to_string(),
                        release_steer: true,
                    }));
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
            crate::api::voice_turn::transcribe_audio_media(&asr_media, asr_language.as_deref())
                .await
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
                ws,
                ledger,
                UiNotification::ProgressUpdated(UiProgressEvent::new(
                    session_id.clone(),
                    Some(turn_id.clone()),
                    no_speech_metadata,
                )),
            );
            try_emit_terminal(
                turn_state,
                TerminalReason::Completed,
                ws,
                ledger,
                session_id,
                turn_id,
                None,
                None,
                steer_buffer.as_ref(),
                peers_root.as_deref(),
                // Outer-loop #4 (§4.2): peer sessions release their held slot at the interrupted terminal; None = no peer context on this path.
            )
            .await
            .unwrap_or_else(report_terminal_delivery_error);
            contracts.scopes.evict_turn(session_id, turn_id);
            return Err(None);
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
                ws,
                ledger,
                UiNotification::ProgressUpdated(UiProgressEvent::new(
                    session_id.clone(),
                    Some(turn_id.clone()),
                    error_metadata,
                )),
            );
            return Err(Some(VoiceInputFailure {
                code: "voice_asr_unavailable",
                message: error_message.to_owned(),
                release_steer: false,
            }));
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
                ws,
                ledger,
                UiNotification::ProgressUpdated(UiProgressEvent::new(
                    session_id.clone(),
                    Some(turn_id.clone()),
                    transcript_metadata,
                )),
            );
            *prompt = combine_typed_prompt_with_transcript(prompt, &joined);
            voice_user_content_for_persist = Some(prompt.clone());
            // Voice-turn only (had_audio_input): replies are spoken aloud by TTS, so
            // ask for short, speakable answers. Text chat (had_audio_input == false)
            // keeps its normal detailed/formatted persona — this branch never runs there.
            *prompt = turn_voice::with_voice_mode_instructions(prompt);
            // The audio is now in the prompt as text. Drop it from the
            // agent-visible media so the model answers the transcript directly
            // instead of re-transcribing the workspace audio file — with the
            // always-on voice skill present, an audio attachment otherwise lures
            // the agent into calling `voice_transcribe` / exploring the workspace.
            turn_media_paths.retain(|p| !octos_bus::media::is_audio(p));
        }
        Ok(TurnInput {
            turn_media_paths,
            asr_media,
            voice_transcripts,
            had_audio_input,
            voice_user_content_for_persist,
        })
    }
}
