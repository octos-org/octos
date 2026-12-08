//! Voice-turn pieces of the OUP turn (`run_standalone_turn`): the
//! sentence-streamed TTS reply, the whole-reply fallback synth, and the
//! `[[VISUAL]]` rich-output dispatch. All of it runs only for turns whose
//! audio input produced a transcript; text turns never construct these.

use super::*;

/// Sentence-streamed TTS for one voice turn.
///
/// Synthesizes the reply sentence-by-sentence AS the LLM streams `token`
/// events, instead of waiting for the whole reply. A FIFO worker keeps the
/// emitted audio ordered without blocking the turn loop. A
/// `VoiceReplySplitter` feeds complete sentences to the worker while holding
/// back any trailing in-band `[[VISUAL:kind|brief]]` marker so it never
/// reaches TTS; a `VisibleDeltaFilter` does the same for the live
/// `message/delta` wire (#1477). The rich-output directive is parsed later
/// from the authoritative final reply (not the splitter), so it is robust
/// whether or not the reply was streamed.
pub(super) struct VoiceReply {
    ws: Arc<dyn TurnConnection>,
    ledger: Arc<UiProtocolLedger>,
    session_id: SessionKey,
    turn_id: TurnId,
    tx: Option<tokio::sync::mpsc::Sender<String>>,
    handle: Option<tokio::task::JoinHandle<usize>>,
    splitter: Option<crate::api::voice_turn::VoiceReplySplitter>,
    delta_filter: Option<crate::api::voice_turn::VisibleDeltaFilter>,
    assistant_iteration: Option<u32>,
    streamed_count: usize,
}

impl VoiceReply {
    /// Spawn the FIFO TTS worker for this turn.
    pub(super) fn start(
        ws: &Arc<dyn TurnConnection>,
        ledger: &Arc<UiProtocolLedger>,
        session_id: &SessionKey,
        turn_id: &TurnId,
        session_runtime: &crate::runtime::SessionRuntime,
        voice_audio: bool,
    ) -> Self {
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
        let w_voice_audio = voice_audio;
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
                    crate::api::ui_protocol_lifecycle_emitters::emit_files_attached_from_background(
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
        Self {
            ws: ws.clone(),
            ledger: ledger.clone(),
            session_id: session_id.clone(),
            turn_id: turn_id.clone(),
            tx: Some(tx),
            handle: Some(handle),
            splitter: Some(crate::api::voice_turn::VoiceReplySplitter::new()),
            delta_filter: Some(crate::api::voice_turn::VisibleDeltaFilter::new()),
            assistant_iteration: None,
            streamed_count: 0,
        }
    }

    /// Sentences handed to (or, once drained, synthesized by) the TTS worker.
    pub(super) fn streamed_count(&self) -> usize {
        self.streamed_count
    }

    /// Handle one progress event. For a `token` event: accumulate the text,
    /// hand each complete sentence to the TTS worker, and emit the same text —
    /// minus the trailing `[[VISUAL:...]]` marker — as the UI `message/delta`.
    /// Returns `Some(sent_delta)` when the event was consumed (the caller must
    /// not forward the raw token), `None` when it is not a voice token.
    pub(super) fn on_token(&mut self, event: &Value) -> Option<bool> {
        let (Some(tx), Some(sp), Some(uf)) = (
            self.tx.as_ref(),
            self.splitter.as_mut(),
            self.delta_filter.as_mut(),
        ) else {
            return None;
        };
        if event.get("type").and_then(Value::as_str) != Some("token") {
            return None;
        }
        let mut sent_delta = false;
        self.assistant_iteration = progress_assistant_iteration(event);
        if let Some(t) = event.get("text").and_then(Value::as_str) {
            for sentence in sp.push(t) {
                if tx.try_send(sentence).is_ok() {
                    self.streamed_count += 1;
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
                    session_id: self.session_id.clone(),
                    topic: None,
                    turn_id: self.turn_id.clone(),
                    text: visible,
                });
                emit_progress_envelope(
                    &self.ledger,
                    &self.session_id,
                    &delta,
                    self.assistant_iteration,
                );
                let _ = send_notification_ephemeral(self.ws.as_ref(), &self.ledger, delta);
                sent_delta = true;
            }
        }
        Some(sent_delta)
    }

