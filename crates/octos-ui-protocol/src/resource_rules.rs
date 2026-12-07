//! Owner-managed resource approval rules (UPCR-2026-RC02A0D4B).
use octos_core::{
    SessionKey,
    resource_rules::{Decision, Operation},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const FEATURE: &str = "approval.resource_rules.v1";
pub const GET_MODE: &str = "workspace/approval_mode/get";
pub const SET_MODE: &str = "workspace/approval_mode/set";
pub const LIST: &str = "approval/rules/list";
pub const PREVIEW: &str = "approval/rules/preview";
pub const APPLY: &str = "approval/rules/apply";
pub const METHODS: [&str; 3] = [LIST, PREVIEW, APPLY];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathScope {
    Exact,
    Subtree,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomainScope {
    Exact,
    Subdomains,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandScope {
    ArgvPrefix,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Selector {
    Path {
        value: String,
        scope: PathScope,
    },
    Domain {
        value: String,
        scope: DomainScope,
    },
    Command {
        value: String,
        scope: CommandScope,
        argv: Vec<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    pub operation: Operation,
    pub decision: Decision,
    pub selector: Selector,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Intent {
    Create { rule: Draft },
    Update { rule_id: Uuid, rule: Draft },
    Delete { rule_id: Uuid },
    Approval { approval_id: Uuid, scope_id: String },
}

#[derive(Debug, Deserialize)]
pub struct List {
    pub session_id: SessionKey,
    pub session_ref: Option<String>,
    pub workspace_id: Option<String>,
    pub revision: Option<String>,
    pub cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Preview {
    pub session_id: SessionKey,
    pub session_ref: Option<String>,
    pub workspace_id: String,
    pub expected_revision: String,
    pub intent: Intent,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Commit {
    pub workspace_id: String,
    pub expected_revision: String,
    pub preview_token: Uuid,
    pub idempotency_key: String,
}

#[derive(Debug, Deserialize)]
pub struct Apply {
    pub session_id: SessionKey,
    pub session_ref: Option<String>,
    #[serde(flatten)]
    pub commit: Commit,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Choices {
    pub can_persist: bool,
    pub narrowest_scope: String,
    pub scopes: Vec<Choice>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Deserialize)]
pub struct SetMode {
    pub workspace_id: String,
    pub expected_revision: String,
    pub enabled: bool,
}
