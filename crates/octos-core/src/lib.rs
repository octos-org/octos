//! Core types, task model, and protocols for octos.
//!
//! This crate defines the foundational types used across all octos crates:
//! - Task model (Task, TaskStatus, TaskKind)
//! - Agent roles and identifiers
//! - Message protocol between agents
//! - Context and result types

pub mod abort;
pub mod bounded_read;
pub mod gateway;
pub mod media;
mod message;
pub mod resume;
pub mod secret_redaction;
mod task;
pub mod task_inputs;
#[cfg(feature = "test-tracing")]
pub mod test_tracing;
mod types;
mod utils;

pub use abort::{abort_response, is_abort_trigger};
pub use gateway::{InboundMessage, METADATA_SENDER_USER_ID, MessageOrigin, OutboundMessage};
pub use message::AgentMessage;
pub use resume::{ReplacementStateRef, SanitizeError, SanitizeOutcome, SessionSanitizeReport};
pub use task::{
    DecisionRecord, FileRecord, SESSION_SUMMARY_SCHEMA_VERSION, STALE_DECISION_PREFIX,
    SessionSummary, TASK_RESULT_SCHEMA_VERSION, Task, TaskContext, TaskKind, TaskResult,
    TaskStatus, TokenUsage, UnsupportedSessionSummaryVersion,
};
pub use types::{
    AgentId, ClientMessageId, EpisodeRef, IdentityError, IdentityKind, MAIN_PROFILE_ID,
    MESSAGE_PARTICIPANT_MAX_BYTES, Message, MessageRole, SessionKey, TaskId, ThreadId, ToolCall,
    TurnId, is_reserved_channel_name,
};
pub use utils::{
    SAFE_FILENAME_MAX_BYTES, TruncatedBy, TruncationReport, constant_time_eq, safe_filename,
    tool_output_limit, truncate_head_tail, truncate_head_tail_report, truncate_utf8,
    truncated_utf8,
};

#[cfg(test)]
mod purity_tests {
    /// Guardrail (T-16): `octos-core` owns pure data primitives only — zero
    /// subprocess spawns (`std::process::Command`) and zero filesystem I/O
    /// calls (`std::fs::*` outside the passive `&std::fs::Metadata` type in
    /// `gateway.rs` and `#[cfg(test)]` blocks).
    #[test]
    fn octos_core_sources_contain_no_os_io_or_process_spawns() {
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let entries = std::fs::read_dir(&src_dir).expect("read octos-core/src");
        let mut violations = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = std::fs::read_to_string(&path).expect("read source file");
            // Stop scanning at the inline unit-test section of each file.
            let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
            for (idx, line) in prod.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                if trimmed.contains("std::process::Command") {
                    violations.push(format!("{}:{}: {trimmed}", path.display(), idx + 1));
                }
                if trimmed.contains("std::fs::") && !trimmed.contains("std::fs::Metadata") {
                    violations.push(format!("{}:{}: {trimmed}", path.display(), idx + 1));
                }
            }
        }
        assert!(
            violations.is_empty(),
            "octos-core must not perform OS filesystem or subprocess I/O:\n{}",
            violations.join("\n")
        );
    }
}