    /// Speak `speech` through the worker, then close the channel and wait for
    /// the worker so the audio is emitted ahead of the terminal frame.
    pub(super) async fn speak_and_drain(&mut self, speech: &str) {
        if let Some(tx) = self.tx.as_ref() {
            let _ = tx.try_send(speech.to_string());
        }
        if let Some(tx) = self.tx.take() {
            drop(tx);
        }
        if let Some(handle) = self.handle.take() {
            self.streamed_count = handle.await.unwrap_or(self.streamed_count);
        }
    }

    /// Flush the trailing partial sentence (marker already held back by the
    /// splitter), close the channel, and wait for the FIFO TTS worker. A no-op
    /// once the channel was closed by [`Self::speak_and_drain`].
    pub(super) async fn finish(&mut self, interrupt_observed: bool) {
        let Some(tx) = self.tx.take() else {
            return;
        };
        if let Some(sp) = self.splitter.take() {
            let (tail, _directive) = sp.finish();
            if !interrupt_observed {
                if let Some(t) = tail {
                    if tx.try_send(t).is_ok() {
                        self.streamed_count += 1;
                    }
                }
            }
        }
        // Flush any held UI text the marker-aware filter retained that turned out
        // NOT to be a real trailing marker (rare mid-reply `[[VISUAL:`); a genuine
        // trailing marker yields nothing so it never reaches the wire (#1477).
        if let Some(uf) = self.delta_filter.take() {
            if !interrupt_observed {
                let recovered = uf.finish();
                if !recovered.is_empty() {
                    // #1477 P2: dual-emit the envelope (see the streaming path
                    // above) so projection.envelope.v1 clients also get the
                    // recovered tail delta.
                    let delta = UiNotification::MessageDelta(MessageDeltaEvent {
                        session_id: self.session_id.clone(),
                        topic: None,
                        turn_id: self.turn_id.clone(),
                        text: recovered,
                    });
                    emit_progress_envelope(
                        &self.ledger,
                        &self.session_id,
                        &delta,
                        self.assistant_iteration,
                    );
                    let _ = send_notification_ephemeral(self.ws.as_ref(), &self.ledger, delta);
                }
            }
        }
        drop(tx);
        if let Some(handle) = self.handle.take() {
            self.streamed_count = handle.await.unwrap_or(self.streamed_count);
        }
    }
}

/// Append the voice-mode instructions to a voice turn's prompt. Replies are
/// spoken aloud by TTS, so this asks for short, speakable answers and defines
/// the in-band `[[VISUAL:kind|brief]]` and `[[EXIT]]` markers.
pub(super) fn with_voice_mode_instructions(prompt: &str) -> String {
    format!(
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
    )
}

/// Whole-reply fallback synth, used only when the sentence-streamed path
/// produced no audio (e.g. a reply with no sentence boundaries). The audio is
/// written under the turn's `workspace_root` and delivered through the
/// existing `file/attached` carrier, which the client auto-plays. A failed
/// synth is skipped silently and never affects the text reply.
pub(super) async fn synthesize_whole_reply(
    reply: &str,
    session_runtime: &crate::runtime::SessionRuntime,
    ledger: &Arc<UiProtocolLedger>,
    session_id: &SessionKey,
    turn_id: &TurnId,
) {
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
    if let Some(audio_path) =
        crate::api::voice_turn::synthesize_reply(reply, &voice, provider, cloud, reply_audio_dir)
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
        crate::api::ui_protocol_lifecycle_emitters::emit_files_attached_from_background(
            ledger,
            session_id,
            turn_id,
            std::slice::from_ref(&audio_rel),
            &[],
            None,
        );
        tracing::info!(audio = %audio_path.display(), "voice_turn: synthesized reply audio");
    }
}

