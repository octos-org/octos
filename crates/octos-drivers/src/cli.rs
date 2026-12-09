//! External drivers: an agent CLI run as a child process, one run per
//! message, that prints what it does as JSON lines on standard output.
//!
//! Each program has its own arguments and its own events; [`Kind`] holds
//! both, and the rest is shared. The program keeps the session itself, so a
//! later message, or a later process, continues it by id.

use std::process::Stdio;

use eyre::{Result, WrapErr, bail};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::{CancellationToken, Event, Reply, Session, Sink, Start, async_trait};

/// The programs this can drive.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Claude,
    Codex,
    Pi,
    /// DeepSeek Harness, through its headless profile.
    Dsh,
}

pub const NAMES: &str = "claude, codex, pi, dsh";

/// Start a session on the program `name`. Nothing runs until the first
/// message is sent.
pub fn start(name: &str, start: Start, sink: Sink) -> Result<Box<dyn Session>> {
    let kind = match name {
        "claude" => Kind::Claude,
        "codex" => Kind::Codex,
        "pi" => Kind::Pi,
        "dsh" => Kind::Dsh,
        other => bail!("unknown driver `{other}`; available: kernel, {NAMES}"),
    };
    let id = start.resume.clone();
    Ok(Box::new(CliSession {
        kind,
        start,
        sink,
        id,
    }))
}

struct CliSession {
    kind: Kind,
    start: Start,
    sink: Sink,
    /// The program's own session id, once it has reported one.
    id: Option<String>,
}

impl Kind {
    fn program(self) -> &'static str {
        match self {
            Kind::Claude => "claude",
            Kind::Codex => "codex",
            Kind::Pi => "pi",
            Kind::Dsh => "dsh",
        }
    }

    /// Arguments for answering one message, continuing session `id` if there
    /// is one. The message itself goes to the program's standard input, so
    /// that no text in it can be read as an option.
    fn arguments(self, id: Option<&str>, start: &Start) -> Vec<String> {
        let mut args: Vec<&str> = match self {
            Kind::Claude => vec!["-p", "--output-format", "stream-json", "--verbose"],
            Kind::Codex => vec!["exec"],
            Kind::Pi => vec!["-p", "--mode", "json"],
            Kind::Dsh => vec!["--profile", "headless", "--json"],
        };
        match (self, id) {
            (Kind::Claude, Some(id)) => args.extend(["--resume", id]),
            (Kind::Codex, Some(id)) => args.extend(["resume", id]),
            (Kind::Pi, Some(id)) => args.extend(["--session", id]),
            (Kind::Dsh, Some(id)) => args.extend(["--session-id", id]),
            (_, None) => {}
        }
        if self == Kind::Codex {
            args.extend(["--json", "--skip-git-repo-check"]);
        }
        // dsh takes its model from its own configuration, not per run.
        if let Some(model) = start.model.as_ref().filter(|_| self != Kind::Dsh) {
            args.extend(["--model", model]);
        }
        let mut args: Vec<String> = args.into_iter().map(String::from).collect();
        args.extend(start.args.iter().cloned());
        if self == Kind::Codex {
            // codex reads the message from standard input when told to.
            args.push("-".to_string());
        }
        args
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// The text of a tool result, which is a string or a list of text blocks.
fn result_text(value: &Value) -> String {
    match value.as_array() {
        Some(blocks) => blocks.iter().map(|b| text(&b["text"])).collect(),
        None => value
            .as_str()
            .map_or_else(|| value.to_string(), String::from),
    }
}

/// What one answer has gathered from the program's lines so far.
#[derive(Default)]
struct Answer {
    reply: Reply,
    failed: Option<String>,
    /// Tokens of the model call in progress (pi reports them per call).
    call: (u64, u64),
}

impl CliSession {
    /// Take one line of the program's output: emit its events, keep what
    /// belongs to the answer.
    fn take(&mut self, line: &Value, answer: &mut Answer) {
        let sink = self.sink.clone();
        let emit = |event| sink(event);
        let kind = line["type"].as_str().unwrap_or_default();
        let tokens = |value: &Value| value.as_u64().unwrap_or(0);
        match (self.kind, kind) {
            (Kind::Claude, "system")
            | (Kind::Pi | Kind::Dsh, "session")
            | (Kind::Codex, "thread.started") => {
                let id =
                    ["session_id", "sessionId", "id", "thread_id"].map(|key| line[key].as_str());
                if let Some(id) = id.into_iter().flatten().next() {
                    self.id = Some(id.to_string());
                }
            }
            (Kind::Claude, "assistant" | "user") => {
                for block in line["message"]["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str().unwrap_or_default() {
                        "text" => emit(Event::Text(text(&block["text"]))),
                        "thinking" => emit(Event::Reasoning(text(&block["thinking"]))),
                        "tool_use" => emit(Event::ToolStart {
                            name: text(&block["name"]),
                            input: block["input"].clone(),
                        }),
                        "tool_result" => emit(Event::ToolEnd {
                            output: result_text(&block["content"]),
                            is_error: block["is_error"].as_bool().unwrap_or(false),
                        }),
                        _ => {}
                    }
                }
            }
            (Kind::Claude, "result") => {
                answer.reply.text = text(&line["result"]);
                answer.reply.input_tokens = tokens(&line["usage"]["input_tokens"])
                    + tokens(&line["usage"]["cache_read_input_tokens"])
                    + tokens(&line["usage"]["cache_creation_input_tokens"]);
                answer.reply.output_tokens = tokens(&line["usage"]["output_tokens"]);
                if line["is_error"].as_bool().unwrap_or(false) {
                    answer.failed = Some(text(&line["result"]));
                }
            }
            (Kind::Codex, "item.started" | "item.completed") => {
                let item = &line["item"];
                let done = kind == "item.completed";
                match (item["type"].as_str().unwrap_or_default(), done) {
                    ("agent_message", true) => {
                        answer.reply.text = text(&item["text"]);
                        emit(Event::Text(text(&item["text"])));
                    }
                    ("reasoning", true) => emit(Event::Reasoning(text(&item["text"]))),
                    ("command_execution", false) => emit(Event::ToolStart {
                        name: "shell".to_string(),
                        input: serde_json::json!({"command": item["command"]}),
                    }),
                    ("command_execution", true) => emit(Event::ToolEnd {
                        output: text(&item["aggregated_output"]),
                        is_error: item["exit_code"].as_i64().unwrap_or(0) != 0,
                    }),
                    _ => {}
                }
            }
            (Kind::Codex, "turn.completed") => {
                answer.reply.input_tokens += tokens(&line["usage"]["input_tokens"]);
                answer.reply.output_tokens += tokens(&line["usage"]["output_tokens"]);
            }
            (Kind::Codex, "turn.failed") => answer.failed = Some(text(&line["error"]["message"])),
            (Kind::Pi, "message_update") => {
                let update = &line["assistantMessageEvent"];
                let usage = &line["usage"];
                let input = tokens(&usage["input"]) + tokens(&usage["cacheRead"]);
                answer.call = (input, tokens(&usage["output"]));
                match update["type"].as_str().unwrap_or_default() {
                    "text_delta" => emit(Event::Text(text(&update["delta"]))),
                    "thinking_delta" => emit(Event::Reasoning(text(&update["delta"]))),
                    "text_end" => answer.reply.text = text(&update["content"]),
                    _ => {}
                }
            }
            (Kind::Pi, "turn_end") => {
                let (input, output) = std::mem::take(&mut answer.call);
                answer.reply.input_tokens += input;
                answer.reply.output_tokens += output;
            }
            (Kind::Pi, "tool_execution_start") => emit(Event::ToolStart {
                name: text(&line["toolName"]),
                input: line["args"].clone(),
            }),
            (Kind::Pi, "tool_execution_end") => emit(Event::ToolEnd {
                output: result_text(&line["result"]["content"]),
                is_error: line["isError"].as_bool().unwrap_or(false),
            }),
            (Kind::Dsh, "text") => emit(Event::Text(text(&line["text"]))),
            (Kind::Dsh, "thinking") => emit(Event::Reasoning(text(&line["text"]))),
            (Kind::Dsh, "tool_call") => emit(Event::ToolStart {
                name: text(&line["tool"]),
                input: line["input"].clone(),
            }),
            (Kind::Dsh, "tool_result") => emit(Event::ToolEnd {
                output: result_text(&line["result"]),
                is_error: line["status"] == "error",
            }),
            // Usage comes with the end of each step, when the step has it.
            (Kind::Dsh, "status") => {
                answer.reply.input_tokens += tokens(&line["usage"]["inputTokens"]);
                answer.reply.output_tokens += tokens(&line["usage"]["outputTokens"]);
            }
            (Kind::Dsh, "error") => answer.failed = Some(text(&line["message"])),
            (Kind::Dsh, "final") => answer.reply.text = text(&line["text"]),
            _ => {}
        }
    }
}

