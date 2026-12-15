//! The context manager of a gateway session: building it from history,
//! storing its snapshot, recording messages into it, and the bridge the agent
//! loop prepares its prompts with.

use super::*;

pub(super) fn context_manager_from_history(
    session_key: &SessionKey,
    messages: &[Message],
) -> ContextManager {
    ContextManager::from_session_history(session_key.to_string(), None, messages)
}

pub(super) fn publish_context_manager_status(_session_key: &SessionKey, _manager: &ContextManager) {
    // OUP `SessionContextStatusStore` is owned per-`AppState` (`ServerRuntime`);
    // gateway `SessionActor` runs in its own process without an OUP `AppState`.
}

pub(super) fn try_persist_context_manager_snapshot_for_session(
    data_dir: &Path,
    session_key: &SessionKey,
    manager: &ContextManager,
) -> Result<PathBuf, String> {
    persist_context_manager_snapshot(data_dir, &session_key.to_string(), manager)
}

pub(super) fn persist_context_manager_snapshot_for_session(
    data_dir: &Path,
    session_key: &SessionKey,
    manager: &ContextManager,
) {
    if let Err(error) =
        try_persist_context_manager_snapshot_for_session(data_dir, session_key, manager)
    {
        warn!(
            session = %session_key,
            error = %error,
            "failed to persist context manager snapshot"
        );
    }
}

/// Keep an automatic compaction usable in memory without claiming that its
/// unpersisted generation is installed. The shared status store preserves
/// this marker across later ordinary context publications for the same record.
pub(super) fn mark_context_manager_compaction_persistence_failed(
    data_dir: &Path,
    session_key: &SessionKey,
    manager: &mut ContextManager,
    operation: &str,
    error: &str,
) {
    let path = context_ledger_path(data_dir, &session_key.to_string());
    let detail = format!(
        "persistence_failed operation={operation} session={} path={} error={error}",
        session_key.0,
        path.display()
    );
    manager.mark_last_compaction_failed(detail);
    warn!(
        session = %session_key,
        operation,
        path = %path.display(),
        error,
        "context manager compaction persistence failed"
    );
}

/// Build a per-child [`ContextManager`] by forking the parent session's
/// context (mirroring the AppUI path in
/// `crates/octos-cli/src/api/ui_protocol.rs`). Centralises the wiring so
/// `SessionActor`-spawned children and AppUI-spawned children both
/// inherit a sanitised slice of the parent transcript instead of starting
/// from an ad-hoc empty context. The returned manager is also persisted
/// so resume-from-disk sees the forked state.
pub(super) fn build_forked_child_context_for_session_actor(
    parent_manager: &Arc<StdMutex<ContextManager>>,
    parent_data_dir: &Path,
    parent_session_key: &SessionKey,
    request: &ChildPromptContextRequest,
) -> (SessionKey, ContextManager) {
    let child_key_string = request.child_session_key.clone().unwrap_or_else(|| {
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
        format!("{}#spawn-{}", parent_session_key.base_key(), worker_suffix)
    });
    let child_session_key = SessionKey(child_key_string);
    let child_manager = {
        let parent = parent_manager
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fork = parent.fork_child_history(&ForkPolicy::default());
        ContextManager::from_forked_child_context(
            child_session_key.to_string(),
            request.task_id.clone(),
            fork,
        )
    };
    publish_context_manager_status(&child_session_key, &child_manager);
    persist_context_manager_snapshot_for_session(
        parent_data_dir,
        &child_session_key,
        &child_manager,
    );
    (child_session_key, child_manager)
}

/// #1020 / M17-B — Build a [`ChildPromptContextManagerFactory`] suitable
/// for [`octos_agent::DelegateTool`] that snapshots the parent's
/// `ContextManager` per child via [`build_forked_child_context_for_session_actor`].
///
/// Mirrors the SpawnTool factory wiring at
/// `session_actor.rs:2704` so delegated children inherit the same
/// sanitised parent transcript fork — without this, `delegate_task`
/// children silently start from an ad-hoc empty context and the
/// audit-trail diverges from the AppUI / SpawnTool paths.
///
/// Returning `None` from the factory keeps legacy callers (no managed
/// `ContextManager` for the parent) on the un-managed code path; the
/// child surfaces this absence via the existing `external_context_*`
/// markers downstream rather than panicking.
pub(crate) fn build_session_actor_delegate_tool_factory(
    parent_manager: Arc<StdMutex<ContextManager>>,
    parent_data_dir: PathBuf,
    parent_session_key: SessionKey,
) -> octos_agent::tools::spawn::ChildPromptContextManagerFactory {
    Arc::new(
        move |request: octos_agent::tools::spawn::ChildPromptContextRequest| {
            let (child_session_key, child_manager) = build_forked_child_context_for_session_actor(
                &parent_manager,
                &parent_data_dir,
                &parent_session_key,
                &request,
            );
            Some(Arc::new(SessionActorPromptContextBridge::new(
                child_session_key,
                parent_data_dir.clone(),
                Arc::new(StdMutex::new(child_manager)),
                // Child/spawn bridges do not hand off Conversation episodes.
                None,
            )) as Arc<dyn PromptContextManager>)
        },
    )
}

