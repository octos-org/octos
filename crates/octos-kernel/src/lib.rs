//! The agent loop and nothing else.
//!
//! One loop: send the session to the model, run the tool calls of its reply,
//! append the results, repeat until the model answers without calling a tool.
//! What a product decides (which tools exist, approval, what to do about a
//! reply cut off or a request that does not fit, when to stop a model that
//! repeats itself) is not written here: it reaches the loop through [`Tools`]
//! and [`Hook`].

mod budget;

use std::collections::VecDeque;
use std::sync::{Mutex, atomic::Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use octos_llm::{
    Block, Error, Event, LlmProvider, Message, Options, Request, Role, StopReason, ToolCall,
    ToolSpec, Usage,
};
use serde::Serialize;
pub use tokio_util::sync::CancellationToken;

pub use budget::{Budget, BudgetShare, BudgetSnapshot};

/// What a tool hands back to the model.
pub struct Output {
    pub content: Vec<Block>,
    pub is_error: bool,
}

impl Output {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            content: vec![Block::Text { text: text.into() }],
            is_error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: vec![Block::Text { text: text.into() }],
            is_error: true,
        }
    }
}

/// How a run that did not produce an answer ended: a stable code and a message.
pub type Failure = (&'static str, String);

/// Delivery mode for queued `follow_up` prompts once the assistant settles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QueueDeliveryMode {
    /// Deliver one queued follow-up per assistant settlement (FIFO).
    #[default]
    OneAtATime,
    /// Drain and deliver all queued follow-ups together on the next settlement.
    All,
}

/// One checklist item reported by the built-in `update_plan` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanItem {
    pub step: String,
    pub status: String,
}

#[derive(Debug, Default)]
struct InputQueues {
    steer: Vec<String>,
    follow_up: VecDeque<String>,
}

/// Text for one running turn: immediate `steer` inputs (preempt between tools)
/// and queued `follow_up` inputs (delivered only once the assistant settles).
/// Closing and accepting input share the same lock, so a final answer cannot
/// race a successful send and lose the new message.
#[derive(Debug)]
pub struct PendingInput {
    queues: Mutex<Option<InputQueues>>,
    ready: tokio::sync::Notify,
}

impl Default for PendingInput {
    fn default() -> Self {
        Self {
            queues: Mutex::new(Some(InputQueues::default())),
            ready: tokio::sync::Notify::new(),
        }
    }
}

impl PendingInput {
    /// Enqueue an immediate steering message that preempts in-flight streaming
    /// and skips remaining tool calls in the current batch.
    pub fn push(&self, message: String) -> bool {
        let mut guard = self.queues.lock().unwrap();
        let Some(queues) = guard.as_mut() else {
            return false;
        };
        queues.steer.push(message);
        self.ready.notify_one();
        true
    }

    /// Enqueue a follow-up message that runs only after the assistant finishes
    /// its current response and tool batches without interrupting them.
    pub fn push_follow_up(&self, message: String) -> bool {
        let mut guard = self.queues.lock().unwrap();
        let Some(queues) = guard.as_mut() else {
            return false;
        };
        queues.follow_up.push_back(message);
        true
    }

