//! Opt-in logical request sizes before provider-specific encoding, cache reuse
//! or transport retries. These counts are neither wire bytes nor token usage.
use std::io::{self, Write};
use std::sync::Arc;

use futures::stream::BoxStream;
use octos_llm::{Block, Error, Event, LlmProvider, Request, Role, SessionControl};
use serde::Serialize;

pub(super) struct Measured(pub Arc<dyn LlmProvider>);

impl LlmProvider for Measured {
    fn stream(&self, request: Request) -> BoxStream<'static, Result<Event, Error>> {
        if let Ok(sizes) = measure(&request)
            && let Ok(line) = serde_json::to_string(&sizes)
        {
            let _ = writeln!(io::stderr().lock(), "LLM request sizes {line}");
        }
        self.0.stream(request)
    }

    fn default_max_output_tokens(&self) -> Option<u32> {
        self.0.default_max_output_tokens()
    }

    fn control(&self) -> Option<&dyn SessionControl> {
        self.0.control()
    }
}

// Count compact JSON bytes without buffering a second copy of the history.
struct Counter(usize);
impl Write for Counter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encoded_len(value: &impl Serialize) -> serde_json::Result<usize> {
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

// The system string and tool array include JSON framing. Message payloads
// count each top-level block exactly once, excluding the outer message wrapper.
#[derive(Default, Serialize)]
struct Sizes {
    system_json_bytes: usize,
    tool_count: usize,
    tools_json_bytes: usize,
    result_json_bytes: usize,
    call_json_bytes: usize,
    user_json_bytes: usize,
    assistant_json_bytes: usize,
    result_count: usize,
    largest_result_json_bytes: usize,
}

fn measure(req: &Request) -> serde_json::Result<Sizes> {
    let mut sizes = Sizes {
        system_json_bytes: encoded_len(&req.system)?,
        tool_count: req.tools.len(),
        tools_json_bytes: encoded_len(&req.tools)?,
        ..Sizes::default()
    };
    for message in &req.messages {
        for block in &message.blocks {
            let bytes = encoded_len(block)?;
            match block {
                Block::ToolResult { .. } => {
                    sizes.result_count += 1;
                    sizes.result_json_bytes += bytes;
                    sizes.largest_result_json_bytes = sizes.largest_result_json_bytes.max(bytes);
                }
                Block::ToolCall(_) => sizes.call_json_bytes += bytes,
                _ if message.role == Role::User => sizes.user_json_bytes += bytes,
                _ => sizes.assistant_json_bytes += bytes,
            }
        }
    }
    Ok(sizes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use octos_llm::{Message, ToolCall, ToolSpec};

    #[test]
    fn accounts_for_escaped_blocks_once_without_logging_values() {
        let text = || Block::Text {
            text: "private\n中\"".into(),
        };
        let result = Block::ToolResult {
            id: "private".into(),
            name: "private".into(),
            content: vec![text()],
            is_error: false,
        };
        let call = Block::ToolCall(ToolCall {
            id: "private".into(),
            name: "private".into(),
            arguments: serde_json::json!({"key":"private"}),
            signature: None,
            invalid_arguments: false,
        });
        let req = Request {
            system: "private".into(),
            tools: vec![ToolSpec {
                name: "private".into(),
                description: "private".into(),
                parameters: serde_json::json!({}),
            }],
            messages: vec![
                Message {
                    role: Role::Assistant,
                    blocks: vec![call.clone(), text()],
                },
                Message {
                    role: Role::User,
                    blocks: vec![result.clone(), result.clone(), text()],
                },
            ],
            options: Default::default(),
            context_id: Some("private".into()),
        };
        let sizes = measure(&req).unwrap();
        let bytes = |b: &Block| serde_json::to_vec(b).unwrap().len();
        assert_eq!(sizes.result_count, 2);
        assert_eq!(sizes.result_json_bytes, 2 * bytes(&result));
        assert_eq!(sizes.largest_result_json_bytes, bytes(&result));
        assert_eq!(sizes.call_json_bytes, bytes(&call));
        assert_eq!(sizes.user_json_bytes, bytes(&text()));
        assert_eq!(sizes.assistant_json_bytes, bytes(&text()));
        assert_eq!(sizes.system_json_bytes, 9);
        assert_eq!(
            sizes.tools_json_bytes,
            serde_json::to_vec(&req.tools).unwrap().len()
        );
        let fields = serde_json::to_value(sizes).unwrap();
        assert!(fields.as_object().unwrap().values().all(|v| v.is_u64()));
    }
}
