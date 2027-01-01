use std::path::Path;
use std::sync::Arc;

use octos_ui_protocol::{
    McpTransport, PermissionProfile, RpcError, SessionSummary, TurnFollowUpParams,
    TurnFollowUpResult, TurnStartParams, TurnStartResult, TurnSteerInput, TurnSteerParams,
    TurnSteerResult, events,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{load_session_for_write, map_store_err};
use crate::AppState;
use crate::auth::AuthIdentity;
use crate::backend::{TurnEvent, TurnRequest};
use crate::mcp::{allow_private_urls, validate_http_url_static};
use crate::voice_duplex::VoiceTurn;

struct TurnSlotClear {
    state: Arc<AppState>,
    session_id: String,
    turn_id: String,
    active: bool,
}

impl TurnSlotClear {
    fn new(state: Arc<AppState>, session_id: String, turn_id: String) -> Self {
        Self {
            state,
            session_id,
            turn_id,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TurnSlotClear {
    fn drop(&mut self) {
        if self.active
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let state = self.state.clone();
            let session_id = std::mem::take(&mut self.session_id);
            let turn_id = std::mem::take(&mut self.turn_id);
            rt.spawn(async move {
                state.hub.finish_turn(&session_id, &turn_id).await;
            });
        }
    }
}

pub(super) async fn handle_turn_steer(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: TurnSteerParams,
) -> Result<TurnSteerResult, RpcError> {
    load_session_for_write(state, identity, &p.session_id)?;
    if p.require_active && p.expected_turn_id.is_none() {
        return Err(RpcError::invalid_params(
            "require_active needs expected_turn_id",
        ));
    }
    let input = p
        .input
        .into_iter()
        .map(|TurnSteerInput::Text { text }| text)
        .collect::<Vec<_>>()
        .join("\n");
    if input.trim().is_empty() {
        return Err(RpcError::invalid_params(
            "turn/steer requires nonempty text",
        ));
    }
    if let Some(turn_id) = state
        .hub
        .steer_turn(
            &p.session_id,
            &identity.user.id,
            p.expected_turn_id.as_deref(),
            &input,
        )
        .await?
    {
        return Ok(TurnSteerResult {
            turn_id,
            steered: true,
        });
    }
    if p.require_active {
        return Err(RpcError::invalid_request(
            "the expected turn is no longer active",
        ));
    }
    let started = handle_turn_start(
        state,
        identity,
        TurnStartParams {
            session_id: p.session_id,
            input,
            media: Vec::new(),
            permission_profile: None,
            model: None,
            effort: None,
            grounding_mode: None,
            source_ids: None,
        },
    )
    .await?;
    Ok(TurnSteerResult {
        turn_id: started.turn_id,
        steered: false,
    })
}

pub(super) async fn handle_turn_follow_up(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: TurnFollowUpParams,
) -> Result<TurnFollowUpResult, RpcError> {
    load_session_for_write(state, identity, &p.session_id)?;
    if p.require_active && p.expected_turn_id.is_none() {
        return Err(RpcError::invalid_params(
            "require_active needs expected_turn_id",
        ));
    }
    let input = p
        .input
        .into_iter()
        .map(|TurnSteerInput::Text { text }| text)
        .collect::<Vec<_>>()
        .join("\n");
    if input.trim().is_empty() {
        return Err(RpcError::invalid_params(
            "turn/follow_up requires nonempty text",
        ));
    }
    if let Some(turn_id) = state
        .hub
        .follow_up_turn(
            &p.session_id,
            &identity.user.id,
            p.expected_turn_id.as_deref(),
            &input,
        )
        .await?
    {
        return Ok(TurnFollowUpResult {
            turn_id,
            queued: true,
        });
    }
    if p.require_active {
        return Err(RpcError::invalid_request(
            "the expected turn is no longer active",
        ));
    }
    let started = handle_turn_start(
        state,
        identity,
        TurnStartParams {
            session_id: p.session_id,
            input,
            media: Vec::new(),
            permission_profile: None,
            model: None,
            effort: None,
            grounding_mode: None,
            source_ids: None,
        },
    )
    .await?;
    Ok(TurnFollowUpResult {
        turn_id: started.turn_id,
        queued: false,
    })
}

pub(super) async fn handle_turn_start(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: TurnStartParams,
) -> Result<TurnStartResult, RpcError> {
    start_turn(state, identity, p, None).await
}

/// Voice and OUP reserve the same turn slot and use one event/persistence pump.
pub(crate) async fn start_turn(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    p: TurnStartParams,
    voice: Option<VoiceTurn>,
) -> Result<TurnStartResult, RpcError> {
    let mut sess = load_session_for_write(state, identity, &p.session_id)?;
    if voice.is_some() && !state.config.solo_mode && !identity.is_admin() {
        let (root, team) = super::resolve_non_admin_workspace_root(
            state,
            identity,
            Some(&sess.workspace_root),
            false,
        )?;
        if team != sess.team_workspace_id || sess.workspace_root.trim().is_empty() {
            return Err(RpcError::permission_denied("invalid session workspace"));
        }
        sess.workspace_root = root;
    }
    let perm = match (
        voice.is_some(),
        p.permission_profile.unwrap_or(sess.permission_profile),
    ) {
        // A full-access Notebook may be open in another tab. Voice never
        // inherits its unrestricted shell or file access.
        (true, PermissionProfile::Full) => PermissionProfile::Sandbox,
        (_, permission) => permission,
    };
    if perm == PermissionProfile::Full && !state.config.solo_mode && !identity.is_admin() {
        return Err(RpcError::permission_denied(
            "full permission profile requires solo mode or admin authority",
        ));
    }

    let mut slot_handle = match &voice {
        Some(call) => call.handle.clone(),
        None => crate::backend::TurnHandle::new(format!("trn_{}", Uuid::now_v7().simple())),
    };
    let turn_id = slot_handle.turn_id.clone();
    for att in &p.media {
        match crate::files::resolve_upload_handle(
            &state.store.uploads_dir(),
            &identity.user.id,
            identity.is_admin(),
            &att.handle,
        ) {
            Ok(_) => {}
            Err(axum::http::StatusCode::FORBIDDEN) => {
                return Err(RpcError::permission_denied(format!(
                    "attachment `{}` does not belong to this user",
                    att.filename
                )));
            }
            Err(_) => {
                return Err(RpcError::invalid_params(format!(
                    "attachment `{}` is invalid or missing",
                    att.filename
                )));
            }
        }
    }
    let notebook = crate::notebook::build_turn_context(
        state,
        &sess,
        p.grounding_mode,
        p.source_ids.as_deref(),
    )?;

    // Reserve the active turn slot BEFORE mutating session config/history or starting the
    // backend so concurrent turn conflicts fail cleanly with zero SQLite pollution or
    // active_cancels race. `slot_guard` ensures cancel-safety if this future is dropped or panics.
    if let Err(msg) = state
        .hub
        .register_turn(
            &sess.session_id,
            &identity.user.id,
            sess.team_workspace_id.clone(),
            slot_handle.clone(),
        )
        .await
    {
        return Err(RpcError::conflict(msg));
    }
    let mut slot_guard =
        TurnSlotClear::new(state.clone(), sess.session_id.clone(), turn_id.clone());

    if p.permission_profile.is_some() {
        let _ = state
            .store
            .update_session_permission(&sess.session_id, perm);
    }
    let session_effort = p
        .effort
        .as_deref()
        .or(sess.effort.as_deref())
        .filter(|&level| level != "default");
    if p.model.is_some() || p.effort.is_some() {
        state
            .store
            .update_session_model(&sess.session_id, p.model.as_deref(), session_effort)
            .map_err(map_store_err)?;
    }

    let history = match state.store.list_active_branch_messages(&sess.session_id) {
        Ok(h) => h,
        Err(err) => {
            state.hub.finish_turn(&sess.session_id, &turn_id).await;
            slot_guard.disarm();
            return Err(map_store_err(err));
        }
    };

    // Best-effort pre-turn workspace filesystem checkpoint for rollback/branch recovery.
    // StrictSources turns only mount read-only `notebook_retrieve`, so they cannot write files.
    let is_strict_sources = notebook
        .as_ref()
        .is_some_and(|nb| nb.grounding_mode == octos_ui_protocol::GroundingMode::StrictSources);
    let capture_checkpoint =
        voice.is_none() && perm != PermissionProfile::ReadOnly && !is_strict_sources;
    if capture_checkpoint {
        let state_chk = state.clone();
        let sid_chk = sess.session_id.clone();
        let ws_chk = std::path::PathBuf::from(&sess.workspace_root);
        let tid_chk = turn_id.clone();
        let label_chk = p.input.clone();
        let _ = tokio::task::spawn_blocking(move || {
            state_chk
                .checkpoints
                .capture_before_turn(&sid_chk, &ws_chk, &tid_chk, &label_chk)
        })
        .await;
    }

    // Persist user message after holding the exclusive turn slot.
    if let Err(err) = state.store.append_message(
        &sess.session_id,
        Some(&turn_id),
        "user",
        &p.input,
        None,
        &[],
        &p.media,
        None,
    ) {
        state.hub.finish_turn(&sess.session_id, &turn_id).await;
        slot_guard.disarm();
        return Err(map_store_err(err));
    }

    // Automatically name sessions that still carry the default placeholder title
    // so the sidebar shows an immediate provisional title, then refine accurately
    // with a lightweight ephemeral LLM call when the turn completes.
    let active_source_titles: Vec<String> = state
        .store
        .list_notebook_sources(&sess.session_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.selected)
        .map(|s| s.title)
        .collect();
    let prior_user_prompts: Vec<String> = history
        .iter()
        .filter(|m| m.role == "user" && !m.content.trim().is_empty())
        .map(|m| m.content.clone())
        .collect();
    let auto_title_provisional = if crate::session_title::is_placeholder_title(&sess.title) {
        let attachment_names: Vec<String> = p.media.iter().map(|m| m.filename.clone()).collect();
        if let Some(provisional) = crate::session_title::derive_title_from_turn_start(
            &p.input,
            &active_source_titles,
            &attachment_names,
        ) {
            let _ = state
                .store
                .update_session_title(&sess.session_id, &provisional);
            state.hub.emit_session_event(
                &sess.session_id,
                Some(&turn_id),
                events::SESSION_TITLE_UPDATED,
                json!({ "session_id": sess.session_id, "title": provisional }),
            );
            Some(provisional)
        } else {
            Some(sess.title.clone())
        }
    } else if prior_user_prompts.len() == 1
        && crate::session_title::derive_title_from_turn_start(
            &prior_user_prompts[0],
            &active_source_titles,
            &[],
        )
        .as_deref()
            == Some(sess.title.as_str())
    {
        // Turn 1 stayed at its raw provisional title (e.g. LLM title call skipped
        // or timed out); allow Turn 2 to refine without ever overriding a manual rename.
        Some(sess.title.clone())
    } else {
        None
    };
    let mut auto_title_prompts = prior_user_prompts;
    auto_title_prompts.push(p.input.clone());

    match crate::notebook::maybe_short_circuit_empty_strict(
        state,
        &sess.session_id,
        &turn_id,
        notebook.as_ref(),
    ) {
        Ok(true) => {
            state.hub.finish_turn(&sess.session_id, &turn_id).await;
            slot_guard.disarm();
            return Ok(TurnStartResult {
                turn_id,
                session_id: sess.session_id,
            });
        }
        Ok(false) => {}
        Err(err) => {
            state.hub.finish_turn(&sess.session_id, &turn_id).await;
            slot_guard.disarm();
            return Err(err);
        }
    }

    let (profile, routes) = match state.store.profile_llm_settings(&sess.profile_id) {
        Ok(settings) => settings,
        Err(err) => {
            state.hub.finish_turn(&sess.session_id, &turn_id).await;
            slot_guard.disarm();
            return Err(map_store_err(err));
        }
    };
    let model = p
        .model
        .or(sess.model.clone())
        .or_else(|| profile.as_ref().and_then(|pr| pr.default_model.clone()));
    let mut routes = routes.into_iter();
    let llm_route = routes.next();
    let fallback_routes = routes.collect();
    let effective_model = model.as_deref().or_else(|| {
        llm_route
            .as_ref()
            .and_then(|r| r.config.models.first().map(String::as_str))
    });
    let effort = session_effort
        .map(str::to_owned)
        .or_else(|| profile.as_ref().and_then(|pr| pr.default_effort.clone()))
        .or_else(|| {
            effective_model
                .and_then(octos_llm::default_effort_for_model)
                .map(|e| match e {
                    octos_llm::Effort::Off => "off",
                    octos_llm::Effort::Low => "low",
                    octos_llm::Effort::Medium => "medium",
                    octos_llm::Effort::High => "high",
                    octos_llm::Effort::Max => "max",
                })
                .map(str::to_owned)
        });
    let allow_private = allow_private_urls(state.config.solo_mode);
    let raw_mcp_connectors: Vec<_> = state
        .store
        .list_mcp_connectors(&sess.profile_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| {
            c.enabled
                && match &c.transport {
                    McpTransport::Stdio { .. } => state.config.solo_mode || identity.is_admin(),
                    McpTransport::Http { url, .. } => {
                        validate_http_url_static(url, allow_private).is_ok()
                    }
                }
        })
        .collect();
    let mcp_connectors = state
        .mcp_oauth
        .resolve_connectors_with_oauth(&state.store, raw_mcp_connectors, allow_private)
        .await;

    let approval_scopes: Vec<String> = match state.store.list_approval_scopes(&sess.session_id) {
        Ok(scopes) => scopes.into_iter().map(|s| s.scope).collect(),
        Err(err) => {
            state.hub.finish_turn(&sess.session_id, &turn_id).await;
            slot_guard.disarm();
            return Err(map_store_err(err));
        }
    };

    let followup_input = p.input.clone();
    let followup_route = llm_route.clone();
    let followup_model = model.clone();
    let (ev_tx, mut ev_rx) = mpsc::channel::<TurnEvent>(128);
    let mut req = TurnRequest {
        session_id: sess.session_id.clone(),
        turn_id: turn_id.clone(),
        workspace_root: sess.workspace_root.clone(),
        input: p.input,
        media: p.media,
        actor_user_id: Some(identity.user.id.clone()),
        actor_is_admin: identity.is_admin(),
        history,
        permission_profile: perm,
        approval_scopes,
        allow_saved_approval_scopes: true,
        allow_user_questions: true,
        allow_web_tools: true,
        allow_goal_tools: voice.is_none(),
        model,
        effort,
        llm_route,
        fallback_routes,
        mcp_connectors,
        notebook,
    };

    if let Some(call) = &voice {
        call.configure(&mut req, &mut slot_handle);
    }

    let turn_started_at = std::time::SystemTime::now();
    let backend_handle = match state
        .backend
        .start_turn_with_handle(req, ev_tx, slot_handle.clone())
        .await
    {
        Ok(h) => h,
        Err(err) => {
            state.hub.finish_turn(&sess.session_id, &turn_id).await;
            slot_guard.disarm();
            return Err(map_store_err(err));
        }
    };

    // Pump TurnEvents -> WebSocket notifications + SQLite assistant message persistence.
    let st = state.clone();
    let sess_for_pump = sess.clone();
    let sid = sess.session_id.clone();
    let tid = turn_id.clone();
    tokio::spawn(async move {
        let mut slot_guard = slot_guard;
        let mut streamed_text = String::new();
        let mut streamed_reasoning = String::new();
        let mut turn_deliverables: Vec<octos_ui_protocol::MediaAttachment> = Vec::new();
        let mut completed = false;
        let mut saw_model_activity = false;
        let close_input = || {
            if let Some(input) = slot_handle.input.get() {
                let inputs = input.close();
                if !inputs.is_empty() {
                    let reason = if slot_handle.is_cancelled() {
                        "interrupted"
                    } else {
                        "turn_ended"
                    };
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TURN_STEER_DROPPED,
                        json!({ "inputs": inputs, "reason": reason }),
                    );
                }
            }
        };
        let mut forwarded_cancel = slot_handle.is_cancelled();
        if forwarded_cancel {
            backend_handle.cancel();
        }

        loop {
            let ev = tokio::select! {
                ev = ev_rx.recv() => match ev {
                    Some(ev) => ev,
                    None => break,
                },
                _ = slot_handle.cancelled(), if !forwarded_cancel => {
                    forwarded_cancel = true;
                    backend_handle.cancel();
                    continue;
                }
            };
            if let Some(call) = &voice {
                if let TurnEvent::ApprovalRequested(request) = &ev {
                    let decision = call.approval(&request.tool_name);
                    let _ = st
                        .backend
                        .respond_approval(&sid, &request.request_id, decision)
                        .await;
                    continue;
                }
                call.forward(&ev).await;
            }
            match ev {
                TurnEvent::Started => {
                    st.hub
                        .emit_session_event(&sid, Some(&tid), events::TURN_STARTED, json!({}));
                }
                TurnEvent::SteerApplied { text } => {
                    // Finish any text already shown before the new user message.
                    // Tool records and usage belong to the turn's terminal reply.
                    let partial = std::mem::take(&mut streamed_text);
                    for (role, content) in [("assistant", &partial), ("user", &text)] {
                        if !content.trim().is_empty()
                            && let Err(err) = st.store.append_message(
                                &sid,
                                Some(&tid),
                                role,
                                content,
                                None,
                                &[],
                                &[],
                                None,
                            )
                        {
                            st.hub.emit_session_event(
                                &sid, Some(&tid), events::WARNING,
                                json!({ "message": format!("Could not save {role} message: {err}") }),
                            );
                        }
                    }
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TURN_STEER_APPLIED,
                        json!({ "text": text }),
                    );
                }
                TurnEvent::FollowUpApplied { text } => {
                    let partial = std::mem::take(&mut streamed_text);
                    for (role, content) in [("assistant", &partial), ("user", &text)] {
                        if !content.trim().is_empty()
                            && let Err(err) = st.store.append_message(
                                &sid,
                                Some(&tid),
                                role,
                                content,
                                None,
                                &[],
                                &[],
                                None,
                            )
                        {
                            st.hub.emit_session_event(
                                &sid, Some(&tid), events::WARNING,
                                json!({ "message": format!("Could not save {role} message: {err}") }),
                            );
                        }
                    }
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TURN_FOLLOW_UP_APPLIED,
                        json!({ "text": text }),
                    );
                }
                TurnEvent::DraftReset {
                    text_bytes,
                    reasoning_bytes,
                } => {
                    crate::backend::discard_draft_tail(&mut streamed_text, text_bytes);
                    crate::backend::discard_draft_tail(&mut streamed_reasoning, reasoning_bytes);
                }
                TurnEvent::MessageDelta { delta } => {
                    if !saw_model_activity {
                        saw_model_activity = true;
                        st.hub.record_model_activity(&sid).await;
                    }
                    streamed_text.push_str(&delta);
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::MESSAGE_DELTA,
                        json!({ "delta": delta }),
                    );
                }
                TurnEvent::ReasoningDelta { delta } => {
                    if !saw_model_activity {
                        saw_model_activity = true;
                        st.hub.record_model_activity(&sid).await;
                    }
                    streamed_reasoning.push_str(&delta);
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::MESSAGE_REASONING_DELTA,
                        json!({ "delta": delta }),
                    );
                }
                TurnEvent::ToolStarted {
                    tool_call_id,
                    name,
                    arguments,
                } => {
                    saw_model_activity = true;
                    st.hub
                        .record_tool_started(&sid, &tool_call_id, &name, &arguments)
                        .await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TOOL_STARTED,
                        json!({ "tool_call_id": tool_call_id, "name": name, "arguments": arguments }),
                    );
                }
                TurnEvent::ToolProgress {
                    tool_call_id,
                    output,
                } => {
                    saw_model_activity = true;
                    st.hub
                        .record_tool_progress(&sid, &tool_call_id, &output)
                        .await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TOOL_PROGRESS,
                        json!({ "tool_call_id": tool_call_id, "output": output }),
                    );
                }
                TurnEvent::ToolCompleted {
                    tool_call_id,
                    name,
                    output,
                    is_error,
                } => {
                    saw_model_activity = true;
                    st.hub
                        .record_tool_completed(&sid, &tool_call_id, &name, &output, is_error)
                        .await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TOOL_COMPLETED,
                        json!({
                            "tool_call_id": tool_call_id,
                            "name": name,
                            "output": output,
                            "is_error": is_error,
                        }),
                    );
                }
                TurnEvent::ApprovalRequested(approval) => {
                    let payload = serde_json::to_value(&approval).unwrap_or(json!({}));
                    st.hub.push_pending_approval(approval).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::APPROVAL_REQUESTED,
                        payload,
                    );
                }
                TurnEvent::ApprovalAutoResolved { request_id, scope } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::APPROVAL_AUTO_RESOLVED,
                        json!({ "request_id": request_id, "scope": scope }),
                    );
                }
                TurnEvent::ApprovalDecided {
                    request_id,
                    decision,
                } => {
                    st.hub.resolve_pending_approval(&sid, &request_id).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::APPROVAL_DECIDED,
                        json!({ "request_id": request_id, "decision": decision }),
                    );
                }
                TurnEvent::ApprovalCancelled { request_id } => {
                    st.hub.resolve_pending_approval(&sid, &request_id).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::APPROVAL_CANCELLED,
                        json!({ "request_id": request_id }),
                    );
                }
                TurnEvent::UserQuestionRequested(q) => {
                    let payload = serde_json::to_value(&q).unwrap_or(json!({}));
                    st.hub.push_pending_question(q).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::USER_QUESTION_REQUESTED,
                        payload,
                    );
                }
                TurnEvent::UserQuestionAnswered {
                    request_id,
                    answers,
                } => {
                    st.hub.resolve_pending_question(&sid, &request_id).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::USER_QUESTION_ANSWERED,
                        json!({ "request_id": request_id, "answers": answers }),
                    );
                }
                TurnEvent::UserQuestionCancelled { request_id } => {
                    st.hub.resolve_pending_question(&sid, &request_id).await;
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::USER_QUESTION_CANCELLED,
                        json!({ "request_id": request_id }),
                    );
                }
                TurnEvent::FileAttached {
                    handle,
                    filename,
                    mime_type,
                } => {
                    let resolved_deliverable =
                        crate::notebook_ingest::workspace_relative_deliverable(
                            Path::new(&sess_for_pump.workspace_root),
                            &handle,
                        );
                    let size_bytes = resolved_deliverable
                        .as_ref()
                        .and_then(|(_, abs)| std::fs::metadata(abs).ok().map(|m| m.len()));
                    let deliverable_ref =
                        resolved_deliverable.map(|(rel, _)| rel).unwrap_or(handle);
                    if !deliverable_ref.is_empty()
                        && !turn_deliverables
                            .iter()
                            .any(|item| item.handle == deliverable_ref)
                    {
                        turn_deliverables.push(octos_ui_protocol::MediaAttachment {
                            handle: deliverable_ref.clone(),
                            filename: filename.clone(),
                            mime_type: mime_type.clone(),
                            size_bytes,
                        });
                    }
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::FILE_ATTACHED,
                        json!({
                            "handle": deliverable_ref,
                            "path": deliverable_ref,
                            "filename": filename,
                            "mime_type": mime_type,
                            "size_bytes": size_bytes,
                        }),
                    );
                }
                TurnEvent::PlanUpdated { steps } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::PLAN_UPDATED,
                        json!({ "steps": steps }),
                    );
                }
                TurnEvent::ProgressUpdated { message, percent } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::PROGRESS_UPDATED,
                        json!({ "message": message, "percent": percent }),
                    );
                }
                TurnEvent::Warning { message } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::WARNING,
                        json!({ "message": message }),
                    );
                }
                TurnEvent::ModelResponse {
                    iteration,
                    stop_reason,
                    tool_calls,
                    usage,
                } => {
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::MODEL_RESPONSE,
                        json!({
                            "iteration": iteration,
                            "stop_reason": stop_reason,
                            "tool_calls": tool_calls,
                            "usage": usage,
                        }),
                    );
                }
                TurnEvent::Completed {
                    content,
                    reasoning,
                    tool_calls,
                    citations,
                    usage,
                } => {
                    completed = true;
                    close_input();
                    if capture_checkpoint {
                        let st_f = st.clone();
                        let sid_f = sid.clone();
                        let tid_f = tid.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            st_f.checkpoints.finalize_turn(&sid_f, &tid_f);
                        })
                        .await;
                    }
                    let final_text = if content.is_empty() {
                        streamed_text.clone()
                    } else {
                        content
                    };
                    let final_reasoning = reasoning.or_else(|| {
                        if streamed_reasoning.is_empty() {
                            None
                        } else {
                            Some(streamed_reasoning.clone())
                        }
                    });
                    // The preview is available at delivery. Index the finished
                    // version once, after any remaining tool edits in this turn.
                    let root = Path::new(&sess_for_pump.workspace_root);
                    for item in &mut turn_deliverables {
                        if let Some((_, path)) =
                            crate::notebook_ingest::workspace_relative_deliverable(
                                root,
                                &item.handle,
                            )
                        {
                            item.size_bytes = std::fs::metadata(path).ok().map(|meta| meta.len());
                            auto_import_deliverable_to_notebook(&st, &sess_for_pump, &item.handle)
                                .await;
                        }
                    }
                    append_discovered_deliverables(
                        &st,
                        &sid,
                        &tid,
                        root,
                        &final_text,
                        &tool_calls,
                        turn_started_at,
                        &mut turn_deliverables,
                    );
                    let saved = st
                        .store
                        .append_message_with_citations(octos_store::NewMessage {
                            session_id: &sid,
                            turn_id: Some(&tid),
                            role: "assistant",
                            content: &final_text,
                            reasoning: final_reasoning.as_deref(),
                            tool_calls: &tool_calls,
                            media: &turn_deliverables,
                            usage: usage.as_ref(),
                            citations: &citations,
                        });
                    match saved {
                        Ok(_) => {
                            if let Some(call) = &voice {
                                call.generated(&final_text, Ok(())).await;
                            }
                        }
                        Err(err) => {
                            if let Some(call) = &voice {
                                call.generated(&final_text, Err(err)).await;
                            }
                            st.report_unsaved_reply(&sid, &tid, usage.as_ref());
                            break;
                        }
                    }
                    let deliverable_handles: Vec<String> = turn_deliverables
                        .iter()
                        .map(|item| item.handle.clone())
                        .collect();
                    let mut done_payload = json!({ "usage": usage, "citations": citations });
                    if !deliverable_handles.is_empty() {
                        done_payload["media"] = json!(deliverable_handles);
                    }
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TURN_COMPLETED,
                        done_payload,
                    );
                    // Refine the auto-generated provisional title asynchronously using a
                    // fast ephemeral LLM call so titles accurately reflect the topic rather
                    // than opening caveats or truncated prompts, while never overwriting a
                    // title the user manually renamed.
                    if voice.is_none()
                        && let Some(expected_title) = auto_title_provisional.clone()
                        && followup_route.is_some()
                        && final_text.trim().chars().count() >= 20
                    {
                        let st_t = st.clone();
                        let sid_t = sid.clone();
                        let tid_t = tid.clone();
                        let route_t = followup_route.clone();
                        let model_t = followup_model.clone();
                        let prompts_t = auto_title_prompts.clone();
                        let sources_t = active_source_titles.clone();
                        let reply_t = final_text.clone();
                        let deliverables_t = deliverable_handles.clone();
                        tokio::spawn(async move {
                            let Some(refined) = crate::harness_backend::generate_session_title(
                                route_t.as_ref(),
                                model_t.as_deref(),
                                allow_private,
                                &prompts_t,
                                &reply_t,
                                &sources_t,
                                &deliverables_t,
                            )
                            .await
                            else {
                                return;
                            };
                            if let Ok(Some(current)) = st_t.store.get_session(&sid_t)
                                && (current.title == expected_title
                                    || crate::session_title::is_placeholder_title(&current.title))
                                && st_t
                                    .store
                                    .update_session_title_preserving_time(&sid_t, &refined)
                                    .unwrap_or(false)
                            {
                                st_t.hub.emit_session_event(
                                    &sid_t,
                                    Some(&tid_t),
                                    events::SESSION_TITLE_UPDATED,
                                    json!({ "session_id": sid_t, "title": refined }),
                                );
                            }
                        });
                    }
                    if voice.is_none()
                        && followup_route.is_some()
                        && final_text.trim().chars().count() >= 40
                    {
                        let st_f = st.clone();
                        let sid_f = sid.clone();
                        let tid_f = tid.clone();
                        let route_f = followup_route.clone();
                        let model_f = followup_model.clone();
                        let input_f = followup_input.clone();
                        let reply_f = final_text.clone();
                        tokio::spawn(async move {
                            let Some(suggestion) =
                                crate::harness_backend::generate_followup_suggestion(
                                    route_f.as_ref(),
                                    model_f.as_deref(),
                                    allow_private,
                                    &input_f,
                                    &reply_f,
                                    &deliverable_handles,
                                )
                                .await
                            else {
                                return;
                            };
                            if st_f.hub.turn_state(&sid_f).await.active_turn_id.is_some() {
                                return;
                            }
                            st_f.hub.emit_session_event(
                                &sid_f,
                                Some(&tid_f),
                                events::TURN_FOLLOWUP_SUGGESTED,
                                json!({
                                    "turn_id": tid_f,
                                    "suggestion": suggestion,
                                }),
                            );
                        });
                    }
                    break;
                }
                TurnEvent::Error {
                    message,
                    tool_calls,
                    usage,
                } => {
                    completed = true;
                    close_input();
                    if capture_checkpoint {
                        let st_f = st.clone();
                        let sid_f = sid.clone();
                        let tid_f = tid.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            st_f.checkpoints.finalize_turn(&sid_f, &tid_f);
                        })
                        .await;
                    }
                    let root = Path::new(&sess_for_pump.workspace_root);
                    for item in &mut turn_deliverables {
                        if let Some((_, path)) =
                            crate::notebook_ingest::workspace_relative_deliverable(
                                root,
                                &item.handle,
                            )
                        {
                            item.size_bytes = std::fs::metadata(path).ok().map(|meta| meta.len());
                        }
                    }
                    append_discovered_deliverables(
                        &st,
                        &sid,
                        &tid,
                        root,
                        &streamed_text,
                        &tool_calls,
                        turn_started_at,
                        &mut turn_deliverables,
                    );
                    let has_partial = !tool_calls.is_empty()
                        || !streamed_text.trim().is_empty()
                        || !streamed_reasoning.trim().is_empty()
                        || !turn_deliverables.is_empty();
                    if has_partial {
                        let partial_reasoning = if streamed_reasoning.is_empty() {
                            None
                        } else {
                            Some(streamed_reasoning.as_str())
                        };
                        let _ = st.store.append_message(
                            &sid,
                            Some(&tid),
                            "assistant",
                            &streamed_text,
                            partial_reasoning,
                            &tool_calls,
                            &turn_deliverables,
                            usage.as_ref(),
                        );
                    }
                    let error_text = if message.trim().is_empty() {
                        "turn failed"
                    } else {
                        message.as_str()
                    };
                    let _ = st.store.append_message(
                        &sid,
                        Some(&tid),
                        "error",
                        error_text,
                        None,
                        &[],
                        &[],
                        if has_partial { None } else { usage.as_ref() },
                    );
                    st.hub.emit_session_event(
                        &sid,
                        Some(&tid),
                        events::TURN_ERROR,
                        json!({ "message": message, "usage": usage }),
                    );
                    break;
                }
            }
        }

        if !completed {
            close_input();
            if capture_checkpoint {
                let st_f = st.clone();
                let sid_f = sid.clone();
                let tid_f = tid.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    st_f.checkpoints.finalize_turn(&sid_f, &tid_f);
                })
                .await;
            }
            let _ = st.store.append_message(
                &sid,
                Some(&tid),
                "error",
                "turn stream ended unexpectedly",
                None,
                &[],
                &turn_deliverables,
                None,
            );
            st.hub.emit_session_event(
                &sid,
                Some(&tid),
                events::TURN_ERROR,
                json!({ "message": "turn stream ended unexpectedly" }),
            );
        }
        st.hub.finish_turn(&sid, &tid).await;
        slot_guard.disarm();
        // Closing the voice event stream also signals that the slot is free.
        drop(voice);
    });

    Ok(TurnStartResult {
        session_id: sess.session_id,
        turn_id,
    })
}

