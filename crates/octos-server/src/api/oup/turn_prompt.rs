//! What a standalone turn puts in front of the model besides the
//! conversation: the system prompt that stays the same between turns, and the
//! runtime state that is appended at the end of the history.

use super::*;

/// What the system prompt of a turn is built from.
pub(super) struct StablePrompt<'a> {
    pub(super) state: &'a Arc<AppState>,
    pub(super) session_runtime: &'a Arc<crate::runtime::SessionRuntime>,
    pub(super) tool_registry: &'a octos_agent::ToolRegistry,
    pub(super) system_prompt_base: String,
    pub(super) workspace_root: &'a Option<PathBuf>,
    pub(super) app_context_allowed: bool,
    pub(super) chat_turn: bool,
    pub(super) skill_entry_hint: Option<&'static str>,
}

impl StablePrompt<'_> {
    /// The system prompt of the turn. It holds nothing that changes from turn
    /// to turn, so the provider can keep its cached prefix.
    pub(super) fn build(self) -> String {
        let Self {
            state,
            session_runtime,
            tool_registry,
            system_prompt_base,
            workspace_root,
            app_context_allowed,
            chat_turn,
            skill_entry_hint,
        } = self;
        #[cfg(not(unix))]
        let _ = state;
        let mut stable_system_prompt = append_workspace_root_hint(
            system_prompt_base,
            workspace_root.as_deref().filter(|_| app_context_allowed),
        );
        if chat_turn {
            let can_deliver_docx = can_deliver_chat_docx(
                session_runtime.permissions.file_access.allows_write(),
                |name| tool_registry.is_tool_model_reachable(name),
            );
            append_chat_delivery_guidance(&mut stable_system_prompt, can_deliver_docx);
        }
        #[cfg(unix)]
        if app_context_allowed {
            session_instructions::append_to_prompt(
                &mut stable_system_prompt,
                state,
                session_runtime,
            );
        }
        stable_system_prompt.push_str("\n\n");
        stable_system_prompt.push_str(OUP_GOAL_LIFECYCLE_INSTRUCTION);
        if let Some(hint) = skill_entry_hint {
            stable_system_prompt.push_str("\n\n");
            stable_system_prompt.push_str(hint);
        }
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
        stable_system_prompt
    }
}

/// The runtime state a turn starts with: peer notes, the workspace team, goal
/// progress, monitor events, the memory snapshot and the goal snapshot.
pub(super) struct TailContext<'a> {
    pub(super) ws: &'a Arc<dyn TurnConnection>,
    pub(super) state: &'a Arc<AppState>,
    pub(super) session_runtime: &'a Arc<crate::runtime::SessionRuntime>,
    pub(super) session_id: &'a SessionKey,
    pub(super) turn_id: &'a TurnId,
    pub(super) is_steer_continuation_turn: bool,
    pub(super) steer_line_to_consume: &'a Option<(String, String)>,
    pub(super) volatile_memory_context: String,
    pub(super) llm_provider: &'a Arc<dyn octos_llm::LlmProvider>,
    pub(super) context_manager: &'a Arc<StdMutex<ContextManager>>,
}

impl TailContext<'_> {
    /// Appends the state to the end of `history`.
    pub(super) fn append(self, history: &mut Vec<Message>) {
        let Self {
            ws,
            state,
            session_runtime,
            session_id,
            turn_id,
            is_steer_continuation_turn,
            steer_line_to_consume,
            volatile_memory_context,
            llm_provider,
            context_manager,
        } = self;
        // Only the dedicated steer continuation consumes its sidecar receipt.
        // Keep this bookkeeping out of the stable system prompt/cache prefix.
        if is_steer_continuation_turn {
            let receipt: Vec<u64> = match steer_line_to_consume {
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
            session_id,
            ws.is_external(),
        )
        .into_iter()
        .map(Into::into)
        .collect();
        if !ws.is_external() {
            if let Ok(team) = state.ui_protocol.workspace_teams.get(
                &session_runtime.profile.data_dir,
                &session_runtime.workspace_root,
                session_id,
            ) {
                tail_context_events.push(TailContextEvent {
                    kind: ContextEventKind::PeerResultsReady,
                    label: "workspace-peer-team",
                    content: team.index(session_id),
                    snapshot_is_empty: Some(
                        team.members
                            .iter()
                            .all(|member| member.session_id == *session_id),
                    ),
                });
            }
        }
        if let Some(notes) = read_and_clear_goal_progress_notes(
            &session_runtime.profile.data_dir,
            &session_id.to_string(),
        ) {
            tail_context_events
                .push((ContextEventKind::GoalProgress, "goal-progress", notes).into());
        }
        if let Some(notes) = crate::autonomy::monitor_runtime::read_and_clear_monitor_notes(
            &session_runtime.profile.data_dir,
            &session_id.to_string(),
        ) {
            tail_context_events
                .push((ContextEventKind::MonitorEvent, "monitor-events", notes).into());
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
            .model_goal_snapshot(session_id, &session_runtime.profile.profile_id);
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
            session_id,
            llm_provider,
            context_manager,
            history,
            tail_context_events,
        );
    }
}

/// What the system prompt and the memory snapshot of a turn start from.
pub(super) struct PromptBase {
    /// Whether the turn may see the app's private context.
    pub(super) app_context_allowed: bool,
    pub(super) volatile_memory_context: String,
    pub(super) system_prompt_base: String,
}

/// Refreshes the session's prompt segments for `prompt` and reads the base
/// of the system prompt and the memory that changes between turns.
pub(super) async fn prompt_base(
    ws: &Arc<dyn TurnConnection>,
    session_runtime: &Arc<crate::runtime::SessionRuntime>,
    session_id: &SessionKey,
    prompt: &str,
    internal_master_continuation: bool,
) -> PromptBase {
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
        session_id,
        host_tools_turn_connection(ws, internal_master_continuation),
    );
    session_runtime
        .agent
        .refresh_prompt_segments_for(Some(prompt))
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
    // A run that answers one message, stores nothing afterwards and was given
    // no memory has no use for the rules on reading memory. It can still
    // write a note to the profile, so the rules on that stay.
    let stable_memory_policy = if session_runtime.profile.prompt_parts.one_shot
        && !session_runtime.agent.agent_config().save_episodes
        && volatile_memory_context.is_empty()
    {
        octos_agent::memory_instructions_without_content(session_runtime.memory.refresh_enabled)
            .to_owned()
    } else {
        octos_agent::stable_memory_instructions(session_runtime.memory.refresh_enabled)
    };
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
    PromptBase {
        app_context_allowed,
        volatile_memory_context,
        system_prompt_base,
    }
}
