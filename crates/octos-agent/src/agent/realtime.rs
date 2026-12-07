//! Realtime profile configuration (`realtime` block of a profile).

use serde::{Deserialize, Serialize};

/// Configuration for real-time agent loop behavior.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RealtimeConfig {
    /// Master switch. Defaults to `false` so absent/unset config is a no-op.
    #[serde(default)]
    pub enabled: bool,

    /// Maximum time per agent loop iteration (LLM call + tool execution).
    /// If exceeded, the loop logs a warning and continues.
    #[serde(default = "default_iteration_deadline_ms")]
    pub iteration_deadline_ms: u64,

    /// Heartbeat interval. If no `beat()` within this period, the agent
    /// is considered stalled and should enter safe-hold.
    #[serde(default = "default_heartbeat_timeout_ms")]
    pub heartbeat_timeout_ms: u64,

    /// LLM call timeout. Aborts the LLM request if it exceeds this.
    #[serde(default = "default_llm_timeout_ms")]
    pub llm_timeout_ms: u64,

    /// Minimum cycle time. The loop sleeps to fill remaining time,
    /// preventing busy-spinning on fast iterations.
    #[serde(default = "default_min_cycle_ms")]
    pub min_cycle_ms: u64,

    /// Whether to check e-stop state before each iteration.
    #[serde(default = "default_true")]
    pub check_estop: bool,

    /// Hard ceiling for the sensor summary appended to the system prompt.
    /// A rough estimate of 4 bytes per token is used to keep this pure and
    /// dependency-free.
    #[serde(default = "default_sensor_budget_tokens")]
    pub sensor_budget_tokens: u32,
}

fn default_iteration_deadline_ms() -> u64 {
    5000
}
fn default_heartbeat_timeout_ms() -> u64 {
    10000
}
fn default_llm_timeout_ms() -> u64 {
    8000
}
fn default_min_cycle_ms() -> u64 {
    100
}
fn default_true() -> bool {
    true
}
fn default_sensor_budget_tokens() -> u32 {
    256
}

impl Default for RealtimeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            iteration_deadline_ms: default_iteration_deadline_ms(),
            heartbeat_timeout_ms: default_heartbeat_timeout_ms(),
            llm_timeout_ms: default_llm_timeout_ms(),
            min_cycle_ms: default_min_cycle_ms(),
            check_estop: true,
            sensor_budget_tokens: default_sensor_budget_tokens(),
        }
    }
}
