//! The agent loop and nothing else.
//!
//! One loop: send the session to the model, run the tool calls of its reply,
//! append the results, repeat until the model answers without calling a tool.
//! What a product decides (which tools exist, approval, what to do about a
//! reply cut off or a request that does not fit, when to stop a model that
//! repeats itself) is not written here: it reaches the loop through [`Tools`]
//! and [`Hook`].

use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use futures::StreamExt;
use octos_llm::{
    Block, Error, Event, LlmProvider, Message, Options, Request, Role, StopReason, ToolCall,
    ToolSpec, Usage,
};
use serde::Serialize;
pub use tokio_util::sync::CancellationToken;

/// What a tool hands back to the model.
pub struct Output {
    pub content: Vec<Block>,
    pub is_error: bool,
}

impl Output {
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: vec![Block::Text { text: text.into() }],
            is_error: true,
        }
    }
}

/// How a run that did not produce an answer ended: a stable code and a message.
pub type Failure = (&'static str, String);

/// A set of tools the model can call: the built-in ones, those of a
/// connected server, one an extension adds.
#[async_trait]
pub trait Tools: Send + Sync {
    fn specs(&self) -> Vec<ToolSpec>;

    /// Whether a call to a name none of the sets declares comes here. The
    /// first set that says so answers it.
    fn accepts(&self, _name: &str) -> bool {
        false
    }

    /// Neighbouring calls that only read run together; any other call runs alone.
    fn read_only(&self, _call: &ToolCall) -> bool {
        false
    }

    async fn run(&self, call: &ToolCall, cancel: &CancellationToken) -> Output;
}

/// What a hook wants done about a failed model call or a reply it does not accept.
pub enum Recover {
    /// Nothing; the next hook is asked.
    No,
    /// Drop the reply and ask the model again.
    Retry,
    Fail(Failure),
}

/// The points where policy enters the loop. Every method has a default that
/// leaves the loop as it is. Hooks are asked in order.
#[async_trait]
pub trait Hook: Send + Sync {
    fn event(&self, _event: TurnEvent) {}

    /// Before each request: trim the session, set the options of this request.
    async fn before_request(&self, _history: &mut Vec<Message>, _options: &mut Options) {}

    /// Optional one-shot reminder injected into the outgoing request only,
    /// without mutating session history or tool results.
    fn request_nudge(&self) -> Option<String> {
        None
    }

    /// Called right before `provider.stream(request)` after request assembly,
    /// nudge resolution, cancellation checks, and call-budget acquisition.
    fn before_stream(&self, _iteration: usize, _options: &Options) {}

    fn on_error(&self, _error: &Error, _history: &mut Vec<Message>) -> Recover {
        Recover::No
    }

    fn on_reply(&self, _reason: StopReason, _calls: &[ToolCall]) -> Recover {
        Recover::No
    }

    /// The model returned no visible text and no tool calls (after `Refused`
    /// and `on_reply` checks). Returning `Some(nudge)` retries once with
    /// `nudge` appended to the next request without writing an empty assistant
    /// reply into session history.
    fn on_empty_reply(
        &self,
        _reason: StopReason,
        _had_reasoning: bool,
        _remaining_calls: usize,
    ) -> Option<String> {
        None
    }

    /// The model answered without calling a tool. A returned message is sent
    /// back to it as the user and the run goes on.
    fn on_answer(&self, _text: &str, _tools_run: usize) -> Option<String> {
        None
    }

    /// An output here answers the call; the tool does not run.
    fn intercept(&self, _call: &ToolCall) -> Option<Output> {
        None
    }

    /// Whether the call may run.
    async fn permit(&self, _call: &ToolCall, _read_only: bool) -> bool {
        true
    }

    /// The tools of a reply are about to run.
    fn before_batch(&self, _calls: &[ToolCall]) {}

    fn after_tool(&self, _call: &ToolCall, _output: &Output) {}

    /// Like [`Hook::after_tool`], also reporting whether the tool actually ran
    /// (`false` for intercepted, invalid-argument, denied, or unknown calls).
    fn after_tool_result(&self, call: &ToolCall, output: &Output, _executed: bool) {
        self.after_tool(call, output);
    }

    /// After the results of a batch are in the session: end the run or go on.
    fn after_batch(&self) -> Option<Failure> {
        None
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnEvent {
    Text {
        text: String,
    },
    /// What the provider measured about a model call, as it reports it.
    Telemetry {
        data: serde_json::Value,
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
        /// The names of the tools called, in order.
        tool_names: Vec<String>,
        /// Milliseconds from asking the provider to the first piece of text
        /// or reasoning of the reply arriving here, and to where the reply
        /// ended: its last piece, or its tool calls, which come whole after
        /// the pieces. None for a reply that came without text or reasoning
        /// in pieces. Of a reply the provider started over, the pieces of the
        /// attempt that counted, on the same clock; a retry made here is
        /// another call, timed from its own request.
        first_output_ms: Option<u64>,
        last_output_ms: Option<u64>,
    },
    /// A reply ran into the output limit before it held anything usable:
    /// what was done about it (`retry` or `stop`), with the output limit and
    /// whether reasoning is off. On a retry these are of the request that
    /// follows; on a stop, of the request that was cut off.
    Truncated {
        how: &'static str,
        max_output_tokens: u32,
        reasoning_off: bool,
    },
    /// The session was cut down to fit: by which way, its estimated tokens
    /// before and after, the messages it has now, and what the model calls
    /// made for it used. The ways are `trim`, `summary` and, for a trim made
    /// because no summary came back, `fallback`; a `fallback` is reported
    /// even when the trim found nothing to cut, for the calls it stands for.
    Compacted {
        how: &'static str,
        usage: Usage,
        tokens_before: usize,
        tokens_after: usize,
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

/// Model calls a run may still make and the tokens it has used. A tool that
/// runs a loop of its own draws on the same budget.
pub struct Budget {
    pub calls: AtomicUsize,
    usage: Mutex<Usage>,
}

impl Budget {
    pub fn new(calls: usize) -> Self {
        Self {
            calls: AtomicUsize::new(calls),
            usage: Mutex::new(Usage::default()),
        }
    }

    /// Atomically consume one model call from the remaining budget.
    /// Returns `false` when exhausted without underflowing.
    pub fn take_call(&self) -> bool {
        self.calls
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |calls| {
                calls.checked_sub(1)
            })
            .is_ok()
    }

    pub fn add(&self, usage: Usage) {
        *self.usage.lock().unwrap_or_else(|e| e.into_inner()) += usage;
    }

    pub fn usage(&self) -> Usage {
        *self.usage.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A model, the tools it may call and the hooks around the loop.
pub struct Agent<'a> {
    pub provider: &'a dyn LlmProvider,
    pub system: String,
    pub options: Options,
    pub tools: Vec<&'a dyn Tools>,
    pub hooks: Vec<&'a dyn Hook>,
    /// A context the provider keeps for this session; every request names it.
    pub context: Option<String>,
}

impl Agent<'_> {
    /// Append `prompt` to `history` and run until the model answers without
    /// calling a tool. `history` is the single record of the session.
    pub async fn run(
        &self,
        history: &mut Vec<Message>,
        prompt: String,
        cancel: &CancellationToken,
        budget: &Budget,
    ) -> Result<String, Failure> {
        self.run_blocks(history, vec![Block::Text { text: prompt }], cancel, budget)
            .await
    }

    /// Append a user message with arbitrary content `blocks` (e.g. text + images)
    /// to `history` and run until the model answers without calling a tool.
    pub async fn run_blocks(
        &self,
        history: &mut Vec<Message>,
        blocks: Vec<Block>,
        cancel: &CancellationToken,
        budget: &Budget,
    ) -> Result<String, Failure> {
        history.push(Message {
            role: Role::User,
            blocks,
        });
        let mut table: Vec<(ToolSpec, &dyn Tools)> = Vec::new();
        for tools in &self.tools {
            table.extend(tools.specs().into_iter().map(|spec| (spec, *tools)));
        }
        let specs: Vec<ToolSpec> = table.iter().map(|(spec, _)| spec.clone()).collect();
        let owner = |call: &ToolCall| {
            let found = table.iter().find(|(spec, _)| spec.name == call.name);
            let named = found.map(|(_, tools)| *tools);
            named.or_else(|| {
                self.tools
                    .iter()
                    .copied()
                    .find(|tools| tools.accepts(&call.name))
            })
        };
        let reads = |call: &ToolCall| owner(call).is_some_and(|tools| tools.read_only(call));
        let mut options = self.options.clone();
        let mut tools_run = 0;
        let mut iteration = 0;
        let mut pending_nudge: Option<String> = None;
        while budget.calls.load(Ordering::Acquire) > 0 {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            for hook in &self.hooks {
                hook.before_request(history, &mut options).await;
            }
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            if !budget.take_call() {
                break;
            }
            let mut req_messages = history.clone();
            let nudge = pending_nudge
                .take()
                .or_else(|| self.hooks.iter().find_map(|h| h.request_nudge()));
            if let Some(nudge) = nudge {
                let append_inline = req_messages.last().is_some_and(|m| {
                    m.role == Role::User
                        && !matches!(m.blocks.first(), Some(Block::ToolResult { .. }))
                });
                if append_inline {
                    if let Some(last) = req_messages.last_mut() {
                        // Separate with a blank line because OpenAI Chat concatenates
                        // consecutive text blocks inside a single message directly.
                        last.blocks.push(Block::Text {
                            text: format!("\n\n{nudge}"),
                        });
                    }
                } else {
                    req_messages.push(Message::text(Role::User, nudge));
                }
            }
            let request = Request {
                system: self.system.clone(),
                messages: req_messages,
                tools: specs.clone(),
                options: options.clone(),
                context_id: self.context.clone(),
            };
            iteration += 1;
            for hook in &self.hooks {
                hook.before_stream(iteration, &request.options);
            }
            let asked = std::time::Instant::now();
            let mut pieces: Option<(u64, u64)> = None;
            let piece = |pieces: &mut Option<(u64, u64)>| {
                let now = asked.elapsed().as_millis() as u64;
                *pieces = Some((pieces.map_or(now, |(first, _)| first), now));
            };
            let mut stream = self.provider.stream(request);
            // Usage of the attempt in flight; a restarted attempt is still paid for.
            let mut attempt = Usage::default();
            let mut streamed = false;
            let mut saw_reasoning = false;
            let resolved = loop {
                let next = tokio::select! {
                    _ = cancel.cancelled() => { budget.add(attempt); return Err(cancelled()); }
                    next = stream.next() => next,
                };
                match next {
                    Some(Ok(Event::TextDelta(text))) => {
                        streamed = true;
                        piece(&mut pieces);
                        self.emit(TurnEvent::Text { text });
                    }
                    Some(Ok(Event::ReasoningDelta(text))) => {
                        streamed = true;
                        saw_reasoning = true;
                        piece(&mut pieces);
                        self.emit(TurnEvent::Reasoning { text });
                    }
                    Some(Ok(Event::Usage(next))) => attempt = next,
                    Some(Ok(Event::Reset)) => {
                        budget.add(std::mem::take(&mut attempt));
                        self.reset(&mut streamed);
                        pieces = None;
                        saw_reasoning = false;
                    }
                    Some(Ok(Event::Done { reason, blocks })) => break Ok((reason, blocks)),
                    Some(Ok(Event::Telemetry(data))) => self.emit(TurnEvent::Telemetry { data }),
                    Some(Ok(Event::ToolCall(_))) => {
                        if pieces.is_some() {
                            piece(&mut pieces);
                        }
                    }
                    Some(Err(error)) => break Err(error),
                    None => {
                        break Err(Error::Interrupted(
                            "stream ended without a terminal event".into(),
                        ));
                    }
                }
            };
            budget.add(attempt);
            let (reason, mut blocks) = match resolved {
                Ok(reply) => reply,
                Err(error) => match self.recover(|hook| hook.on_error(&error, history)) {
                    Recover::Retry => {
                        self.reset(&mut streamed);
                        continue;
                    }
                    Recover::Fail(failure) => return Err(failure),
                    Recover::No => return Err(("provider_error", error.to_string())),
                },
            };
            let text: String = blocks
                .iter()
                .filter_map(|block| match block {
                    Block::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let calls: Vec<ToolCall> = blocks
                .iter()
                .filter_map(|block| match block {
                    Block::ToolCall(call) => Some(call.clone()),
                    _ => None,
                })
                .collect();
            let had_reasoning = saw_reasoning
                || blocks.iter().any(|block| {
                    matches!(
                        block,
                        Block::Reasoning { .. }
                            | Block::RedactedReasoning { .. }
                            | Block::ResponsesReasoning { .. }
                    )
                });
            self.emit(TurnEvent::ModelResponse {
                iteration,
                reason,
                usage: attempt,
                tool_calls: calls.len(),
                tool_names: calls.iter().map(|call| call.name.clone()).collect(),
                first_output_ms: pieces.map(|(first, _)| first),
                last_output_ms: pieces.map(|(_, last)| last),
            });
            if reason == StopReason::Refused {
                let message = if text.trim().is_empty() {
                    "the model refused the request".into()
                } else {
                    text
                };
                return Err(("model_refused", message));
            }
            match self.recover(|hook| hook.on_reply(reason, &calls)) {
                Recover::Retry => {
                    self.reset(&mut streamed);
                    continue;
                }
                Recover::Fail(failure) => return Err(failure),
                Recover::No => {}
            }
            if calls.is_empty() {
                if text.trim().is_empty() {
                    let remaining = budget.calls.load(Ordering::Acquire);
                    if remaining > 0
                        && let Some(nudge) = self
                            .hooks
                            .iter()
                            .find_map(|h| h.on_empty_reply(reason, had_reasoning, remaining))
                    {
                        pending_nudge = Some(nudge);
                        self.reset(&mut streamed);
                        continue;
                    }
                    return Err((
                        "empty_response",
                        "the model stopped without a response or tool call".into(),
                    ));
                }
                history.push(Message {
                    role: Role::Assistant,
                    blocks,
                });
                let go_on = (!specs.is_empty() && budget.calls.load(Ordering::Relaxed) > 0)
                    .then(|| {
                        self.hooks
                            .iter()
                            .find_map(|h| h.on_answer(&text, tools_run))
                    })
                    .flatten();
                let Some(go_on) = go_on else {
                    return Ok(text);
                };
                history.push(Message::text(Role::User, go_on));
                self.reset(&mut streamed);
                continue;
            }
            // Malformed parameters are sent back as a tool error. Keep the paired call in history.
            for block in &mut blocks {
                if let Block::ToolCall(call) = block
                    && !call.arguments.is_object()
                {
                    call.arguments = serde_json::json!({});
                }
            }
            history.push(Message {
                role: Role::Assistant,
                blocks,
            });
            for hook in &self.hooks {
                hook.before_batch(&calls);
            }
            let mut results = Vec::with_capacity(calls.len());
            let mut at = 0;
            while at < calls.len() {
                if cancel.is_cancelled() {
                    for call in &calls[at..] {
                        results.push(result(call, Output::error("turn cancelled")));
                    }
                    break;
                }
                // Neighbouring calls that only read run together.
                let end = if reads(&calls[at]) {
                    (at + 1..calls.len())
                        .find(|&i| !reads(&calls[i]))
                        .unwrap_or(calls.len())
                } else {
                    at + 1
                };
                let batch = calls[at..end].iter().map(|call| {
                    let answered = self.hooks.iter().find_map(|hook| hook.intercept(call));
                    async {
                        match answered {
                            Some(output) => (output, false),
                            None => self.execute(call, owner(call), cancel).await,
                        }
                    }
                });
                let outputs = futures::future::join_all(batch).await;
                for (call, (output, executed)) in calls[at..end].iter().zip(outputs) {
                    if executed {
                        tools_run += 1;
                    }
                    for hook in &self.hooks {
                        hook.after_tool_result(call, &output, executed);
                    }
                    results.push(result(call, output));
                }
                at = end;
            }
            history.push(Message {
                role: Role::User,
                blocks: results,
            });
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            if let Some(failure) = self.hooks.iter().find_map(|hook| hook.after_batch()) {
                return Err(failure);
            }
        }
        Err(("budget_exhausted", "model call budget exhausted".into()))
    }

    fn emit(&self, event: TurnEvent) {
        for hook in &self.hooks {
            hook.event(event.clone());
        }
    }

    /// Tell the listeners that the draft they were shown is being replaced.
    fn reset(&self, streamed: &mut bool) {
        if std::mem::take(streamed) {
            self.emit(TurnEvent::Reset);
        }
    }

    /// The first hook that wants something done decides.
    fn recover(&self, mut ask: impl FnMut(&dyn Hook) -> Recover) -> Recover {
        for hook in &self.hooks {
            let answer = ask(*hook);
            if !matches!(answer, Recover::No) {
                return answer;
            }
        }
        Recover::No
    }

    async fn execute(
        &self,
        call: &ToolCall,
        tools: Option<&dyn Tools>,
        cancel: &CancellationToken,
    ) -> (Output, bool) {
        self.emit(TurnEvent::ToolStarted { call: call.clone() });
        let (output, executed) = if call.invalid_arguments {
            (
                Output::error("incomplete tool arguments; provide a JSON object"),
                false,
            )
        } else if let Some(tools) = tools {
            let run = async {
                for hook in &self.hooks {
                    if !hook.permit(call, tools.read_only(call)).await {
                        return (Output::error("tool approval denied"), false);
                    }
                }
                (tools.run(call, cancel).await, true)
            };
            tokio::select! {
                _ = cancel.cancelled() => (Output::error("turn cancelled"), false),
                res = run => res,
            }
        } else {
            (Output::error("tool is unavailable"), false)
        };
        self.emit(TurnEvent::ToolFinished {
            id: call.id.clone(),
            name: call.name.clone(),
            output: preview(&output.content, 8192),
            is_error: output.is_error,
        });
        (output, executed)
    }
}

fn result(call: &ToolCall, output: Output) -> Block {
    Block::ToolResult {
        id: call.id.clone(),
        name: call.name.clone(),
        content: output.content,
        is_error: output.is_error,
    }
}

fn cancelled() -> Failure {
    ("cancelled", "turn cancelled".into())
}

/// The text of a tool result as listeners are shown it, cut at `max` bytes.
fn preview(blocks: &[Block], max: usize) -> String {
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
        if joined.len() > max {
            break;
        }
    }
    if joined.len() <= max {
        return joined;
    }
    format!("{}…", &joined[..joined.floor_char_boundary(max)])
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn budget_take_call_is_atomic_and_never_underflows() {
        let empty = Budget::new(0);
        assert!(!empty.take_call());
        assert_eq!(empty.calls.load(Ordering::SeqCst), 0);

        let budget = Arc::new(Budget::new(5));
        let mut handles = Vec::new();
        for _ in 0..64 {
            let b = budget.clone();
            handles.push(tokio::spawn(async move { b.take_call() }));
        }
        let mut granted = 0;
        for handle in handles {
            if handle.await.unwrap() {
                granted += 1;
            }
        }
        assert_eq!(granted, 5);
        assert_eq!(budget.calls.load(Ordering::SeqCst), 0);
        assert!(!budget.take_call());
        assert_eq!(budget.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn agent_run_does_not_underflow_when_before_request_exhausts_budget() {
        struct CountingProvider(AtomicUsize);
        impl LlmProvider for CountingProvider {
            fn stream(
                &self,
                _request: Request,
            ) -> futures::stream::BoxStream<'static, Result<Event, Error>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(futures::stream::iter(vec![Ok(Event::Done {
                    reason: StopReason::EndTurn,
                    blocks: vec![Block::Text { text: "ok".into() }],
                })]))
            }
        }

        struct DrainHook<'a>(&'a Budget);
        #[async_trait]
        impl Hook for DrainHook<'_> {
            async fn before_request(&self, _history: &mut Vec<Message>, _options: &mut Options) {
                assert!(self.0.take_call());
            }
        }

        let provider = CountingProvider(AtomicUsize::new(0));
        let budget = Budget::new(1);
        let hook = DrainHook(&budget);
        let agent = Agent {
            provider: &provider,
            system: String::new(),
            options: Options::default(),
            tools: Vec::new(),
            hooks: vec![&hook],
            context: None,
        };
        let mut history = Vec::new();
        let cancel = CancellationToken::new();
        let err = agent
            .run(&mut history, "hello".into(), &cancel, &budget)
            .await
            .unwrap_err();
        assert_eq!(err.0, "budget_exhausted");
        assert_eq!(budget.calls.load(Ordering::SeqCst), 0);
        assert_eq!(provider.0.load(Ordering::SeqCst), 0);
    }
}
