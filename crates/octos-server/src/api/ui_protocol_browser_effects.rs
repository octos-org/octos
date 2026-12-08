//! OUP handlers and turn bridge for session browser approved external effects
//! (`UPCR-2026-R9B3E5C12`).

use std::path::{Path, PathBuf};

use super::super::*;
use super::handoff::controller_label;
use super::{Target, denied, wire_state};
use octos_agent::tools::browser::{
    handoff::HandoffError,
    managed::{BrowserUpdate, SessionBrowser},
    view::BrowserViewConfig,
};
use octos_agent::{BrowserDownloadDestination, BrowserEffectBridge, SendFileTool, Tool};
use octos_ui_protocol::browser_action::ApprovalBrowserActionDetails;
use octos_ui_protocol::ui_protocol::{
    ApprovalRenderHints, ApprovalRequestedEvent, ApprovalTypedDetails, approval_kinds,
    rpc_error_codes,
};

pub(in super::super) const FEATURE: &str = "session.browser_effects.v1";
pub(super) const METHODS: &[&str] = &["session/browser/effect/check"];

pub(in super::super) fn advertise(caps: &mut UiProtocolCapabilities) {
    if !caps.supported_features.iter().any(|f| f == FEATURE) {
        caps.supported_features.push(FEATURE.into());
    }
    for m in METHODS {
        if !caps.supported_methods.iter().any(|x| x == m) {
            caps.supported_methods.push((*m).to_owned());
        }
    }
}

pub(super) fn wire_effect(
    browser: Option<&SessionBrowser>,
    update: &BrowserUpdate,
    cfg: Option<&BrowserViewConfig>,
    can_control: bool,
) -> Value {
    let available = can_control
        && cfg.is_some_and(|c| c.enabled && c.handoff_enabled && c.effects_enabled)
        && browser.is_some();
    json!({
        "available": available,
        "pending_action_id": update.effect.pending_action_id,
        "pending_kind": update.effect.pending_kind,
        "downloading": update.effect.downloading,
        "download_filename": update.effect.download_filename,
        "download_received_bytes": update.effect.download_received_bytes,
        "download_total_bytes": update.effect.download_total_bytes,
        "outcome": update.effect.outcome.as_str(),
        "outcome_detail": update.effect.outcome_detail,
        "unknown_outcome_origin": update.effect.unknown_outcome_origin,
        "unknown_outcome_summary": update.effect.unknown_outcome_summary,
    })
}

fn conflict(kind: &str, msg: &str) -> RpcError {
    RpcError::new(rpc_error_codes::RESOURCE_CONFLICT, msg).with_data(json!({ "kind": kind }))
}

pub(super) async fn dispatch_check(
    reference: &str,
    target: Target,
    conn_id: u64,
    agent_input_enabled: bool,
) -> Result<Value, RpcError> {
    let browser = target.browser.map_err(|reason| {
        if reason == "not_permitted" {
            return denied();
        }
        conflict(reason, "Session browser unavailable")
    })?;
    let actor = controller_label(&target.identity, conn_id);
    match browser.check_effect_state().await {
        Ok((cleared, upd)) => {
            tracing::info!(
                target: "octos.browser.audit",
                actor = %actor,
                session_ref = reference,
                action = "effect_check",
                origin = upd.origin.as_deref().unwrap_or(""),
                outcome = if cleared { "cleared" } else { "checked" },
                "session browser effect check"
            );
            let state = wire_state(
                reference,
                &upd,
                &target.limits,
                Some(&browser),
                target.config.as_ref(),
                super::WireFlags {
                    handoff: true,
                    can_control: target.team_can_write,
                    effects: true,
                    agent_input: agent_input_enabled,
                },
                conn_id,
            );
            Ok(json!({ "cleared": cleared, "state": state }))
        }
        Err(HandoffError::Disabled) => Err(conflict(
            "effects_disabled",
            "Approved browser effects are disabled on this server",
        )),
        Err(HandoffError::NotRunning) => Err(conflict(
            "browser_not_running",
            "No browser is running in this session",
        )),
        Err(_) => Err(conflict(
            "effect_check_failed",
            "Failed to check page state",
        )),
    }
}

