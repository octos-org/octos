//! Per-hop CDP `Fetch` request filter for SSRF, `allowed_origins`, cross-origin
//! non-read-only request blocking, and popup containment (`UPCR-2026-N188`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams, EventRequestPaused, FailRequestParams, RequestPattern,
    RequestStage,
};
use chromiumoxide::cdp::browser_protocol::network::{ErrorReason, ResourceType};
use chromiumoxide::cdp::browser_protocol::page::AddScriptToEvaluateOnNewDocumentParams;
use eyre::Result;
use futures::StreamExt;

use super::view::BrowserViewConfig;
use crate::tools::ssrf::check_ssrf;

const POPUP_CONTAINMENT_JS: &str = "(()=>{window.open=function(u){if(!u)return null;\
try{const r=new URL(String(u),location.href);if(r.origin===location.origin)location.assign(r.href);}catch(_){}\
return null;};document.addEventListener('click',(ev)=>{\
for(const n of (ev.composedPath?ev.composedPath():[])){\
if(n&&n.tagName&&String(n.tagName).toUpperCase()==='A'){\
const t=(n.getAttribute('target')||'').toLowerCase();\
if(t&&t!=='_self')n.setAttribute('target','_self');break;}}},true);})();";

pub(super) struct ManagedFilterContext {
    pub config: Arc<BrowserViewConfig>,
    pub rejected_navigation: Arc<AtomicU64>,
}

async fn request_allowed(
    managed: Option<&ManagedFilterContext>,
    resource_type: &ResourceType,
    method: &str,
    url: &str,
) -> bool {
    let is_doc = matches!(resource_type, ResourceType::Document);
    if url == "about:blank" || (!is_doc && (url.starts_with("data:") || url.starts_with("blob:"))) {
        return true;
    }
    match managed {
        Some(ctx) => {
            if is_doc {
                return ctx.config.allows(url)
                    && (ctx.config.allows_explicit_loopback(url)
                        || check_ssrf(url).await.is_none());
            }
            let ro = matches!(
                method.to_ascii_uppercase().as_str(),
                "GET" | "HEAD" | "OPTIONS"
            );
            if ctx.config.effects_enabled && !ro && !ctx.config.allows(url) {
                return false;
            }
            ctx.config.allows_explicit_loopback(url) || check_ssrf(url).await.is_none()
        }
        None => {
            (is_doc && (url.starts_with("data:") || url.starts_with("blob:")))
                || check_ssrf(url).await.is_none()
        }
    }
}

/// Install CDP `Fetch.enable` per-hop interception (and popup containment in
/// managed mode) on `page` before any navigation is issued.
pub(super) async fn install(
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
    let mut paused = page.event_listener::<EventRequestPaused>().await?;
    let filter_page = page.clone();
    let handle = tokio::spawn(async move {
        while let Some(ev) = paused.next().await {
            let allowed = request_allowed(
                managed.as_ref(),
                &ev.resource_type,
                ev.request.method.as_str(),
                ev.request.url.as_str(),
            )
            .await;
            if allowed {
                let _ = filter_page
                    .execute(ContinueRequestParams::new(ev.request_id.clone()))
                    .await;
            } else {
                if matches!(ev.resource_type, ResourceType::Document)
                    && let Some(ctx) = managed.as_ref()
                {
                    ctx.rejected_navigation.fetch_add(1, Ordering::Release);
                }
                tracing::warn!(
                    target: "octos.browser.audit",
                    resource_type = ?ev.resource_type,
                    method = ev.request.method.as_str(),
                    "blocked browser request outside allowed origins or SSRF policy"
                );
                let _ = filter_page
                    .execute(FailRequestParams::new(
                        ev.request_id.clone(),
                        ErrorReason::BlockedByClient,
                    ))
                    .await;
            }
        }
    });
    page.execute(
        EnableParams::builder()
            .pattern(
                RequestPattern::builder()
                    .url_pattern("*")
                    .request_stage(RequestStage::Request)
                    .build(),
            )
            .build(),
    )
    .await?;
    Ok(handle)
}
