//! Approval-gated form submission orchestration and shared effect helpers
//! for a managed session browser (UPCR-2026-R9B3E5C12).

use std::sync::Arc;
use std::time::{Duration, Instant};

use chromiumoxide::Page;
use eyre::Result;
use octos_ui_protocol::browser_action::ApprovalBrowserActionDetails;
use tokio::sync::watch;

use super::effects::{BrowserEffectOutcome, execute_submit, inspect_submit_target};
use super::handoff::ControlMode;
use super::managed::SessionBrowser;
use super::view;
use crate::tools::{TOOL_APPROVAL_CTX, ToolApprovalOutcome, ToolApprovalRequest, ToolResult};

pub(super) struct EffectSnapshot {
    pub(super) page: Page,
    pub(super) forgotten_epoch: u64,
    pub(super) browser_gen: u64,
    pub(super) page_gen: u64,
    pub(super) doc: view::Document,
    pub(super) deadline: Instant,
    pub(super) expires_at: String,
    pub(super) action_id: String,
}

pub(super) fn fail(msg: &str) -> ToolResult {
    ToolResult::fail(msg.to_owned())
}

pub(super) fn finish_effect(
    browser: &SessionBrowser,
    outcome: BrowserEffectOutcome,
    detail: impl Into<String>,
) {
    let detail = detail.into();
    browser.update_effect(|e| {
        e.pending_action_id = None;
        e.pending_kind = None;
        e.downloading = false;
        e.outcome = outcome;
        e.outcome_detail = Some(detail);
    });
}

pub(super) fn audit_effect(
    action: &str,
    origin: &str,
    dest_origin: &str,
    bytes: Option<u64>,
    outcome: &str,
) {
    tracing::info!(
        target: "octos.browser.audit",
        action = action,
        origin = origin,
        destination_origin = dest_origin,
        bytes = bytes.unwrap_or(0),
        outcome = outcome,
        "session browser effect"
    );
}

pub(super) fn check_preconditions(browser: &SessionBrowser) -> Option<ToolResult> {
    if !browser.config.effects_enabled {
        return Some(fail(
            "Approved browser effects (submit/download) are disabled on this server",
        ));
    }
    if browser.is_paused_for_human() {
        return Some(fail(
            "Session browser is paused for owner handoff; wait for the owner to resume",
        ));
    }
    if browser.has_unknown_outcome() {
        return Some(fail(
            "Previous browser action outcome is unknown; ask the owner to check the page state before retrying",
        ));
    }
    if TOOL_APPROVAL_CTX.try_with(|_| ()).is_err() {
        return Some(fail(
            "Interactive owner approval is required for browser submit and download",
        ));
    }
    None
}

pub(super) async fn capture_snapshot(
    browser: &Arc<SessionBrowser>,
) -> std::result::Result<EffectSnapshot, ToolResult> {
    let page = browser
        .tool_page()
        .await
        .map_err(|e| fail(&format!("Session browser unavailable: {e}")))?;
    let st = browser.state();
    let (Some(browser_gen), Some(page_gen)) = (st.browser_generation, st.page_generation) else {
        return Err(fail("Session browser is not running"));
    };
    let doc = view::document(&page)
        .await
        .map_err(|e| fail(&format!("Failed to inspect page: {e}")))?;
    let secs = browser.config.effect_approval_timeout_secs;
    Ok(EffectSnapshot {
        page,
        forgotten_epoch: browser.forgotten_epoch(),
        browser_gen,
        page_gen,
        doc,
        deadline: Instant::now() + Duration::from_secs(secs),
        expires_at: (chrono::Utc::now() + chrono::Duration::seconds(secs as i64)).to_rfc3339(),
        action_id: uuid::Uuid::now_v7().to_string(),
    })
}

