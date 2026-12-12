//! A file of what a run did, one JSON object a line, written as it happens
//! so that a run stopped from outside still leaves what it did so far.
//! Off unless `OCTOS_RECORD` names the file.

use std::{fs::File, io::Write, sync::Mutex};

use serde_json::json;

use crate::TurnEvent;

/// The events of a run, appended to a file. Text and reasoning arrive in
/// pieces; they are written whole, before the reply they belong to.
pub struct Record {
    file: Option<Mutex<(File, String, String)>>,
}

impl Record {
    /// The file `OCTOS_RECORD` names, opened for appending; without the
    /// variable nothing is written.
    pub fn from_env() -> std::io::Result<Self> {
        let Some(path) = std::env::var_os("OCTOS_RECORD") else {
            return Ok(Self { file: None });
        };
        let file = File::options().create(true).append(true).open(path)?;
        Ok(Self {
            file: Some(Mutex::new((file, String::new(), String::new()))),
        })
    }

    pub fn event(&self, event: &TurnEvent) {
        let Some(file) = &self.file else { return };
        let (file, text, reasoning) = &mut *file.lock().unwrap();
        match event {
            TurnEvent::Text { text: piece } => text.push_str(piece),
            TurnEvent::Reasoning { text: piece } => reasoning.push_str(piece),
            // The draft is being replaced; what was written of it is dropped.
            TurnEvent::Reset => {
                text.clear();
                reasoning.clear();
            }
            event => {
                if matches!(event, TurnEvent::ModelResponse { .. }) {
                    let said = json!({"type": "assistant", "text": text, "reasoning": reasoning});
                    let _ = writeln!(file, "{said}");
                    text.clear();
                    reasoning.clear();
                }
                if let Ok(line) = serde_json::to_string(event) {
                    let _ = writeln!(file, "{line}");
                }
            }
        }
    }
}
