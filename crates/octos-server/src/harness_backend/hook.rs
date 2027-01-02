use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use chrono::Utc;
use octos_harness::{
    ApprovalSink, CancellationToken, Hook, McpConfig, McpManager, Message as HarnessMessage,
    QuestionSink, Role as HarnessRole, ToolCall as HarnessToolCall, TurnEvent as HarnessEvent,
    UserQuestion as HarnessUserQuestion,
};
use octos_ui_protocol::{
    ApprovalDecision, McpConnectorConfig, McpTransport, MessageRecord, PendingApproval,
    PendingUserQuestion, PlanStep, ToolCallRecord, TurnUsage, UserQuestionItem,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::{
    LatestOaspTelemetry, OaspStateMap, PendingApprovalMap, PendingQuestionMap, SessionAllowedMap,
};
use crate::backend::TurnEvent;

/// The history a session resumes with, from the messages stored for it.
pub fn convert_history(records: &[MessageRecord]) -> Vec<HarnessMessage> {
    // A live harness drops unanswered input on failure. Do the same on resume,
    // up to the last visible reply or tool round. Standalone appends have no
    // turn ID and may be interleaved with an interrupted turn.
    let mut failed = HashSet::new();
    let mut unanswered = HashSet::new();
    for m in records.iter().rev() {
        let Some(turn) = m.turn_id.as_deref() else {
            continue;
        };
        match m.role.as_str() {
            "error" => {
                failed.insert(turn);
            }
            "assistant" if !m.content.trim().is_empty() || !m.tool_calls.is_empty() => {
                failed.remove(turn);
            }
            "user" if failed.contains(turn) => {
                unanswered.insert(m.seq);
            }
            _ => {}
        }
    }
    let mut out: Vec<HarnessMessage> = Vec::new();
    for m in records {
        if unanswered.contains(&m.seq) {
            continue;
        }
        match m.role.as_str() {
            "user" => {
                if !m.content.trim().is_empty() {
                    let merge_into_prev = out.last().is_some_and(|prev| {
                        prev.role == HarnessRole::User
                            && !prev
                                .blocks
                                .iter()
                                .any(|b| matches!(b, octos_llm::Block::ToolResult { .. }))
                    });
                    if merge_into_prev {
                        if let Some(prev) = out.last_mut() {
                            prev.blocks.push(octos_llm::Block::Text {
                                text: format!("\n\n{}", m.content),
                            });
                        }
                    } else {
                        out.push(HarnessMessage::text(HarnessRole::User, m.content.clone()));
                    }
                }
            }
            "assistant" => {
                let has_text = !m.content.trim().is_empty();
                if !m.tool_calls.is_empty() {
                    let mut calls = Vec::with_capacity(m.tool_calls.len());
                    let mut results = Vec::with_capacity(m.tool_calls.len());
                    for tc in &m.tool_calls {
                        calls.push(octos_llm::Block::ToolCall(HarnessToolCall {
                            id: tc.tool_call_id.clone(),
                            name: tc.name.clone(),
                            arguments: if tc.arguments.is_object() {
                                tc.arguments.clone()
                            } else {
                                serde_json::json!({})
                            },
                            signature: None,
                            invalid_arguments: false,
                        }));
                        let output = tc
                            .output
                            .clone()
                            .unwrap_or_else(|| "tool did not finish before turn failed".into());
                        results.push(octos_llm::Block::ToolResult {
                            id: tc.tool_call_id.clone(),
                            name: tc.name.clone(),
                            content: vec![octos_llm::Block::Text { text: output }],
                            is_error: tc.is_error || tc.output.is_none(),
                        });
                    }
                    out.push(HarnessMessage {
                        role: HarnessRole::Assistant,
                        blocks: calls,
                    });
                    out.push(HarnessMessage {
                        role: HarnessRole::User,
                        blocks: results,
                    });
                }
                if has_text {
                    out.push(HarnessMessage::text(
                        HarnessRole::Assistant,
                        m.content.clone(),
                    ));
                } else if !m.tool_calls.is_empty() {
                    out.push(HarnessMessage::text(
                        HarnessRole::Assistant,
                        "[Previous turn stopped before final response]",
                    ));
                }
            }
            _ => {}
        }
    }
    out
}

pub(super) async fn connect_mcp_connectors(
    connectors: &[McpConnectorConfig],
    workspace: &Path,
    events: &mpsc::UnboundedSender<TurnEvent>,
    allow_private_mcp_urls: bool,
) -> McpManager {
    let enabled: Vec<&McpConnectorConfig> = connectors.iter().filter(|c| c.enabled).collect();
    if enabled.is_empty() {
        return McpManager::default();
    }
    // Connect all enabled MCP servers concurrently so multi-connector startup latency
    // is max(server) rather than sum(servers), then merge deterministically.
    let futs = enabled.into_iter().map(|conn| {
        let name = conn.name.clone();
        let cfg = match &conn.transport {
            McpTransport::Stdio { command, args, env } => McpConfig::Stdio {
                command: command.clone(),
                args: args.clone(),
                env: env.clone(),
                cwd: Some(workspace.to_path_buf()),
            },
            McpTransport::Http { url, headers } => McpConfig::Http {
                url: url.clone(),
                bearer_token_env: None,
                headers: headers.clone(),
            },
        };
        async move {
            let mut single = McpManager::default();
            match single
                .connect_with_policy(&name, cfg, allow_private_mcp_urls)
                .await
            {
                Ok(_) => Ok(single),
                Err(err) => Err((name, err)),
            }
        }
    });
    let mut manager = McpManager::default();
    for outcome in futures::future::join_all(futs).await {
        match outcome {
            Ok(single) => manager.merge(single),
            Err((name, err)) => {
                let _ = events.send(TurnEvent::Warning {
                    message: format!("MCP connector `{name}` failed to connect: {err}"),
                });
            }
        }
    }
    manager
}

/// Reasoning is returned with the completed turn. Track the start of each
/// attempt so a retry removes only the uncommitted tail from both streams.
#[derive(Default)]
pub(super) struct StreamedReply {
    pub(super) reasoning: String,
    pub(super) committed_reasoning: usize,
    pub(super) draft_text_bytes: usize,
}

impl StreamedReply {
    pub(super) fn commit(&mut self) {
        self.committed_reasoning = self.reasoning.len();
        self.draft_text_bytes = 0;
    }

    pub(super) fn discard_draft(&mut self) -> TurnEvent {
        let reasoning_bytes = self.reasoning.len() - self.committed_reasoning;
        self.reasoning.truncate(self.committed_reasoning);
        TurnEvent::DraftReset {
            text_bytes: std::mem::take(&mut self.draft_text_bytes),
            reasoning_bytes,
        }
    }
}

pub(super) struct HarnessHook {
    pub(super) session_id: String,
    pub(super) turn_id: String,
    pub(super) input: Arc<std::sync::OnceLock<octos_harness::PendingInput>>,
    pub(super) events: mpsc::UnboundedSender<TurnEvent>,
    pub(super) pending_approvals: PendingApprovalMap,
    pub(super) pending_questions: PendingQuestionMap,
    pub(super) session_allowed_tools: SessionAllowedMap,
    pub(super) allow_saved_approval_scopes: bool,
    pub(super) allow_user_questions: bool,
    pub(super) cancel: CancellationToken,
    pub(super) reply: StdMutex<StreamedReply>,
    pub(super) tool_calls: StdMutex<Vec<ToolCallRecord>>,
    pub(super) recorded_citations: Option<crate::notebook::RecordedCitations>,
    pub(super) oasp_states: OaspStateMap,
    pub(super) latest_oasp: StdMutex<LatestOaspTelemetry>,
}

#[async_trait]
impl ApprovalSink for HarnessHook {
    async fn approve(&self, call: &HarnessToolCall, workspace: &Path) -> bool {
        let exec_cmd = (call.name == "exec_command")
            .then(|| {
                call.arguments["cmd"]
                    .as_str()
                    .or_else(|| call.arguments["command"].as_str())
            })
            .flatten();
        let matched_scope = if self.allow_saved_approval_scopes {
            let guard = self
                .session_allowed_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.get(&self.session_id).and_then(|set| {
                if set.contains(&call.name) {
                    return Some(call.name.clone());
                }
                if let Some(cmd) = exec_cmd {
                    let rules = octos_harness::ExecPolicyRules::from_approval_scopes(
                        set.iter().map(String::as_str),
                    );
                    if let octos_harness::ExecPolicyDecision::Allow(rule) = rules.evaluate(cmd) {
                        return Some(format!(
                            "{}{rule}",
                            octos_harness::exec_policy::EXEC_SCOPE_PREFIX
                        ));
                    }
                }
                None
            })
        } else {
            None
        };
        let request_id = format!("apr_{}", Uuid::now_v7().simple());
        if let Some(scope) = matched_scope {
            let _ = self
                .events
                .send(TurnEvent::ApprovalAutoResolved { request_id, scope });
            return true;
        }

        let (tx, rx) = oneshot::channel();
        self.pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id.clone(), (self.session_id.clone(), tx));

        struct PendingApprovalCleanup {
            pending_approvals: PendingApprovalMap,
            events: mpsc::UnboundedSender<TurnEvent>,
            request_id: String,
            resolved: bool,
        }

        impl Drop for PendingApprovalCleanup {
            fn drop(&mut self) {
                self.pending_approvals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.request_id);
                if !self.resolved {
                    let _ = self.events.send(TurnEvent::ApprovalCancelled {
                        request_id: self.request_id.clone(),
                    });
                }
            }
        }

        let mut cleanup = PendingApprovalCleanup {
            pending_approvals: self.pending_approvals.clone(),
            events: self.events.clone(),
            request_id: request_id.clone(),
            resolved: false,
        };

        let suggested_scope = exec_cmd.and_then(octos_harness::suggest_exec_scope);
        let approval = PendingApproval {
            request_id: request_id.clone(),
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            tool_name: call.name.clone(),
            summary: format!("Run `{}` in {}", call.name, workspace.display()),
            input: call.arguments.clone(),
            suggested_scope,
            created_at: Utc::now(),
        };
        let _ = self.events.send(TurnEvent::ApprovalRequested(approval));

        let (decision, chosen_scope) = tokio::select! {
            _ = self.cancel.cancelled() => return false,
            res = rx => match res {
                Ok(d) => d,
                Err(_) => return false,
            }
        };

        cleanup.resolved = true;

        if self.allow_saved_approval_scopes && matches!(decision, ApprovalDecision::AllowSession) {
            let saved_scope = chosen_scope
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| call.name.clone());
            self.session_allowed_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(self.session_id.clone())
                .or_default()
                .insert(saved_scope);
        }
        let _ = self.events.send(TurnEvent::ApprovalDecided {
            request_id,
            decision,
        });
        !matches!(decision, ApprovalDecision::Deny)
    }
}

