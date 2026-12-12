//! The one tool the minimal entry loads by default: run a shell command.

use std::collections::HashMap;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::{CancellationToken, Tool, ToolCall, ToolOutput, ToolSpec, async_trait};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::watch;

/// Seconds a command may run when the call does not say.
const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// The same for a command that may be left running as a job.
const JOB_TIMEOUT_SECS: u64 = 1800;
/// Bytes of output the model is given; the middle of longer output is cut.
const OUTPUT_LIMIT: usize = 30_000;
/// Bytes of output kept between two reads where commands may become jobs;
/// the oldest go first. Without jobs all of it is kept, as it always was.
const KEPT: usize = 1 << 20;

/// Runs shell commands. By default a call returns when its command ends.
/// [`Bash::yielding`] makes a command that takes longer a job instead: the
/// call returns, the command keeps running, and later calls read its output
/// or stop it.
#[derive(Default)]
pub struct Bash {
    after: Option<Duration>,
    last: AtomicU64,
    jobs: Mutex<HashMap<u64, Job>>,
}

/// A running command. Dropping it stops the command, unless it has ended.
struct Job {
    /// Output not read yet: stdout, stderr.
    output: Arc<Mutex<[Vec<u8>; 2]>>,
    /// How the command ended, once it has.
    ended: watch::Receiver<Option<End>>,
    stop: CancellationToken,
    group: Arc<Group>,
}

#[derive(Clone)]
enum End {
    Exit(ExitStatus),
    Failed(String),
    TimedOut(u64),
    Stopped,
}

impl Bash {
    /// A command still running `after` this long is left running as a job.
    pub fn yielding(after: Duration) -> Self {
        Self {
            after: Some(after),
            ..Self::default()
        }
    }
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        let mut spec = ToolSpec {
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
        };
        if let Some(after) = self.after {
            spec.description.push_str(&format!(
                " A command still running after {} seconds keeps running as a job: the call \
                 returns the output so far and the job's number. Do other work meanwhile; \
                 call again with `job` to read what it wrote since.",
                after.as_secs()
            ));
            let schema = &mut spec.input_schema;
            schema["properties"]["timeout_secs"]["description"] =
                "Seconds before the command is stopped. Default 1800.".into();
            schema["properties"]["background"] = serde_json::json!(
                {"type": "boolean", "description": "Make the command a job at once."});
            schema["properties"]["job"] = serde_json::json!(
                {"type": "integer", "description": "Instead of `command`: the number of a job to read."});
            schema["properties"]["stop"] = serde_json::json!(
                {"type": "boolean", "description": "With `job`: stop it."});
            schema["required"] = serde_json::json!([]);
        }
        spec
    }

    async fn execute(&self, call: &ToolCall, cancel: &CancellationToken) -> ToolOutput {
        let args = &call.arguments;
        let job = args["job"].as_u64().filter(|_| self.after.is_some());
        let (number, job) = match (job, args["command"].as_str()) {
            (Some(number), _) => match self.jobs.lock().unwrap().remove(&number) {
                Some(job) => (number, job),
                None => return ToolOutput::error(format!("There is no job {number}.")),
            },
            (None, Some(command)) => {
                let default = match self.after {
                    Some(_) => JOB_TIMEOUT_SECS,
                    None => DEFAULT_TIMEOUT_SECS,
                };
                let secs = args["timeout_secs"].as_u64().unwrap_or(default).max(1);
                let kept = self.after.map_or(usize::MAX, |_| KEPT);
                match start(command, Duration::from_secs(secs), kept) {
                    Ok(job) => (self.last.fetch_add(1, Ordering::Relaxed) + 1, job),
                    Err(error) => {
                        return ToolOutput::error(format!("Could not start bash: {error}"));
                    }
                }
            }
            (None, None) => return ToolOutput::error("bash needs a string argument `command`."),
        };
        if args["stop"].as_bool() == Some(true) {
            job.stop.cancel();
        }
        let wait = match args["background"].as_bool() {
            Some(true) => self.after.map(|_| Duration::ZERO),
            _ => self.after,
        };
        let pause = async {
            match wait {
                Some(wait) => tokio::time::sleep(wait).await,
                None => std::future::pending().await,
            }
        };
        let mut ended = job.ended.clone();
        let end = tokio::select! {
            // The sender is gone only when the runtime is, and with it this call.
            end = ended.wait_for(Option::is_some) => end.ok().and_then(|end| end.clone()),
            () = pause => None,
            () = cancel.cancelled() => return ToolOutput::error("Operation aborted"),
        };
        let [stdout, stderr] = std::mem::take(&mut *job.output.lock().unwrap());
        let mut text = String::from_utf8_lossy(&stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&stderr));
        let mut text = shorten(text);
        match end {
            None => {
                self.jobs.lock().unwrap().insert(number, job);
                ToolOutput::ok(format!("{text}\n[still running: job {number}]"))
            }
            Some(End::Exit(status)) if status.success() => ToolOutput::ok(text),
            Some(End::Exit(status)) => {
                let code = status.code().map_or_else(
                    || "none (killed by a signal)".into(),
                    |code| code.to_string(),
                );
                text.push_str(&format!("\n[exit code: {code}]"));
                ToolOutput::error(text)
            }
            Some(End::Failed(error)) => ToolOutput::error(format!("bash failed: {error}")),
            Some(End::TimedOut(secs)) => {
                ToolOutput::error(format!("Stopped after {secs} seconds."))
            }
            Some(End::Stopped) => ToolOutput::ok(format!("{text}\n[stopped]")),
        }
    }
}