pub(super) fn record_context_manager_message(
    context_manager: &Arc<StdMutex<ContextManager>>,
    session_key: &SessionKey,
    data_dir: &Path,
    message: &Message,
    seq: usize,
) {
    let mut manager = context_manager.lock().unwrap_or_else(|e| e.into_inner());
    let ids = manager.record_persisted_message_merging_prompt_equivalent(message, seq);
    let state = manager.state();
    debug!(
        session = %session_key,
        seq,
        role = message.role.as_str(),
        generated_items = ids.len(),
        generation = state.generation,
        transcript_hash = %state.transcript_hash,
        "context manager shadow transcript recorded persisted session message"
    );
    publish_context_manager_status(session_key, &manager);
    persist_context_manager_snapshot_for_session(data_dir, session_key, &manager);
}

pub(super) fn reset_context_manager_from_history(
    context_manager: &Arc<StdMutex<ContextManager>>,
    session_key: &SessionKey,
    data_dir: &Path,
    messages: &[Message],
) {
    let mut rebuilt = context_manager_from_history(session_key, messages);
    // The canonical rollback/reset already committed; this deliberately
    // starts a new context lineage rather than overwriting from a stale clone.
    rebuilt.mark_ledger_rebuilt();
    let state = rebuilt.state();
    let mut manager = context_manager.lock().unwrap_or_else(|e| e.into_inner());
    *manager = rebuilt;
    publish_context_manager_status(session_key, &manager);
    persist_context_manager_snapshot_for_session(data_dir, session_key, &manager);
    info!(
        session = %session_key,
        generation = state.generation,
        transcript_hash = %state.transcript_hash,
        item_count = state.item_count,
        "context manager shadow transcript rebuilt from session history"
    );
}

#[derive(Clone)]
pub(super) struct LoopPromptContextScratch {
    manager: ContextManager,
    observed_messages: usize,
    /// Cached runtime System captured at TurnStart, reused across
    /// iterations to avoid re-capturing an already-merged `messages[0]`
    /// (see analogue in `AppUiLoopPromptScratch`).
    runtime_system: Option<Message>,
    /// Escalated context-pressure tier after `PromptContextPhase::Retry`
    /// recoveries in this turn (see analogue in `AppUiLoopPromptScratch`).
    retry_pressure_level: u8,
}

pub(super) struct SessionActorPromptContextBridge {
    session_key: SessionKey,
    data_dir: PathBuf,
    context_manager: Arc<StdMutex<ContextManager>>,
    scratch: StdMutex<Option<LoopPromptContextScratch>>,
    /// #1620: session memory wiring for the once-per-session Conversation
    /// episode handoff after an installed compaction.
    episode_handoff: Option<crate::conversation_episode::BridgeMemoryContext>,
}

impl SessionActorPromptContextBridge {
    pub(super) fn new(
        session_key: SessionKey,
        data_dir: PathBuf,
        context_manager: Arc<StdMutex<ContextManager>>,
        episode_handoff: Option<crate::conversation_episode::BridgeMemoryContext>,
    ) -> Self {
        Self {
            session_key,
            data_dir,
            context_manager,
            scratch: StdMutex::new(None),
            episode_handoff,
        }
    }

    fn threshold_tokens(request: &PromptContextRequest) -> usize {
        std::env::var("OCTOS_CONTEXT_COMPACT_THRESHOLD_TOKENS")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or_else(|| {
                octos_llm::context::default_compact_threshold_tokens(request.context_window)
            })
    }

    fn prompt_policy(request: &PromptContextRequest) -> PromptBuildPolicy {
        PromptBuildPolicy {
            include_reasoning: PromptBuildPolicy::reasoning_for_model(&request.model_id),
            supports_media: true,
            max_prompt_token_estimate: None,
            context_pressure_budget: None,
            strip_reasoning_content: false,
            model_capability_id: format!("{}/{}", request.provider_name, request.model_id),
            redact_memory_events: false,
        }
    }
}

