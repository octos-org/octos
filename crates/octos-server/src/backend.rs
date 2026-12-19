//! Minimal `TurnBackend` trait decoupling `octos-server` / `octos-cli` from `octos-harness`.
//!
//! `octos-harness` plugs in by implementing [`TurnBackend`] and passing an `Arc<dyn TurnBackend>`
//! into `AppState::new`. A lightweight [`DefaultTurnBackend`] is bundled so the server and CLI
//! run out-of-the-box (using any configured OpenAI-compatible route, or an offline echo fallback).

use async_trait::async_trait;
use eyre::Result;
use octos_store::LlmRouteSecret;
use octos_ui_protocol::{
    ApprovalDecision, McpConnectorConfig, MediaAttachment, MessageRecord, PendingApproval,
    PendingUserQuestion, PermissionProfile, PlanStep, ToolCallRecord, ToolStatusItem, TurnUsage,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Cancellation handle returned when a turn starts.
#[derive(Debug, Clone)]
pub struct TurnHandle {
    pub turn_id: String,
    cancel: CancellationToken,
}

impl TurnHandle {
    pub fn new(turn_id: impl Into<String>) -> Self {
        Self {
            turn_id: turn_id.into(),
            cancel: CancellationToken::new(),
        }
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }
}

/// Complete context passed to [`TurnBackend::start_turn`].
#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub session_id: String,
    pub turn_id: String,
    pub workspace_root: String,
    pub input: String,
    pub media: Vec<MediaAttachment>,
    pub actor_user_id: Option<String>,
    pub actor_is_admin: bool,
    pub history: Vec<MessageRecord>,
    pub permission_profile: PermissionProfile,
    pub approval_scopes: Vec<String>,
    pub allow_saved_approval_scopes: bool,
    pub allow_user_questions: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub llm_route: Option<LlmRouteSecret>,
    pub fallback_routes: Vec<LlmRouteSecret>,
    pub mcp_connectors: Vec<McpConnectorConfig>,
}

/// Streaming events produced by a [`TurnBackend`] during a turn.
#[derive(Debug, Clone)]
pub enum TurnEvent {
    Started,
    MessageDelta {
        delta: String,
    },
    ReasoningDelta {
        delta: String,
    },
    ToolStarted {
        tool_call_id: String,
        name: String,
        arguments: Value,
    },
    ToolProgress {
        tool_call_id: String,
        output: String,
    },
    ToolCompleted {
        tool_call_id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    ApprovalRequested(PendingApproval),
    ApprovalAutoResolved {
        request_id: String,
        scope: String,
    },
    ApprovalDecided {
        request_id: String,
        decision: ApprovalDecision,
    },
    ApprovalCancelled {
        request_id: String,
    },
    UserQuestionRequested(PendingUserQuestion),
    UserQuestionAnswered {
        request_id: String,
        answers: Value,
    },
    UserQuestionCancelled {
        request_id: String,
    },
    FileAttached {
        handle: String,
        filename: String,
        mime_type: Option<String>,
    },
    PlanUpdated {
        steps: Vec<PlanStep>,
    },
    ProgressUpdated {
        message: String,
        percent: Option<u8>,
    },
    Warning {
        message: String,
    },
    ModelResponse {
        iteration: usize,
        stop_reason: String,
        tool_calls: usize,
        usage: TurnUsage,
    },
    Completed {
        content: String,
        reasoning: Option<String>,
        tool_calls: Vec<ToolCallRecord>,
        usage: Option<TurnUsage>,
    },
    Error {
        message: String,
        tool_calls: Vec<ToolCallRecord>,
        /// Tokens the turn used before it failed, when the backend counted them.
        usage: Option<TurnUsage>,
    },
}

/// Minimal execution boundary between the thin server/CLI and an agent harness (`octos-harness`).
#[async_trait]
pub trait TurnBackend: Send + Sync + 'static {
    /// Start executing a turn asynchronously, streaming [`TurnEvent`]s into `events`.
    async fn start_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<TurnEvent>,
    ) -> Result<TurnHandle>;

    /// Deliver an approval decision for a pending tool request.
    async fn respond_approval(
        &self,
        session_id: &str,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> Result<()>;

    /// Deliver structured user answers to a pending `user_question/requested` prompt.
    async fn respond_user_question(
        &self,
        session_id: &str,
        request_id: &str,
        answers: Value,
    ) -> Result<()>;

    /// Advertise built-in tools supported by this backend for `tool/status/list`.
    async fn list_builtin_tools(&self) -> Vec<ToolStatusItem>;

    /// Tear down a deleted session and reap any background commands it owns.
    async fn close_session(&self, _session_id: &str) {}

    /// Gracefully tear down all sessions and reap every background command process group.
    async fn shutdown(&self) {}
}

