//! Typed approval details for session browser external effects
//! (UPCR-2026-R9B3E5C12: form submission and file download).

use serde::{Deserialize, Serialize};

/// Non-secret metadata attached to `approval/requested` when the model asks to
/// submit a form or download a file in a session browser.
///
/// Field values, passwords, MFA codes, cookies, headers, and raw HTML are
/// intentionally excluded so approval payloads never carry secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalBrowserActionDetails {
    /// `"submit"` or `"download"`.
    pub action: String,
    /// Unique opaque identifier binding one approval to at most one dispatch.
    pub action_id: String,
    /// Sanitized `scheme://host[:port]` of the active page.
    pub origin: String,
    /// Sanitized `scheme://host[:port]` receiving the form or serving the file.
    pub destination_origin: String,
    /// Browser process generation captured when the action was inspected.
    pub browser_generation: u64,
    /// Page generation captured when the action was inspected.
    pub page_generation: u64,
    /// RFC 3339 deadline after which the approval expires automatically.
    pub expires_at: String,
    /// Non-secret human-readable summary of the action.
    pub summary: String,
    /// HTTP method for form submissions (`GET`, `POST`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_method: Option<String>,
    /// Number of form controls in the target form (never their values).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_count: Option<u32>,
    /// Sanitized visible label of the submit control, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub button_label: Option<String>,
    /// Sanitized suggested filename for downloads, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_filename: Option<String>,
    /// Advertised download size in bytes (`None` when the site omits it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertised_bytes: Option<u64>,
    /// Hard server-enforced download size ceiling in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Relative destination folder inside the authorized workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_destination: Option<String>,
}
