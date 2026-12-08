//! Browser-wide CDP `Fetch` + `Target` filter for SSRF, `allowed_origins`,
//! cross-origin non-read-only request blocking, and unbypassable popup
//! containment (`UPCR-2026-N188`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams, EventRequestPaused, FailRequestParams, RequestPattern,
    RequestStage,
};
use chromiumoxide::cdp::browser_protocol::network::{ErrorReason, ResourceType};
use chromiumoxide::cdp::browser_protocol::page::{
    AddScriptToEvaluateOnNewDocumentParams, EventFrameAttached, EventFrameNavigated, FrameTree,
    GetFrameTreeParams,
};
use chromiumoxide::cdp::browser_protocol::target::{
    CloseTargetParams, EventTargetCreated, GetTargetsParams, TargetId,
};
use chromiumoxide::{Browser, Page};
use eyre::Result;
use futures::{FutureExt, StreamExt};
use tokio::sync::RwLock;

use super::view::{BrowserViewConfig, display_origin};
use crate::tools::ssrf::check_ssrf;

const POPUP_CONTAINMENT_JS: &str = "(()=>{window.open=function(u){if(!u)return null;\
try{const r=new URL(String(u),location.href);if(r.origin===location.origin)location.assign(r.href);}catch(_){}\
return null;};const fix=(n)=>{const t=(n.getAttribute('target')||'').toLowerCase();\
if(t&&t!=='_self')n.setAttribute('target','_self');};document.addEventListener('click',(ev)=>{\
for(const n of (ev.composedPath?ev.composedPath():[])){\
if(n&&n.tagName&&String(n.tagName).toUpperCase()==='A'){fix(n);break;}}},true);\
document.addEventListener('submit',(ev)=>{const f=ev.target;\
if(f&&f.tagName&&String(f.tagName).toUpperCase()==='FORM')fix(f);},true);})();";

pub(super) struct ManagedFilterContext {
    pub config: Arc<BrowserViewConfig>,
    pub rejected_navigation: Arc<AtomicU64>,
}

fn is_popup_target_type(target_type: &str) -> bool {
    matches!(target_type, "page" | "webview")
}

fn header_value<'a>(headers: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    let obj = headers.as_object()?;
    for (k, v) in obj {
        if k.eq_ignore_ascii_case(name) {
            return v.as_str();
        }
    }
    None
}

fn collect_frame_tree(tree: &FrameTree, out: &mut HashMap<String, Option<String>>) {
    out.insert(
        tree.frame.id.as_ref().to_owned(),
        display_origin(&tree.frame.url),
    );
    if let Some(children) = &tree.child_frames {
        for child in children {
            collect_frame_tree(child, out);
        }
    }
}

async fn refresh_primary_frames(page: &Page, out: &mut HashMap<String, Option<String>>) {
    if let Ok(Ok(resp)) = tokio::time::timeout(
        Duration::from_millis(250),
        page.execute(GetFrameTreeParams::default()),
    )
    .await
    {
        collect_frame_tree(&resp.result.frame_tree, out);
    }
}

/// Fail-closed check that a non-read-only request targets the exact same origin
/// as its initiator/document origin.
fn same_origin_write_allowed(
    target_url: &str,
    headers: &serde_json::Value,
    doc_origin: Option<&str>,
) -> bool {
    let Some(target_origin) = display_origin(target_url) else {
        return false;
    };
    if let Some(raw_origin) = header_value(headers, "origin") {
        let trimmed = raw_origin.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
            return false;
        }
        if display_origin(trimmed).as_deref() != Some(target_origin.as_str()) {
            return false;
        }
    }
    if let Some(raw_referer) = header_value(headers, "referer") {
        let trimmed = raw_referer.trim();
        if !trimmed.is_empty() && display_origin(trimmed).as_deref() != Some(target_origin.as_str())
        {
            return false;
        }
    }
    doc_origin == Some(target_origin.as_str())
}

