//! The one tool the minimal entry loads by default: run a shell command.
//!
//! A command that is still running after a short wait is left running in the
//! background and the call returns, so a long build or a server does not hold
//! up the loop; its output keeps going to a log file the model can read later.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::{CancellationToken, Hook, Message, Tool, ToolCall, ToolOutput, ToolSpec, async_trait};
use tokio::process::Command;

/// Seconds a call waits for its command when the call does not say.
const DEFAULT_WAIT_SECS: u64 = 10;
/// Most seconds a call waits before the command goes to the background.
const MAX_WAIT_SECS: u64 = 30;
/// Bytes of output the model is given; the middle of longer output is cut.
const OUTPUT_LIMIT: usize = 30_000;

/// The shell tool. Commands it leaves in the background are listed in
/// `jobs`; attach the same [`Jobs`] as a hook so their results reach the model.
#[derive(Default)]
pub struct Bash {
    pub jobs: Arc<Jobs>,
}

/// Commands left running in the background that the model has not yet been
/// told the end of. As a hook, when a run would end it waits up to `wait` for
/// them and hands their output and exit codes to the model as a new message,
/// so a one-shot run does not end while its build or test is still going.
#[derive(Default)]
pub struct Jobs {
    wait: Duration,
    running: Mutex<Vec<Job>>,
}

impl Jobs {
    pub fn new(wait: Duration) -> Self {
        Self {
            wait,
            running: Mutex::default(),
        }
    }
}

struct Job {
    command: String,
    log: PathBuf,
    exit: PathBuf,
}

#[async_trait]
impl Hook for Jobs {
    async fn follow_up(&self) -> Vec<Message> {
        let jobs = std::mem::take(&mut *self.running.lock().unwrap_or_else(|e| e.into_inner()));
        if jobs.is_empty() {
            return Vec::new();
        }
        let deadline = tokio::time::Instant::now() + self.wait;
        while tokio::time::Instant::now() < deadline && jobs.iter().any(|job| !job.exit.exists()) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let mut report = String::from("Commands that were left in the background:\n");
        for job in &jobs {
            let code = std::fs::read_to_string(&job.exit).unwrap_or_default();
            let state = match code.trim() {
                "" => "still running".to_string(),
                code => format!("ended, exit code {code}"),
            };
            let output = std::fs::read(&job.log).unwrap_or_default();
            let output = shorten(String::from_utf8_lossy(&output).into_owned());
            report.push_str(&format!(
                "\n$ {}\n[{state}; log {}]\n{output}\n",
                job.command,
                job.log.display()
            ));
        }
        vec![Message::user(report)]
    }
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Run a shell command in the working directory and return its output \
                          (stdout and stderr) and exit code. A command still running after \
                          `wait_secs` keeps running in the background: the result then names \
                          the log file its output goes to, and the exit code is written to \
                          that file with `.exit` added once it ends. Do other work meanwhile \
                          rather than waiting with sleep."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "The command line to run."},
                    "wait_secs": {"type": "integer", "description": "Seconds to wait before the command goes to the background. Default 10, at most 30."}
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, cancel: &CancellationToken) -> ToolOutput {
        static RUNS: AtomicU64 = AtomicU64::new(0);
        let Some(command) = call.arguments["command"].as_str() else {
            return ToolOutput::error("bash needs a string argument `command`.");
        };
        let secs = call.arguments["wait_secs"].as_u64();
        let wait = Duration::from_secs(secs.unwrap_or(DEFAULT_WAIT_SECS).clamp(1, MAX_WAIT_SECS));
        let run = RUNS.fetch_add(1, Ordering::Relaxed);
        let log = std::env::temp_dir().join(format!("octos-bash-{}-{run}.log", std::process::id()));
        let exit = log.with_extension("log.exit");
        // The output goes to a file rather than a pipe, so that the command can
        // outlive this call; an outer shell writes its exit code when it ends.
        let mut shell = Command::new("bash");
        shell
            .arg("-c")
            .arg(r#"bash -c "$1" > "$2" 2>&1; echo $? > "$3""#)
            .arg("bash")
            .arg(command)
            .arg(&log)
            .arg(&exit)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // The shell leads a process group of its own, so that stopping it
        // stops what it started as well.
        #[cfg(unix)]
        shell.process_group(0);
        let mut child = match shell.spawn() {
            Ok(child) => child,
            Err(error) => return ToolOutput::error(format!("Could not start bash: {error}")),
        };
        let group = child.id();
        tokio::select! {
            status = child.wait() => {
                if let Err(error) = status {
                    return ToolOutput::error(format!("bash failed: {error}"));
                }
            }
            () = tokio::time::sleep(wait) => {
                let so_far = std::fs::read(&log).unwrap_or_default();
                let so_far = shorten(String::from_utf8_lossy(&so_far).into_owned());
                // Reap the shell when it ends, so it does not linger as a zombie.
                tokio::spawn(async move { child.wait().await });
                self.jobs.running.lock().unwrap_or_else(|e| e.into_inner()).push(Job {
                    command: command.to_string(),
                    log: log.clone(),
                    exit: exit.clone(),
                });
                return ToolOutput::ok(format!(
                    "Still running after {} s; it goes on in the background (process group {}). \
                     Its output goes to {log}, and its exit code to {exit} when it ends. \
                     Output so far:\n{so_far}",
                    wait.as_secs(),
                    group.unwrap_or_default(),
                    log = log.display(),
                    exit = exit.display(),
                ));
            }
            () = cancel.cancelled() => {
                let _ = child.start_kill();
                stop_group(group);
                return ToolOutput::error("Operation aborted");
            }
        }
        let output = std::fs::read(&log).unwrap_or_default();
        let code = std::fs::read_to_string(&exit).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        let _ = std::fs::remove_file(&exit);
        let mut text = shorten(String::from_utf8_lossy(&output).into_owned());
        let code = match code.trim() {
            "" => "none (killed by a signal)",
            code => code,
        };
        if code == "0" {
            return ToolOutput::ok(text);
        }
        text.push_str(&format!("\n[exit code: {code}]"));
        ToolOutput::error(text)
    }
}

/// Keep the start and the end of output longer than [`OUTPUT_LIMIT`].
pub(super) fn shorten(text: String) -> String {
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

/// Kill the process group the shell leads, with the pipelines and background
/// jobs it started. Unix only.
fn stop_group(group: Option<u32>) {
    if let (true, Some(group)) = (cfg!(unix), group) {
        let group = format!("-{group}");
        let mut kill = std::process::Command::new("kill");
        let _ = kill.args(["-KILL", "--", &group]).status();
    }
}