#[async_trait]
impl QuestionSink for HarnessHook {
    async fn ask(&self, questions: Vec<HarnessUserQuestion>) -> Option<Value> {
        let request_id = format!("qst_{}", Uuid::now_v7().simple());
        let (tx, rx) = oneshot::channel();
        self.pending_questions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id.clone(), (self.session_id.clone(), tx));

        struct PendingQuestionCleanup {
            pending_questions: PendingQuestionMap,
            events: mpsc::UnboundedSender<TurnEvent>,
            request_id: String,
            resolved: bool,
        }

        impl Drop for PendingQuestionCleanup {
            fn drop(&mut self) {
                self.pending_questions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.request_id);
                if !self.resolved {
                    let _ = self.events.send(TurnEvent::UserQuestionCancelled {
                        request_id: self.request_id.clone(),
                    });
                }
            }
        }

        let mut cleanup = PendingQuestionCleanup {
            pending_questions: self.pending_questions.clone(),
            events: self.events.clone(),
            request_id: request_id.clone(),
            resolved: false,
        };

        let pending = PendingUserQuestion {
            request_id: request_id.clone(),
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            questions: questions
                .into_iter()
                .map(|q| UserQuestionItem {
                    id: q.id,
                    question: q.question,
                    options: q.options,
                    multi_select: q.multi_select,
                })
                .collect(),
            created_at: Utc::now(),
        };
        let _ = self.events.send(TurnEvent::UserQuestionRequested(pending));

        let answers = tokio::select! {
            _ = self.cancel.cancelled() => return None,
            res = rx => match res {
                Ok(answers) => answers,
                Err(_) => return None,
            }
        };

        cleanup.resolved = true;
        let _ = self.events.send(TurnEvent::UserQuestionAnswered {
            request_id,
            answers: answers.clone(),
        });
        Some(answers)
    }
}

