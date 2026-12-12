use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    sync::Arc,
};

use async_trait::async_trait;
use futures::{FutureExt, StreamExt, future::BoxFuture};
use octos_llm::{
    Block, Effort, Event, LlmProvider, Message, Options, Request, Role, StopReason, ToolCall, Usage,
};
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{McpManager, context, exec::Commands, tools, workspace::Workspace};

const DEFAULT_PROMPT: &str = "You are a coding agent working in the supplied repository. Inspect the code, make focused changes, and run the relevant checks. Finish the task before responding. Keep working through ordinary command and test failures. Give a concise final answer.";

#[derive(Clone)]
pub struct AgentConfig {
    pub system_prompt: String,
    pub context_window: usize,
    pub model: Options,
    pub max_model_calls: usize,
    pub max_images: usize,
    pub sandbox: bool,
    pub require_approval: bool,
    /// None enables every built-in tool. MCP tools are opt-in through the manager.
    pub tools: Option<Vec<String>>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system_prompt: DEFAULT_PROMPT.into(),
            context_window: 65_536,
            model: Options {
                max_output_tokens: 8192,
                ..Options::default()
            },
            max_model_calls: 256,
            max_images: 4,
            sandbox: true,
            require_approval: true,
            tools: None,
        }
    }
}

#[async_trait]
pub trait ApprovalSink: Send + Sync {
    async fn approve(&self, call: &ToolCall, workspace: &Path) -> bool;
}

pub trait Hook: Send + Sync {
    fn event(&self, _event: TurnEvent) {}
    fn approvals(&self) -> Option<&dyn ApprovalSink> {
        None
    }
}