#[async_trait]
impl Session for CliSession {
    async fn send(&mut self, prompt: &str, cancel: &CancellationToken) -> Result<Reply> {
        let program = self.kind.program();
        let mut command = tokio::process::Command::new(program);
        command.args(self.kind.arguments(self.id.as_deref(), &self.start));
        if let Some(cwd) = &self.start.cwd {
            command.current_dir(cwd);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        command.stderr(Stdio::piped()).kill_on_drop(true);
        // The program leads a process group of its own, so that cancelling
        // stops the shells and tools it started as well.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .wrap_err_with(|| format!("could not run `{program}`; is it installed?"))?;
        let group = child.id();
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let message = prompt.to_string();
        // Written aside: a long message must not wait on a program that is
        // not reading yet. Dropping the pipe ends the message.
        tokio::spawn(async move {
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stdin, message.as_bytes()).await;
        });
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut stderr = child.stderr.take().expect("stderr is piped");
        // Read the program's complaints aside so a full pipe cannot stall it.
        let complaints = tokio::spawn(async move {
            let mut said = String::new();
            let _ = tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut said).await;
            said
        });
        let mut lines = BufReader::new(stdout).lines();
        let mut answer = Answer::default();
        loop {
            let line = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    stop_group(group);
                    let _ = child.kill().await;
                    answer.reply.cancelled = true;
                    return Ok(answer.reply);
                }
                line = lines.next_line() => line?,
            };
            let Some(line) = line else { break };
            // A line that is not JSON is the program talking to a person.
            if let Ok(line) = serde_json::from_str::<Value>(&line) {
                self.take(&line, &mut answer);
            }
        }
        let status = child.wait().await?;
        if let Some(reason) = answer.failed {
            bail!("{program} failed: {reason}");
        }
        if !status.success() {
            let said = complaints.await.unwrap_or_default();
            let said = said.trim().lines().last().unwrap_or_default().to_string();
            bail!("{program} exited with {status}: {said}");
        }
        Ok(answer.reply)
    }

    fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
}

/// Kill the process group the program leads. Unix only; elsewhere the
/// program alone is stopped.
fn stop_group(group: Option<u32>) {
    if let (true, Some(group)) = (cfg!(unix), group) {
        let mut kill = std::process::Command::new("kill");
        let _ = kill.args(["-KILL", "--", &format!("-{group}")]).status();
    }
}