/// Default lightweight backend: forwards to any configured OpenAI-compatible endpoint if available,
/// otherwise replies locally so the server/CLI works cleanly before `octos-harness` is wired in.
pub struct DefaultTurnBackend {
    http: reqwest::Client,
}

impl Default for DefaultTurnBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl DefaultTurnBackend {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl TurnBackend for DefaultTurnBackend {
    async fn start_turn(
        &self,
        req: TurnRequest,
        events: mpsc::Sender<TurnEvent>,
    ) -> Result<TurnHandle> {
        let handle = TurnHandle::new(req.turn_id.clone());
        let task_handle = handle.clone();
        let http = self.http.clone();

        tokio::spawn(async move {
            let _ = events.send(TurnEvent::Started).await;

            // If an LLM route with a base URL is configured, call OpenAI-compatible `/chat/completions`.
            if let Some(route) = req
                .llm_route
                .as_ref()
                .filter(|r| !r.config.base_url.is_empty())
            {
                let model = req
                    .model
                    .clone()
                    .or_else(|| route.config.models.first().cloned())
                    .unwrap_or_else(|| "gpt-4o-mini".to_string());
                let endpoint = format!(
                    "{}/chat/completions",
                    route.config.base_url.trim_end_matches('/')
                );

                let mut messages: Vec<Value> = req
                    .history
                    .iter()
                    .map(|m| json!({ "role": m.role, "content": m.content }))
                    .collect();
                messages.push(json!({ "role": "user", "content": req.input }));

                let mut body = json!({
                    "model": model,
                    "messages": messages,
                    "stream": false
                });
                if let Some(effort) = req.effort.as_deref().filter(|s| !s.is_empty()) {
                    body["reasoning_effort"] = Value::String(effort.to_string());
                }

                let mut builder = http.post(&endpoint).json(&body);
                if let Some(key) = route.api_key.as_deref().filter(|k| !k.trim().is_empty()) {
                    builder = builder.bearer_auth(key.trim());
                }

                let response = tokio::select! {
                    _ = task_handle.cancelled() => {
                        let _ = events.send(TurnEvent::Error {
                            message: "turn interrupted".into(),
                            tool_calls: Vec::new(),
                            usage: None,
                        }).await;
                        return;
                    }
                    res = builder.send() => res,
                };

                match response {
                    Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
                        Ok(json_body) => {
                            let content = json_body["choices"][0]["message"]["content"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            let reasoning = json_body["choices"][0]["message"]["reasoning_content"]
                                .as_str()
                                .map(ToOwned::to_owned);
                            let usage = json_body.get("usage").map(|u| TurnUsage {
                                input_tokens: u["prompt_tokens"].as_u64().unwrap_or(0),
                                output_tokens: u["completion_tokens"].as_u64().unwrap_or(0),
                                cache_read_tokens: u["prompt_tokens_details"]["cached_tokens"]
                                    .as_u64()
                                    .unwrap_or(0),
                                cache_write_tokens: 0,
                            });
                            if let Some(ref r) = reasoning {
                                let _ = events
                                    .send(TurnEvent::ReasoningDelta { delta: r.clone() })
                                    .await;
                            }
                            if !content.is_empty() {
                                let _ = events
                                    .send(TurnEvent::MessageDelta {
                                        delta: content.clone(),
                                    })
                                    .await;
                            }
                            let _ = events
                                .send(TurnEvent::Completed {
                                    content,
                                    reasoning,
                                    tool_calls: Vec::new(),
                                    usage,
                                })
                                .await;
                            return;
                        }
                        Err(e) => {
                            let _ = events
                                .send(TurnEvent::Error {
                                    message: format!("invalid LLM response: {e}"),
                                    tool_calls: Vec::new(),
                                    usage: None,
                                })
                                .await;
                            return;
                        }
                    },
                    Ok(resp) => {
                        let status = resp.status();
                        let text = resp.text().await.unwrap_or_default();
                        let _ = events
                            .send(TurnEvent::Error {
                                message: format!("LLM request failed ({status}): {text}"),
                                tool_calls: Vec::new(),
                                usage: None,
                            })
                            .await;
                        return;
                    }
                    Err(e) => {
                        let _ = events
                            .send(TurnEvent::Error {
                                message: format!("LLM network error: {e}"),
                                tool_calls: Vec::new(),
                                usage: None,
                            })
                            .await;
                        return;
                    }
                }
            }

            // Offline fallback when no LLM provider is configured yet.
            if task_handle.is_cancelled() {
                let _ = events
                    .send(TurnEvent::Error {
                        message: "turn interrupted".into(),
                        tool_calls: Vec::new(),
                        usage: None,
                    })
                    .await;
                return;
            }
            let reply = format!(
                "[octos-server ready; configure an LLM route or attach octos-harness] Echo: {}",
                req.input
            );
            let _ = events
                .send(TurnEvent::MessageDelta {
                    delta: reply.clone(),
                })
                .await;
            let _ = events
                .send(TurnEvent::Completed {
                    content: reply,
                    reasoning: None,
                    tool_calls: Vec::new(),
                    usage: Some(TurnUsage {
                        input_tokens: req.input.len() as u64,
                        output_tokens: 16,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    }),
                })
                .await;
        });

        Ok(handle)
    }