impl PromptContextManager for SessionActorPromptContextBridge {
    fn prepare_prompt(
        &self,
        request: PromptContextRequest,
        messages: &mut Vec<Message>,
    ) -> Result<PromptContextReport, String> {
        let messages_before = messages.len();
        let policy = Self::prompt_policy(&request);
        let mut scratch_guard = self
            .scratch
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if request.phase == PromptContextPhase::TurnStart || scratch_guard.is_none() {
            let mut manager = self
                .context_manager
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            record_prompt_messages_not_covered_by_context(&mut manager, &policy, messages);
            *scratch_guard = Some(LoopPromptContextScratch {
                manager,
                observed_messages: messages.len(),
                runtime_system: None,
                retry_pressure_level: 0,
            });
        }
        let scratch = scratch_guard
            .as_mut()
            .ok_or_else(|| "prompt context scratch was not initialized".to_string())?;
        if request.phase != PromptContextPhase::TurnStart
            && scratch.observed_messages < messages.len()
        {
            for message in messages.iter().skip(scratch.observed_messages) {
                scratch.manager.record_message(message);
            }
        } else if scratch.observed_messages > messages.len() {
            scratch.observed_messages = messages.len();
        }

        let is_retry = request.phase == PromptContextPhase::Retry;
        if is_retry {
            scratch.retry_pressure_level = scratch.retry_pressure_level.saturating_add(1);
        }
        let threshold = Self::threshold_tokens(&request);
        let mut compaction_performed = false;
        let over_threshold = scratch
            .manager
            .should_auto_compact(threshold, policy.include_reasoning);
        if over_threshold || is_retry {
            let mut compact_policy = CompactContextPolicy {
                trigger: format!("agent_loop:{}", request.phase.as_str()),
                include_reasoning_in_budget: policy.include_reasoning,
                ..CompactContextPolicy::default()
            };
            if is_retry {
                let current_est = scratch
                    .manager
                    .token_estimate_for_reasoning(policy.include_reasoning);
                let retry_keep = (current_est / 3).min(threshold / 3).max(1024);
                compact_policy.keep_recent_tokens = Some(retry_keep);
                compact_policy.keep_recent_items = compact_policy.keep_recent_items.min(2);
            }
            if (over_threshold
                || !scratch
                    .manager
                    .compaction_input(&compact_policy, &policy)
                    .messages
                    .is_empty())
                && let Some(record) = scratch.manager.auto_compact_extractive(
                    compact_policy,
                    &policy,
                    threshold.clamp(256, 4096) as u32,
                )
            {
                compaction_performed = record.output_generation.is_some();
                info!(
                    session = %self.session_key,
                    phase = request.phase.as_str(),
                    iteration = request.iteration,
                    compaction_id = %record.compaction_id.as_str(),
                    checkpoint_id = %record.checkpoint_id.as_str(),
                    token_estimate_before = record.token_estimate_before,
                    token_estimate_after = ?record.token_estimate_after,
                    "context manager compact_context installed for in-loop model prompt"
                );
                publish_context_manager_status(&self.session_key, &scratch.manager);
            }
        }

        // Capture runtime System once per turn at TurnStart, reuse on
        // every Iteration. See the AppUI analogue in
        // `api::ui_protocol_transport::AppUiPromptContextBridge::prepare_prompt`
        // for the duplication concern that motivates the cache.
        if request.phase == PromptContextPhase::TurnStart {
            scratch.runtime_system = messages
                .first()
                .filter(|m| m.role == MessageRole::System)
                .cloned();
        }
        let runtime_system = scratch.runtime_system.clone();
        let mut out_policy = policy.clone();
        let pressure_numerator = match scratch.retry_pressure_level {
            0 => 85,
            1 => 65,
            _ => 45,
        };
        let pressure_budget = (request.context_window as usize * pressure_numerator / 100).max(1);
        out_policy.context_pressure_budget = Some(pressure_budget);
        if scratch.retry_pressure_level > 0 {
            out_policy.strip_reasoning_content = true;
            if scratch.retry_pressure_level >= 2 {
                out_policy.max_prompt_token_estimate = Some(pressure_budget);
            }
        }
        let frame = scratch.manager.for_prompt(&out_policy);
        let prompt_replaced = messages.len() != frame.messages.len()
            || messages
                .iter()
                .zip(frame.messages.iter())
                .any(|(left, right)| !prompt_message_matches(left, right));
        *messages = frame.messages;
        if let Some(system) = runtime_system {
            // Merge in place when the frame leads with a System (legacy
            // guard — compaction summaries now render as protected User
            // rows). `normalize_system_messages` runs BEFORE this bridge
            // in the agent loop (`loop_compaction.rs:35`), so
            // multi-System payloads produced here would reach the
            // provider unmerged. Anthropic in particular rejects them
            // outright. See the AppUI analogue in
            // `api::ui_protocol_transport::AppUiPromptContextBridge::prepare_prompt`
            // for the rationale.
            match messages.first_mut() {
                Some(first) if first.role == MessageRole::System => {
                    let existing = std::mem::take(&mut first.content);
                    first.content = if existing.is_empty() {
                        system.content
                    } else {
                        format!("{}\n\n{}", system.content, existing)
                    };
                }
                _ => messages.insert(0, system),
            }
        }
        scratch.observed_messages = messages.len();
        {
            let mut canonical = self
                .context_manager
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *canonical = scratch.manager.clone();
            publish_context_manager_status(&self.session_key, &canonical);
            if let Err(error) = try_persist_context_manager_snapshot_for_session(
                &self.data_dir,
                &self.session_key,
                &canonical,
            ) {
                warn!(
                    session = %self.session_key,
                    error = %error,
                    "failed to persist automatic in-loop compaction snapshot"
                );
                if compaction_performed {
                    mark_context_manager_compaction_persistence_failed(
                        &self.data_dir,
                        &self.session_key,
                        &mut canonical,
                        "session_actor_in_loop_snapshot",
                        &error,
                    );
                    scratch.manager = canonical.clone();
                }
            }
        }
        // #1620: hand the installed compaction summary off as the session's
        // single Conversation episode. Best-effort (never fails the turn);
        // the durable-id check makes reconnects/restarts idempotent.
        if let Some(handoff) = self.episode_handoff.as_ref() {
            crate::conversation_episode::handoff_conversation_episode(
                &self.context_manager,
                &self.session_key,
                &handoff.profile_id,
                &handoff.workspace_root,
                &handoff.memory,
                handoff.memory_enabled,
                &handoff.embedder,
                &handoff.recall,
                compaction_performed,
            );
        }
        Ok(PromptContextReport {
            prompt_replaced,
            compaction_performed,
            messages_before,
            messages_after: messages.len(),
            token_estimate: Some(frame.report.token_estimate),
            generation: Some(frame.context_state.generation),
        })
    }
}

