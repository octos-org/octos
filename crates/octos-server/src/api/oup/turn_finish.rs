//! What an OUP turn (`run_standalone_turn`) does once the agent run returns:
//! classify the result, persist the reply and its projections, record usage,
//! and emit the terminal `done` / `error` progress event.

use super::*;

/// Map a failed turn's error chain to a structured `turn/error` code so web
/// and IM clients can distinguish timeouts, bad keys, quota exhaustion, and
/// network failures from opaque runtime errors.
fn classify_runtime_error_code(error: &eyre::Report) -> &'static str {
    use octos_agent::HarnessError;
    use octos_llm::{LlmError, LlmErrorKind};
    for cause in error.chain() {
        if let Some(harness) = cause.downcast_ref::<HarnessError>() {
            return match harness {
                HarnessError::Timeout { .. } => "model_timeout",
                HarnessError::Authentication { .. } => "authentication_failed",
                HarnessError::Quota { .. } => "quota_exhausted",
                HarnessError::Network { .. } => "network_error",
                HarnessError::RateLimited { .. } => "rate_limited",
                _ => "runtime_error",
            };
        }
    }
    for cause in error.chain() {
        if let Some(llm) = cause.downcast_ref::<LlmError>() {
            return match llm.kind {
                LlmErrorKind::Timeout => "model_timeout",
                LlmErrorKind::Authentication => "authentication_failed",
                LlmErrorKind::Quota => "quota_exhausted",
                LlmErrorKind::Network => "network_error",
                LlmErrorKind::RateLimited { .. } => "rate_limited",
                _ => "runtime_error",
            };
        }
        if matches!(
            cause.downcast_ref::<octos_llm::StreamError>(),
            Some(octos_llm::StreamError::IdleTimeout { .. })
        ) {
            return "model_timeout";
        }
        if let Some(req) = cause.downcast_ref::<reqwest::Error>()
            && req.is_timeout()
        {
            return "model_timeout";
        }
    }
    "runtime_error"
}

/// What the end-of-run step owns from the turn; moved out of the agent task.
pub(super) struct AgentRunEnd {
    pub(super) agent_server_runtime: Arc<server_runtime::ServerRuntime>,
    pub(super) agent_session_id: SessionKey,
    pub(super) context_data_dir_for_result: PathBuf,
    pub(super) context_manager_for_result: Arc<StdMutex<ContextManager>>,
    pub(super) exit_directive_tx: tokio::sync::oneshot::Sender<bool>,
    pub(super) final_reply_tx: tokio::sync::oneshot::Sender<Option<String>>,
    pub(super) had_audio_input: bool,
    pub(super) initial_user_persisted: bool,
    pub(super) progress_dropped_for_agent: Arc<AtomicU64>,
    pub(super) progress_tx_for_result: tokio::sync::mpsc::Sender<String>,
    pub(super) run_model_task: Option<String>,
    pub(super) run_provider_task: Option<String>,
    pub(super) run_usage_recorded_task: Arc<std::sync::atomic::AtomicBool>,
    pub(super) sessions: Arc<TokioMutex<octos_bus::SessionManager>>,
    pub(super) skip_internal_user_persist: bool,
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
    pub(super) voice_user_content_for_persist: Option<String>,
    pub(super) ws_for_team_usage: Arc<dyn TurnConnection>,
}