/// Start `command` and the task that follows it to its end.
fn start(command: &str, limit: Duration, kept: usize) -> std::io::Result<Job> {
    let mut shell = Command::new("bash");
    shell.arg("-c").arg(command).stdin(Stdio::null());
    shell.stdout(Stdio::piped()).stderr(Stdio::piped());
    // The shell leads a process group of its own, so that stopping it
    // stops what it started as well.
    #[cfg(unix)]
    shell.process_group(0);
    shell.kill_on_drop(true);
    let mut child = shell.spawn()?;
    let output = Arc::new(Mutex::new([Vec::new(), Vec::new()]));
    let copies = [
        tokio::spawn(copy(child.stdout.take(), output.clone(), 0, kept)),
        tokio::spawn(copy(child.stderr.take(), output.clone(), 1, kept)),
    ];
    let group = Arc::new(Group {
        id: child.id(),
        live: AtomicBool::new(true),
    });
    let (report, ended) = watch::channel(None);
    let stop = CancellationToken::new();
    let (stopped, running) = (stop.clone(), group.clone());
    tokio::spawn(async move {
        // One time limit for the whole command, its output included.
        let late = tokio::time::sleep(limit);
        tokio::pin!(late);
        let read = async {
            for copy in copies {
                let _ = copy.await;
            }
        };
        tokio::pin!(read);
        let end = tokio::select! {
            status = child.wait() => match status {
                Ok(status) => End::Exit(status),
                Err(error) => End::Failed(error.to_string()),
            },
            () = &mut late => End::TimedOut(limit.as_secs()),
            () = stopped.cancelled() => End::Stopped,
        };
        // The shell has ended, but what it started may still hold the pipes:
        // the output is read to its end, within the same limit.
        let end = match end {
            End::Exit(status) => tokio::select! {
                () = &mut read => End::Exit(status),
                () = &mut late => End::TimedOut(limit.as_secs()),
                () = stopped.cancelled() => End::Stopped,
            },
            end => end,
        };
        match end {
            // What a command that ended by itself left running stays.
            End::Exit(_) => running.live.store(false, Ordering::Relaxed),
            _ => {
                running.stop();
                let _ = tokio::time::timeout(Duration::from_secs(2), read).await;
            }
        }
        let _ = report.send(Some(end));
    });
    Ok(Job {
        output,
        ended,
        stop,
        group,
    })
}

/// Append what `pipe` yields to one of the two streams of `output`.
async fn copy(
    pipe: Option<impl AsyncRead + Unpin>,
    output: Arc<Mutex<[Vec<u8>; 2]>>,
    stream: usize,
    kept: usize,
) {
    let Some(mut pipe) = pipe else { return };
    let mut chunk = [0; 4096];
    while let Ok(read @ 1..) = pipe.read(&mut chunk).await {
        let bytes = &mut output.lock().unwrap()[stream];
        bytes.extend_from_slice(&chunk[..read]);
        let extra = bytes.len().saturating_sub(kept);
        bytes.drain(..extra);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.group.stop();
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

/// The process group a shell leads: the shell is killed when its handle is
/// dropped, but the pipelines and background jobs it started are not.
struct Group {
    id: Option<u32>,
    /// Cleared once the group has been stopped or its shell has ended.
    live: AtomicBool,
}

impl Group {
    /// Kill the group. Unix only; elsewhere the shell alone is stopped.
    fn stop(&self) {
        if let (true, true, Some(id)) = (
            cfg!(unix),
            self.live.swap(false, Ordering::Relaxed),
            self.id,
        ) {
            let group = format!("-{id}");
            let mut kill = std::process::Command::new("kill");
            let _ = kill.args(["-KILL", "--", &group]).status();
        }
    }
}
