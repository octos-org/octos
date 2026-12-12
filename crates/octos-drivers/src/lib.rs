//! One interface for a single agent session.
//!
//! A host starts a [`Session`], sends it user messages one at a time and
//! gets [`Event`]s while each is answered. What answers is a driver: the
//! octos kernel loop in this process ([`KernelSession`]), or an external
//! agent CLI run as a child process that reports its work as JSON lines
//! ([`cli::start`]). The host sees the same events and cancels the same way
//! whichever it is.
//!
//! The interface, by what a host does:
//! - start: [`KernelSession::new`] or [`cli::start`], with the sink that
//!   receives the events;
//! - send and stream events: [`Session::send`];
//! - cancel: the token passed to `send`;
//! - resume: [`Session::id`] now, [`Start::resume`] later.
//!
//! This is about one session only. Nothing here lets one agent call or
//! schedule another.

pub mod cli;
mod kernel;
#[cfg(feature = "minimal")]
mod mcp;
#[cfg(feature = "minimal")]
pub mod minimal;

use std::sync::Arc;

pub use kernel::KernelSession;
pub use octos_kernel::{CancellationToken, async_trait};

/// What a session reports while it answers a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Answer text, as it arrives.
    Text(String),
    Reasoning(String),
    ToolStart {
        name: String,
        input: serde_json::Value,
    },
    ToolEnd {
        output: String,
        is_error: bool,
    },
    /// Something the driver did that the person may want to know.
    Notice(String),
}

/// Receives the events of a session, in order.
pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

/// The answer to one message.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reply {
    pub text: String,
    /// Everything sent to the model, cached or not.
    pub input_tokens: u64,
    /// The part of `input_tokens` the provider read from its cache.
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    /// The message was cancelled before the answer was complete.
    pub cancelled: bool,
}

/// A message that was not answered, with what it had used by then.
#[derive(Debug)]
pub struct Failed {
    pub error: eyre::Report,
    pub reply: Reply,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

impl std::error::Error for Failed {}

/// How to start a session on an external driver.
#[derive(Debug, Clone, Default)]
pub struct Start {
    /// Folder the agent works in. Default: the current one.
    pub cwd: Option<std::path::PathBuf>,
    /// Continue the session with this id, as [`Session::id`] gave it.
    pub resume: Option<String>,
    pub model: Option<String>,
    /// Extra arguments for the driver's program, passed as they are.
    pub args: Vec<String>,
}

/// One agent session.
#[async_trait]
pub trait Session: Send {
    /// Send one user message and wait for the answer. Events go to the
    /// session's sink while it runs. Cancelling `cancel` stops the work.
    async fn send(&mut self, prompt: &str, cancel: &CancellationToken) -> eyre::Result<Reply>;

    /// The id to resume this session with, once the driver has given one.
    /// A driver that cannot resume has none.
    fn id(&self) -> Option<&str>;
}