    /// Number of queued follow-up messages waiting for turn settlement.
    pub fn pending_follow_up_count(&self) -> usize {
        self.queues
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |q| q.follow_up.len())
    }

    fn has_pending(&self) -> bool {
        self.queues
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|q| !q.steer.is_empty())
    }

    fn has_any_pending(&self) -> bool {
        self.queues
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|q| !q.steer.is_empty() || !q.follow_up.is_empty())
    }

    async fn wait(&self) {
        while !self.has_pending() {
            self.ready.notified().await;
        }
    }

    fn drain(&self) -> Vec<String> {
        self.queues
            .lock()
            .unwrap()
            .as_mut()
            .map(|q| std::mem::take(&mut q.steer))
            .unwrap_or_default()
    }

    fn drain_follow_up(&self, mode: QueueDeliveryMode) -> Vec<String> {
        let mut guard = self.queues.lock().unwrap();
        let Some(queues) = guard.as_mut() else {
            return Vec::new();
        };
        match mode {
            QueueDeliveryMode::OneAtATime => queues.follow_up.pop_front().into_iter().collect(),
            QueueDeliveryMode::All => queues.follow_up.drain(..).collect(),
        }
    }

    fn finish_if_empty(&self) -> bool {
        let mut guard = self.queues.lock().unwrap();
        if guard
            .as_ref()
            .is_some_and(|q| !q.steer.is_empty() || !q.follow_up.is_empty())
        {
            return false;
        }
        *guard = None;
        true
    }

    /// Return undelivered input (both steer and follow-up) on cancellation or failure.
    pub fn close(&self) -> Vec<String> {
        let Some(mut queues) = self.queues.lock().unwrap().take() else {
            return Vec::new();
        };
        queues.steer.extend(queues.follow_up);
        queues.steer
    }
}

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

    /// Whether executing this call can mutate workspace or external state
    /// (resetting the consecutive read-only exploration budget when it succeeds).
    /// Separate from [`Self::read_only`] so read-only shell commands still require
    /// approval/serialization without resetting exploration budgets.
    fn mutates_state(&self, call: &ToolCall) -> bool {
        !self.read_only(call)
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

    fn pending_input(&self) -> Option<&PendingInput> {
        None
    }

    fn on_input(&self, _text: &str) {}

    /// Called when a queued `follow_up` message is applied after the assistant settles.
    fn on_follow_up(&self, _text: &str) {}

    /// Delivery policy for queued `follow_up` messages.
    fn follow_up_mode(&self) -> QueueDeliveryMode {
        QueueDeliveryMode::OneAtATime
    }

    /// When set, finish with a tool-free response. These instructions apply only
    /// to this request and do not become part of the session transcript.
    fn reply_instructions(&self) -> Option<&str> {
        None
    }

    /// Before each request: trim the session, set the options of this request.
    async fn before_request(&self, _history: &mut Vec<Message>, _options: &mut Options) {}

    /// Optional one-shot reminder injected into the outgoing request only,
    /// without mutating session history or tool results.
    fn request_nudge(&self) -> Option<String> {
        None
    }

    /// Optional soft budget warning injected into the outgoing request when
    /// remaining headroom drops to <= 20% in any dimension.
    fn budget_notice(&self, _snapshot: &BudgetSnapshot) -> Option<String> {
        None
    }

    /// Instructions for a final grounded tool-free wrap-up when a budget
    /// dimension exhausts after work has already been performed.
    fn wrap_up_instructions(&self, _reason: &str) -> Option<String> {
        None
    }

    /// Called right before `provider.stream(request)` after request assembly,
    /// nudge resolution, cancellation checks, and call-budget acquisition.
    fn before_stream(&self, _iteration: usize, _options: &Options) {}

    fn on_error(&self, _error: &Error, _history: &mut Vec<Message>) -> Recover {
        Recover::No
    }

    /// Inspect an in-flight reasoning fragment before forwarding it. Retrying
    /// drops the stream and any partial tool arguments, preserving the transcript.
    fn on_reasoning_delta(&self, _text: &str) -> Recover {
        Recover::No
    }

    fn on_reply(&self, _reason: StopReason, _calls: &[ToolCall]) -> Recover {
        Recover::No
    }

    /// A reply containing only reasoning, including providers that report
    /// reasoning in the final blocks instead of streaming it.
    fn on_reasoning_only(&self, reason: StopReason) -> Recover {
        self.on_reply(reason, &[])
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

    /// Optionally rewrite a tool call's arguments before execution.
    fn rewrite_call(&self, _call: &ToolCall) -> Option<ToolCall> {
        None
    }

    /// Apply a single pre-call decision. A response stops the call before any
    /// permission request. All interceptors see the final rewritten arguments.
    fn prepare_call(&self, call: &mut ToolCall) -> Option<Output> {
        if let Some(rewritten) = self.rewrite_call(call) {
            *call = rewritten;
        }
        None
    }

    /// Optionally transform a tool's output before it is recorded into history.
    fn transform_result(&self, _call: &ToolCall, _output: &mut Output, _executed: bool) {}

    /// Whether the call may run.
    async fn permit(&self, _call: &ToolCall, _read_only: bool) -> bool {
        true
    }

    /// An explicit approval decision prevented execution.
    fn on_approval_denied(&self, _call: &ToolCall, _read_only: bool) {}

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
    Warning {
        message: String,
    },
    ToolStarted {
        call: ToolCall,
    },
    ToolProgress {
        id: String,
        output: String,
    },
    /// A tool produced a workspace deliverable file (e.g. a completed workflow report).
    Deliverable {
        path: String,
    },
    /// The model updated its structured execution plan via `update_plan`.
    PlanUpdated {
        explanation: Option<String>,
        plan: Vec<PlanItem>,
    },
    /// A queued follow-up user prompt was applied after the assistant settled.
    FollowUpApplied {
        text: String,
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

/// A model, the tools it may call and the hooks around the loop.
pub struct Agent<'a> {
    pub provider: &'a dyn LlmProvider,
    pub system: String,
    pub options: Options,
    pub tools: Vec<&'a dyn Tools>,
    /// Optional exact tool schema prefix sent in `Request::tools` (e.g. for
    /// OASP `ctx.fork` subagents that inherit the parent's KV prefix while
    /// confining execution strictly to `self.tools`).
    pub request_tools: Option<Vec<ToolSpec>>,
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
        let mut options = self.options.clone();
        let mut tools_run = 0;
        let mut iteration = 0;
        let mut pending_nudge: Option<String> = None;
        let mut last_specs: Vec<ToolSpec> = self.request_tools.clone().unwrap_or_default();
        let input = self.hooks.iter().find_map(|hook| hook.pending_input());
        'session: loop {
            let exhausted_reason: &'static str = 'turn: loop {
                if cancel.is_cancelled() {
                    return Err(cancelled());
                }
                if let Some(input) = input {
                    for text in input.drain() {
                        pending_nudge = None;
                        budget.reset_read_only();
                        for hook in &self.hooks {
                            hook.on_input(&text);
                        }
                        history.push(Message::text(Role::User, text));
                    }
                }
                let snap = budget.snapshot();
                if let Some(reason) = snap.exhausted_reason() {
                    if reason == "read_only_budget"
                        && let Some(input) = input
                        && self.drain_follow_ups_into_history(
                            input,
                            history,
                            budget,
                            &mut pending_nudge,
                        )
                    {
                        continue 'turn;
                    }
                    break 'turn reason;
                }
                for hook in &self.hooks {
                    hook.before_request(history, &mut options).await;
                }
                if cancel.is_cancelled() {
                    return Err(cancelled());
                }
                if !limit_output(budget, &mut options) {
                    break 'turn "output_token_budget";
                }
                if budget
                    .deadline_instant()
                    .is_some_and(|d| d <= std::time::Instant::now())
                {
                    break 'turn "time_budget";
                }
                if !budget.take_call() {
                    break 'turn "call_budget";
                }
                let mut req_messages = history.clone();
                let post_snap = budget.snapshot();
                let nudge = pending_nudge
                    .take()
                    .or_else(|| self.hooks.iter().find_map(|h| h.request_nudge()))
                    .or_else(|| self.hooks.iter().find_map(|h| h.budget_notice(&post_snap)));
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
                let reply_instructions =
                    self.hooks.iter().find_map(|hook| hook.reply_instructions());
                if let Some(instructions) = reply_instructions {
                    req_messages.push(Message::text(Role::User, instructions));
                }
                let reply_only = reply_instructions.is_some();
                // Rebuild tool declarations each iteration so tools activated dynamically
                // (e.g. via MCP `tool_search`) become callable on the next step of the
                // same turn. `self.request_tools` pins declarations for OASP `ctx.fork`.
                let mut table: Vec<(ToolSpec, &dyn Tools)> = Vec::new();
                for tools in &self.tools {
                    table.extend(tools.specs().into_iter().map(|spec| (spec, *tools)));
                }
                let specs: Vec<ToolSpec> = self
                    .request_tools
                    .clone()
                    .unwrap_or_else(|| table.iter().map(|(spec, _)| spec.clone()).collect());
                last_specs = specs.clone();
                let default_owner = |call: &ToolCall| {
                    let found = table.iter().find(|(spec, _)| spec.name == call.name);
                    let named = found.map(|(_, tools)| *tools);
                    named.or_else(|| {
                        self.tools
                            .iter()
                            .copied()
                            .find(|tools| tools.accepts(&call.name))
                    })
                };
                let owner = |call: &ToolCall| {
                    if reply_only {
                        None
                    } else {
                        default_owner(call)
                    }
                };
                let reads =
                    |call: &ToolCall| owner(call).is_some_and(|tools| tools.read_only(call));
                let request = Request {
                    system: self.system.clone(),
                    messages: req_messages,
                    // Preserve tool declarations when continuing a server-side KV context
                    // (e.g. OASP) so reply-only wrap-up does not invalidate the KV prefix.
                    tools: if reply_only && self.context.is_none() {
                        Vec::new()
                    } else {
                        specs.clone()
                    },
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
                // Usage of the attempt in flight; a restarted or aborted attempt is still paid for.
                let mut attempt = Usage::default();
                let mut attempt_streamed_bytes: usize = 0;
                let mut streamed = false;
                let mut saw_reasoning = false;
                let mut visible = String::new();
                let pending = async {
                    match input {
                        Some(input) => input.wait().await,
                        None => std::future::pending().await,
                    }
                };
                let deadline_fut = async {
                    match budget.deadline_instant() {
                        Some(d) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await
                        }
                        None => std::future::pending().await,
                    }
                };
                tokio::pin!(pending);
                tokio::pin!(deadline_fut);
                let mut stream_exhausted: Option<&'static str> = None;
                let resolved = loop {
                    let next = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            Budget::credit_partial_output(&mut attempt, attempt_streamed_bytes);
                            budget.add(attempt);
                            return Err(cancelled());
                        }
                        _ = &mut pending => {
                            Budget::credit_partial_output(&mut attempt, attempt_streamed_bytes);
                            budget.add(attempt);
                            if !visible.trim().is_empty() {
                                history.push(Message::text(Role::Assistant, visible));
                            }
                            // Drop the unfinished request, including partial tool arguments.
                            continue 'turn;
                        }
                        _ = &mut deadline_fut => {
                            stream_exhausted = Some("time_budget");
                            break Err(Error::Interrupted("turn deadline reached mid-stream".into()));
                        }
                        next = stream.next() => next,
                    };
                    match next {
                        Some(Ok(Event::TextDelta(text))) => {
                            attempt_streamed_bytes =
                                attempt_streamed_bytes.saturating_add(text.len());
                            if input.is_some() {
                                visible.push_str(&text);
                            }
                            streamed = true;
                            piece(&mut pieces);
                            self.emit(TurnEvent::Text { text });
                            if budget.remaining_output_tokens().is_some_and(|rem| {
                                (attempt_streamed_bytes as u64).div_ceil(4) >= rem
                            }) {
                                stream_exhausted = Some("output_token_budget");
                                break Err(Error::Interrupted(
                                    "turn output token budget reached mid-stream".into(),
                                ));
                            }
                        }
                        Some(Ok(Event::ReasoningDelta(text))) => {
                            attempt_streamed_bytes =
                                attempt_streamed_bytes.saturating_add(text.len());
                            match self.recover(|hook| hook.on_reasoning_delta(&text)) {
                                Recover::No => {}
                                action => {
                                    drop(stream);
                                    Budget::credit_partial_output(
                                        &mut attempt,
                                        attempt_streamed_bytes,
                                    );
                                    budget.add(attempt);
                                    self.reset(&mut streamed);
                                    if let Recover::Fail(failure) = action {
                                        return Err(failure);
                                    }
                                    continue 'turn;
                                }
                            }
                            streamed = true;
                            saw_reasoning = true;
                            piece(&mut pieces);
                            self.emit(TurnEvent::Reasoning { text });
                            if budget.remaining_output_tokens().is_some_and(|rem| {
                                (attempt_streamed_bytes as u64).div_ceil(4) >= rem
                            }) {
                                stream_exhausted = Some("output_token_budget");
                                break Err(Error::Interrupted(
                                    "turn output token budget reached mid-stream".into(),
                                ));
                            }
                        }
                        Some(Ok(Event::Usage(next))) => attempt = next,
                        Some(Ok(Event::Reset)) => {
                            visible.clear();
                            Budget::credit_partial_output(&mut attempt, attempt_streamed_bytes);
                            attempt_streamed_bytes = 0;
                            budget.add(std::mem::take(&mut attempt));
                            self.reset(&mut streamed);
                            pieces = None;
                            saw_reasoning = false;
                        }
                        Some(Ok(Event::Done { reason, blocks })) => break Ok((reason, blocks)),
                        Some(Ok(Event::Telemetry(data))) => {
                            self.emit(TurnEvent::Telemetry { data })
                        }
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
                drop(stream);
                Budget::credit_partial_output(&mut attempt, attempt_streamed_bytes);
                budget.add(attempt);
                if let Some(reason) = stream_exhausted {
                    self.reset(&mut streamed);
                    break 'turn reason;
                }
                let (reason, mut blocks) = match resolved {
                    Ok(reply) => reply,
                    Err(error) => match self.recover(|hook| hook.on_error(&error, history)) {
                        Recover::Retry => {
                            self.reset(&mut streamed);
                            continue;
                        }
                        Recover::Fail(failure) => return Err(failure),
                        Recover::No => return Err(provider_failure(error)),
                    },
                };
                let (text, calls) = match self
                    .model_response(iteration, reason, attempt, pieces, &blocks, reply_only)
                {
                    Ok(reply) => reply,
                    Err(failure) => {
                        self.reset(&mut streamed);
                        return Err(failure);
                    }
                };
                let had_reasoning = saw_reasoning
                    || blocks.iter().any(|block| {
                        matches!(
                            block,
                            Block::Reasoning { .. }
                                | Block::RedactedReasoning { .. }
                                | Block::ResponsesReasoning { .. }
                        )
                    });
                let empty = calls.is_empty() && text.trim().is_empty();
                let recovery = self.recover(|hook| {
                    if empty && had_reasoning {
                        hook.on_reasoning_only(reason)
                    } else {
                        hook.on_reply(reason, &calls)
                    }
                });
                match recovery {
                    Recover::Retry => {
                        self.reset(&mut streamed);
                        continue;
                    }
                    Recover::Fail(failure) => return Err(failure),
                    Recover::No => {}
                }
                if calls.is_empty() {
                    if reason == StopReason::MaxTokens {
                        return Err((
                            "output_truncated",
                            "model output was truncated before completing".into(),
                        ));
                    }
                    if empty {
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
                    let go_on = (!reply_only
                        && !specs.is_empty()
                        && budget.calls.load(Ordering::Relaxed) > 0)
                        .then(|| {
                            self.hooks
                                .iter()
                                .find_map(|h| h.on_answer(&text, tools_run))
                        })
                        .flatten();
                    let Some(go_on) = go_on else {
                        if let Some(input) = input {
                            if input.has_pending() {
                                continue;
                            }
                            if self.drain_follow_ups_into_history(
                                input,
                                history,
                                budget,
                                &mut pending_nudge,
                            ) {
                                self.reset(&mut streamed);
                                continue;
                            }
                            if !input.finish_if_empty() {
                                continue;
                            }
                        }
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
                let mut batch_had_mutation = false;
                let mut batch_executed_any = false;
                let mut results = Vec::with_capacity(calls.len());
                let mut at = 0;
                let mut deferred_write = None;
                while at < calls.len() {
                    let skipped = if cancel.is_cancelled() {
                        Some("turn cancelled")
                    } else if self
                        .hooks
                        .iter()
                        .any(|hook| hook.reply_instructions().is_some())
                    {
                        Some("not executed: only a final answer is allowed")
                    } else if input.is_some_and(PendingInput::has_pending) {
                        Some("not executed: new user input arrived before this call")
                    } else {
                        None
                    };
                    if let Some(reason) = skipped {
                        for call in &calls[at..] {
                            let mut output = Output::error(reason);
                            if let Some(prepared) = deferred_write.take() {
                                for hook in &self.hooks {
                                    hook.transform_result(&prepared, &mut output, false);
                                }
                                for hook in &self.hooks {
                                    hook.after_tool_result(&prepared, &output, false);
                                }
                            }
                            results.push(result(call, output));
                        }
                        break;
                    }
                    // An extension can change a read-only command into a write.
                    // Keep that decision for the next slice without invoking it twice.
                    let mut prepared = Vec::new();
                    for original in &calls[at..] {
                        if !prepared.is_empty() && !reads(original) {
                            break;
                        }
                        if let Some(write) = deferred_write.take() {
                            prepared.push((write, None));
                            break;
                        }
                        let mut effective = original.clone();
                        let blocked = self
                            .hooks
                            .iter()
                            .find_map(|h| h.prepare_call(&mut effective));
                        let read_only = reads(&effective);
                        if !read_only && blocked.is_none() && !prepared.is_empty() {
                            deferred_write = Some(effective);
                            break;
                        }
                        prepared.push((effective, blocked));
                        if !read_only {
                            break;
                        }
                    }
                    let end = at + prepared.len();
                    let batch = prepared.into_iter().map(|(effective, blocked)| {
                        let answered = blocked.or_else(|| {
                            self.hooks
                                .iter()
                                .find_map(|hook| hook.intercept(&effective))
                        });
                        async move {
                            let (mut output, executed) = match answered {
                                Some(output) => (output, false),
                                None => self.execute(&effective, owner(&effective), cancel).await,
                            };
                            for hook in &self.hooks {
                                hook.transform_result(&effective, &mut output, executed);
                            }
                            (effective, output, executed)
                        }
                    });
                    let outputs = futures::future::join_all(batch).await;
                    for (original, (call, output, executed)) in calls[at..end].iter().zip(outputs) {
                        let mutates = owner(&call).is_some_and(|t| t.mutates_state(&call));
                        if executed {
                            tools_run += 1;
                            batch_executed_any = true;
                            if mutates && !output.is_error {
                                batch_had_mutation = true;
                            }
                        }
                        for hook in &self.hooks {
                            hook.after_tool_result(&call, &output, executed);
                        }
                        results.push(result(original, output));
                    }
                    at = end;
                }
                if batch_had_mutation {
                    budget.reset_read_only();
                } else if batch_executed_any {
                    budget.record_read_only_step();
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
            };
            let reason = exhausted_reason;
            if iteration > 0 && !cancel.is_cancelled() && budget.take_wrap_up() {
                match self
                    .final_grounded_wrap_up(
                        history,
                        &mut options,
                        &last_specs,
                        reason,
                        iteration,
                        input,
                        cancel,
                        budget,
                    )
                    .await
                {
                    WrapUpOutcome::Completed(text) => return Ok(text),
                    WrapUpOutcome::ContinueTurn => {
                        budget.reset_read_only();
                        continue 'session;
                    }
                    WrapUpOutcome::Failed(failure) => return Err(failure),
                    WrapUpOutcome::Unavailable => {}
                }
            }
            return Err((
                "budget_exhausted",
                format!("turn budget exhausted ({reason})"),
            ));
        }
    }

    fn drain_follow_ups_into_history(
        &self,
        input: &PendingInput,
        history: &mut Vec<Message>,
        budget: &Budget,
        pending_nudge: &mut Option<String>,
    ) -> bool {
        let mode = self
            .hooks
            .iter()
            .find_map(|h| {
                let m = h.follow_up_mode();
                (m != QueueDeliveryMode::OneAtATime).then_some(m)
            })
            .unwrap_or(QueueDeliveryMode::OneAtATime);
        let follow_ups = input.drain_follow_up(mode);
        if follow_ups.is_empty() {
            return false;
        }
        *pending_nudge = None;
        budget.reset_read_only();
        for follow_up in follow_ups {
            self.emit(TurnEvent::FollowUpApplied {
                text: follow_up.clone(),
            });
            for hook in &self.hooks {
                hook.on_follow_up(&follow_up);
            }
            history.push(Message::text(Role::User, follow_up));
        }
        true
    }

    /// Perform one final tool-free grounded wrap-up call when a budget dimension
    /// exhausts after real work has already taken place, so open-ended tasks
    /// converge with a structured answer instead of crashing with `budget_exhausted`.
    #[allow(clippy::too_many_arguments)]
    async fn final_grounded_wrap_up(
        &self,
        history: &mut Vec<Message>,
        options: &mut Options,
        specs: &[ToolSpec],
        reason: &'static str,
        iteration: usize,
        input: Option<&PendingInput>,
        cancel: &CancellationToken,
        budget: &Budget,
    ) -> WrapUpOutcome {
        if let Some(input) = input {
            for text in input.drain() {
                for hook in &self.hooks {
                    hook.on_input(&text);
                }
                history.push(Message::text(Role::User, text));
            }
        }
        self.emit(TurnEvent::Warning {
            message: format!(
                "Turn budget reached ({reason}). Generating a final grounded answer from the evidence gathered so far."
            ),
        });
        for hook in &self.hooks {
            hook.before_request(history, options).await;
        }
        if cancel.is_cancelled() {
            return WrapUpOutcome::Failed(cancelled());
        }
        let wrap_up = self
            .hooks
            .iter()
            .find_map(|h| h.wrap_up_instructions(reason))
            .unwrap_or_else(|| {
                "The turn's exploration/execution budget has been reached. Provide a concise, \
                 grounded final answer in the user's language summarizing all verified findings \
                 and deliverables obtained so far, and clearly state anything unfinished or \
                 unverified. Do not invent unverified facts. No tools are available for this final response."
                    .to_string()
            });
        let mut req_messages = history.clone();
        req_messages.push(Message::text(Role::User, wrap_up));
        let mut final_options = options.clone();
        if !limit_output(budget, &mut final_options) {
            return WrapUpOutcome::Unavailable;
        }
        if final_options.effort.is_some() {
            final_options.effort = Some(octos_llm::Effort::Off);
        }
        let request = Request {
            system: self.system.clone(),
            messages: req_messages,
            // Preserve tool schema prefix when continuing a server KV context (e.g. OASP).
            tools: if self.context.is_some() {
                specs.to_vec()
            } else {
                Vec::new()
            },
            options: final_options,
            context_id: self.context.clone(),
        };
        for hook in &self.hooks {
            hook.before_stream(iteration + 1, &request.options);
        }
        let asked = std::time::Instant::now();
        let mut pieces: Option<(u64, u64)> = None;
        let mut stream = self.provider.stream(request);
        let mut attempt = Usage::default();
        let mut attempt_streamed_bytes: usize = 0;
        let mut streamed = false;
        let wrap_deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        let deadline_fut = tokio::time::sleep_until(tokio::time::Instant::from_std(wrap_deadline));
        tokio::pin!(deadline_fut);
        let resolved = loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    Budget::credit_partial_output(&mut attempt, attempt_streamed_bytes);
                    budget.add(attempt);
                    return WrapUpOutcome::Failed(cancelled());
                }
                _ = &mut deadline_fut => {
                    break Err(Error::Interrupted("wrap-up timed out".into()));
                }
                next = stream.next() => next,
            };
            match next {
                Some(Ok(Event::TextDelta(text))) => {
                    attempt_streamed_bytes = attempt_streamed_bytes.saturating_add(text.len());
                    streamed = true;
                    let now = asked.elapsed().as_millis() as u64;
                    pieces = Some((pieces.map_or(now, |(first, _)| first), now));
                    self.emit(TurnEvent::Text { text });
                }
                Some(Ok(Event::ReasoningDelta(text))) => {
                    attempt_streamed_bytes = attempt_streamed_bytes.saturating_add(text.len());
                    streamed = true;
                    let now = asked.elapsed().as_millis() as u64;
                    pieces = Some((pieces.map_or(now, |(first, _)| first), now));
                    self.emit(TurnEvent::Reasoning { text });
                }
                Some(Ok(Event::Usage(next))) => attempt = next,
                Some(Ok(Event::Reset)) => {
                    Budget::credit_partial_output(&mut attempt, attempt_streamed_bytes);
                    attempt_streamed_bytes = 0;
                    budget.add(std::mem::take(&mut attempt));
                    self.reset(&mut streamed);
                    pieces = None;
                }
                Some(Ok(Event::Done { reason, blocks })) => break Ok((reason, blocks)),
                Some(Ok(Event::Telemetry(data))) => self.emit(TurnEvent::Telemetry { data }),
                Some(Ok(Event::ToolCall(_))) => {}
                Some(Err(err)) => break Err(err),
                None => break Err(Error::Interrupted("wrap-up stream ended early".into())),
            }
        };
        drop(stream);
        Budget::credit_partial_output(&mut attempt, attempt_streamed_bytes);
        budget.add(attempt);
        let (stop_reason, blocks) = match resolved {
            Ok(reply) => reply,
            Err(error) => {
                self.reset(&mut streamed);
                return WrapUpOutcome::Failed(provider_failure(error));
            }
        };
        let text =
            match self.model_response(iteration + 1, stop_reason, attempt, pieces, &blocks, true) {
                Ok((text, _)) => text,
                Err(failure) => {
                    self.reset(&mut streamed);
                    return WrapUpOutcome::Failed(failure);
                }
            };
        if stop_reason == StopReason::MaxTokens {
            return WrapUpOutcome::Failed((
                "output_truncated",
                "final wrap-up response was truncated before completing".into(),
            ));
        }
        if text.trim().is_empty() {
            return WrapUpOutcome::Unavailable;
        }
        history.push(Message {
            role: Role::Assistant,
            blocks,
        });
        if let Some(input) = input {
            if reason == "read_only_budget"
                && budget.calls.load(Ordering::Acquire) > 0
                && !cancel.is_cancelled()
                && input.has_any_pending()
            {
                let mut ignored_nudge = None;
                let _ =
                    self.drain_follow_ups_into_history(input, history, budget, &mut ignored_nudge);
                return WrapUpOutcome::ContinueTurn;
            }
            // Close the input queue atomically when empty; if new input arrived
            // under a hard budget, leave it queued so the caller's `close()`
            // returns it via `turn/steer_dropped` rather than silently losing it.
            let _ = input.finish_if_empty();
        }
        WrapUpOutcome::Completed(text)
    }

    /// A retained OASP prefix may still advertise tools during a final answer.
    /// Report what the model returned before rejecting any unpaired calls.
    fn model_response(
        &self,
        iteration: usize,
        reason: StopReason,
        usage: Usage,
        pieces: Option<(u64, u64)>,
        blocks: &[Block],
        reply_only: bool,
    ) -> Result<(String, Vec<ToolCall>), Failure> {
        let mut text = String::new();
        let mut calls = Vec::new();
        for block in blocks {
            match block {
                Block::Text { text: part } => text.push_str(part),
                Block::ToolCall(call) => calls.push(call.clone()),
                _ => {}
            }
        }
        self.emit(TurnEvent::ModelResponse {
            iteration,
            reason,
            usage,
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
        if reply_only && (reason == StopReason::ToolUse || !calls.is_empty()) {
            if reason == StopReason::MaxTokens {
                return Err(("output_truncated", "final tool call was truncated".into()));
            }
            return Err((
                "tool_loop",
                "The model requested more tools instead of returning a final answer.".into(),
            ));
        }
        Ok((text, calls))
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
                let read_only = tools.read_only(call);
                for hook in &self.hooks {
                    if !hook.permit(call, read_only).await {
                        for listener in &self.hooks {
                            listener.on_approval_denied(call, read_only);
                        }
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

fn limit_output(budget: &Budget, options: &mut Options) -> bool {
    if let Some(remaining) = budget.remaining_output_tokens() {
        let limit = u32::try_from(remaining).unwrap_or(u32::MAX);
        if limit == 0 {
            return false;
        }
        if options.max_output_tokens == 0 || options.max_output_tokens > limit {
            options.max_output_tokens = limit;
        }
    }
    true
}

fn provider_failure(error: Error) -> Failure {
    let code = match error {
        Error::StreamIdle => "stream_idle",
        Error::StreamAborted(_) => "stream_aborted",
        _ => "provider_error",
    };
    (code, error.to_string())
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

enum WrapUpOutcome {
    Completed(String),
    ContinueTurn,
    Failed(Failure),
    Unavailable,
}

#[cfg(test)]
mod tests;