impl Hook for HarnessHook {
    fn pending_input(&self) -> Option<&octos_harness::PendingInput> {
        self.input.get()
    }

    fn on_input(&self, text: &str) {
        self.reply
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .commit();
        let _ = self.events.send(TurnEvent::SteerApplied {
            text: text.to_owned(),
        });
    }

    fn on_follow_up(&self, text: &str) {
        self.reply
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .commit();
        let _ = self.events.send(TurnEvent::FollowUpApplied {
            text: text.to_owned(),
        });
    }

    fn approvals(&self) -> Option<&dyn ApprovalSink> {
        Some(self)
    }

    fn questions(&self) -> Option<&dyn QuestionSink> {
        self.allow_user_questions.then_some(self)
    }

    fn event(&self, event: HarnessEvent) {
        match event {
            HarnessEvent::Text { text } => {
                if !text.is_empty() {
                    self.reply
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .draft_text_bytes += text.len();
                    let _ = self.events.send(TurnEvent::MessageDelta { delta: text });
                }
            }
            HarnessEvent::Reasoning { text } => {
                if !text.is_empty() {
                    self.reply
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .reasoning
                        .push_str(&text);
                    let _ = self.events.send(TurnEvent::ReasoningDelta { delta: text });
                }
            }
            HarnessEvent::Reset => {
                let reset = self
                    .reply
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .discard_draft();
                let _ = self.events.send(reset);
            }
            HarnessEvent::Warning { message } => {
                tracing::warn!(session_id = %self.session_id, turn_id = %self.turn_id, %message);
                let _ = self.events.send(TurnEvent::Warning { message });
            }
            HarnessEvent::ToolStarted { call } => {
                self.reply
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .commit();
                if let Ok(mut list) = self.tool_calls.lock() {
                    list.push(ToolCallRecord {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        output: None,
                        is_error: false,
                    });
                }
                let _ = self.events.send(TurnEvent::ToolStarted {
                    tool_call_id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                });
            }
            HarnessEvent::ToolProgress { id, output } => {
                let _ = self.events.send(TurnEvent::ToolProgress {
                    tool_call_id: id,
                    output,
                });
            }
            HarnessEvent::Deliverable { path } => {
                let p = Path::new(&path);
                let filename = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&path)
                    .to_string();
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                let mime_type = if ext.is_empty() {
                    None
                } else {
                    Some(crate::notebook_chunk::guess_mime(&ext).to_string())
                };
                let _ = self.events.send(TurnEvent::FileAttached {
                    handle: path,
                    filename,
                    mime_type,
                });
            }
            HarnessEvent::PlanUpdated { plan, .. } => {
                let steps = plan
                    .into_iter()
                    .enumerate()
                    .map(|(idx, item)| PlanStep {
                        id: format!("step_{}", idx + 1),
                        title: item.step,
                        status: item.status,
                    })
                    .collect();
                let _ = self.events.send(TurnEvent::PlanUpdated { steps });
            }
            HarnessEvent::FollowUpApplied { .. } => {
                // Emitted with committed partial-reply handling in `on_follow_up`.
            }
            HarnessEvent::ToolFinished {
                id,
                name,
                output,
                is_error,
            } => {
                if let Ok(mut list) = self.tool_calls.lock()
                    && let Some(rec) = list.iter_mut().rev().find(|r| r.tool_call_id == id)
                {
                    rec.output = Some(output.clone());
                    rec.is_error = is_error;
                }
                let _ = self.events.send(TurnEvent::ToolCompleted {
                    tool_call_id: id,
                    name,
                    output,
                    is_error,
                });
            }
            HarnessEvent::Telemetry { data } => {
                tracing::info!(
                    session_id = %self.session_id,
                    turn_id = %self.turn_id,
                    %data,
                    "LLM telemetry"
                );
                let server_ctx_id = data
                    .get("output_ctx_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let cp = data.get("semantic_checkpoint");
                let restored_boundary_id = cp
                    .and_then(|v| v.get("restored_boundary_id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let restored_prefix_tokens = cp
                    .and_then(|v| v.get("restored_prefix_tokens"))
                    .and_then(Value::as_u64);
                let re_prefill_tokens = cp
                    .and_then(|v| v.get("re_prefill_tokens"))
                    .and_then(Value::as_u64);
                let anchor_count = cp
                    .and_then(|v| v.get("anchor_count"))
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let tok_per_s = data
                    .pointer("/timing/tok_per_s")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0);
                if let Ok(mut latest) = self.latest_oasp.lock() {
                    if server_ctx_id.is_some() {
                        latest.server_ctx_id.clone_from(&server_ctx_id);
                    }
                    if restored_boundary_id.is_some() {
                        latest
                            .restored_boundary_id
                            .clone_from(&restored_boundary_id);
                    }
                    if restored_prefix_tokens.is_some() {
                        latest.restored_prefix_tokens = restored_prefix_tokens;
                    }
                    if re_prefill_tokens.is_some() {
                        latest.re_prefill_tokens = re_prefill_tokens;
                    }
                    if anchor_count.is_some() {
                        latest.anchor_count = anchor_count;
                    }
                    if tok_per_s.is_some() {
                        latest.tok_per_s = tok_per_s;
                    }
                }
                if let Ok(mut states) = self.oasp_states.lock()
                    && let Some(st) = states.get_mut(&self.session_id)
                {
                    if data.get("model").and_then(Value::as_str) == Some(st.provider.model()) {
                        st.last_max_output_tokens = data
                            .get("max_output_tokens")
                            .and_then(Value::as_u64)
                            .and_then(|value| u32::try_from(value).ok());
                    }
                    if server_ctx_id.is_some() {
                        st.server_ctx_id = server_ctx_id;
                    }
                    if restored_boundary_id.is_some() {
                        st.restored_boundary_id = restored_boundary_id;
                    }
                    if restored_prefix_tokens.is_some() {
                        st.restored_prefix_tokens = restored_prefix_tokens;
                    }
                    if re_prefill_tokens.is_some() {
                        st.re_prefill_tokens = re_prefill_tokens;
                    }
                    if anchor_count.is_some() {
                        st.anchor_count = anchor_count;
                    }
                    if tok_per_s.is_some() {
                        st.tok_per_s = tok_per_s;
                    }
                }
            }
            HarnessEvent::Truncated {
                how,
                max_output_tokens,
                reasoning_off,
            } => tracing::info!(
                session_id = %self.session_id,
                turn_id = %self.turn_id,
                how,
                max_output_tokens,
                reasoning_off,
                "Output truncated"
            ),
            HarnessEvent::Compacted {
                how,
                usage,
                tokens_before,
                tokens_after,
                messages,
            } => {
                tracing::info!(
                    session_id = %self.session_id,
                    turn_id = %self.turn_id,
                    how,
                    tokens_before,
                    tokens_after,
                    messages,
                    input_tokens = usage.input_tokens,
                    output_tokens = usage.output_tokens,
                    cache_read_tokens = usage.cache_read_tokens,
                    "Context compacted"
                );
                let _ = self.events.send(TurnEvent::ProgressUpdated {
                    message: format!("Compacted session context ({messages} messages retained)"),
                    percent: None,
                });
            }
            HarnessEvent::ModelResponse {
                iteration,
                reason,
                usage,
                tool_calls,
                tool_names,
                ..
            } => {
                tracing::info!(
                    session_id = %self.session_id,
                    turn_id = %self.turn_id,
                    iteration,
                    stop_reason = ?reason,
                    tool_calls,
                    tool_names = %tool_names.join(","),
                    input_tokens = usage.input_tokens,
                    output_tokens = usage.output_tokens,
                    cache_read_tokens = usage.cache_read_tokens,
                    "LLM response received"
                );
                let latest_oasp = self
                    .latest_oasp
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if let Ok(mut states) = self.oasp_states.lock()
                    && let Some(st) = states.get_mut(&self.session_id)
                {
                    st.cache_read_tokens = usage.cache_read_tokens;
                    st.input_tokens = usage.input_tokens;
                }
                let _ = self.events.send(TurnEvent::ModelResponse {
                    iteration,
                    stop_reason: format!("{reason:?}"),
                    tool_calls,
                    usage: TurnUsage {
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                        cache_read_tokens: usage.cache_read_tokens,
                        cache_write_tokens: 0,
                        semantic_boundary_id: latest_oasp.restored_boundary_id,
                        semantic_restored_tokens: latest_oasp.restored_prefix_tokens,
                        semantic_anchor_count: latest_oasp.anchor_count,
                        tok_per_s: latest_oasp.tok_per_s,
                    },
                });
            }
            HarnessEvent::Terminal { result } => match result {
                Ok(mut res) => {
                    let reasoning = self
                        .reply
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .reasoning
                        .clone();
                    let reasoning = (!reasoning.is_empty()).then_some(reasoning);
                    let tool_calls = self
                        .tool_calls
                        .lock()
                        .ok()
                        .map(|v| v.clone())
                        .unwrap_or_default();
                    let latest_oasp = self
                        .latest_oasp
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let citations = crate::notebook::finalize_turn_reply(
                        &mut res.text,
                        self.recorded_citations.as_ref(),
                        &self.events,
                    );
                    let _ = self.events.send(TurnEvent::Completed {
                        content: res.text,
                        reasoning,
                        tool_calls,
                        citations,
                        usage: Some(TurnUsage {
                            input_tokens: res.usage.input_tokens,
                            output_tokens: res.usage.output_tokens,
                            cache_read_tokens: res.usage.cache_read_tokens,
                            cache_write_tokens: 0,
                            semantic_boundary_id: latest_oasp.restored_boundary_id,
                            semantic_restored_tokens: latest_oasp.restored_prefix_tokens,
                            semantic_anchor_count: latest_oasp.anchor_count,
                            tok_per_s: latest_oasp.tok_per_s,
                        }),
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        session_id = %self.session_id,
                        turn_id = %self.turn_id,
                        code = err.code,
                        message = %err.message,
                        "agent turn failed"
                    );
                    let tool_calls = self
                        .tool_calls
                        .lock()
                        .ok()
                        .map(|v| v.clone())
                        .unwrap_or_default();
                    let latest_oasp = self
                        .latest_oasp
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let _ = self.events.send(TurnEvent::Error {
                        message: format!("[{}] {}", err.code, err.message),
                        tool_calls,
                        usage: Some(TurnUsage {
                            input_tokens: err.usage.input_tokens,
                            output_tokens: err.usage.output_tokens,
                            cache_read_tokens: err.usage.cache_read_tokens,
                            cache_write_tokens: 0,
                            semantic_boundary_id: latest_oasp.restored_boundary_id,
                            semantic_restored_tokens: latest_oasp.restored_prefix_tokens,
                            semantic_anchor_count: latest_oasp.anchor_count,
                            tok_per_s: latest_oasp.tok_per_s,
                        }),
                    });
                }
            },
        }
    }
}
