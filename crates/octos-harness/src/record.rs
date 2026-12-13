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
        let open = &mut *open.lock().unwrap();
        match event {
            TurnEvent::Text { text } => open.text.push_str(text),
            TurnEvent::Reasoning { text } => open.reasoning.push_str(text),
            // The draft is being replaced; what was written of it is dropped.
            TurnEvent::Reset => {
                open.text.clear();
                open.reasoning.clear();
            }
            event => {
                if matches!(event, TurnEvent::ModelResponse { .. }) {
                    let said = json!({
                        "type": "assistant",
                        "text": std::mem::take(&mut open.text),
                        "reasoning": std::mem::take(&mut open.reasoning),
                    });
                    open.line(said);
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
