//! Model request and response types. The data lives in `octos-core`.

pub use octos_core::llm_types::*;

/// A boxed stream of StreamEvents.
pub type ChatStream = std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send>>;
