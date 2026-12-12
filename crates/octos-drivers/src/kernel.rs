//! The built-in driver: the octos kernel loop, in this process.

use std::sync::Arc;

use octos_kernel::{Agent, CancellationToken, Hook, Message, MessageRole, Repeats, RunEnd};

use crate::{Event, Failed, Reply, Session, Sink, async_trait};

/// A session run by an [`Agent`] the caller has set up with its model, tools
/// and extensions. It lives as long as this value; it has no id to resume.
pub struct KernelSession {
    agent: Agent<'static>,
    messages: Vec<Message>,
    repeats: Arc<Repeats>,
}

impl KernelSession {
    /// `messages` is what the session starts from, usually the system prompt.
    pub fn new(mut agent: Agent<'static>, messages: Vec<Message>, sink: Sink) -> Self {
        agent.hooks.push(Arc::new(Forward(sink)));
        // A model that keeps making one call is stopped, whatever else is attached.
        let repeats = Arc::new(Repeats::new(&["write", "edit"]));
        // First, so a call it skips is never put to an approval hook.
        agent.hooks.insert(0, repeats.clone());
        Self {
            agent,
            messages,
            repeats,
        }
    }
}

/// Passes the loop's events to the session's sink.
struct Forward(Sink);

impl Hook for Forward {
    fn on_event(&self, event: &octos_kernel::Event) {
        use octos_kernel::Event as Loop;
        let event = match event {
            Loop::TextDelta(text) => Event::Text(text.clone()),
            Loop::ReasoningDelta(text) => Event::Reasoning(text.clone()),
            Loop::ToolStart(call) => Event::ToolStart {
                name: call.name.clone(),
                input: call.arguments.clone(),
            },
            Loop::ToolEnd { output, .. } => Event::ToolEnd {
                output: output.content.clone(),
                is_error: output.is_error,
            },
            Loop::Compacted {
                tokens_before,
                tokens_after,
                ..
            } => Event::Notice(format!(
                "context summarised: {tokens_before} -> {tokens_after} tokens"
            )),
            _ => return,
        };
        (self.0)(event);
    }
}

#[async_trait]
impl Session for KernelSession {
    async fn send(&mut self, prompt: &str, cancel: &CancellationToken) -> eyre::Result<Reply> {
        let prompts = vec![Message::user(prompt)];
        let out = self.agent.run(&mut self.messages, prompts, cancel).await;
        let mut answers = out.messages.iter().rev();
        let answer = answers.find(|message| message.role == MessageRole::Assistant);
        let reply = Reply {
            text: answer.map(|m| m.content.clone()).unwrap_or_default(),
            // Everything sent to the model, cached or not, as the other drivers count it.
            input_tokens: u64::from(out.usage.input_tokens)
                + u64::from(out.usage.cache_read_tokens)
                + u64::from(out.usage.cache_write_tokens),
            cache_read_tokens: out.usage.cache_read_tokens.into(),
            output_tokens: out.usage.output_tokens.into(),
            cancelled: out.end == RunEnd::Cancelled,
        };
        let looped = self.repeats.take_stopped().then(|| {
            eyre::eyre!(
                "stopped after repeated identical tool calls; change the command or approach"
            )
        });
        match out.error.or(looped) {
            Some(error) => Err(Failed { error, reply }.into()),
            None => Ok(reply),
        }
    }

    fn id(&self) -> Option<&str> {
        None
    }
}
