//! OUP read-only snapshot representations (UPCR-2026-R25A52424).
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const FEATURE: &str = "share.snapshot.v1";
pub const CREATE: &str = "share/create";
pub const LIST: &str = "share/list";
pub const REVOKE: &str = "share/revoke";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateParams {
    pub operation_id: Uuid,
    pub session_id: String,
    pub source: Source,
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    Conversation,
    Artifact { reference: String },
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Snapshot {
    Conversation {
        messages: Vec<PublicMessage>,
    },
    Artifact {
        filename: String,
        media_type: String,
        content_base64: String,
    },
}

#[derive(Serialize)]
pub struct PublicMessage {
    pub role: PublicRole,
    pub text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicRole {
    User,
    Assistant,
}

#[derive(Serialize)]
pub struct Share {
    pub share_id: String,
    pub kind: String,
    pub label: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub state: &'static str,
}
