//! Turn-local failure accounting. Independent calls in a parallel batch count as
//! one attempt. A successful diagnostic does not mean an attachment was delivered.
use std::collections::VecDeque;

use octos_core::{Message, MessageRole, ToolCall};
use serde_json::Value;

const REPEATED_FAILURES: usize = 3;
const COMMAND_WINDOW: usize = 12;

#[derive(Default)]
pub(super) struct ToolFailures {
    failed_rounds: usize,
    failed_deliveries: usize,
    // Keep recent foreground command outcomes so an occasional successful probe
    // cannot turn a series of failed installation attempts into an unbounded wait.
    command_errors: VecDeque<Option<String>>,
}

impl ToolFailures {
    pub(super) fn before_command(&self, call: &ToolCall, interactive_secs: u64) -> Option<String> {
        if !foreground_exec(&call.name, &call.arguments) {
            return None;
        }
        let timeout = crate::tools::coding_tools::exec_timeout_secs(
            call.arguments.get("timeout_secs").and_then(Value::as_u64),
        );
        if timeout <= interactive_secs {
            return None;
        }
        let mut errors = self.command_errors.iter().rev().flatten();
        let last = errors.next()?;
        let count = errors.count() + 1;
        (count >= REPEATED_FAILURES).then(|| format!(
            "Stopped before another foreground command requesting {timeout}s after {count} recent command failures. Last command error: {last}. Review the completed steps and send a follow-up if you want to continue."
        ))
    }

    pub(super) fn observe(
        &mut self,
        calls: &[ToolCall],
        outcomes: &[(String, bool)],
        rows: &[Message],
        round_limit: u32,
    ) -> Option<String> {
        let mut last_error = None;
        let mut delivery_error = None;
        let mut command_error = None;
        let mut any_success = false;
        let mut delivered = false;
        let mut command_succeeded = false;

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
        if command_succeeded || command_error.is_some() {
            if self.command_errors.len() == COMMAND_WINDOW {
                self.command_errors.pop_front();
            }
            self.command_errors.push_back(if command_succeeded {
                None
            } else {
                command_error.map(error_excerpt)
            });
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
        let limit = round_limit.max(1) as usize;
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
    let output = result.split("\n\n[").next().unwrap_or(result);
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