#[allow(clippy::too_many_arguments)]
fn append_discovered_deliverables(
    st: &Arc<AppState>,
    sid: &str,
    tid: &str,
    root: &Path,
    text: &str,
    tool_calls: &[octos_ui_protocol::ToolCallRecord],
    turn_started_at: std::time::SystemTime,
    turn_deliverables: &mut Vec<octos_ui_protocol::MediaAttachment>,
) {
    for (rel, abs) in collect_turn_deliverables(root, text, tool_calls, turn_started_at) {
        if turn_deliverables.iter().any(|item| item.handle == rel) {
            continue;
        }
        let filename = abs
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&rel)
            .to_string();
        let ext = abs
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let mime_type = if ext.is_empty() {
            None
        } else {
            Some(crate::notebook_chunk::guess_mime(&ext).to_string())
        };
        let size_bytes = std::fs::metadata(&abs).ok().map(|m| m.len());
        st.hub.emit_session_event(
            sid,
            Some(tid),
            events::FILE_ATTACHED,
            json!({
                "handle": rel,
                "path": rel,
                "filename": filename,
                "mime_type": mime_type,
                "size_bytes": size_bytes,
            }),
        );
        turn_deliverables.push(octos_ui_protocol::MediaAttachment {
            handle: rel,
            filename,
            mime_type,
            size_bytes,
        });
    }
}

