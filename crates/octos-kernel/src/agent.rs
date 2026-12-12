//! The loop: stream an assistant message, run its tool calls, repeat.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use eyre::{Result, eyre};
use futures::StreamExt;
use octos_core::chat_config::{ChatConfig, ReasoningEffort};
use octos_core::llm_types::{StopReason, StreamEvent, TokenUsage, ToolSpec};
use octos_core::{Message, MessageRole, ToolCall};

use crate::{
    CancellationToken, Compaction, Event, Extension, Hook, Model, Tool, ToolOutput, Turn,
    TurnDecision,
};

/// A model, the tools it may call and the hooks around the loop.
/// Tools and hooks may borrow from the caller for `'a`.
pub struct Agent<'a> {
    pub model: Arc<dyn Model + 'a>,
    pub tools: Vec<Arc<dyn Tool + 'a>>,
    pub hooks: Vec<Arc<dyn Hook + 'a>>,
    pub chat: ChatConfig,
    pub compaction: Compaction,
}

/// Why a run returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    /// The model stopped asking for tools and nothing was queued.
    Done,
    /// A hook ended the run, or every call of a tool batch asked to terminate.
    Stopped,
    Cancelled,
    /// A model call or compaction failed; see [`RunOutcome::error`].
    Failed,
}

/// What a run did. Usage and messages are reported on every ending, a failed
/// run included, so nothing already spent or appended is lost.
#[derive(Debug)]
pub struct RunOutcome {
    pub end: RunEnd,
    /// Set when `end` is [`RunEnd::Failed`].
    pub error: Option<eyre::Report>,
    /// Tokens used by every model call of the run, compaction included.
    pub usage: TokenUsage,
    /// Messages the run appended, in order.
    pub messages: Vec<Message>,
}

/// One streamed assistant message.
struct Streamed {
    message: Message,
    stop: StopReason,
    /// Tool call id -> why its arguments could not be parsed.
    bad_arguments: HashMap<String, String>,
    cancelled: bool,
}

impl<'a> Agent<'a> {
    pub fn new(model: Arc<dyn Model + 'a>) -> Self {
        Self {
            model,
            tools: Vec::new(),
            hooks: Vec::new(),
            chat: ChatConfig::default(),
            compaction: Compaction::default(),
        }
    }

    pub fn with_extension(mut self, extension: &dyn Extension) -> Self {
        for tool in extension.tools() {
            self.tools.push(tool);
        }
        if let Some(hook) = extension.hook() {
            self.hooks.push(hook);
        }
        self
    }

    /// Append `prompts` to `session` and run until the model stops asking for
    /// tools. `session` is the single source of truth: it is appended to, and
    /// compacted in place when the next request would not fit.
    pub async fn run(
        &self,
        session: &mut Vec<Message>,
        prompts: Vec<Message>,
        cancel: &CancellationToken,
    ) -> RunOutcome {
        let mut out = RunOutcome {
            end: RunEnd::Done,
            error: None,
            usage: TokenUsage::default(),
            messages: Vec::new(),
        };
        match self.run_loop(session, prompts, cancel, &mut out).await {
            Ok(end) => out.end = end,
            Err(error) => {
                out.end = RunEnd::Failed;
                out.error = Some(error);
            }
        }
        out
    }

