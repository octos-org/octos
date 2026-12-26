//! A file of what a run did, one JSON object a line, written as it happens
//! so that a run stopped from outside still leaves what it did so far: the
//! replies that were complete, and the tool calls and results. Of a reply
//! still arriving when the run stops, nothing is written.
//! Every line has `ms`, the milliseconds since the record was opened.
//! Off unless `OCTOS_RECORD` names the file.

use std::{fs::File, io::Write, sync::Mutex, time::Instant};

use serde_json::json;

use crate::TurnEvent;

/// The events of a run, appended to a file. Text and reasoning arrive in
/// pieces; they are written whole, before the reply they belong to.
pub struct Record {
    file: Option<Mutex<Open>>,
}

struct Open {
    /// None once a write has failed: the record ends there, and says so.
    file: Option<File>,
    opened: Instant,
    text: String,
    reasoning: String,
}

impl Record {
    /// The file `OCTOS_RECORD` names, opened for appending; without the
    /// variable nothing is written.
    pub fn from_env() -> std::io::Result<Self> {
        let Some(path) = std::env::var_os("OCTOS_RECORD") else {
            return Ok(Self { file: None });
        };
        let open = Open {
            file: Some(File::options().create(true).append(true).open(path)?),
            opened: Instant::now(),
            text: String::new(),
            reasoning: String::new(),
        };
        Ok(Self {
            file: Some(Mutex::new(open)),
        })
    }

    pub fn event(&self, event: &TurnEvent) {
        let Some(open) = &self.file else { return };
        let open = &mut *open.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            TurnEvent::Text { text } => open.text.push_str(text),
            TurnEvent::Reasoning { text } => open.reasoning.push_str(text),
            // The draft is being replaced; record the reset metadata before dropping partial buffers.
            TurnEvent::Reset => {
                let dropped_text_bytes = open.text.len();
                let dropped_reasoning_bytes = open.reasoning.len();
                open.text.clear();
                open.reasoning.clear();
                open.line(json!({
                    "type": "reset",
                    "dropped_text_bytes": dropped_text_bytes,
                    "dropped_reasoning_bytes": dropped_reasoning_bytes,
                }));
            }
            event => {
                if matches!(event, TurnEvent::ModelResponse { .. }) {
                    let said = json!({
                        "type": "assistant",
                        "text": std::mem::take(&mut open.text),
                        "reasoning": std::mem::take(&mut open.reasoning),
                    });
                    open.line(said);
                } else if matches!(event, TurnEvent::Terminal { .. }) {
                    // Drop any unfinished partial draft so it cannot leak into the next turn.
                    open.text.clear();
                    open.reasoning.clear();
                }
                open.line(serde_json::to_value(event).expect("an event is plain data"));
            }
        }
    }
}

impl Open {
    fn line(&mut self, mut line: serde_json::Value) {
        line["ms"] = json!(self.opened.elapsed().as_millis() as u64);
        let Some(file) = &mut self.file else { return };
        if let Err(error) = writeln!(file, "{line}") {
            eprintln!("OCTOS_RECORD: the record ends here, a write failed: {error}");
            self.file = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octos_kernel::{TurnError, TurnResult};
    use octos_llm::{StopReason, Usage};

    #[test]
    fn terminal_event_clears_unfinished_partial_text_and_reasoning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.jsonl");
        let record = Record {
            file: Some(Mutex::new(Open {
                file: Some(
                    File::options()
                        .create(true)
                        .append(true)
                        .open(&path)
                        .unwrap(),
                ),
                opened: Instant::now(),
                text: String::new(),
                reasoning: String::new(),
            })),
        };

        // Turn 1 streams partial text/reasoning, receives Reset, then cancels before ModelResponse.
        record.event(&TurnEvent::Reasoning {
            text: "aborted thought".into(),
        });
        record.event(&TurnEvent::Text {
            text: "aborted text".into(),
        });
        record.event(&TurnEvent::Reset);
        record.event(&TurnEvent::Reasoning {
            text: "cancelled retry thought".into(),
        });
        record.event(&TurnEvent::Terminal {
            result: Err(TurnError {
                code: "cancelled",
                message: "cancelled".into(),
                usage: Usage::default(),
            }),
        });

        // Turn 2 completes normally; its assistant line must not contain Turn 1's partial buffers.
        record.event(&TurnEvent::Reasoning {
            text: "turn2 thought".into(),
        });
        record.event(&TurnEvent::Text {
            text: "turn2 reply".into(),
        });
        record.event(&TurnEvent::ModelResponse {
            iteration: 1,
            reason: StopReason::EndTurn,
            usage: Usage::default(),
            tool_calls: 0,
            tool_names: Vec::new(),
            first_output_ms: None,
            last_output_ms: None,
        });
        record.event(&TurnEvent::Terminal {
            result: Ok(TurnResult {
                text: "turn2 reply".into(),
                usage: Usage::default(),
            }),
        });

        let contents = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<serde_json::Value> = contents
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let reset = lines
            .iter()
            .find(|v| v["type"] == "reset")
            .expect("reset line");
        assert_eq!(reset["dropped_text_bytes"], "aborted text".len());
        assert_eq!(reset["dropped_reasoning_bytes"], "aborted thought".len());
        let assistant = lines
            .iter()
            .find(|v| v["type"] == "assistant")
            .expect("assistant line");
        assert_eq!(assistant["text"], "turn2 reply");
        assert_eq!(assistant["reasoning"], "turn2 thought");
    }
}
