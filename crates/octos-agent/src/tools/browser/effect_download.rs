//! Approval-gated file download orchestration for a managed session browser
//! (UPCR-2026-R9B3E5C12).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use eyre::{Result, WrapErr};
use octos_ui_protocol::browser_action::ApprovalBrowserActionDetails;
use tokio::sync::watch;

use super::downloads::{
    StagedDownloadOutcome, StagedDownloadWatch, monitor_staged_download, persist_staged_download,
};
use super::effect_submit::{
    audit_effect, await_approval, capture_snapshot, check_preconditions, fail, finish_effect,
    handle_not_approved, verify_pre_dispatch,
};
use super::effects::{
    BrowserEffectOutcome, ClickEffectKind, classify_click_target, inspect_download_target,
};
use super::managed::SessionBrowser;
use crate::tools::{BROWSER_EFFECT_CTX, ToolResult};

struct ResetAtomic<'a>(&'a AtomicBool);

impl Drop for ResetAtomic<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(super) async fn run_managed_download(
    browser: &Arc<SessionBrowser>,
    selector: Option<&str>,
    url: Option<&str>,
    timeout: Duration,
) -> Result<ToolResult> {
    if let Some(err) = check_preconditions(browser) {
        return Ok(err);
    }
    let Ok(bridge) = BROWSER_EFFECT_CTX.try_with(Clone::clone) else {
        return Ok(fail("Downloads require an active session workspace bridge"));
    };
    let Some(dest) = bridge.download_destination() else {
        return Ok(fail("Downloads require an authorized workspace"));
    };
    if !dest.can_write {
        return Ok(fail("Downloads are refused in a read-only workspace"));
    }
    if browser.download_active.load(Ordering::Acquire) {
        return Ok(fail("Another download is already in progress"));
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
        let target = match inspect_download_target(&snap.page, selector, url, &browser.config).await
        {
            Ok(t) => t,
            Err(e) => return Ok(fail(&format!("Download refused: {e}"))),
        };
        browser.update_effect(|e| {
            e.pending_action_id = Some(snap.action_id.clone());
            e.pending_kind = Some("download".to_owned());
            e.outcome = BrowserEffectOutcome::Pending;
            e.outcome_detail = Some(target.summary.clone());
        });
        (snap, target)
    };
    let max_bytes = browser.config.limits.max_download_bytes;
    let details = ApprovalBrowserActionDetails {
        action: "download".to_owned(),
        action_id: snap.action_id.clone(),
        origin: target.origin.clone(),
        destination_origin: target.destination_origin.clone(),
        browser_generation: snap.browser_gen,
        page_generation: snap.page_gen,
        expires_at: snap.expires_at.clone(),
        summary: target.summary.clone(),
        http_method: None,
        field_count: None,
        button_label: None,
        suggested_filename: target.suggested_filename.clone(),
        advertised_bytes: target.advertised_bytes,
        max_bytes: Some(max_bytes),
        workspace_destination: Some(dest.display_dir.clone()),
    };
    let outcome = await_approval(
        browser,
        &snap,
        &target.origin,
        details,
        format!("Approve file download from {}", target.destination_origin),
        format!("{} → {}", target.summary, dest.display_dir),
    )
    .await;
    if let Some(res) = handle_not_approved(
        browser,
        "download",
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
            "download",
            &target.origin,
            &target.destination_origin,
            None,
            reason,
        );
        return Ok(fail(&format!("File download refused ({reason})")));
    }
    let rechecked = match inspect_download_target(&snap.page, selector, url, &browser.config).await
    {
        Ok(t)
            if t.origin == target.origin
                && t.destination_origin == target.destination_origin
                && t.download_url == target.download_url
                && t.suggested_filename == target.suggested_filename =>
        {
            t
        }
        _ => {
            finish_effect(browser, BrowserEffectOutcome::Cancelled, "target_changed");
            audit_effect(
                "download",
                &target.origin,
                &target.destination_origin,
                None,
                "target_changed",
            );
            return Ok(fail("File download refused (target_changed)"));
        }
    };
    if let Some(sel) = selector {
        match classify_click_target(&snap.page, sel).await {
            Ok(ClickEffectKind::Submit) | Err(_) => {
                finish_effect(browser, BrowserEffectOutcome::Cancelled, "target_changed");
                audit_effect(
                    "download",
                    &target.origin,
                    &target.destination_origin,
                    None,
                    "target_changed",
                );
                return Ok(fail("File download refused (target_changed)"));
            }
            Ok(ClickEffectKind::Download | ClickEffectKind::Normal) => {}
        }
    }
    let Some(dest_now) = bridge.download_destination().filter(|d| d.can_write) else {
        audit_effect(
            "download",
            &target.origin,
            &target.destination_origin,
            None,
            "read_only",
        );
        return Ok(fail("Downloads are refused in a read-only workspace"));
    };
    if browser
        .download_active
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(fail("Another download is already in progress"));
    }
    let _dl_guard = ResetAtomic(&browser.download_active);
    let staging = tempfile::Builder::new()
        .prefix("octos-dl-stage-")
        .tempdir()
        .wrap_err("failed to create private download staging dir")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(staging.path(), std::fs::Permissions::from_mode(0o700));
    }
    let (will_begin, progress) = browser.begin_cdp_download(staging.path()).await?;
    let (dl_cancel_tx, dl_cancel_rx) = watch::channel(None::<String>);
    let (wb, fepoch) = (browser.clone(), snap.forgotten_epoch);
    let dl_watcher = tokio::spawn(async move {
        let mut rx = wb.subscribe_state();
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if wb.forgotten_epoch() != fepoch {
                let _ = dl_cancel_tx.send(Some("forgotten".to_owned()));
                break;
            }
            if wb.is_paused_for_human() {
                let _ = dl_cancel_tx.send(Some("control_revoked".to_owned()));
                break;
            }
            tokio::select! {
                _ = tick.tick() => {}
                res = rx.changed() => if res.is_err() {
                    let _ = dl_cancel_tx.send(Some("forgotten".to_owned()));
                    break;
                }
            }
        }
    });
    browser.update_effect(|e| {
        e.pending_action_id = None;
        e.pending_kind = None;
        e.downloading = true;
        e.download_filename = target.suggested_filename.clone();
        e.download_received_bytes = 0;
        e.download_total_bytes = target.advertised_bytes;
    });
    let trigger_res = if let Some(sel) = selector {
        match snap.page.find_element(sel).await {
            Ok(el) => el.click().await.map(|_| ()).map_err(|e| eyre::eyre!("{e}")),
            Err(e) => Err(eyre::eyre!("download element missing: {e}")),
        }
    } else {
        let url_json = serde_json::to_string(&target.download_url)?;
        snap.page
            .evaluate(format!(
                "(()=>{{const a=document.createElement('a');a.href={url_json};a.download='';\
                a.style.display='none';document.body.appendChild(a);a.click();a.remove();}})()"
            ))
            .await
            .map(|_| ())
            .map_err(|e| eyre::eyre!("download trigger failed: {e}"))
    };
    if let Err(err) = trigger_res {
        dl_watcher.abort();
        browser.finish_cdp_download(None).await;
        finish_effect(browser, BrowserEffectOutcome::Failed, err.to_string());
        audit_effect(
            "download",
            &target.origin,
            &target.destination_origin,
            None,
            "failed",
        );
        return Ok(fail(&format!("Download failed to start: {err}")));
    }
    let dl_result = monitor_staged_download(
        StagedDownloadWatch {
            staging_dir: staging.path(),
            config: &browser.config,
            expected_origin: Some(rechecked.destination_origin.as_str()),
            max_bytes,
            timeout: timeout.min(Duration::from_secs(120)),
            will_begin,
            progress,
            cancel_rx: dl_cancel_rx,
        },
        |name, recv, total| {
            browser.update_effect(|e| {
                if let Some(n) = name {
                    e.download_filename = Some(n.to_owned());
                }
                e.download_received_bytes = recv;
                e.download_total_bytes = total;
            });
        },
    )
    .await;
    dl_watcher.abort();
    match dl_result {
        StagedDownloadOutcome::Completed {
            suggested_filename,
            staged_path,
            ..
        } => {
            browser.finish_cdp_download(None).await;
            let (saved_path, final_name, bytes) = match persist_staged_download(
                &staged_path,
                &dest_now.workspace_root,
                &suggested_filename,
                max_bytes,
            ) {
                Ok(v) => v,
                Err(err) => {
                    finish_effect(browser, BrowserEffectOutcome::Failed, err.to_string());
                    audit_effect(
                        "download",
                        &target.origin,
                        &target.destination_origin,
                        None,
                        "failed",
                    );
                    return Ok(fail(&format!("Download save refused: {err}")));
                }
            };
            drop(staging);
            let caption = format!(
                "Downloaded from {}: {final_name}",
                target.destination_origin
            );
            if let Err(err) = bridge.deliver_file(&saved_path, &caption).await {
                finish_effect(
                    browser,
                    BrowserEffectOutcome::Failed,
                    format!("Artifact delivery failed: {err}"),
                );
                audit_effect(
                    "download",
                    &target.origin,
                    &target.destination_origin,
                    Some(bytes),
                    "delivery_failed",
                );
                return Ok(fail(&format!(
                    "Downloaded {final_name} but artifact delivery failed: {err}"
                )));
            }
            browser.update_effect(|e| {
                e.downloading = false;
                e.download_filename = Some(final_name.clone());
                e.download_received_bytes = bytes;
                e.download_total_bytes = Some(bytes);
                e.outcome = BrowserEffectOutcome::Completed;
                e.outcome_detail = Some(format!("Saved downloads/{final_name}"));
            });
            audit_effect(
                "download",
                &target.origin,
                &target.destination_origin,
                Some(bytes),
                "ok",
            );
            Ok(ToolResult::ok(format!(
                "Downloaded {final_name} ({bytes} bytes) to downloads/{final_name} and delivered as session artifact"
            )))
        }
        StagedDownloadOutcome::Oversized { guid, limit } => {
            browser.finish_cdp_download(guid.as_deref()).await;
            drop(staging);
            finish_effect(
                browser,
                BrowserEffectOutcome::Failed,
                format!("Exceeded max size ({limit} bytes)"),
            );
            audit_effect(
                "download",
                &target.origin,
                &target.destination_origin,
                None,
                "oversized",
            );
            Ok(fail(&format!(
                "Download cancelled: file exceeded maximum allowed size ({limit} bytes)"
            )))
        }
        StagedDownloadOutcome::DisallowedOrigin { guid } => {
            browser.finish_cdp_download(guid.as_deref()).await;
            drop(staging);
            finish_effect(
                browser,
                BrowserEffectOutcome::Failed,
                "Download redirected outside allowed origins",
            );
            audit_effect(
                "download",
                &target.origin,
                &target.destination_origin,
                None,
                "origin_blocked",
            );
            Ok(fail(
                "Download cancelled: redirected outside configured browser origins",
            ))
        }
        StagedDownloadOutcome::Interrupted { guid, reason } => {
            browser.finish_cdp_download(guid.as_deref()).await;
            drop(staging);
            finish_effect(browser, BrowserEffectOutcome::Failed, &reason);
            audit_effect(
                "download",
                &target.origin,
                &target.destination_origin,
                None,
                "interrupted",
            );
            Ok(fail(&format!("Download interrupted: {reason}")))
        }
        StagedDownloadOutcome::Cancelled { guid, reason } => {
            browser.finish_cdp_download(guid.as_deref()).await;
            drop(staging);
            finish_effect(browser, BrowserEffectOutcome::Cancelled, &reason);
            audit_effect(
                "download",
                &target.origin,
                &target.destination_origin,
                None,
                &reason,
            );
            Ok(fail(&format!("Download cancelled ({reason})")))
        }
    }
}