    async fn respond_approval(
        &self,
        _session_id: &str,
        _request_id: &str,
        _decision: ApprovalDecision,
    ) -> Result<()> {
        Ok(())
    }

    async fn respond_user_question(
        &self,
        _session_id: &str,
        _request_id: &str,
        _answers: Value,
    ) -> Result<()> {
        Ok(())
    }

    async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
        vec![
            ToolStatusItem {
                name: "exec_command".into(),
                source: "builtin".into(),
                description: Some("Execute shell commands in workspace".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "read_file".into(),
                source: "builtin".into(),
                description: Some("Read workspace files".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "write_file".into(),
                source: "builtin".into(),
                description: Some("Write workspace files".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "edit_file".into(),
                source: "builtin".into(),
                description: Some("Edit existing workspace files".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "apply_patch".into(),
                source: "builtin".into(),
                description: Some("Apply unified patches".into()),
                enabled: true,
            },
            ToolStatusItem {
                name: "search".into(),
                source: "builtin".into(),
                description: Some("Search files and code".into()),
                enabled: true,
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn turn_handle_cancel_before_cancelled_resolves_immediately() {
        let handle = TurnHandle::new("trn_pre_cancel");
        assert!(!handle.is_cancelled());
        handle.cancel();
        assert!(handle.is_cancelled());

        tokio::time::timeout(Duration::from_millis(200), handle.cancelled())
            .await
            .expect("cancelled() must resolve immediately when cancel() was called first");
    }

    #[tokio::test]
    async fn turn_handle_cancel_wakes_concurrent_waiters() {
        let handle = TurnHandle::new("trn_concurrent");
        let w1 = handle.clone();
        let w2 = handle.clone();
        let t1 = tokio::spawn(async move { w1.cancelled().await });
        let t2 = tokio::spawn(async move { w2.cancelled().await });

        tokio::task::yield_now().await;
        handle.cancel();

        tokio::time::timeout(Duration::from_millis(200), async {
            t1.await.unwrap();
            t2.await.unwrap();
        })
        .await
        .expect("all waiters must observe cancellation without lost wakeups");
    }
}