async fn request_allowed(
    managed: Option<&ManagedFilterContext>,
    ev: &EventRequestPaused,
    primary_frames: &mut HashMap<String, Option<String>>,
    page: &Page,
) -> bool {
    let url = ev.request.url.as_str();
    let method = ev.request.method.as_str();
    let is_doc = matches!(ev.resource_type, ResourceType::Document);
    if url == "about:blank" || (!is_doc && (url.starts_with("data:") || url.starts_with("blob:"))) {
        return true;
    }
    match managed {
        Some(ctx) => {
            let ro = matches!(
                method.to_ascii_uppercase().as_str(),
                "GET" | "HEAD" | "OPTIONS"
            );
            let ssrf_ok =
                ctx.config.allows_explicit_loopback(url) || check_ssrf(url).await.is_none();
            if ctx.config.effects_enabled && !ro {
                if !ctx.config.allows(url) || !ssrf_ok {
                    return false;
                }
                let frame_id = ev.frame_id.as_ref();
                let mut doc_origin = primary_frames.get(frame_id).and_then(|o| o.as_deref());
                let target_origin = display_origin(url);
                // If committed frame origin hasn't caught up with a just-committed
                // same-origin navigation yet (and Origin header doesn't contradict),
                // refresh from Page.getFrameTree once before deciding.
                let origin_hdr = header_value(ev.request.headers.inner(), "origin");
                let origin_contradicts = origin_hdr.is_some_and(|raw| {
                    let t = raw.trim();
                    t.is_empty()
                        || t.eq_ignore_ascii_case("null")
                        || display_origin(t) != target_origin
                });
                if !origin_contradicts && doc_origin != target_origin.as_deref() {
                    refresh_primary_frames(page, primary_frames).await;
                    doc_origin = primary_frames.get(frame_id).and_then(|o| o.as_deref());
                }
                return same_origin_write_allowed(url, ev.request.headers.inner(), doc_origin);
            }
            if is_doc {
                return ctx.config.allows(url) && ssrf_ok;
            }
            ssrf_ok
        }
        None => {
            (is_doc && (url.starts_with("data:") || url.starts_with("blob:")))
                || check_ssrf(url).await.is_none()
        }
    }
}

fn fetch_enable_params() -> EnableParams {
    EnableParams::builder()
        .pattern(
            RequestPattern::builder()
                .url_pattern("*")
                .request_stage(RequestStage::Request)
                .build(),
        )
        .build()
}

async fn close_unmanaged_target(
    browser: &Arc<RwLock<Browser>>,
    target_id: TargetId,
    managed: Option<&ManagedFilterContext>,
) {
    if let Some(ctx) = managed {
        ctx.rejected_navigation.fetch_add(1, Ordering::Release);
    }
    tracing::warn!(
        target: "octos.browser.audit",
        target_id = target_id.as_ref(),
        "closed unmanaged popup/secondary browser target"
    );
    let guard = browser.read().await;
    let _ = guard.execute(CloseTargetParams::new(target_id)).await;
}