    async fn run_loop(
        &self,
        session: &mut Vec<Message>,
        prompts: Vec<Message>,
        cancel: &CancellationToken,
        out: &mut RunOutcome,
    ) -> Result<RunEnd> {
        let specs: Vec<ToolSpec> = self.tools.iter().map(|tool| tool.spec()).collect();
        let mut pending = prompts;
        pending.extend(self.steering().await);
        // Changed at most once per run, when a reply is cut off; see `reply`.
        let mut chat = self.chat.clone();
        let mut enlarged = false;
        loop {
            let mut more_tools = true;
            let mut continue_once = false;
            while more_tools || !pending.is_empty() {
                self.emit(Event::TurnStart);
                for message in pending.drain(..) {
                    self.append(session, out, message);
                }
                let compacted = self.compaction.run(&*self.model, session, &specs, cancel);
                // The summary call is part of this turn's spend.
                let mut turn_usage = TokenUsage::default();
                if let Some(compacted) = compacted.await? {
                    add_usage(&mut turn_usage, &compacted.usage);
                    self.emit(Event::Compacted {
                        tokens_before: compacted.tokens_before,
                        tokens_after: compacted.tokens_after,
                        replaced: compacted.replaced,
                        summary: compacted.summary,
                    });
                }

                let streamed = self
                    .reply(
                        session,
                        &specs,
                        &mut chat,
                        &mut enlarged,
                        cancel,
                        &mut turn_usage,
                    )
                    .await;
                add_usage(&mut out.usage, &turn_usage);
                let streamed = streamed?;
                if streamed.cancelled {
                    if !streamed.message.content.is_empty() {
                        self.append(session, out, streamed.message);
                    }
                    return Ok(RunEnd::Cancelled);
                }
                let assistant = streamed.message;
                let calls = assistant.tool_calls.clone().unwrap_or_default();
                self.append(session, out, assistant.clone());

                let outputs = if streamed.stop == StopReason::MaxTokens {
                    // The reply was cut off, so the arguments may be truncated.
                    calls
                        .iter()
                        .map(|call| self.refuse_truncated(call))
                        .collect()
                } else {
                    self.run_tools(&specs, &calls, &streamed.bad_arguments, cancel)
                        .await
                };
                more_tools = !calls.is_empty() && !outputs.iter().all(|o| o.terminate);
                let stopped_by_tools = !calls.is_empty() && !more_tools;
                let mut results = Vec::with_capacity(calls.len());
                for (call, output) in calls.iter().zip(outputs) {
                    let result = Message {
                        role: MessageRole::Tool,
                        tool_call_id: Some(call.id.clone()),
                        media: output.media,
                        ..Message::user(output.content)
                    };
                    results.push(result.clone());
                    self.append(session, out, result);
                }

                let turn = Turn {
                    assistant: &assistant,
                    stop: streamed.stop,
                    tool_results: &results,
                    usage: &turn_usage,
                    session,
                };
                let decision = self.after_turn(&turn).await;
                self.emit(Event::TurnEnd);
                if cancel.is_cancelled() {
                    return Ok(RunEnd::Cancelled);
                }
                if decision == TurnDecision::End || stopped_by_tools {
                    return Ok(RunEnd::Stopped);
                }
                pending = self.steering().await;
                continue_once =
                    decision == TurnDecision::Continue && !more_tools && pending.is_empty();
            }
            pending = self.follow_up().await;
            if pending.is_empty() && !continue_once {
                return Ok(RunEnd::Done);
            }
        }
    }

    fn append(&self, session: &mut Vec<Message>, out: &mut RunOutcome, message: Message) {
        self.emit(Event::Message(message.clone()));
        out.messages.push(message.clone());
        session.push(message);
    }

    fn emit(&self, event: Event) {
        for hook in &self.hooks {
            hook.on_event(&event);
        }
    }

    async fn steering(&self) -> Vec<Message> {
        let mut messages = Vec::new();
        for hook in &self.hooks {
            messages.extend(hook.steering().await);
        }
        messages
    }

    async fn follow_up(&self) -> Vec<Message> {
        let mut messages = Vec::new();
        for hook in &self.hooks {
            messages.extend(hook.follow_up().await);
        }
        messages
    }

    /// The first hook that does not answer `Natural` decides.
    async fn after_turn(&self, turn: &Turn<'_>) -> TurnDecision {
        let mut decision = TurnDecision::Natural;
        for hook in &self.hooks {
            let answer = hook.after_turn(turn).await;
            if decision == TurnDecision::Natural {
                decision = answer;
            }
        }
        decision
    }

    /// One assistant message that holds an answer or a tool call. A reply the
    /// output limit cut off before any text, leaving no call or a call with
    /// broken arguments, is asked for again with reasoning off and twice the
    /// limit, up to a quarter of the context. That happens once per run.
    async fn reply(
        &self,
        session: &[Message],
        specs: &[ToolSpec],
        chat: &mut ChatConfig,
        enlarged: &mut bool,
        cancel: &CancellationToken,
        usage: &mut TokenUsage,
    ) -> Result<Streamed> {
        loop {
            let streamed = self.stream(session, specs, chat, cancel, usage).await?;
            let message = &streamed.message;
            let cut_off = streamed.stop == StopReason::MaxTokens
                && message.content.is_empty()
                && (message.tool_calls.is_none() || !streamed.bad_arguments.is_empty());
            if cut_off && !*enlarged {
                let cap = (self.compaction.context_tokens / 4).clamp(1024, 32768);
                let larger = chat.max_tokens.map(|n| n.saturating_mul(2).min(cap).max(n));
                let off = Some(ReasoningEffort::Disabled);
                if larger != chat.max_tokens || chat.reasoning_effort != off {
                    chat.max_tokens = larger;
                    chat.reasoning_effort = off;
                    *enlarged = true;
                    continue;
                }
            }
            if streamed.cancelled || !message.content.is_empty() || message.tool_calls.is_some() {
                return Ok(streamed);
            }
            return Err(match streamed.stop {
                StopReason::MaxTokens => eyre!("the reply hit the output token limit"),
                _ => eyre!("the model returned an empty response"),
            });
        }
    }