/// Turn-scoped bridge connecting approved session-browser downloads to the
/// existing workspace write policy and `SendFileTool` artifact delivery path.
pub(crate) struct TurnBrowserEffectBridge {
    scope_id: String,
    workspace_root: PathBuf,
    can_write: bool,
    send_file: SendFileTool,
}

impl TurnBrowserEffectBridge {
    pub(crate) fn new(workspace_root: PathBuf, can_write: bool, send_file: SendFileTool) -> Self {
        Self {
            scope_id: uuid::Uuid::now_v7().to_string(),
            workspace_root,
            can_write,
            send_file,
        }
    }
}

#[async_trait::async_trait]
impl BrowserEffectBridge for TurnBrowserEffectBridge {
    fn turn_scope_id(&self) -> Option<String> {
        Some(self.scope_id.clone())
    }

    fn download_destination(&self) -> Option<BrowserDownloadDestination> {
        Some(BrowserDownloadDestination {
            workspace_root: self.workspace_root.clone(),
            display_dir: "downloads".to_owned(),
            can_write: self.can_write,
        })
    }

    async fn deliver_file(&self, path: &Path, caption: &str) -> eyre::Result<()> {
        let res = self
            .send_file
            .execute(&json!({
                "file_path": path.to_string_lossy(),
                "caption": caption,
            }))
            .await?;
        if !res.success {
            eyre::bail!("{}", res.output);
        }
        Ok(())
    }
}

/// Build the typed `approval/requested` event for a browser submit or download.
pub(crate) fn approval_event_for_browser_action(
    session_id: SessionKey,
    approval_id: ApprovalId,
    turn_id: TurnId,
    request: octos_agent::ToolApprovalRequest,
    details: ApprovalBrowserActionDetails,
) -> ApprovalRequestedEvent {
    let kind = if details.action == "download" {
        approval_kinds::BROWSER_DOWNLOAD
    } else {
        approval_kinds::BROWSER_SUBMIT
    };
    let mut event = ApprovalRequestedEvent::generic(
        session_id,
        approval_id,
        turn_id,
        request.tool_name,
        request.title,
        request.body,
    );
    event.approval_kind = Some(kind.to_owned());
    event.risk = Some("high".to_owned());
    event.typed_details = Some(ApprovalTypedDetails::browser_action(kind, details));
    event.render_hints = Some(ApprovalRenderHints {
        default_decision: Some("deny".to_owned()),
        primary_label: Some("Allow once".to_owned()),
        secondary_label: Some("Deny".to_owned()),
        danger: Some(true),
        monospace_fields: Vec::new(),
    });
    event
}

/// Wait until a cancellation reason is sent on `cancel_rx`.
pub(crate) async fn wait_cancel_reason(
    rx: &mut tokio::sync::watch::Receiver<Option<String>>,
) -> String {
    loop {
        if let Some(reason) = rx.borrow().clone() {
            return reason;
        }
        if rx.changed().await.is_err() {
            return "cancelled".to_owned();
        }
    }
}

/// Cancel a pending approval with a typed reason and append durable `approval/cancelled`.
pub(crate) async fn cancel_pending_approval_durable(
    contracts: &UiProtocolContractStores,
    ws: &dyn TurnConnection,
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    approval_id: &ApprovalId,
    turn_id: &TurnId,
    reason: &str,
) {
    let Some(cancelled) =
        contracts
            .approvals
            .cancel_pending_approval(session_id, approval_id, turn_id, reason)
    else {
        return;
    };
    let _ = super::super::send_notification_durable_offloaded_budgeted(
        ws,
        ledger,
        UiNotification::ApprovalCancelled(ApprovalCancelledEvent {
            session_id: session_id.clone(),
            topic: session_id.topic().map(ToOwned::to_owned),
            approval_id: cancelled.approval_id,
            turn_id: cancelled.turn_id,
            reason: reason.to_owned(),
        }),
    )
    .await;
}

