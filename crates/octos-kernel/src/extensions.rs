//! Extensions a host can attach by name. Each is built on
//! the kernel's own [`Extension`] and works without the others; with none
//! attached the loop runs bare.

use std::io::{BufRead, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::{Event, Extension, Hook, ToolCall, ToolOutput, Turn, TurnDecision, async_trait};
use eyre::{Result, WrapErr, bail};

pub const NAMES: &str = "approve, turns=N, save=FILE, check=COMMAND";

/// The extension `spec` names: `name` or `name=value`.
pub fn load(spec: &str) -> Result<Box<dyn Extension>> {
    let (name, value) = match spec.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (spec, None),
    };
    Ok(match (name, value) {
        ("approve", None) => Box::new(With(Arc::new(Approve::default()))),
        ("turns", Some(limit)) => {
            let limit: std::num::NonZeroU32 = limit
                .parse()
                .wrap_err("`turns` takes a number above zero, as in turns=20")?;
            let limit = limit.get();
            Box::new(With(Arc::new(Turns {
                limit,
                used: AtomicU32::new(0),
            })))
        }
        ("save", Some(path)) => {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path);
            let file = file.wrap_err_with(|| format!("cannot open {path}"))?;
            Box::new(With(Arc::new(Save(std::sync::Mutex::new(file)))))
        }
        ("check", Some(command)) if !command.trim().is_empty() => {
            Box::new(With(Arc::new(Check(command.to_string()))))
        }
        _ => bail!("unknown extension `{spec}`; available: {NAMES}"),
    })
}

/// An extension that is one hook.
struct With(Arc<dyn Hook>);

impl Extension for With {
    fn hook(&self) -> Option<Arc<dyn Hook>> {
        Some(self.0.clone())
    }
}

/// Asks on the terminal before each tool call. A call that cannot be asked
/// about is not run.
#[derive(Default)]
struct Approve {
    /// Calls of one batch ask one at a time.
    asking: tokio::sync::Mutex<()>,
}

#[async_trait]
impl Hook for Approve {
    async fn before_tool_call(&self, call: &ToolCall) -> Option<ToolOutput> {
        let _one_at_a_time = self.asking.lock().await;
        let what = match call.arguments["command"].as_str() {
            Some(command) => command.to_string(),
            // A command is shown whole: it is what is being approved. Other
            // arguments, such as a file's content, are shown in part.
            None => {
                let all = call.arguments.to_string();
                let shown: String = all.chars().take(300).collect();
                match all.len() - shown.len() {
                    0 => all,
                    more => format!("{shown}... ({more} more bytes)"),
                }
            }
        };
        let question = format!("Run {}: {what} ? [y/N] ", call.name);
        let answer = tokio::task::spawn_blocking(move || ask_terminal(&question)).await;
        match answer {
            Ok(Ok(true)) => None,
            Ok(Ok(false)) => Some(ToolOutput::error("The user declined this call.")),
            Ok(Err(error)) => Some(ToolOutput::error(format!(
                "Not run: approval is on and the terminal could not be asked ({error})."
            ))),
            Err(error) => Some(ToolOutput::error(format!("Not run: {error}."))),
        }
    }
}

/// Ask a yes/no question on the controlling terminal, which standard input
/// may not be.
fn ask_terminal(question: &str) -> std::io::Result<bool> {
    let terminal = if cfg!(windows) { "CONIN$" } else { "/dev/tty" };
    let mut answers = std::io::BufReader::new(std::fs::File::open(terminal)?);
    eprint!("{question}");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    answers.read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

/// Ends a run that has taken `limit` turns and still asks for tools.
struct Turns {
    limit: u32,
    used: AtomicU32,
}

#[async_trait]
impl Hook for Turns {
    async fn after_turn(&self, turn: &Turn<'_>) -> TurnDecision {
        let used = self.used.fetch_add(1, Ordering::Relaxed) + 1;
        let calls = turn.assistant.tool_calls.as_ref();
        let wants_more = calls.is_some_and(|calls| !calls.is_empty());
        if wants_more && used < self.limit {
            return TurnDecision::Natural;
        }
        // The run ends here, by itself or by the limit; the next one starts
        // counting again.
        self.used.store(0, Ordering::Relaxed);
        if !wants_more {
            return TurnDecision::Natural;
        }
        eprintln!("[stopped after {} turns]", self.limit);
        TurnDecision::End
    }
}

/// Appends every message of the session to a file, one JSON object a line.
/// A compaction adds a line `{"compacted": {"replaced": N, "summary": message}}`,
/// so the file still tells what the session holds: drop the N messages after
/// the system messages and put the summary there.
struct Save(std::sync::Mutex<std::fs::File>);

impl Hook for Save {
    fn on_event(&self, event: &Event) {
        let line = match event {
            Event::Message(message) => serde_json::to_string(message),
            Event::Compacted {
                replaced, summary, ..
            } => serde_json::to_string(&serde_json::json!({
                "compacted": { "replaced": replaced, "summary": summary },
            })),
            _ => return,
        };
        let mut file = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(line) = line {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// Runs a command after each `write` or `edit` that succeeded, with the call
/// on standard input as `{"tool_name", "arguments", "success", "cwd"}`. When
/// the command exits non-zero, what it printed is added to the tool's result
/// as `[hook] ...`, so the model sees it with the edit. A silent command, or
/// one that cannot be started, changes nothing. This is the payload and the
/// exit-code rule of an `after_tool_call` hook in the full octos.
struct Check(String);

#[async_trait]
impl Hook for Check {
    async fn after_tool_call(&self, call: &ToolCall, mut output: ToolOutput) -> ToolOutput {
        if output.is_error || !matches!(call.name.as_str(), "write" | "edit") {
            return output;
        }
        let cwd = std::env::current_dir().unwrap_or_default();
        let payload = serde_json::json!({
            "tool_name": call.name,
            "arguments": call.arguments,
            "success": true,
            "cwd": cwd,
        });
        if let Some(found) = check(&self.0, payload.to_string()).await {
            output
                .content
                .push_str(&format!("\n[hook] {}:\n{found}", self.0));
        }
        output
    }
}

/// What `command` prints when it exits non-zero within 30 seconds, if anything.
async fn check(command: &str, payload: String) -> Option<String> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new("bash")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    // A command that does not read its input still runs.
    let _ = stdin.write_all(payload.as_bytes()).await;
    drop(stdin);
    let limit = std::time::Duration::from_secs(30);
    let output = tokio::time::timeout(limit, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!output.status.success() && !text.is_empty()).then_some(text)
}