/// Voice rich output: dispatch the in-band `[[VISUAL]]` directive.
/// HTML → a focused tool-less LLM call (rich_output); image-class → a
/// backend-orchestrated mofa skill. Fire-and-forget: the artifact arrives
/// async via the same `files_attached` channel as the reply audio, so the
/// turn completes while the client shows a "generating" state. The client is
/// told a visual is coming by the typed `visual/generating` event below (no
/// in-band marker is on the wire). The model emits no tool call, so the
/// Gemini-3 thought_signature path never arises.
#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_visual(
    directive: crate::api::voice_turn::VisualDirective,
    ledger: &Arc<UiProtocolLedger>,
    session_id: &SessionKey,
    turn_id: &TurnId,
    session_runtime: &crate::runtime::SessionRuntime,
    tool_registry: &Arc<octos_agent::ToolRegistry>,
    r_provider: Arc<dyn octos_llm::LlmProvider>,
    r_transcript: String,
    r_spoken: String,
    r_ref_images: Vec<String>,
    live_video: bool,
) {
    use crate::api::voice_turn::VisualKind;
    // Tell the client a visual is generating (typed signal, replaces the
    // old in-band-marker scrape). The lifecycle terminates on the typed
    // `visual/succeeded` or `visual/failed` (below) — never on
    // `file/attached`, which is a pure artifact-delivery signal.
    crate::api::ui_protocol_lifecycle_emitters::emit_visual_generating_from_background(
        ledger,
        session_id,
        turn_id,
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
    let r_registry = tool_registry.clone();
    tracing::info!(
        kind = ?directive.kind,
        brief = %directive.brief,
        // Diagnostics for camera-frame grounding: `live_video` is the
        // explicit signal from the client; `ref_images` is how many
        // camera frames are forwarded to the illustration generator.
        // Both 0/false here means the generated image cannot be
        // grounded on the real subject in front of the camera.
        live_video,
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
        const VISUAL_DISPATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
        let produce = async {
            let rels: Vec<String> = match directive.kind {
                VisualKind::Html | VisualKind::Illustrated => {
                    let png_bytes = if matches!(directive.kind, VisualKind::Illustrated) {
                        match crate::api::voice_turn::run_illustration_image(
                            &r_registry,
                            &directive.brief,
                            &r_dir,
                            &r_ref_images,
                        )
                        .await
                        {
                            Some(p) => tokio::fs::read(&p).await.ok(),
                            None => None,
                        }
                    } else {
                        None
                    };
                    let ctx = octos_agent::rich_output::RichHtmlContext {
                        transcript: r_transcript,
                        spoken_reply: r_spoken,
                        brief: directive.brief,
                        illustration: png_bytes.is_some(),
                    };
                    match octos_agent::rich_output::author_html(r_provider.as_ref(), &ctx).await {
                        Ok(html) => {
                            let html = match png_bytes {
                                Some(bytes) => {
                                    octos_agent::rich_output::inline_illustration(&html, &bytes)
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
                            tracing::warn!(error = %e, kind = r_kind, "voice rich: author_html failed");
                            Vec::new()
                        }
                    }
                }
                VisualKind::Image | VisualKind::Infographic => {
                    crate::api::voice_turn::run_image_skill(&r_registry, &directive, &r_dir).await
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
                crate::api::ui_protocol_lifecycle_emitters::emit_visual_failed_from_background(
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
                    crate::api::ui_protocol_lifecycle_emitters::emit_visual_failed_from_background(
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
            crate::api::ui_protocol_lifecycle_emitters::emit_visual_failed_from_background(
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
            crate::api::ui_protocol_lifecycle_emitters::emit_files_attached_from_background(
                &r_ledger,
                &r_session,
                &r_turn,
                &rels,
                &[],
                None,
            );
            crate::api::ui_protocol_lifecycle_emitters::emit_visual_succeeded_from_background(
                &r_ledger, &r_session, &r_turn, r_kind, &rels,
            );
        }
    });
}