/// Discover user-facing deliverable files (`.html`, `.md`, `.pdf`, `.svg`, images,
/// Office docs, audio/video) written during this turn either by `write_file`/`edit_file`
/// or by scripts and explicitly referenced in the final reply.
pub(super) fn collect_turn_deliverables(
    workspace_root: &Path,
    reply: &str,
    tool_calls: &[octos_ui_protocol::ToolCallRecord],
    turn_started_at: std::time::SystemTime,
) -> Vec<(String, std::path::PathBuf)> {
    const MAX_DIR_HINTS: usize = 16;
    const MAX_DISCOVERED_DELIVERABLES: usize = 32;

    let canon_root = workspace_root.canonicalize().ok();
    let mut found: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut push_if_deliverable = |raw: &str, require_recent: bool, skip_scratch: bool| -> bool {
        if found.len() >= MAX_DISCOVERED_DELIVERABLES {
            return false;
        }
        let Some((rel, abs)) =
            crate::notebook_ingest::workspace_relative_deliverable(workspace_root, raw)
        else {
            return false;
        };
        if skip_scratch && is_auto_harvest_scratch(&rel) {
            return false;
        }
        let ext = abs
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !crate::notebook_ingest::is_previewable_deliverable_ext(&ext) {
            return false;
        }
        if require_recent {
            let cutoff = turn_started_at
                .checked_sub(std::time::Duration::from_secs(2))
                .unwrap_or(std::time::UNIX_EPOCH);
            let Ok(meta) = std::fs::metadata(&abs) else {
                return false;
            };
            let Ok(mtime) = meta.modified() else {
                return false;
            };
            if mtime < cutoff {
                return false;
            }
        }
        if !found.iter().any(|(existing, _)| existing == &rel) {
            found.push((rel, abs));
        }
        true
    };

    let mut dir_hints: Vec<String> = Vec::new();
    let mut add_dir_hint = |raw: &str| {
        if dir_hints.len() >= MAX_DIR_HINTS {
            return;
        }
        if let Some(ref root) = canon_root
            && let Some(rel_dir) = workspace_relative_dir_with_canon(root, raw)
            && !dir_hints.iter().any(|d| d == &rel_dir)
        {
            dir_hints.push(rel_dir);
        }
    };

    for call in tool_calls {
        if call.is_error {
            continue;
        }
        if matches!(call.name.as_str(), "write_file" | "edit_file") {
            for key in ["path", "file_path", "filepath", "filePath", "file"] {
                if let Some(p) = call.arguments.get(key).and_then(Value::as_str) {
                    push_if_deliverable(p, false, false);
                    break;
                }
            }
        } else if call.name.starts_with("mcp__") {
            let mut mcp_paths = Vec::new();
            collect_mcp_write_paths(&call.arguments, &mut mcp_paths);
            for raw in mcp_paths {
                push_if_deliverable(&raw, true, true);
                if let Some(parent) = Path::new(&raw).parent().and_then(Path::to_str)
                    && !parent.is_empty()
                {
                    add_dir_hint(parent);
                }
            }
        }
    }

    let reply_tokens: Vec<&str> = reply
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '`' | '\''
                        | '"'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '<'
                        | '>'
                        | ','
                        | ';'
                        | '*'
                        | '|'
                        | '（'
                        | '）'
                        | '，'
                        | '。'
                        | '：'
                        | '；'
                        | '、'
                        | '「'
                        | '」'
                        | '『'
                        | '』'
                )
        })
        .map(|token| token.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?')))
        .filter(|candidate| {
            !candidate.is_empty()
                && !candidate.starts_with("http://")
                && !candidate.starts_with("https://")
        })
        .collect();

    for candidate in &reply_tokens {
        add_dir_hint(candidate);
    }

    for candidate in &reply_tokens {
        if !candidate.contains('.') {
            continue;
        }
        if push_if_deliverable(candidate, true, false) {
            continue;
        }
        // When prose names an output directory once (e.g. `pro-launch/`) and lists bare
        // filenames in a table (e.g. `motion-intro.mp4`), resolve against recent files there.
        if !candidate.contains('/') && !candidate.contains('\\') {
            for dir in &dir_hints {
                let joined = format!("{dir}/{candidate}");
                if push_if_deliverable(&joined, true, false) {
                    break;
                }
            }
        }
    }

    // When a turn delivers a primary document/presentation/media artifact (e.g. `output/deck.pptx`),
    // suppress intermediate QA render images living under `work/` or `_qa/` so they do not
    // crowd out the real deliverable.
    let has_primary_deliverable = found.iter().any(|(rel, _)| is_primary_deliverable(rel));
    if has_primary_deliverable {
        found.retain(|(rel, _)| !is_work_intermediate_image(rel));
    }
    found.sort_by_key(|(rel, _)| deliverable_display_rank(rel));

    found
}

