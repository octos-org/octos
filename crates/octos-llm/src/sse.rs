//! Server-Sent Events (SSE) line parser for streaming LLM responses.

use futures::stream::{self, Stream, StreamExt};

/// Maximum SSE buffer size (1 MB). Prevents unbounded memory growth from
/// a malicious or buggy server that never sends event delimiters.
const MAX_BUFFER_SIZE: usize = 1024 * 1024;

/// A parsed SSE event with optional event type and data.
#[derive(Debug, Clone)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Parse SSE events from a reqwest response using its bytes_stream().
///
/// Uses a byte buffer to avoid corrupting multi-byte UTF-8 characters that
/// may be split across HTTP chunks. UTF-8 conversion happens only after
/// complete SSE event blocks (delimited by `\n\n`) are extracted.
pub fn parse_sse_response(response: reqwest::Response) -> impl Stream<Item = SseEvent> + Send {
    let byte_stream = response.bytes_stream();
    stream::unfold(
        (Box::pin(byte_stream), Vec::<u8>::new()),
        |(mut stream, mut buffer)| async move {
            loop {
                if let Some(event) = try_extract_event_bytes(&mut buffer) {
                    return Some((event, (stream, buffer)));
                }

                match stream.next().await {
                    Some(Ok(bytes)) => {
                        buffer.extend_from_slice(&bytes);
                        if buffer.len() > MAX_BUFFER_SIZE {
                            let error = SseEvent {
                                event: None,
                                data: format!(
                                    "{{\"error\":\"SSE buffer exceeded {MAX_BUFFER_SIZE} bytes\"}}"
                                ),
                            };
                            buffer.clear();
                            return Some((error, (stream, buffer)));
                        }
                    }
                    Some(Err(e)) => {
                        tracing::warn!("SSE stream error: {e}");
                        let error = SseEvent {
                            event: Some("error".to_string()),
                            data: format_sse_error_json(&format!("Stream error: {e}")),
                        };
                        return Some((error, (stream, buffer)));
                    }
                    None => {
                        tracing::debug!(remaining_buffer = buffer.len(), "SSE byte stream ended");
                        if !buffer.is_empty() {
                            let block =
                                String::from_utf8_lossy(&std::mem::take(&mut buffer)).to_string();
                            let trimmed = block.trim();
                            if !trimmed.is_empty() {
                                if let Some(event) = parse_event_block(trimmed) {
                                    return Some((event, (stream, buffer)));
                                }
                            }
                        }
                        return None;
                    }
                }
            }
        },
    )
}

fn format_sse_error_json(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Try to extract one complete SSE event from a byte buffer.
///
/// Searches for the earliest event delimiter (`\n\n` or `\r\n\r\n`) in raw
/// bytes, then converts only the extracted block to a UTF-8 string. This
/// prevents multi-byte characters (e.g. CJK) split across HTTP chunks from
/// being corrupted by premature `from_utf8_lossy` calls.
fn try_extract_event_bytes(buffer: &mut Vec<u8>) -> Option<SseEvent> {
    loop {
        let next_sep = [b"\n\n".as_slice(), b"\r\n\r\n".as_slice()]
            .into_iter()
            .filter_map(|sep| find_bytes(buffer, sep).map(|pos| (pos, sep.len())))
            .min_by_key(|&(pos, _)| pos);

        let (pos, sep_len) = next_sep?;

        let parsed = {
            let event_block = String::from_utf8_lossy(&buffer[..pos]);
            parse_event_block(&event_block)
        };
        buffer.drain(..pos + sep_len);

        if let Some(event) = parsed {
            return Some(event);
        }
    }
}

/// Find the position of a byte subsequence in a buffer.
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Parse a single SSE event block into an SseEvent.
fn parse_event_block(block: &str) -> Option<SseEvent> {
    let mut event_type = None;
    let mut data_lines = Vec::new();

    for line in block.lines() {
        let line = line.trim_start_matches('\r');
        if let Some(val) = line.strip_prefix("event:") {
            event_type = Some(val.trim().to_string());
        } else if let Some(val) = line.strip_prefix("data:") {
            // Per the W3C Server-Sent Events specification, strip at most one
            // leading ASCII space after `data:`.
            let val = val.strip_prefix(' ').unwrap_or(val);
            data_lines.push(val.to_string());
        }
    }

    if data_lines.is_empty() {
        return None;
    }

    Some(SseEvent {
        event: event_type,
        data: data_lines.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t12_sse_picks_earliest_delimiter_when_crlf_precedes_lf() {
        let mut buf = b"data: first\r\n\r\ndata: second\n\n".to_vec();
        let first = try_extract_event_bytes(&mut buf).expect("first event");
        assert_eq!(first.data, "first");
        let second = try_extract_event_bytes(&mut buf).expect("second event");
        assert_eq!(second.data, "second");
        assert!(buf.is_empty());
    }

    #[test]
    fn t12_sse_strips_at_most_one_leading_space_per_w3c_spec() {
        let mut buf = b"data:   two_leading_spaces\n\n".to_vec();
        let ev = try_extract_event_bytes(&mut buf).expect("event");
        assert_eq!(ev.data, "  two_leading_spaces");
    }

    #[test]
    fn t12_sse_error_payload_escapes_quotes_and_backslashes_into_valid_json() {
        let raw_err = "broken \"quoted\" \\ path\nline2";
        let payload = format_sse_error_json(&format!("Stream error: {raw_err}"));
        let parsed: serde_json::Value =
            serde_json::from_str(&payload).expect("stream error payload must be valid JSON");
        assert!(parsed["error"].as_str().unwrap().contains(raw_err));
    }
}