impl Hook for () {}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnEvent {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    Reset,
    ToolStarted {
        call: ToolCall,
    },
    ToolFinished {
        id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    ModelResponse {
        iteration: usize,
        reason: StopReason,
        usage: Usage,
        tool_calls: usize,
    },
    Compacted {
        messages: usize,
    },
    Terminal {
        result: Result<TurnResult, TurnError>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnResult {
    pub text: String,
    pub usage: Usage,
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnError {
    pub code: &'static str,
    pub message: String,
    pub usage: Usage,
}

impl std::fmt::Display for TurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TurnError {}

pub struct Session {
    pub(crate) workspace: Workspace,
    pub(crate) commands: Commands,
    history: Vec<Message>,
    pub usage: Usage,
    instructions: String,
    vision: Option<usize>,
}

impl Session {
    pub fn new(workspace: impl AsRef<Path>) -> eyre::Result<Self> {
        Ok(Self {
            workspace: Workspace::new(workspace.as_ref())?,
            commands: Commands::default(),
            history: Vec::new(),
            usage: Usage::default(),
            instructions: String::new(),
            vision: None,
        })
    }

    pub fn with_history(mut self, history: Vec<Message>) -> Self {
        self.history = history;
        self
    }

    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = instructions.into();
        self
    }

    pub fn history(&self) -> &[Message] {
        &self.history
    }
    pub fn workspace(&self) -> &Path {
        self.workspace.root()
    }

    /// Synchronously kill all command process groups spawned in this session.
    pub fn stop_all_commands(&self) {
        self.commands.stop_all();
    }

    /// Kill all command process groups spawned in this session and wait briefly for reaping.
    pub async fn stop_all_commands_and_wait(&self) {
        self.commands.stop_all_and_wait().await;
    }
}

pub struct Agent {
    provider: Arc<dyn LlmProvider>,
    pub(crate) config: AgentConfig,
    pub(crate) mcp: McpManager,
}

impl Agent {
    pub fn new(provider: Arc<dyn LlmProvider>, config: AgentConfig) -> Self {
        Self {
            provider,
            config,
            mcp: McpManager::default(),
        }
    }

    pub fn with_mcp(mut self, mcp: McpManager) -> Self {
        self.mcp = mcp;
        self
    }

    pub async fn turn(
        &self,
        session: &mut Session,
        prompt: impl Into<String>,
        hook: &dyn Hook,
        cancel: &CancellationToken,
    ) -> Result<TurnResult, TurnError> {
        let mut usage = Usage::default();
        let mut remaining = self.config.max_model_calls;
        let result = self
            .run(
                session,
                prompt.into(),
                hook,
                cancel,
                false,
                &mut remaining,
                &mut usage,
            )
            .await;
        if cancel.is_cancelled() {
            session.commands.stop_foreground_and_wait().await;
        }
        session.usage += usage;
        let result = result
            .map(|text| TurnResult { text, usage })
            .map_err(|(code, message)| TurnError {
                code,
                message,
                usage,
            });
        hook.event(TurnEvent::Terminal {
            result: result.clone(),
        });
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn run<'a>(
        &'a self,
        session: &'a mut Session,
        prompt: String,
        hook: &'a dyn Hook,
        cancel: &'a CancellationToken,
        child: bool,
        remaining: &'a mut usize,
        usage: &'a mut Usage,
    ) -> BoxFuture<'a, Result<String, (&'static str, String)>> {
        async move {
            let mut task = session.history.len();
            session.history.push(Message::text(Role::User, prompt));
            let mut model = self.config.model.clone();
            let system = if session.instructions.is_empty() { self.config.system_prompt.clone() }
                else { format!("{}\n\n{}", self.config.system_prompt, session.instructions) };
            let mut specs = tools::specs(self.config.tools.as_deref(), child);
            specs.extend(self.mcp.specs());
            let fixed = context::estimate_text(&system)
                + specs.iter().map(|s| context::estimate_text(&s.parameters.to_string()) + 24).sum::<usize>();
            let mut repeats = VecDeque::new();
            let mut image_limit = session.vision.unwrap_or(self.config.max_images).min(4);
            let mut recovered_images = false;
            let mut recovered_context = false;
            let mut recovered_tokens = false;
            let mut nudged_plan_only = false;
            let mut tool_calls_executed = 0usize;
            let mut iteration = 0;
            while *remaining > 0 {
                if cancel.is_cancelled() { return Err(cancelled()); }
                let budget = self.config.context_window.saturating_sub(fixed + model.max_output_tokens as usize).max(768);
                if context::compact(&mut session.history, &mut task, budget) {
                    hook.event(TurnEvent::Compacted { messages: session.history.len() });
                }
                context::limit_images(&mut session.history, image_limit);
                let request = Request { system: system.clone(), messages: session.history.clone(),
                    tools: specs.clone(), options: model.clone() };
                *remaining -= 1;
                iteration += 1;
                let mut stream = self.provider.stream(request);
                let mut attempt_usage = Usage::default();
                let mut streamed = false;
                let resolved = loop {
                    let next = tokio::select! {
                        _ = cancel.cancelled() => { *usage += attempt_usage; return Err(cancelled()); }
                        next = stream.next() => next,
                    };
                    match next {
                        Some(Ok(Event::TextDelta(text))) => { streamed = true; hook.event(TurnEvent::Text { text }); }
                        Some(Ok(Event::ReasoningDelta(text))) => { streamed = true; hook.event(TurnEvent::Reasoning { text }); }
                        Some(Ok(Event::Usage(next))) => attempt_usage = next,
                        Some(Ok(Event::Reset)) => {
                            *usage += std::mem::take(&mut attempt_usage);
                            if streamed { hook.event(TurnEvent::Reset); streamed = false; }
                        }
                        Some(Ok(Event::Done { reason, blocks })) => break Ok((reason, blocks)),
                        Some(Ok(Event::ToolCall(_))) => {}
                        Some(Err(error)) => break Err(error),
                        None => break Err(octos_llm::Error::Interrupted("stream ended without a terminal event".into())),
                    }
                };
                *usage += attempt_usage;
                let (reason, mut blocks) = match resolved {
                    Ok(response) => response,
                    Err(error) if !recovered_images && error.rejects_images() && session.history.iter().any(context::image) => {
                        let message = error.to_string().to_ascii_lowercase();
                        image_limit = message.split_once("at most ")
                            .and_then(|(_, limit)| limit.split_whitespace().next())
                            .and_then(|limit| limit.parse().ok())
                            .filter(|&limit| limit < image_limit)
                            .unwrap_or(0);
                        session.vision = Some(image_limit);
                        recovered_images = true;
                        if streamed { hook.event(TurnEvent::Reset); }
                        continue;
                    }
                    Err(error) if !recovered_context && error.context_overflow() => {
                        recovered_context = true;
                        if context::compact(&mut session.history, &mut task, (budget / 2).max(512)) {
                            hook.event(TurnEvent::Compacted { messages: session.history.len() });
                            if streamed { hook.event(TurnEvent::Reset); }
                            continue;
                        }
                        return Err(("context_exhausted", error.to_string()));
                    }
                    Err(error) => return Err(("provider_error", error.to_string())),
                };
                let text: String = blocks.iter().filter_map(|b| match b { Block::Text { text } => Some(text.as_str()), _ => None }).collect();
                let calls: Vec<_> = blocks.iter().filter_map(|b| match b { Block::ToolCall(call) => Some(call.clone()), _ => None }).collect();
                hook.event(TurnEvent::ModelResponse { iteration, reason, usage: attempt_usage, tool_calls: calls.len() });
                if reason == StopReason::Refused {
                    return Err(("model_refused", if text.trim().is_empty() { "the model refused the request".into() } else { text }));
                }
                if reason == StopReason::MaxTokens && (calls.is_empty() || calls.iter().any(|c| c.invalid_arguments)) {
                    if recovered_tokens {
                        return Err(("output_truncated", "model output ran out of tokens after the recovery attempt".into()));
                    }
                    let cap = (self.config.context_window / 4).clamp(1024, 32768) as u32;
                    let larger = model.max_output_tokens.saturating_mul(2).min(cap).max(model.max_output_tokens);
                    if model.effort == Some(Effort::Off) && larger == model.max_output_tokens {
                        return Err(("output_truncated", "model output ran out of tokens before completing".into()));
                    }
                    model.effort = Some(Effort::Off);
                    model.max_output_tokens = larger;
                    recovered_tokens = true;
                    if streamed { hook.event(TurnEvent::Reset); }
                    continue;
                }
                if calls.is_empty() {
                    if text.trim().is_empty() {
                        return Err(("empty_response", "the model stopped without a response or tool call".into()));
                    }
                    if !nudged_plan_only
                        && tool_calls_executed == 0
                        && !specs.is_empty()
                        && *remaining > 0
                        && looks_like_unexecuted_plan(&text)
                    {
                        nudged_plan_only = true;
                        session.history.push(Message { role: Role::Assistant, blocks });
                        session.history.push(Message::text(
                            Role::User,
                            "Proceed to execute your plan using the available tools instead of stopping after describing it. If no tool is needed, give the final answer directly.",
                        ));
                        if streamed { hook.event(TurnEvent::Reset); }
                        continue;
                    }
                    session.history.push(Message { role: Role::Assistant, blocks });
                    return Ok(text);
                }
                tool_calls_executed += calls.len();
                // Malformed parameters are sent back as a tool error. Keep the paired call in history.
                for block in &mut blocks {
                    if let Block::ToolCall(call) = block && !call.arguments.is_object() {
                        call.arguments = serde_json::json!({});
                    }
                }
                session.history.push(Message { role: Role::Assistant, blocks });
                let mut results = Vec::new();
                let mut at = 0;
                let mut circuit_open = false;
                while at < calls.len() {
                    if cancel.is_cancelled() {
                        for call in &calls[at..] {
                            results.push(result_block(call, tools::Output::error("turn cancelled")));
                        }
                        break;
                    }
                    if tools::read_only(&calls[at]) {
                        let end = (at + 1..calls.len()).find(|&i| !tools::read_only(&calls[i])).unwrap_or(calls.len());
                        let mut batch = Vec::new();
                        for call in &calls[at..end] {
                            let intervention = repeated(call, &mut repeats, &mut circuit_open);
                            batch.push(async {
                                match intervention {
                                    Some(output) => output,
                                    None => self.execute(session, call, hook, cancel).await,
                                }
                            });
                        }
                        let outputs = futures::future::join_all(batch).await;
                        results.extend(calls[at..end].iter().zip(outputs).map(|(call, output)| result_block(call, output)));
                        at = end;
                        continue;
                    }
                    let call = &calls[at];
                    let output = if circuit_open {
                        tools::Output::error("turn stopped after repeated identical calls")
                    } else if let Some(output) = repeated(call, &mut repeats, &mut circuit_open) {
                        output
                    } else if call.name == "subagent" && !call.invalid_arguments && !child && self.available("subagent") {
                        self.subagent(session, call, hook, cancel, remaining, usage).await
                    } else {
                        self.execute(session, call, hook, cancel).await
                    };
                    if !output.is_error && matches!(call.name.as_str(), "write_file" | "edit_file" | "apply_patch") {
                        repeats.clear();
                    }
                    results.push(result_block(call, output));
                    at += 1;
                }
                session.history.push(Message { role: Role::User, blocks: results });
                if cancel.is_cancelled() { return Err(cancelled()); }
                if circuit_open { return Err(("tool_loop", "stopped after repeated identical tool calls; change the command or approach before continuing".into())); }
            }
            Err(("budget_exhausted", "model call budget exhausted".into()))
        }.boxed()
    }

    fn available(&self, name: &str) -> bool {
        self.config
            .tools
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|tool| tool == name))
    }