pub(super) async fn await_approval(
    browser: &Arc<SessionBrowser>,
    snap: &EffectSnapshot,
    origin: &str,
    details: ApprovalBrowserActionDetails,
    title: String,
    body: String,
) -> ToolApprovalOutcome {
    let Ok(requester) = TOOL_APPROVAL_CTX.try_with(Clone::clone) else {
        return ToolApprovalOutcome::Denied;
    };
    let (cancel_tx, cancel_rx) = watch::channel(None::<String>);
    let (wb, wp, loader, exp_origin) = (
        browser.clone(),
        snap.page.clone(),
        snap.doc.loader.clone(),
        origin.to_owned(),
    );
    let (bgen, pgen, fepoch, deadline) = (
        snap.browser_gen,
        snap.page_gen,
        snap.forgotten_epoch,
        snap.deadline,
    );
    let watcher = tokio::spawn(async move {
        let mut rx = wb.subscribe_state();
        let mut poll = tokio::time::interval(Duration::from_millis(100));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let expiry = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
        tokio::pin!(expiry);
        let reason = loop {
            if wb.forgotten_epoch() != fepoch {
                break "forgotten";
            }
            let st = rx.borrow().clone();
            if wb.is_paused_for_human() || st.control.mode != ControlMode::Agent {
                break "control_revoked";
            }
            if st.browser_generation != Some(bgen)
                || st.page_generation != Some(pgen)
                || st.origin.as_deref() != Some(exp_origin.as_str())
            {
                break "page_changed";
            }
            tokio::select! {
                _ = &mut expiry => break "expired",
                res = rx.changed() => if res.is_err() { break "forgotten"; },
                _ = poll.tick() => match view::document(&wp).await {
                    Ok(d) if d.loader == loader && d.origin().as_deref() == Some(exp_origin.as_str()) => {}
                    _ => break "page_changed",
                },
            }
        };
        let _ = cancel_tx.send(Some(reason.to_owned()));
    });
    let req = ToolApprovalRequest {
        tool_id: snap.action_id.clone(),
        tool_name: "browser".to_owned(),
        title,
        body,
        command: None,
        cwd: None,
        once_only: true,
        host_tool: None,
    };
    let outcome = requester
        .request_browser_action_approval(req, details, cancel_rx)
        .await;
    watcher.abort();
    outcome
}

pub(super) async fn verify_pre_dispatch(
    browser: &SessionBrowser,
    snap: &EffectSnapshot,
    origin: &str,
) -> std::result::Result<(), &'static str> {
    if Instant::now() > snap.deadline {
        return Err("expired");
    }
    if browser.forgotten_epoch() != snap.forgotten_epoch {
        return Err("forgotten");
    }
    if browser.is_paused_for_human() {
        return Err("control_revoked");
    }
    if browser.has_unknown_outcome() {
        return Err("unknown_outcome");
    }
    let st = browser.state();
    if st.browser_generation != Some(snap.browser_gen)
        || st.page_generation != Some(snap.page_gen)
        || st.origin.as_deref() != Some(origin)
    {
        return Err("page_changed");
    }
    let Ok(live_doc) = view::document(&snap.page).await else {
        return Err("page_changed");
    };
    if live_doc.loader != snap.doc.loader
        || live_doc.origin().as_deref() != Some(origin)
        || !browser.config.allows(&live_doc.address)
    {
        return Err("page_changed");
    }
    if !browser.try_mark_dispatched(&snap.action_id) {
        return Err("already_dispatched");
    }
    Ok(())
}

pub(super) fn handle_not_approved(
    browser: &SessionBrowser,
    action: &str,
    origin: &str,
    dest_origin: &str,
    outcome: ToolApprovalOutcome,
) -> Option<ToolResult> {
    match outcome {
        ToolApprovalOutcome::Approved => None,
        ToolApprovalOutcome::Denied => {
            finish_effect(browser, BrowserEffectOutcome::Denied, "Denied by owner");
            audit_effect(action, origin, dest_origin, None, "denied");
            Some(fail(&format!("Browser {action} was denied by the owner")))
        }
        ToolApprovalOutcome::Cancelled(reason) => {
            finish_effect(browser, BrowserEffectOutcome::Cancelled, &reason);
            audit_effect(action, origin, dest_origin, None, &reason);
            Some(fail(&format!("Browser {action} cancelled ({reason})")))
        }
    }
}