#[cfg(test)]
mod session_actor_retry_pressure_tests {
    use super::*;
    use octos_core::ToolCall;

    #[test]
    fn session_actor_bridge_applies_context_pressure_and_sticky_retry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session_key = SessionKey::new("test", "test-session-actor-retry");
        let cm = Arc::new(StdMutex::new(ContextManager::new(
            session_key.0.clone(),
            None,
        )));
        let bridge = SessionActorPromptContextBridge::new(
            session_key,
            dir.path().to_path_buf(),
            cm,
            None,
        );

        let mut messages = vec![
            Message::system("System prompt."),
            Message::user("Solve optimization problem."),
        ];
        for i in 0..3 {
            let call_id = format!("call_{i}");
            let mut assistant = Message::assistant("");
            assistant.reasoning_content = Some(format!("chain_{i} ").repeat(1_500));
            assistant.tool_calls = Some(vec![ToolCall {
                id: call_id.clone(),
                name: "shell".to_string(),
                arguments: serde_json::json!({"command": "echo ok"}),
                metadata: None,
            }]);
            messages.push(assistant);
            let mut tool = Message::user("ok");
            tool.role = MessageRole::Tool;
            tool.tool_call_id = Some(call_id);
            messages.push(tool);
        }

        let make_req = |phase: PromptContextPhase, iteration: u32| PromptContextRequest {
            phase,
            iteration,
            provider_name: "oasp".to_string(),
            model_id: "DeepSeek-V4.1-Flash".to_string(),
            context_window: 110_464,
            cancel: None,
        };

        bridge
            .prepare_prompt(make_req(PromptContextPhase::TurnStart, 1), &mut messages)
            .expect("turn start");
        assert!(messages.iter().any(|m| m.reasoning_content.is_some()));

        bridge
            .prepare_prompt(make_req(PromptContextPhase::Retry, 1), &mut messages)
            .expect("retry");
        assert!(messages.iter().all(|m| m.reasoning_content.is_none()));

        bridge
            .prepare_prompt(make_req(PromptContextPhase::Iteration, 2), &mut messages)
            .expect("iteration after retry");
        assert!(messages.iter().all(|m| m.reasoning_content.is_none()));
    }
}