    /// Stream one assistant message. Deltas are emitted as they arrive.
    async fn stream(
        &self,
        session: &[Message],
        specs: &[ToolSpec],
        chat: &ChatConfig,
        cancel: &CancellationToken,
        usage: &mut TokenUsage,
    ) -> Result<Streamed> {
        let mut request = std::borrow::Cow::Borrowed(session);
        for hook in &self.hooks {
            request = hook.before_request(request.into_owned()).await.into();
        }
        let mut stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(Streamed::cancelled(String::new())),
            stream = self.model.stream(&request, specs, chat) => stream?,
        };

        let mut text = String::new();
        let mut reasoning = String::new();
        // index -> (id, name, arguments as JSON text, provider metadata)
        let mut partial: BTreeMap<usize, (String, String, String, Option<serde_json::Value>)> =
            BTreeMap::new();
        let mut stop = StopReason::EndTurn;
        // Providers report usage as a running total, so only the last one counts.
        let mut last_usage = None;
        let mut failure = None;
        loop {
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    add_usage(usage, &last_usage.unwrap_or_default());
                    return Ok(Streamed::cancelled(text));
                }
                event = stream.next() => event,
            };
            match event {
                None => break,
                Some(StreamEvent::TextDelta(delta)) => {
                    text.push_str(&delta);
                    self.emit(Event::TextDelta(delta));
                }
                Some(StreamEvent::ReasoningDelta(delta)) => {
                    reasoning.push_str(&delta);
                    self.emit(Event::ReasoningDelta(delta));
                }
                Some(StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_delta,
                }) => {
                    let call = partial.entry(index).or_default();
                    if let Some(id) = id {
                        call.0 = id;
                    }
                    if let Some(name) = name {
                        call.1 = name;
                    }
                    call.2.push_str(&arguments_delta);
                }
                Some(StreamEvent::ToolCallMetadata { index, metadata }) => {
                    partial.entry(index).or_default().3 = Some(metadata);
                }
                Some(StreamEvent::Usage(total)) => last_usage = Some(total),
                Some(StreamEvent::Done(reason)) => stop = reason,
                Some(StreamEvent::Error(error)) => {
                    failure = Some(eyre!(error));
                    break;
                }
                Some(StreamEvent::ProviderIndex(_)) => {}
            }
        }

        add_usage(usage, &last_usage.unwrap_or_default());
        if let Some(failure) = failure {
            return Err(failure);
        }

        let mut bad_arguments = HashMap::new();
        let mut calls = Vec::with_capacity(partial.len());
        for (index, (id, name, arguments, metadata)) in partial {
            let id = if id.is_empty() {
                format!("call_{index}")
            } else {
                id
            };
            let arguments = if arguments.trim().is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str(&arguments).unwrap_or_else(|error| {
                    bad_arguments.insert(id.clone(), error.to_string());
                    serde_json::json!({})
                })
            };
            calls.push(ToolCall {
                id,
                name,
                arguments,
                metadata,
            });
        }
        Ok(Streamed {
            message: Message {
                tool_calls: (!calls.is_empty()).then_some(calls),
                reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
                ..Message::assistant(text)
            },
            stop,
            bad_arguments,
            cancelled: false,
        })
    }

    /// Run a batch of tool calls; outputs come back in call order.
    async fn run_tools(
        &self,
        specs: &[ToolSpec],
        calls: &[ToolCall],
        bad_arguments: &HashMap<String, String>,
        cancel: &CancellationToken,
    ) -> Vec<ToolOutput> {
        if let Some(outputs) = self.run_batch(specs, calls, bad_arguments, cancel).await {
            return outputs;
        }
        let sequential = calls.iter().any(|call| {
            self.tool(specs, &call.name)
                .is_some_and(|tool| tool.sequential())
        });
        if sequential {
            let mut outputs = Vec::with_capacity(calls.len());
            for call in calls {
                outputs.push(self.run_tool(specs, call, bad_arguments, cancel).await);
            }
            outputs
        } else {
            let runs = calls
                .iter()
                .map(|call| self.run_tool(specs, call, bad_arguments, cancel));
            futures::future::join_all(runs).await
        }
    }

    /// Hand the calls with usable arguments to the hook that runs batches.
    /// That hook is the executor: it also gets calls to tools this agent has
    /// no declaration for, and answers for them. A call whose arguments are
    /// not valid JSON still gets its error result from `run_tool`.
    async fn run_batch(
        &self,
        specs: &[ToolSpec],
        calls: &[ToolCall],
        bad_arguments: &HashMap<String, String>,
        cancel: &CancellationToken,
    ) -> Option<Vec<ToolOutput>> {
        let hook = self.hooks.iter().find(|hook| hook.runs_tool_batches())?;
        let runnable = |call: &ToolCall| !bad_arguments.contains_key(&call.id);
        let batch: Vec<ToolCall> = calls
            .iter()
            .filter(|call| runnable(call))
            .cloned()
            .collect();
        if cancel.is_cancelled() {
            return None;
        }
        for call in &batch {
            self.emit(Event::ToolStart(call.clone()));
        }
        let mut ran = match batch.is_empty() {
            true => Vec::new(),
            false => hook.run_tool_batch(&batch, cancel).await,
        }
        .into_iter();
        let mut outputs = Vec::with_capacity(calls.len());
        for call in calls {
            if !runnable(call) {
                outputs.push(self.run_tool(specs, call, bad_arguments, cancel).await);
                continue;
            }
            let output = ran.next().unwrap_or_else(|| {
                ToolOutput::error(format!("Tool {} returned no result", call.name))
            });
            self.emit(Event::ToolEnd {
                call_id: call.id.clone(),
                output: output.clone(),
            });
            outputs.push(output);
        }
        Some(outputs)
    }

    async fn run_tool(
        &self,
        specs: &[ToolSpec],
        call: &ToolCall,
        bad_arguments: &HashMap<String, String>,
        cancel: &CancellationToken,
    ) -> ToolOutput {
        self.emit(Event::ToolStart(call.clone()));
        let output = if let Some(error) = bad_arguments.get(&call.id) {
            ToolOutput::error(format!(
                "Tool call \"{}\" was not executed: its arguments are not valid JSON ({error}).",
                call.name
            ))
        } else if let Some(tool) = self.tool(specs, &call.name) {
            match self.before_tool_call(call).await {
                Some(answered) => answered,
                None if cancel.is_cancelled() => ToolOutput::error("Operation aborted"),
                None => {
                    let mut output = tool.execute(call, cancel).await;
                    for hook in &self.hooks {
                        output = hook.after_tool_call(call, output).await;
                    }
                    output
                }
            }
        } else {
            ToolOutput::error(format!("Tool {} not found", call.name))
        };
        self.emit(Event::ToolEnd {
            call_id: call.id.clone(),
            output: output.clone(),
        });
        output
    }

    fn refuse_truncated(&self, call: &ToolCall) -> ToolOutput {
        self.emit(Event::ToolStart(call.clone()));
        let output = ToolOutput::error(format!(
            "Tool call \"{}\" was not executed: the response hit the output token limit, so its \
             arguments may be truncated. Re-issue the call with complete arguments.",
            call.name
        ));
        self.emit(Event::ToolEnd {
            call_id: call.id.clone(),
            output: output.clone(),
        });
        output
    }

    async fn before_tool_call(&self, call: &ToolCall) -> Option<ToolOutput> {
        for hook in &self.hooks {
            if let Some(output) = hook.before_tool_call(call).await {
                return Some(output);
            }
        }
        None
    }

    /// `specs` are the specs of `self.tools`, in the same order.
    fn tool(&self, specs: &[ToolSpec], name: &str) -> Option<&Arc<dyn Tool + 'a>> {
        let index = specs.iter().position(|spec| spec.name == name)?;
        self.tools.get(index)
    }
}

impl Streamed {
    fn cancelled(text: String) -> Self {
        Self {
            message: Message::assistant(text),
            stop: StopReason::EndTurn,
            bad_arguments: HashMap::new(),
            cancelled: true,
        }
    }
}

fn add_usage(total: &mut TokenUsage, delta: &TokenUsage) {
    total.input_tokens = total.input_tokens.saturating_add(delta.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(delta.output_tokens);
    total.reasoning_tokens = total
        .reasoning_tokens
        .saturating_add(delta.reasoning_tokens);
    total.cache_read_tokens = total
        .cache_read_tokens
        .saturating_add(delta.cache_read_tokens);
    total.cache_write_tokens = total
        .cache_write_tokens
        .saturating_add(delta.cache_write_tokens);
}