    async fn execute(
        &self,
        session: &Session,
        call: &ToolCall,
        hook: &dyn Hook,
        cancel: &CancellationToken,
    ) -> tools::Output {
        hook.event(TurnEvent::ToolStarted { call: call.clone() });
        let result = if call.invalid_arguments {
            tools::Output::error("incomplete tool arguments; provide a JSON object")
        } else if call.name == "subagent"
            || (!self.available(&call.name) && !self.mcp.contains(&call.name))
        {
            tools::Output::error("tool is unavailable")
        } else {
            let operation = async {
                if self.config.require_approval && !tools::read_only(call) {
                    let approved = match hook.approvals() {
                        Some(sink) => sink.approve(call, session.workspace()).await,
                        None => false,
                    };
                    if !approved {
                        return tools::Output::error("tool approval denied");
                    }
                }
                let result = if self.mcp.contains(&call.name) {
                    self.mcp.call(call).await
                } else {
                    tools::run(
                        session,
                        call,
                        self.config.sandbox,
                        session.vision.unwrap_or(self.config.max_images) > 0,
                    )
                    .await
                };
                result.unwrap_or_else(|error| tools::Output::error(error.to_string()))
            };
            tokio::select! {
                _ = cancel.cancelled() => tools::Output::error("turn cancelled"),
                output = operation => output,
            }
        };
        hook.event(TurnEvent::ToolFinished {
            id: call.id.clone(),
            name: call.name.clone(),
            output: tool_output_preview(&result.content, 8192),
            is_error: result.is_error,
        });
        result
    }

