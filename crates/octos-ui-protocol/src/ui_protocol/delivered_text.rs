//! UPCR-2026-R36BA863C. Only a transport that enforces local write authority
//! advertises these extension methods.
use octos_core::SessionKey;

pub const FEATURE: &str = "session.delivered_text.edit.v1";

pub const HTML_FEATURE: &str = "session.delivered_text.html.v1";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Open {
    pub session_id: SessionKey,
    pub reference: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Save {
    pub session_id: SessionKey,
    pub reference: String,
    pub expected_revision: String,
    pub operation_id: uuid::Uuid,
    pub content_base64: String,
}
