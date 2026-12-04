//! UPCR-2026-R94F8B0DC — run identity, revisions, and delivery association.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const FEATURE: &str = "task.background_runs.v1";
pub const LIST: &str = "task/run/list";
pub const READ: &str = "task/run/read";
pub const RESUME: &str = "task/run/resume";
pub const METHODS: [&str; 3] = [LIST, READ, RESUME];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Queued,
    Running,
    Recoverable,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDelivery {
    pub delivery_id: Uuid,
    pub display_name: String,
    pub download_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub session_ref: String,
    pub run_id: Uuid,
    pub revision: u64,
    pub state: RunState,
    pub attempt_task_id: Option<Uuid>,
    pub can_resume: bool,
    pub failure_code: Option<String>,
    pub deliveries: Vec<RunDelivery>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ListParams {
    pub session_ref: String,
    pub limit: Option<u32>,
    pub cursor: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ListResult {
    pub runs: Vec<RunSnapshot>,
    pub next_cursor: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ReadParams {
    pub session_ref: String,
    pub run_id: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ResumeParams {
    pub session_ref: String,
    pub run_id: Uuid,
    pub expected_revision: u64,
    pub request_id: String,
}