    async fn subagent(
        &self,
        parent: &Session,
        call: &ToolCall,
        hook: &dyn Hook,
        cancel: &CancellationToken,
        remaining: &mut usize,
        usage: &mut Usage,
    ) -> tools::Output {
        hook.event(TurnEvent::ToolStarted { call: call.clone() });
        // Child execution uses the parent's approvals while keeping its private text draft separate.
        struct ChildHook<'a>(&'a dyn Hook);
        impl Hook for ChildHook<'_> {
            fn event(&self, event: TurnEvent) {
                if matches!(event, TurnEvent::ModelResponse { .. }) {
                    self.0.event(event);
                }
            }
            fn approvals(&self) -> Option<&dyn ApprovalSink> {
                self.0.approvals()
            }
        }
        let output = match call.arguments["task"]
            .as_str()
            .filter(|task| !task.trim().is_empty())
        {
            Some(task) => match Session::new(parent.workspace()) {
                Ok(session) => {
                    let mut session = session.with_instructions(parent.instructions.clone());
                    let allocation = (*remaining).min(24);
                    let mut allowance = allocation;
                    let result = self
                        .run(
                            &mut session,
                            task.into(),
                            &ChildHook(hook),
                            cancel,
                            true,
                            &mut allowance,
                            usage,
                        )
                        .await;
                    *remaining -= allocation - allowance;
                    match result {
                        Ok(text) => tools::Output::text(text),
                        Err((_, message)) => tools::Output::error(message),
                    }
                }
                Err(error) => tools::Output::error(error.to_string()),
            },
            None => tools::Output::error("subagent requires a task"),
        };
        hook.event(TurnEvent::ToolFinished {
            id: call.id.clone(),
            name: call.name.clone(),
            output: tool_output_preview(&output.content, 8192),
            is_error: output.is_error,
        });
        output
    }
}

fn tool_output_preview(blocks: &[Block], max_bytes: usize) -> String {
    let mut joined = String::new();
    for block in blocks {
        let piece = match block {
            Block::Text { text } if !text.is_empty() => text.as_str(),
            Block::Image { .. } => "[image]",
            _ => continue,
        };
        if !joined.is_empty() {
            joined.push('\n');
        }
        joined.push_str(piece);
        if joined.len() > max_bytes {
            break;
        }
    }
    if joined.len() <= max_bytes {
        joined
    } else {
        format!("{}…", context::shorten(&joined, max_bytes))
    }
}

fn result_block(call: &ToolCall, output: tools::Output) -> Block {
    Block::ToolResult {
        id: call.id.clone(),
        name: call.name.clone(),
        content: output.content,
        is_error: output.is_error,
    }
}

