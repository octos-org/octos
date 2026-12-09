//! The one tool the bare loop has by default: run a shell command.

use std::process::Stdio;
use std::time::Duration;

use octos_kernel::{CancellationToken, Tool, ToolCall, ToolOutput, ToolSpec, async_trait};
use tokio::process::Command;

/// Seconds a command may run when the call does not say.
const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Bytes of output the model is given; the middle of longer output is cut.
const OUTPUT_LIMIT: usize = 30_000;

pub struct Bash;

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Run a shell command in the working directory and return its output \
                          (stdout, then stderr) and exit code."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "The command line to run."},
                    "timeout_secs": {"type": "integer", "description": "Seconds before the command is stopped. Default 120."}
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, cancel: &CancellationToken) -> ToolOutput {
        let Some(command) = call.arguments["command"].as_str() else {
            return ToolOutput::error("bash needs a string argument `command`.");
        };
        let secs = call.arguments["timeout_secs"].as_u64();
        let limit = Duration::from_secs(secs.unwrap_or(DEFAULT_TIMEOUT_SECS).max(1));
        let mut shell = Command::new("bash");
        shell.arg("-c").arg(command).stdin(Stdio::null());
        shell.stdout(Stdio::piped()).stderr(Stdio::piped());
        // The shell leads a process group of its own, so that stopping it
        // stops what it started as well.
        #[cfg(unix)]
        shell.process_group(0);
        shell.kill_on_drop(true);
        let child = match shell.spawn() {
            Ok(child) => child,
            Err(error) => return ToolOutput::error(format!("Could not start bash: {error}")),
        };
        let group = child.id();
        let output = tokio::select! {
            output = child.wait_with_output() => output,
            () = tokio::time::sleep(limit) => {
                stop_group(group);
                return ToolOutput::error(format!("Stopped after {} seconds.", limit.as_secs()));
            }
            () = cancel.cancelled() => {
                stop_group(group);
                return ToolOutput::error("Operation aborted");
            }
        };
        let output = match output {
            Ok(output) => output,
            Err(error) => return ToolOutput::error(format!("bash failed: {error}")),
        };
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        let mut text = shorten(text);
        if output.status.success() {
            return ToolOutput::ok(text);
        }
        let code = output.status.code();
        let code = code.map_or_else(
            || "none (killed by a signal)".into(),
            |code| code.to_string(),
        );
        text.push_str(&format!("\n[exit code: {code}]"));
        ToolOutput::error(text)
    }
}

/// Keep the start and the end of output longer than [`OUTPUT_LIMIT`].
pub(crate) fn shorten(text: String) -> String {
    if text.len() <= OUTPUT_LIMIT {
        return text;
    }
    let half = OUTPUT_LIMIT / 2;
    let mut head = half;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - half;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let cut = tail - head;
    format!(
        "{}\n[... {cut} bytes cut ...]\n{}",
        &text[..head],
        &text[tail..]
    )
}

/// Kill the process group the shell leads: the shell is killed when its
/// handle is dropped, but the pipelines and background jobs it started are
/// not. Unix only; elsewhere the shell alone is stopped.
fn stop_group(group: Option<u32>) {
    if let (true, Some(group)) = (cfg!(unix), group) {
        let group = format!("-{group}");
        let mut kill = std::process::Command::new("kill");
        let _ = kill.args(["-KILL", "--", &group]).status();
    }
}
