//! Shared types for external child-agent dispatch: the host-owned session
//! permission ceiling, the context contract attached to each dispatch, and
//! the `octos_sub_agent_dispatch_total` outcome counter.

use std::path::PathBuf;
use std::sync::Arc;

use metrics::counter;
use serde::{Deserialize, Serialize};


/// Outcome label for a dispatch attempt. Stable strings — extending this
/// requires updating the `octos_sub_agent_dispatch_total` counter
/// documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// Remote agent returned a well-formed response with a completed
    /// artifact.
    Success,
    /// The remote agent returned a JSON-RPC error or a `content` array
    /// flagged with `isError: true`.
    RemoteError,
    /// The dispatch exceeded its wallclock budget and the child was
    /// killed (stdio) or the HTTP request was aborted.
    Timeout,
    /// Spawn/connect failure before the remote agent saw the request.
    TransportError,
    /// Response body was malformed JSON or missing required fields.
    ProtocolError,
    /// URL failed the SSRF allowlist (remote backend only).
    SsrfBlocked,
}

impl DispatchOutcome {
    /// Stable label used in metrics and typed harness events.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::RemoteError => "remote_error",
            Self::Timeout => "timeout",
            Self::TransportError => "transport_error",
            Self::ProtocolError => "protocol_error",
            Self::SsrfBlocked => "ssrf_blocked",
        }
    }
}

/// Host-owned ceiling for one external session dispatch. A trusted adapter
/// may narrow it further. Runtime-only scope, hidden folders and the active
/// sandbox stay local to the adapter; these are not remote tool arguments.
#[derive(Clone)]
pub struct SessionDispatchPermissions {
    pub effective: crate::EffectivePermissions,
    pub workspace: PathBuf,
    pub scope: Option<Arc<octos_runtime_support::SessionScope>>,
    pub sandbox: crate::SandboxConfig,
    pub active_sandbox: Arc<dyn crate::Sandbox>,
    pub tools: super::ToolPermissions,
    /// An empty explicit list grants no tools.
    pub allowed_tools: Option<Vec<String>>,
    pub disallowed_tools: Vec<String>,
}

impl SessionDispatchPermissions {
    /// A raw process can serve only a deliberately unconfined host call.
    pub fn permits_unconfined_execution(&self) -> bool {
        self.effective == crate::EffectivePermissions::danger_full_access()
            && self.sandbox
                == self
                    .effective
                    .apply_to_sandbox(&crate::SandboxConfig::default())
            && self.active_sandbox.permits_unconfined_dispatch()
            && self.scope.is_none()
            && self.tools == super::ToolPermissions::allow_all()
            && self.allowed_tools.is_none()
            && self.disallowed_tools.is_empty()
    }
}

/// Context evidence attached to external child-agent dispatches.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DispatchContextContract {
    /// Stable mode label, for example `managed_payload` or
    /// `external_context_unmanaged`.
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_key: Option<String>,
    /// #1021 / M17-C — which kind of backend is consuming this dispatch
    /// (`"native"`, `"cli"`, or `"mcp"`). Lets validators and AppUI
    /// evidence ledgers tell apart context modes per specialist kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_kind: Option<String>,
    /// #1021 / M17-C — agent id (M13 task id) for evidence cross-
    /// referencing. Pairs with `backend_kind` so a single line of the
    /// evidence ledger fully identifies the child the contract belongs
    /// to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// #1021 / M17-C — risk indicator when emitting
    /// `external_context_unmanaged` (e.g. `"low"`, `"medium"`, `"high"`).
    /// Captures whether the unmanaged dispatch leaks privileged data or
    /// runs in a read-only context so consumers can prioritise follow-
    /// up. Free-form by convention to stay forward-compatible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<String>,
}

impl DispatchContextContract {
    pub fn external_unmanaged(reason: impl Into<String>) -> Self {
        Self {
            mode: "external_context_unmanaged".to_string(),
            reason: Some(reason.into()),
            context_ref: None,
            parent_session_key: None,
            child_session_key: None,
            backend_kind: None,
            agent_id: None,
            risk: None,
        }
    }

    pub fn managed_payload(context_ref: impl Into<String>) -> Self {
        Self {
            mode: "managed_payload".to_string(),
            reason: None,
            context_ref: Some(context_ref.into()),
            parent_session_key: None,
            child_session_key: None,
            backend_kind: None,
            agent_id: None,
            risk: None,
        }
    }

    pub fn with_parent_session_key(mut self, value: Option<String>) -> Self {
        self.parent_session_key = value;
        self
    }

    pub fn with_child_session_key(mut self, value: Option<String>) -> Self {
        self.child_session_key = value;
        self
    }

    /// #1021 — set the backend kind (`"native"` / `"cli"` / `"mcp"`).
    pub fn with_backend_kind(mut self, value: impl Into<String>) -> Self {
        self.backend_kind = Some(value.into());
        self
    }

    /// #1021 — set the agent id (M13 task id) the contract applies to.
    pub fn with_agent_id(mut self, value: impl Into<String>) -> Self {
        self.agent_id = Some(value.into());
        self
    }

    /// #1021 — set the risk indicator (e.g. `"low"`, `"medium"`,
    /// `"high"`). Most useful alongside `external_unmanaged`.
    pub fn with_risk(mut self, value: impl Into<String>) -> Self {
        self.risk = Some(value.into());
        self
    }
}

/// Record a dispatch attempt against the `octos_sub_agent_dispatch_total`
/// counter. Stable label set: `backend` (`"local"` | `"remote"`) and
/// `outcome` (one of [`DispatchOutcome::as_str`]).
pub fn record_dispatch(backend: &str, outcome: DispatchOutcome) {
    counter!(
        "octos_sub_agent_dispatch_total",
        "backend" => backend.to_string(),
        "outcome" => outcome.as_str().to_string()
    )
    .increment(1);
}