fn workspace_relative_dir_with_canon(canon_root: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
        return None;
    }
    let p = Path::new(trimmed);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        canon_root.join(trimmed)
    };
    let canon = candidate.canonicalize().ok()?;
    if !canon.is_dir() || !canon.starts_with(canon_root) {
        return None;
    }
    let rel = canon
        .strip_prefix(canon_root)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    if rel.is_empty() || rel.starts_with('.') {
        return None;
    }
    Some(rel)
}

fn collect_mcp_write_paths(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(op) = map
                .get("tool")
                .or_else(|| map.get("id"))
                .or_else(|| map.get("command"))
                .and_then(Value::as_str)
            {
                let lower = op.to_ascii_lowercase();
                if lower.contains("open")
                    || lower.contains("import")
                    || lower.contains("inspect")
                    || lower.starts_with("read")
                {
                    return;
                }
            }
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "open" | "input" | "inputs" | "import" | "source" | "sources" | "template"
                ) {
                    continue;
                }
                if matches!(
                    k.as_str(),
                    "path"
                        | "output"
                        | "outputPath"
                        | "output_path"
                        | "save"
                        | "savePath"
                        | "dest"
                        | "file"
                        | "filePath"
                        | "export_pdf"
                        | "export_idml"
                        | "export_png"
                ) {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        out.push(s.to_string());
                    }
                } else if matches!(k.as_str(), "params" | "args" | "steps") {
                    collect_mcp_write_paths(v, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_mcp_write_paths(item, out);
            }
        }
        _ => {}
    }
}