/// Install browser-wide CDP `Fetch.enable` per-hop interception and target-level
/// popup containment before any navigation is issued.
pub(super) async fn install(
    browser: &Arc<RwLock<Browser>>,
    page: &Page,
    managed: Option<ManagedFilterContext>,
) -> Result<tokio::task::JoinHandle<()>> {
    if managed.is_some() {
        let _ = page
            .execute(AddScriptToEvaluateOnNewDocumentParams::new(
                POPUP_CONTAINMENT_JS,
            ))
            .await;
    }

    let primary_target = page.target_id().as_ref().to_owned();
    let mut primary_frames: HashMap<String, Option<String>> = HashMap::new();
    primary_frames.insert(primary_target.clone(), None);
    refresh_primary_frames(page, &mut primary_frames).await;

    // Close any pre-existing secondary page targets (e.g., default startup blank tab).
    if managed.is_some() {
        let extra_targets = {
            let guard = browser.read().await;
            guard
                .execute(GetTargetsParams::default())
                .await
                .ok()
                .map(|r| r.result.target_infos)
                .unwrap_or_default()
        };
        for info in extra_targets {
            if is_popup_target_type(&info.r#type) && info.target_id.as_ref() != primary_target {
                let guard = browser.read().await;
                let _ = guard.execute(CloseTargetParams::new(info.target_id)).await;
            }
        }
    }

    let mut target_created = {
        let guard = browser.read().await;
        guard.event_listener::<EventTargetCreated>().await?
    };
    let mut frame_attached = page.event_listener::<EventFrameAttached>().await?;
    let mut frame_navigated = page.event_listener::<EventFrameNavigated>().await?;

    // Require Browser-level Fetch.enable so requests from ALL targets (primary
    // page, popups, iframes/OOPIFs, workers) are intercepted before leaving
    // Chromium; fail closed if browser-wide interception cannot be enabled.
    let mut paused = {
        let guard = browser.read().await;
        let stream = guard.event_listener::<EventRequestPaused>().await?;
        guard.execute(fetch_enable_params()).await?;
        stream
    };

    let filter_browser = Arc::clone(browser);
    let filter_page = page.clone();
    let handle = tokio::spawn(async move {
        let mut blocked_targets: HashSet<String> = HashSet::new();
        loop {
            tokio::select! {
                ev = target_created.next() => {
                    let Some(ev) = ev else { break };
                    if managed.is_some()
                        && is_popup_target_type(&ev.target_info.r#type)
                        && ev.target_info.target_id.as_ref() != primary_target
                    {
                        blocked_targets.insert(ev.target_info.target_id.as_ref().to_owned());
                        close_unmanaged_target(
                            &filter_browser,
                            ev.target_info.target_id.clone(),
                            managed.as_ref(),
                        )
                        .await;
                    }
                }
                ev = frame_attached.next() => {
                    if let Some(ev) = ev
                        && primary_frames.contains_key(ev.parent_frame_id.as_ref())
                    {
                        primary_frames
                            .entry(ev.frame_id.as_ref().to_owned())
                            .or_insert(None);
                    }
                }
                ev = frame_navigated.next() => {
                    if let Some(ev) = ev {
                        primary_frames.insert(
                            ev.frame.id.as_ref().to_owned(),
                            display_origin(&ev.frame.url),
                        );
                    }
                }
                ev = paused.next() => {
                    let Some(ev) = ev else { break };
                    // Drain any queued target/frame lifecycle events first so a
                    // newly created popup is always classified before its first fetch.
                    while let Some(Some(t)) = target_created.next().now_or_never() {
                        if managed.is_some()
                            && is_popup_target_type(&t.target_info.r#type)
                            && t.target_info.target_id.as_ref() != primary_target
                        {
                            blocked_targets.insert(t.target_info.target_id.as_ref().to_owned());
                            close_unmanaged_target(
                                &filter_browser,
                                t.target_info.target_id.clone(),
                                managed.as_ref(),
                            )
                            .await;
                        }
                    }
                    while let Some(Some(a)) = frame_attached.next().now_or_never() {
                        if primary_frames.contains_key(a.parent_frame_id.as_ref()) {
                            primary_frames
                                .entry(a.frame_id.as_ref().to_owned())
                                .or_insert(None);
                        }
                    }
                    while let Some(Some(n)) = frame_navigated.next().now_or_never() {
                        primary_frames.insert(
                            n.frame.id.as_ref().to_owned(),
                            display_origin(&n.frame.url),
                        );
                    }

                    let frame_id = ev.frame_id.as_ref();
                    let mut unmanaged_popup = blocked_targets.contains(frame_id);
                    if !unmanaged_popup && managed.is_some() && !primary_frames.contains_key(frame_id) {
                        refresh_primary_frames(&filter_page, &mut primary_frames).await;
                        if !primary_frames.contains_key(frame_id) {
                            unmanaged_popup = true;
                            blocked_targets.insert(frame_id.to_owned());
                            close_unmanaged_target(
                                &filter_browser,
                                TargetId::new(frame_id.to_owned()),
                                managed.as_ref(),
                            )
                            .await;
                        }
                    }

                    let allowed = if unmanaged_popup {
                        false
                    } else {
                        request_allowed(managed.as_ref(), &ev, &mut primary_frames, &filter_page)
                            .await
                    };

                    if allowed {
                        let guard = filter_browser.read().await;
                        let _ = guard
                            .execute(ContinueRequestParams::new(ev.request_id.clone()))
                            .await;
                    } else {
                        if !unmanaged_popup
                            && matches!(ev.resource_type, ResourceType::Document)
                            && let Some(ctx) = managed.as_ref()
                        {
                            ctx.rejected_navigation.fetch_add(1, Ordering::Release);
                        }
                        tracing::warn!(
                            target: "octos.browser.audit",
                            resource_type = ?ev.resource_type,
                            method = ev.request.method.as_str(),
                            unmanaged_popup = unmanaged_popup,
                            "blocked browser request outside allowed origins, same-origin write, or SSRF policy"
                        );
                        let guard = filter_browser.read().await;
                        let _ = guard
                            .execute(FailRequestParams::new(
                                ev.request_id.clone(),
                                ErrorReason::BlockedByClient,
                            ))
                            .await;
                    }
                }
            }
        }
    });
    Ok(handle)
}