impl AgentRunEnd {
    /// Finish the turn from the `result` of `request_agent`'s run.
    pub(super) async fn finish(
        self,
        request_agent: &octos_agent::Agent,
        result: eyre::Result<octos_agent::ConversationResponse>,
    ) {
        let Self {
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
        } = self;
        // Reuse the canonical persistence path for actual truncated output,
        // without turning an incomplete model response into a successful turn.
        let rate_limit_exhausted = result
            .as_ref()
            .err()
            .is_some_and(octos_llm::LlmError::rate_limit_retries_exhausted);
        let terminal_error_code = if result.as_ref().err().is_some_and(|error| {
            error
                .downcast_ref::<octos_agent::IncompleteResponseError>()
                .is_some()
        }) {
            "output_truncated"
        } else if rate_limit_exhausted {
            "rate_limited"
        } else {
            result
                .as_ref()
                .err()
                .map(classify_runtime_error_code)
                .filter(|code| *code != "runtime_error")
                .unwrap_or("turn_failed")
        };
        let incomplete_message = result.as_ref().err().and_then(|error| {
            if error
                .downcast_ref::<octos_agent::IncompleteResponseError>()
                .is_some()
                || error
                    .downcast_ref::<octos_agent::FailedConversationProgress>()
                    .is_some()
            {
                Some(classify_runtime_error_message(error))
            } else {
                None
            }
        });
        let result = match result {
            Err(error) if incomplete_message.is_some() => {
                let partial = error
                    .downcast_ref::<octos_agent::IncompleteResponseError>()
                    .map(|carrier| carrier.partial.clone())
                    .or_else(|| {
                        error
                            .downcast_ref::<octos_agent::FailedConversationProgress>()
                            .map(|carrier| carrier.partial.clone())
                    })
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
                    &mut response.content,
                    &mut response.messages,
                    had_audio_input,
                    incomplete_message.is_some(),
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
                    for (message_index, message) in response.messages.iter().cloned().enumerate() {
                        if (skip_internal_user_persist || initial_user_persisted)
                            && !skipped_internal_user
                            && message.role == MessageRole::User
                        {
                            skipped_internal_user = true;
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
                            response.assistant_segments.message_iterations.iter().any(
                                |(index, iteration)| {
                                    *index == message_index
                                        && *iteration == response.assistant_segments.final_iteration
                                },
                            ) && is_final_assistant_carrier_under_trimmed_equality(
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
                        let projection = assistant_message_projection(
                            &response,
                            message_index,
                            &turn_thread_id_for_persist,
                        );
                        match MESSAGE_PROJECTION_OVERRIDE
                            .scope(
                                projection,
                                sessions.add_message_with_seq(&agent_session_id, to_save),
                            )
                            .await
                        {
                            Ok(seq) => {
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
                            if first_persistence_error.is_none() {
                                let to_save =
                                    pre_stamp_turn_thread_id(message, &turn_thread_id_for_persist);
                                let saved_for_context = to_save.clone();
                                let session_id_for_persist = agent_session_id.clone();
                                let projection = MessageProjectionOverride::AssistantSegment(
                                    final_assistant_segment_id(
                                        &response,
                                        &turn_thread_id_for_persist,
                                    ),
                                );
                                let commit = MESSAGE_PROJECTION_OVERRIDE
                                    .scope(
                                        Some(projection),
                                        sessions
                                            .add_message_with_seq(&session_id_for_persist, to_save),
                                    )
                                    .await;
                                match commit {
                                    Ok(seq) => {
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
                let final_send =
                    if incomplete_message.is_some() || first_persistence_error.is_some() {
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
                            match provider_metadata.as_ref() {
                                // Authoritative cache lane from the answering
                                // slot: a relabeled Anthropic proxy prices its
                                // cache reads at the real lane, not the label.
                                Some(meta) => pricing.cost_with_cache_for_metadata(
                                    meta,
                                    response.token_usage.input_tokens,
                                    response.token_usage.output_tokens,
                                    response.token_usage.cache_read_tokens,
                                    response.token_usage.cache_write_tokens,
                                ),
                                // Legacy rows without metadata keep the
                                // provider-string heuristic.
                                None => pricing.cost_with_cache_for_provider(
                                    provider.as_deref().unwrap_or(""),
                                    model.as_deref().unwrap_or(""),
                                    response.token_usage.input_tokens,
                                    response.token_usage.output_tokens,
                                    response.token_usage.cache_read_tokens,
                                    response.token_usage.cache_write_tokens,
                                ),
                            }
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
                    crate::api::team_spend::record_completed_run_if_team(
                        &state_for_team_usage,
                        ws_for_team_usage.spend_identity(),
                        &usage_profile_id_for_result,
                        &SessionKey(usage_session_id_for_result.clone()),
                        &usage_run_id_for_result,
                        run_provider_task.as_deref(),
                        run_model_task.as_deref(),
                        u64::from(response.token_usage.input_tokens),
                        u64::from(response.token_usage.output_tokens),
                        estimated_cost_usd,
                    );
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
                    let error = turn_service::with_token_usage(
                        json!({
                            "type": "error", "code": "persistence_failed", "message": message,
                            "partial_result": TurnErrorPartialResult { session_result: None },
                        }),
                        &response.token_usage,
                    );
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
                                message_id,
                                committed_seq,
                                client_message_id: None,
                            }),
                    };
                    let error = turn_service::with_token_usage(
                        json!({
                            "type": "error", "code": terminal_error_code, "message": message,
                            "partial_result": partial_result,
                        }),
                        &response.token_usage,
                    );
                    deliver_terminal_progress_event(
                        &progress_tx_for_result,
                        &progress_dropped_for_agent,
                        error.to_string(),
                    )
                    .await;
                    return;
                }
                let done = turn_service::with_token_usage(
                    json!({
                        "type": "done",
                        "content": response.content,
                        "cursor": cursor,
                        "message_id": final_assistant_message_id,
                        "final_assistant_committed_seq": final_assistant_committed_seq,
                        "thread_id": turn_thread_id_for_done,
                    }),
                    &response.token_usage,
                );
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
                    // An incomplete-response failure still carries the
                    // answering slot's metadata on its partial payload; price
                    // from that authoritative lane when present.
                    let partial_metadata = error
                        .downcast_ref::<octos_agent::IncompleteResponseError>()
                        .and_then(|e| e.partial.provider_metadata.as_ref());
                    record_unfinished_run_usage(
                        usage_ledger,
                        &usage_profile_id_for_result,
                        &usage_session_id_for_result,
                        &usage_run_id_for_result,
                        run_provider_task.clone(),
                        run_model_task.clone(),
                        partial_metadata,
                        usage,
                    )
                    .await;
                }
                let error = json!({
                    "type": "error",
                    "code": if rate_limit_exhausted {
                        terminal_error_code
                    } else {
                        classify_runtime_error_code(&error)
                    },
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
    }
}