fn is_auto_harvest_scratch(rel: &str) -> bool {
    if is_work_dir_path(rel) {
        return true;
    }
    for seg in rel.split('/') {
        if seg.starts_with('_')
            || matches!(seg, "stems" | "Audio Files" | "Backups" | "tmp" | "temp")
        {
            return true;
        }
    }
    false
}

fn rel_ext(rel: &str) -> String {
    Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

fn is_work_dir_path(rel: &str) -> bool {
    let trimmed = rel.trim_start_matches("./");
    trimmed.split('/').any(|seg| {
        matches!(
            seg,
            "work" | "_work" | "_qa" | "_test" | "_tmp" | "stems" | "Audio Files" | "Backups"
        )
    })
}

fn is_primary_deliverable(rel: &str) -> bool {
    if is_work_dir_path(rel) {
        return false;
    }
    matches!(
        rel_ext(rel).as_str(),
        "pptx"
            | "html"
            | "htm"
            | "pdf"
            | "docx"
            | "xlsx"
            | "designcraft"
            | "idml"
            | "md"
            | "markdown"
            | "mp4"
            | "webm"
            | "wav"
            | "mp3"
    )
}

fn is_work_intermediate_image(rel: &str) -> bool {
    is_work_dir_path(rel)
        && matches!(
            rel_ext(rel).as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "gif"
        )
}

fn deliverable_display_rank(rel: &str) -> u8 {
    match rel_ext(rel).as_str() {
        "pptx" | "pdf" | "designcraft" | "idml" => 0,
        "html" | "htm" => 1,
        "docx" | "xlsx" => 2,
        "md" | "markdown" | "csv" => 3,
        "mp4" | "webm" | "mp3" | "wav" | "m4a" | "ogg" => 4,
        _ => 5,
    }
}

pub(super) async fn auto_import_deliverable_to_notebook(
    state: &Arc<AppState>,
    sess: &SessionSummary,
    raw_path: &str,
) {
    let ingested = match crate::notebook_ingest::ingest_workspace_deliverable(sess, raw_path).await
    {
        Ok(Some(pair)) => pair,
        Ok(None) => return,
        Err(err) => {
            tracing::warn!(
                session_id = %sess.session_id,
                path = %raw_path,
                error = %err.message,
                "auto-import of workflow deliverable into notebook sources skipped"
            );
            return;
        }
    };
    let (rel_path, doc) = ingested;
    let existing = state
        .store
        .list_notebook_sources(&sess.session_id)
        .ok()
        .and_then(|sources| {
            sources.into_iter().find(|s| {
                s.kind == octos_ui_protocol::NotebookSourceKind::WorkspaceFile
                    && s.workspace_path.as_deref() == Some(rel_path.as_str())
            })
        });
    let result = if let Some(prev) = existing {
        state
            .store
            .replace_notebook_source_content(
                &sess.session_id,
                &prev.id,
                &doc.title,
                doc.word_count,
                &doc.chunks,
            )
            .map(|opt| opt.map(|source| ("updated", source)))
    } else {
        state
            .store
            .create_notebook_source(
                octos_store::NewNotebookSource {
                    session_id: sess.session_id.clone(),
                    title: doc.title,
                    kind: octos_ui_protocol::NotebookSourceKind::WorkspaceFile,
                    status: octos_ui_protocol::NotebookSourceStatus::Ready,
                    selected: true,
                    mime_type: doc.mime_type,
                    file_handle: None,
                    workspace_path: Some(rel_path.clone()),
                    source_url: None,
                    sensitivity_label: None,
                    page_count: doc.page_count,
                    word_count: doc.word_count,
                    error_message: None,
                },
                &doc.chunks,
            )
            .map(|source| Some(("added", source)))
    };
    match result {
        Ok(Some((action, source))) => {
            state.hub.emit_session_event(
                &sess.session_id,
                None,
                events::NOTEBOOK_SOURCE_UPDATED,
                json!({ "action": action, "source": source }),
            );
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                session_id = %sess.session_id,
                path = %rel_path,
                error = %err,
                "failed to persist auto-imported deliverable notebook source"
            );
        }
    }
}
