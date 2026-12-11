//! A command that is still running after a short while does not hold the
//! turn: it goes on as a background task, and the session is told when it
//! ends.

use std::time::Duration;

use tokio::time::timeout;

use super::command_output::{CommandOutput, wait_with_capture};
use super::{ToolContext, ToolResult};

/// What a tool result keeps of the output so far.
const OUTPUT_SO_FAR_BYTES: usize = 48_000;
/// What the notice of the end carries of the output.
const TAIL_BYTES: usize = 4096;

/// How the wait for a command ended.
pub(super) enum Waited {
    /// The command ended, failed to be waited for, or ran out of time.
    Ended(Result<std::io::Result<std::process::ExitStatus>, tokio::time::error::Elapsed>),
    /// The command goes on in the background; this is the tool result.
    Background(ToolResult),
}

/// How long a command holds the turn before it goes on in the background.
/// `OCTOS_EXEC_YIELD_SECS` overrides the default of ten seconds.
fn held() -> Duration {
    let seconds = std::env::var("OCTOS_EXEC_YIELD_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10);
    Duration::from_secs(seconds)
}

/// Waits for `child` up to `timeout_secs`. In a session that outlives the
/// turn (`ctx.commands_yield`), the wait is given up after [`held`] and the
/// command is registered with the task supervisor instead.
pub(super) async fn wait(
    ctx: &ToolContext,
    command: &str,
    child: tokio::process::Child,
    capture: CommandOutput,
    timeout_secs: u64,
    max_output_tokens: Option<usize>,
) -> Waited {
    let limit = Duration::from_secs(timeout_secs);
    let child_pid = child.id();
    let mut wait = Box::pin(wait_with_capture(child, capture.clone()));
    let held = held().min(limit);
    if !ctx.commands_yield || held == limit {
        return Waited::Ended(timeout(limit, &mut wait).await);
    }
    let ended = timeout(held, &mut wait).await;
    if ended.is_ok() {
        return Waited::Ended(ended);
    }
    // With no supervisor, or none of its slots free, there is nowhere to
    // report the end to, and the turn waits as it did.
    let task = ctx.task_supervisor.clone().and_then(|supervisor| {
        let id = supervisor.register_with_lineage(
            &super::shell::background_label(command),
            &super::shell::background_tool_call_id(ctx),
            ctx.parent_session_key.as_deref(),
            None,
        );
        (!id.is_empty()).then_some((supervisor, id))
    });
    let Some((supervisor, id)) = task else {
        return Waited::Ended(timeout(limit - held, &mut wait).await);
    };
    supervisor.mark_running(&id);
    let mut view = capture.view(false);
    let text = format!(
        "Still running after {} seconds; it continues as background task {id} and its result \
         arrives when it ends. Go on with other work.\nOutput so far:\n{}\nFull output: {}",
        held.as_secs(),
        view.render(OUTPUT_SO_FAR_BYTES),
        view.path.display()
    );
    let result = ToolResult {
        output: view.apply_token_budget(text, max_output_tokens),
        success: true,
        structured_metadata: Some(view.metadata()),
        ..Default::default()
    };
    let cancel = supervisor.cancel_token(&id);
    tokio::spawn(async move {
        let ended = tokio::select! {
            ended = timeout(limit - held, wait) => ended,
            // The task was cancelled: its record is already terminal, and the
            // processes must not go on writing to the workspace.
            () = cancel.cancelled() => {
                super::coding_tools::kill_timed_out_child(child_pid).await;
                return;
            }
        };
        let mut view = capture.view(false);
        let tail = view.render(TAIL_BYTES);
        let log = view.path.display().to_string();
        supervisor.record_shell_output_preview(&id, tail.as_bytes());
        match ended {
            Ok(Ok(status)) if status.success() => supervisor.mark_completed(&id, vec![log]),
            Ok(Ok(status)) => supervisor.mark_failed(
                &id,
                format!(
                    "exited with status {}; full output: {log}\n{tail}",
                    status.code().unwrap_or(-1)
                ),
            ),
            Ok(Err(error)) => {
                supervisor.mark_failed(&id, format!("failed to wait on command: {error}"))
            }
            Err(_) => {
                super::coding_tools::kill_timed_out_child(child_pid).await;
                let reason =
                    format!("timed out after {timeout_secs} seconds; full output: {log}\n{tail}");
                supervisor.mark_failed(&id, reason);
            }
        }
    });
    Waited::Background(result)
}