struct PendingCancelDrop {
    contracts: Arc<UiProtocolContractStores>,
    session_id: SessionKey,
    approval_id: ApprovalId,
    turn_id: TurnId,
    armed: bool,
}

impl Drop for PendingCancelDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.contracts.approvals.cancel_pending_approval(
                &self.session_id,
                &self.approval_id,
                &self.turn_id,
                "cancelled",
            );
        }
    }
}

/// Request a once-only, cancellable browser-effect approval over the existing
/// OUP approval pipeline (`approval/requested` → `approval/respond` / `approval/cancelled`).
pub(crate) async fn request_browser_approval(
    requester: &super::super::UiProtocolApprovalRequester,
    request: octos_agent::ToolApprovalRequest,
    details: ApprovalBrowserActionDetails,
    mut cancel_rx: tokio::sync::watch::Receiver<Option<String>>,
) -> octos_agent::ToolApprovalOutcome {
    if let Some(group) = requester.ws.group()
        && !group.current(&requester.state, &requester.ledger).await
    {
        return octos_agent::ToolApprovalOutcome::Denied;
    }
    let approval_id = ApprovalId::new();
    let event = approval_event_for_browser_action(
        requester.session_id.clone(),
        approval_id.clone(),
        requester.turn_id.clone(),
        request,
        details,
    );
    let response_rx = requester.contracts.approvals.request_runtime_entry(
        event.clone(),
        Some(requester.ws.connection_id().0),
        true,
        None,
        None,
        None,
        requester
            .ws
            .group()
            .map(super::super::external_turns::AdmittedGroup::approval),
    );
    let mut guard = PendingCancelDrop {
        contracts: requester.contracts.clone(),
        session_id: requester.session_id.clone(),
        approval_id: approval_id.clone(),
        turn_id: requester.turn_id.clone(),
        armed: true,
    };
    if let Err(err) = super::super::send_notification_durable_offloaded_budgeted(
        &requester.ws,
        &requester.ledger,
        UiNotification::ApprovalRequested(event),
    )
    .await
    {
        match err {
            super::super::SendError::Closed | super::super::SendError::FatalClosed => {}
            _ => {
                cancel_pending_approval_durable(
                    requester.contracts.as_ref(),
                    requester.ws.as_ref(),
                    &requester.ledger,
                    &requester.session_id,
                    &approval_id,
                    &requester.turn_id,
                    "request_send_failed",
                )
                .await;
                guard.armed = false;
                return octos_agent::ToolApprovalOutcome::Denied;
            }
        }
    }
    let outcome = tokio::select! {
        res = response_rx => match res.unwrap_or(ApprovalDecision::Deny) {
            ApprovalDecision::Approve => {
                if let Some(group) = requester.ws.group() {
                    let _permit = requester.ledger.group_admission.lock().await;
                    if !group.current(&requester.state, &requester.ledger).await {
                        octos_agent::ToolApprovalOutcome::Denied
                    } else {
                        octos_agent::ToolApprovalOutcome::Approved
                    }
                } else {
                    octos_agent::ToolApprovalOutcome::Approved
                }
            }
            ApprovalDecision::Deny | ApprovalDecision::Unknown(_) => {
                octos_agent::ToolApprovalOutcome::Denied
            }
        },
        reason = wait_cancel_reason(&mut cancel_rx) => {
            cancel_pending_approval_durable(
                requester.contracts.as_ref(),
                requester.ws.as_ref(),
                &requester.ledger,
                &requester.session_id,
                &approval_id,
                &requester.turn_id,
                &reason,
            )
            .await;
            octos_agent::ToolApprovalOutcome::Cancelled(reason)
        }
    };
    guard.armed = false;
    outcome
}