pub(super) async fn run_managed_submit(
    browser: &Arc<SessionBrowser>,
    selector: Option<&str>,
) -> Result<ToolResult> {
    let Some(selector) = selector.filter(|s| !s.trim().is_empty()) else {
        return Ok(fail("'selector' parameter is required for submit"));
    };
    if let Some(err) = check_preconditions(browser) {
        return Ok(err);
    }
    let (snap, target) = {
        let _action = browser.action.lock().await;
        if let Some(err) = check_preconditions(browser) {
            return Ok(err);
        }
        let snap = match capture_snapshot(browser).await {
            Ok(s) => s,
            Err(r) => return Ok(r),
        };
        let target = match inspect_submit_target(&snap.page, selector, &browser.config).await {
            Ok(t) => t,
            Err(e) => return Ok(fail(&format!("Submit refused: {e}"))),
        };
        browser.update_effect(|e| {
            e.pending_action_id = Some(snap.action_id.clone());
            e.pending_kind = Some("submit".to_owned());
            e.outcome = BrowserEffectOutcome::Pending;
            e.outcome_detail = Some(target.summary.clone());
        });
        (snap, target)
    };
    let details = ApprovalBrowserActionDetails {
        action: "submit".to_owned(),
        action_id: snap.action_id.clone(),
        origin: target.origin.clone(),
        destination_origin: target.destination_origin.clone(),
        browser_generation: snap.browser_gen,
        page_generation: snap.page_gen,
        expires_at: snap.expires_at.clone(),
        summary: target.summary.clone(),
        http_method: Some(target.http_method.clone()),
        field_count: Some(target.field_count),
        button_label: target.button_label.clone(),
        suggested_filename: None,
        advertised_bytes: None,
        max_bytes: None,
        workspace_destination: None,
    };
    let outcome = await_approval(
        browser,
        &snap,
        &target.origin,
        details,
        format!("Approve form submission on {}", target.origin),
        format!("{} → {}", target.summary, target.destination_origin),
    )
    .await;
    if let Some(res) = handle_not_approved(
        browser,
        "submit",
        &target.origin,
        &target.destination_origin,
        outcome,
    ) {
        return Ok(res);
    }
    let _action = browser.action.lock().await;
    if let Err(reason) = verify_pre_dispatch(browser, &snap, &target.origin).await {
        finish_effect(browser, BrowserEffectOutcome::Cancelled, reason);
        audit_effect(
            "submit",
            &target.origin,
            &target.destination_origin,
            None,
            reason,
        );
        return Ok(fail(&format!("Form submission refused ({reason})")));
    }
    let rechecked = match inspect_submit_target(&snap.page, selector, &browser.config).await {
        Ok(t)
            if t.origin == target.origin
                && t.destination_origin == target.destination_origin
                && t.http_method == target.http_method =>
        {
            t
        }
        _ => {
            finish_effect(browser, BrowserEffectOutcome::Cancelled, "page_changed");
            audit_effect(
                "submit",
                &target.origin,
                &target.destination_origin,
                None,
                "page_changed",
            );
            return Ok(fail("Form submission refused (page_changed)"));
        }
    };
    if let Err(err) = execute_submit(&snap.page, selector).await {
        browser.set_unknown_outcome(
            rechecked.origin.clone(),
            rechecked.summary.clone(),
            format!("Submission outcome unknown: {err}"),
        );
        audit_effect(
            "submit",
            &rechecked.origin,
            &rechecked.destination_origin,
            None,
            "unknown",
        );
        return Ok(fail(
            "Form submission outcome is unknown. Ask the owner to check the page state before retrying.",
        ));
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    match view::document(&snap.page).await {
        Ok(doc) if doc.address != "about:blank" && !browser.config.allows(&doc.address) => {
            let _ = snap.page.goto("about:blank").await;
            finish_effect(
                browser,
                BrowserEffectOutcome::Failed,
                "Navigation left allowed origins",
            );
            audit_effect(
                "submit",
                &rechecked.origin,
                &rechecked.destination_origin,
                None,
                "origin_blocked",
            );
            Ok(fail("Navigation left the configured browser origins"))
        }
        Ok(_) => {
            finish_effect(browser, BrowserEffectOutcome::Completed, &rechecked.summary);
            audit_effect(
                "submit",
                &rechecked.origin,
                &rechecked.destination_origin,
                None,
                "ok",
            );
            Ok(ToolResult::ok(format!("Submitted: {}", rechecked.summary)))
        }
        Err(_) => {
            browser.set_unknown_outcome(
                rechecked.origin.clone(),
                rechecked.summary.clone(),
                "Page disconnected after submit; verify page state before retrying".to_owned(),
            );
            audit_effect(
                "submit",
                &rechecked.origin,
                &rechecked.destination_origin,
                None,
                "unknown",
            );
            Ok(fail(
                "Form submission outcome is unknown. Ask the owner to check the page state before retrying.",
            ))
        }
    }
}