fn looks_like_unexecuted_plan(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    [
        "i'll ",
        "i will ",
        "let me ",
        "next,",
        "first,",
        "let's start",
        "i'm going to ",
        "i am going to ",
    ]
    .iter()
    .any(|cue| lower.contains(cue))
}

fn cancelled() -> (&'static str, String) {
    ("cancelled", "turn cancelled".into())
}

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map
                .iter()
                .map(|(key, value)| (key.clone(), canonical(value)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(values) => Value::Array(values.iter().map(canonical).collect()),
        value => value.clone(),
    }
}

fn repeated(
    call: &ToolCall,
    recent: &mut VecDeque<(String, Value)>,
    stop: &mut bool,
) -> Option<tools::Output> {
    if *stop {
        return Some(tools::Output::error(
            "turn stopped after repeated identical calls",
        ));
    }
    if call.name == "exec_command" && call.arguments.get("job_id").is_some() {
        return None;
    }
    let key = (call.name.clone(), canonical(&call.arguments));
    let count = recent.iter().filter(|past| **past == key).count();
    recent.push_back(key);
    if recent.len() > 12 {
        recent.pop_front();
    }
    if count >= 5 {
        *stop = true;
        Some(tools::Output::error("too many identical tool calls"))
    } else if count >= 3 {
        Some(tools::Output::error(
            "repeated identical tool call skipped; use the previous result and change your approach",
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_tool_arguments_receive_feedback_then_stop() {
        let mut history = VecDeque::new();
        let mut stop = false;
        let call = ToolCall {
            id: "ignored".into(),
            name: "exec_command".into(),
            arguments: serde_json::json!({"cmd":"cargo check","cwd":"."}),
            signature: None,
            invalid_arguments: false,
        };
        for _ in 0..3 {
            assert!(repeated(&call, &mut history, &mut stop).is_none());
        }
        assert!(repeated(&call, &mut history, &mut stop).unwrap().is_error);
        assert!(!stop);
        assert!(repeated(&call, &mut history, &mut stop).unwrap().is_error);
        assert!(repeated(&call, &mut history, &mut stop).unwrap().is_error);
        assert!(stop);
    }

    struct Scripted(std::sync::Mutex<VecDeque<Vec<Block>>>);

    impl LlmProvider for Scripted {
        fn stream(
            &self,
            _request: Request,
        ) -> futures::stream::BoxStream<'static, Result<Event, octos_llm::Error>> {
            let blocks = self.0.lock().unwrap().pop_front().unwrap();
            let reason = if blocks.iter().any(|b| matches!(b, Block::ToolCall(_))) {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                reason,
                blocks,
            })]))
        }
    }

    #[tokio::test]
    async fn plan_only_first_turn_nudges_once_and_direct_answers_exit_immediately() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello").unwrap();
        let cancel = CancellationToken::new();

        // 1. Planning preface on turn 1 triggers 1 nudge -> model runs read_file -> final answer.
        let p = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([
            vec![Block::Text {
                text: "I'll start by exploring the repository structure.".into(),
            }],
            vec![Block::ToolCall(ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "note.txt"}),
                signature: None,
                invalid_arguments: false,
            })],
            vec![Block::Text {
                text: "Done reading note.txt.".into(),
            }],
        ]))));
        let agent = Agent::new(p.clone(), AgentConfig::default());
        let mut s = Session::new(dir.path()).unwrap();
        let res = agent
            .turn(&mut s, "inspect note", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res.text, "Done reading note.txt.");
        assert!(p.0.lock().unwrap().is_empty());

        // 2. Direct Q&A exits immediately on iteration 1 without nudging.
        let p2 = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([vec![
            Block::Text { text: "42".into() },
        ]]))));
        let mut s2 = Session::new(dir.path()).unwrap();
        let res2 = Agent::new(p2, AgentConfig::default())
            .turn(&mut s2, "6*7?", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res2.text, "42");

        // 3. Repeated planning text without tools exits cleanly after at most 1 nudge.
        let p3 = Arc::new(Scripted(std::sync::Mutex::new(VecDeque::from([
            vec![Block::Text {
                text: "Let me check the files first.".into(),
            }],
            vec![Block::Text {
                text: "First, no tool is needed: final answer.".into(),
            }],
        ]))));
        let mut s3 = Session::new(dir.path()).unwrap();
        let res3 = Agent::new(p3, AgentConfig::default())
            .turn(&mut s3, "explain", &(), &cancel)
            .await
            .unwrap();
        assert_eq!(res3.text, "First, no tool is needed: final answer.");
    }
}
