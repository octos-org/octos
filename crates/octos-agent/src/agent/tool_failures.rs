//! Turn-local failure accounting. Independent calls in a parallel batch count as
//! one attempt. A successful diagnostic does not mean an attachment was delivered.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use octos_core::{Message, MessageRole, ToolCall};
use serde_json::Value;

const REPEATED_FAILURES: usize = 3;
const COMMAND_WINDOW: usize = 12;

struct CommandFailure {
    at: Instant,
    reason: String,
}

pub(super) struct ToolFailures {
    round_limit: usize,
    interactive_secs: u64,
    failed_rounds: usize,
    failed_deliveries: usize,
    // Keep recent foreground command outcomes so an occasional successful probe
    // cannot turn a series of failed installation attempts into an unbounded wait.
    command_errors: VecDeque<Option<CommandFailure>>,
}

impl ToolFailures {
    pub(super) fn new(round_limit: u32, interactive_secs: u64) -> Self {
        Self {
            round_limit: round_limit.max(1) as usize,
            interactive_secs,
            failed_rounds: 0,
            failed_deliveries: 0,
            command_errors: VecDeque::new(),
        }
    }

    pub(super) fn before_command(&self, call: &ToolCall) -> Option<String> {
        if !foreground_exec(&call.name, &call.arguments) {
            return None;
        }
        let timeout = crate::tools::coding_tools::exec_timeout_secs(
            call.arguments.get("timeout_secs").and_then(Value::as_u64),
        );
        self.command_stop_reason(Some(timeout))
    }

    fn command_stop_reason(&self, requested: Option<u64>) -> Option<String> {
        let interactive_secs = self.interactive_secs;
        let mut errors = self.command_errors.iter().flatten();
        let first = errors.next()?;
        let last = errors.next_back()?;
        let count = errors.count() + 2;
        if count < REPEATED_FAILURES {
            return None;
        }
        let reason = if count >= self.round_limit {
            format!(
                "Stopped after {count} unsuccessful foreground command rounds in the last {COMMAND_WINDOW} rounds."
            )
        } else if last.at.duration_since(first.at) >= Duration::from_secs(interactive_secs) {
            format!(
                "Stopped after {count} recent command failures spanning the {interactive_secs}s interactive retry budget."
            )
        } else {
            let timeout = requested.filter(|t| *t > interactive_secs)?;
            format!(
                "Stopped before another foreground command requesting {timeout}s after {count} recent command failures."
            )
        };
        Some(format!(
            "{reason} Review the completed steps and send a follow-up if you want to continue.\nLast command error: {}",
            last.reason
        ))
    }

    pub(super) fn observe(
        &mut self,
        calls: &[ToolCall],
        outcomes: &[(String, bool)],
        rows: &[Message],
    ) -> Option<String> {
        let mut last_error = None;
        let mut delivery_error = None;
        let mut command_error = None;
        let mut any_success = false;
        let mut delivered = false;
        let mut command_succeeded = false;
        let mut workspace_edited = false;

        for call in calls {
            let Some(row) = rows.iter().find(|m| {
                m.role == MessageRole::Tool && m.tool_call_id.as_deref() == Some(&call.id)
            }) else {
                continue;
            };
            let success = outcomes.iter().find(|(id, _)| id == &call.id).map_or_else(
                || !super::loop_runner::is_error_tool_message(&row.content),
                |(_, ok)| *ok,
            );
            let (name, args) = crate::tools::dispatcher::logical_call(&call.name, &call.arguments);
            if success {
                any_success = true;
                workspace_edited |= matches!(
                    name,
                    "write_file" | "edit_file" | "diff_edit" | "apply_patch"
                );
                delivered |= name == "send_file";
                command_succeeded |= foreground_exec(name, args);
            } else {
                last_error = Some((name, row.content.as_str()));
                if name == "send_file" {
                    delivery_error = Some(row.content.as_str());
                }
                if foreground_exec(name, args) {
                    command_error = Some(row.content.as_str());
                }
            }
        }
        // A test run against an edited workspace starts a new attempt.
        if workspace_edited {
            self.command_errors.clear();
        } else if command_succeeded || command_error.is_some() {
            if self.command_errors.len() == COMMAND_WINDOW {
                self.command_errors.pop_front();
            }
            self.command_errors.push_back(if command_succeeded {
                None
            } else {
                command_error.map(|error| CommandFailure {
                    at: Instant::now(),
                    reason: error_excerpt(error),
                })
            });
            if !command_succeeded {
                if let Some(reason) = self.command_stop_reason(None) {
                    return Some(reason);
                }
            }
        }
        if delivered {
            self.failed_deliveries = 0;
        } else if let Some(error) = delivery_error {
            self.failed_deliveries += 1;
            if self.failed_deliveries >= REPEATED_FAILURES {
                return Some(format!(
                    "File delivery failed in {REPEATED_FAILURES} attempts. Which workspace file should I deliver, or would you like another format?\nLast send_file error: {}",
                    error_excerpt(error)
                ));
            }
        }
        self.failed_rounds = if any_success || last_error.is_none() {
            0
        } else {
            self.failed_rounds + 1
        };
        let limit = self.round_limit;
        if self.failed_rounds < limit {
            return None;
        }
        let (tool, error) = last_error?;
        Some(format!(
            "Stopped after {limit} consecutive unsuccessful tool rounds. You can continue from the completed steps or choose another approach.\nLast error ({tool}): {}",
            error_excerpt(error)
        ))
    }
}

fn foreground_exec(name: &str, args: &Value) -> bool {
    name == "exec_command"
        && !args.get("yield_time_ms").is_some_and(Value::is_number)
        && args.get("tty").and_then(Value::as_bool) != Some(true)
}

fn error_excerpt(result: &str) -> String {
    // Command tools append generic sandbox guidance after the process output.
    // Preserve the reported failure in the summary.
    let output = result.split("\n[sandbox]").next().unwrap_or(result);
    let output = output.split("\n\n[").next().unwrap_or(output);
    let reason = output
        .lines()
        .map(str::trim)
        .rev()
        .find(|line| {
            !line.is_empty()
                && *line != "(no output)"
                && !line.starts_with("Exit code:")
                && !line.starts_with("Full output:")
        })
        .or_else(|| output.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or("Tool returned no error details.");
    reason.chars().take(240).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_time_after_command_failures_does_not_exhaust_the_retry_budget() {
        let mut failures = ToolFailures::new(8, 60);
        let first = Instant::now() - Duration::from_secs(120);
        for delay in [0, 0, 1] {
            failures.command_errors.push_back(Some(CommandFailure {
                at: first + Duration::from_secs(delay),
                reason: String::from("command failed"),
            }));
        }
        assert!(failures.command_stop_reason(Some(5)).is_none());
        assert!(failures.command_stop_reason(Some(120)).is_some());
    }
}
