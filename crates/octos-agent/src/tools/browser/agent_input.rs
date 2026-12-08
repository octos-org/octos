//! Controlled agent pointer, wheel, keyboard, and hardened text input for a
//! managed session browser (`UPCR-2026-N188`).

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chromiumoxide::Page;
use eyre::{Result, WrapErr};
use serde::Deserialize;
use serde_json::json;

use super::Input;
use super::effect_download::run_managed_download;
use super::effect_submit::run_managed_submit;
use super::handoff::{BrowserInputEvent, dispatch_cdp_input};
use super::managed::SessionBrowser;
use super::observe::{ObservedSnapshot, SENSITIVE_AND_EFFECT_JS, sanitize_short_label};
use super::view::{self, FrameViewport};
use crate::tools::{BROWSER_EFFECT_CTX, ToolResult};

#[derive(Deserialize)]
struct TargetHit {
    kind: String,
    #[serde(default)]
    label: String,
}

const DEEP_HELPERS_JS: &str = "\
const deepQuery=(s,r=document)=>{const h=r&&r.querySelector?r.querySelector(s):null;if(h)return h;\
if(!r||!r.querySelectorAll)return null;for(const n of r.querySelectorAll('*'))if(n.shadowRoot){\
const x=deepQuery(s,n.shadowRoot);if(x)return x;}return null;};\
const frameDoc=(n)=>{try{return n&&n.contentDocument||null;}catch(_){return null;}};\
const deepActive=()=>{let a=document.activeElement;for(;;){\
const n=a&&a.shadowRoot&&a.shadowRoot.activeElement?a.shadowRoot.activeElement:(frameDoc(a)?frameDoc(a).activeElement:null);\
if(!n||n===a)return a;a=n;}};\
const deepFromPoint=(x,y)=>{const out=[],seen=new Set();\
const push=(r,x,y)=>{if(!r||!r.elementsFromPoint)return;for(const n of r.elementsFromPoint(x,y)){\
if(!seen.has(n)){seen.add(n);if(n.shadowRoot)push(n.shadowRoot,x,y);const d=frameDoc(n);\
if(d){const b=n.getBoundingClientRect();push(d,x-b.left-n.clientLeft,y-b.top-n.clientTop);}out.push(n);}}};\
push(document,x,y);return out;};\
const isJsLink=(n)=>{const a=n&&n.closest?n.closest('a[href]'):null;\
return !!(a&&(a.getAttribute('href')||a.href||'').trim().toLowerCase().startsWith('javascript:'));};\
const labelCtrl=(n)=>{const l=n&&n.closest?n.closest('label'):null;if(!l)return null;\
if(l.control)return l.control;const f=(l.getAttribute('for')||'').trim();\
return f?(document.getElementById(f)||null):null;};\
const shortLbl=(n)=>n?((n.getAttribute&&n.getAttribute('aria-label'))||(n.innerText||'').trim()||(n.getAttribute&&n.getAttribute('value'))||''):'';";

pub(super) async fn ensure_not_sensitive_selector(page: &Page, selector: &str) -> Result<bool> {
    let sel = serde_json::to_string(selector)?;
    let script = format!(
        "(()=>{{{SENSITIVE_AND_EFFECT_JS}{DEEP_HELPERS_JS}\
        const e=deepQuery({sel});if(!e)return false;\
        const c=labelCtrl(e);return isSensitiveField(e)||isSensitiveField(c);}})()"
    );
    page.evaluate(script)
        .await
        .wrap_err("failed to inspect input target sensitivity")?
        .into_value::<bool>()
        .wrap_err("failed to decode input target sensitivity")
}

async fn is_sensitive_active(page: &Page) -> Result<bool> {
    let script = format!(
        "(()=>{{{SENSITIVE_AND_EFFECT_JS}{DEEP_HELPERS_JS}return isSensitiveField(deepActive());}})()"
    );
    page.evaluate(script)
        .await
        .wrap_err("failed to inspect active element sensitivity")?
        .into_value::<bool>()
        .wrap_err("failed to decode active element sensitivity")
}

async fn classify_point(page: &Page, x: f64, y: f64, marker: &str) -> Result<TargetHit> {
    let mk = serde_json::to_string(marker)?;
    let script = format!(
        "(()=>{{{SENSITIVE_AND_EFFECT_JS}{DEEP_HELPERS_JS}\
        const nodes=deepFromPoint({x},{y}),top=nodes[0]||null;\
        for(const n of nodes){{\
          const c=labelCtrl(n);\
          if(isSensitiveField(n)||isSensitiveField(c))return{{kind:'sensitive',label:''}};\
          if(isDownloadControl(n)){{const a=n.closest('a[download]');a.setAttribute('data-octos-n188-target',{mk});return{{kind:'download',label:shortLbl(a)}};}}\
          if(c&&isDownloadControl(c)){{const a=c.closest('a[download]');a.setAttribute('data-octos-n188-target',{mk});return{{kind:'download',label:shortLbl(a)}};}}\
          if(isJsLink(n)||(c&&isJsLink(c)))return{{kind:'javascript_link',label:''}};\
          if(isSubmitControl(n)){{const b=n.closest('button,input[type=\"submit\"],input[type=\"image\"],[formaction]');b.setAttribute('data-octos-n188-target',{mk});return{{kind:'submit',label:shortLbl(b)}};}}\
          if(c&&isSubmitControl(c)){{const b=c.closest('button,input[type=\"submit\"],input[type=\"image\"],[formaction]');b.setAttribute('data-octos-n188-target',{mk});return{{kind:'submit',label:shortLbl(b)}};}}\
        }}\
        return{{kind:'normal',label:shortLbl(top)}};}})()"
    );
    page.evaluate(script)
        .await
        .wrap_err("failed to classify coordinate target")?
        .into_value::<TargetHit>()
        .wrap_err("failed to decode coordinate target")
}

async fn classify_active_key(page: &Page, key: &str, marker: &str) -> Result<TargetHit> {
    let mk = serde_json::to_string(marker)?;
    let k = serde_json::to_string(key)?;
    let script = format!(
        "(()=>{{{SENSITIVE_AND_EFFECT_JS}{DEEP_HELPERS_JS}\
        const a=deepActive(),k={k};\
        if(isSensitiveField(a)&&k!=='Tab'&&k!=='Escape')return{{kind:'sensitive',label:''}};\
        if(a&&(k==='Enter'||k==='Space'||k===' ')) {{\
          if(isDownloadControl(a)){{const d=a.closest('a[download]');d.setAttribute('data-octos-n188-target',{mk});return{{kind:'download',label:shortLbl(d)}};}}\
          if(isJsLink(a))return{{kind:'javascript_link',label:''}};\
          if(isSubmitControl(a)){{const b=a.closest('button,input[type=\"submit\"],input[type=\"image\"],[formaction]');b.setAttribute('data-octos-n188-target',{mk});return{{kind:'submit',label:shortLbl(b)}};}}\
          const t=String(a.tagName||'').toUpperCase();\
          if(k==='Enter'&&(t==='INPUT'||t==='SELECT')){{\
            const f=a.form||a.closest('form');\
            if(f){{f.setAttribute('data-octos-n188-target',{mk});return{{kind:'submit',label:shortLbl(a)}};}}\
          }}\
        }}\
        return{{kind:'normal',label:shortLbl(a)}};}})()"
    );
    page.evaluate(script)
        .await
        .wrap_err("failed to classify active element")?
        .into_value::<TargetHit>()
        .wrap_err("failed to decode active element")
}

async fn clear_marker(page: &Page, marker: &str) {
    if let Ok(sel) = serde_json::to_string(&format!("[data-octos-n188-target=\"{marker}\"]")) {
        let _ = page
            .evaluate(format!(
                "(()=>{{{DEEP_HELPERS_JS}const e=deepQuery({sel});if(e)e.removeAttribute('data-octos-n188-target');}})()"
            ))
            .await;
    }
}

fn sensitive_refusal(browser: &SessionBrowser, action: &str) -> ToolResult {
    browser.record_agent_action(
        action,
        None,
        None,
        None,
        "blocked",
        Some("Sensitive input requires owner private handoff".to_owned()),
    );
    ToolResult::fail(
        "sensitive_input_refused: password or authentication fields cannot be filled by the agent; ask the owner to use private handoff to sign in",
    )
}

fn consume_step_or_pause(
    browser: &SessionBrowser,
    action: &str,
) -> std::result::Result<(u32, u32), ToolResult> {
    let scope = BROWSER_EFFECT_CTX
        .try_with(|b| b.turn_scope_id())
        .ok()
        .flatten()
        .unwrap_or_else(|| "default".to_owned());
    browser.consume_agent_step(&scope).map_err(|(used, max)| {
        browser.pause_for_step_limit(action, used, max);
        ToolResult::fail(format!(
            "step_limit_reached: session browser agent reached max steps ({used}/{max}) and paused for owner review; ask the owner to take control or resume"
        ))
    })
}

async fn verify_frame(
    browser: &SessionBrowser,
    page: &Page,
    expected_page_gen: u64,
) -> std::result::Result<(FrameViewport, ObservedSnapshot), ToolResult> {
    let st = browser.state();
    let doc = view::document(page)
        .await
        .map_err(|e| ToolResult::fail(format!("Failed to inspect page: {e}")))?;
    if doc.address != "about:blank" && !browser.config.allows(&doc.address) {
        let _ = page.goto("about:blank").await;
        return Err(ToolResult::fail(
            "Navigation left the configured browser origins",
        ));
    }
    let Some(obs) = browser.observed_snapshot() else {
        return Err(ToolResult::fail(
            "stale_frame: call observe before performing coordinate or keyboard input",
        ));
    };
    if st.browser_generation != Some(obs.browser_generation)
        || st.page_generation != Some(expected_page_gen)
        || obs.page_generation != expected_page_gen
        || obs.loader != doc.loader
    {
        return Err(ToolResult::fail(
            "stale_frame: page changed since last observe; call observe again before acting",
        ));
    }
    Ok((obs.viewport.clone(), obs))
}

fn resolve_point(
    input: &Input,
    obs: &ObservedSnapshot,
    default_center: bool,
) -> std::result::Result<(f64, f64, Option<String>), ToolResult> {
    if let Some(ref_id) = input.ref_id.as_deref() {
        let Some(el) = obs.elements.get(ref_id) else {
            return Err(ToolResult::fail(format!(
                "stale_frame: ref_id '{ref_id}' not found in current observation; call observe again"
            )));
        };
        return Ok((el.x, el.y, (!el.label.is_empty()).then(|| el.label.clone())));
    }
    match (input.x, input.y) {
        (Some(x), Some(y)) => Ok((x, y, None)),
        (None, None) if default_center => Ok((
            f64::from(obs.viewport.width) / 2.0,
            f64::from(obs.viewport.height) / 2.0,
            None,
        )),
        _ => Err(ToolResult::fail(
            "Coordinates ('x' and 'y') or 'ref_id' are required",
        )),
    }
}

async fn route_hit_effect<'a>(
    browser: &'a Arc<SessionBrowser>,
    page: &'a Page,
    action: &str,
    hit: &TargetHit,
    marker: &str,
    action_guard: tokio::sync::MutexGuard<'a, ()>,
    timeout: Duration,
) -> Result<std::result::Result<tokio::sync::MutexGuard<'a, ()>, ToolResult>> {
    let sel = format!("[data-octos-n188-target=\"{marker}\"]");
    match hit.kind.as_str() {
        "sensitive" => Ok(Err(sensitive_refusal(browser, action))),
        "javascript_link" if browser.config.effects_enabled => Ok(Err(ToolResult::fail(
            "Refused: javascript: links are disabled when browser effects approval is enabled",
        ))),
        "submit" | "download" => {
            if let Err(res) = consume_step_or_pause(browser, action) {
                clear_marker(page, marker).await;
                return Ok(Err(res));
            }
            drop(action_guard);
            let res = if hit.kind == "submit" {
                run_managed_submit(browser, Some(&sel)).await?
            } else {
                run_managed_download(browser, Some(&sel), None, timeout).await?
            };
            clear_marker(page, marker).await;
            Ok(Err(res))
        }
        _ => Ok(Ok(action_guard)),
    }
}

fn fail(msg: impl Into<String>) -> ToolResult {
    ToolResult::fail(msg.into())
}

fn check_ready(browser: &SessionBrowser) -> Option<ToolResult> {
    if !browser.config.agent_input_enabled {
        return Some(fail(
            "Session browser agent input is disabled on this server",
        ));
    }
    if browser.is_paused_for_human() {
        return Some(fail(
            "Session browser is paused for owner handoff; wait for the owner to resume",
        ));
    }
    if browser.has_unknown_outcome() {
        return Some(fail(
            "Previous browser action outcome is unknown; ask the owner to check the page state before continuing",
        ));
    }
    None
}

pub(super) async fn run_managed_agent_action(
    browser: &Arc<SessionBrowser>,
    input: &Input,
    timeout: Duration,
) -> Result<ToolResult> {
    if let Some(err) = check_ready(browser) {
        return Ok(err);
    }
    let Some(expected_page_gen) = input.page_generation else {
        return Ok(fail(format!(
            "'page_generation' (from observe) is required for '{}'",
            input.action
        )));
    };
    let action_guard = browser.action.lock().await;
    if let Some(err) = check_ready(browser) {
        return Ok(err);
    }
    let page = browser.tool_page().await?;
    let (vp, obs) = match verify_frame(browser, &page, expected_page_gen).await {
        Ok(v) => v,
        Err(res) => return Ok(res),
    };
    let prior_rejected = browser.rejected_navigation.load(Ordering::Acquire);
    let marker = uuid::Uuid::now_v7().to_string();

    let (_guard, event, pt_xy, lbl) = match input.action.as_str() {
        "click_at" => {
            let (x, y, ref_lbl) = match resolve_point(input, &obs, false) {
                Ok(v) => v,
                Err(res) => return Ok(res),
            };
            let hit = classify_point(&page, x, y, &marker).await?;
            let g = match route_hit_effect(
                browser,
                &page,
                "click_at",
                &hit,
                &marker,
                action_guard,
                timeout,
            )
            .await?
            {
                Ok(g) => g,
                Err(res) => return Ok(res),
            };
            let clean = ref_lbl.or_else(|| {
                let s = sanitize_short_label(&hit.label);
                (!s.is_empty()).then_some(s)
            });
            let ev = BrowserInputEvent::Click {
                x,
                y,
                button: input.button.clone(),
                click_count: input.click_count,
            };
            (g, ev, Some((x, y)), clean)
        }
        "hover" => {
            let (x, y, ref_lbl) = match resolve_point(input, &obs, false) {
                Ok(v) => v,
                Err(res) => return Ok(res),
            };
            (
                action_guard,
                BrowserInputEvent::Move { x, y },
                Some((x, y)),
                ref_lbl,
            )
        }
        "scroll" => {
            let (x, y, _) = match resolve_point(input, &obs, true) {
                Ok(v) => v,
                Err(res) => return Ok(res),
            };
            let (dx, dy) = (input.delta_x.unwrap_or(0.0), input.delta_y.unwrap_or(0.0));
            if dx == 0.0 && dy == 0.0 {
                return Ok(fail("'delta_x' or 'delta_y' must be non-zero for scroll"));
            }
            let ev = BrowserInputEvent::Wheel {
                x,
                y,
                delta_x: dx,
                delta_y: dy,
            };
            (action_guard, ev, Some((x, y)), None)
        }
        "press_key" => {
            let Some(key) = input.key.as_deref().filter(|k| !k.is_empty()) else {
                return Ok(fail("'key' parameter is required for press_key"));
            };
            let hit = classify_active_key(&page, key, &marker).await?;
            let g = match route_hit_effect(
                browser,
                &page,
                "press_key",
                &hit,
                &marker,
                action_guard,
                timeout,
            )
            .await?
            {
                Ok(g) => g,
                Err(res) => return Ok(res),
            };
            let ev = BrowserInputEvent::Key {
                key: key.to_owned(),
                code: None,
                modifiers: input.modifiers,
            };
            (g, ev, None, Some(sanitize_short_label(key)))
        }
        "type" => {
            let Some(text) = input.text.as_deref().filter(|t| !t.is_empty()) else {
                return Ok(fail("'text' parameter is required for type"));
            };
            if is_sensitive_active(&page).await? {
                return Ok(sensitive_refusal(browser, "type"));
            }
            (
                action_guard,
                BrowserInputEvent::Text {
                    text: text.to_owned(),
                },
                None,
                None,
            )
        }
        _ => return Ok(fail("Unsupported agent browser action")),
    };

    let (steps_used, max_steps) = match consume_step_or_pause(browser, &input.action) {
        Ok(c) => c,
        Err(res) => return Ok(res),
    };
    if let Err(err) = dispatch_cdp_input(&page, &vp, &event).await {
        return Ok(fail(format!("Browser {} failed: {err:?}", input.action)));
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    let committed = view::document(&page).await?;
    if committed.address != "about:blank" && !browser.config.allows(&committed.address) {
        let _ = page.goto("about:blank").await;
        return Ok(fail("Navigation left the configured browser origins"));
    }
    if browser.rejected_navigation.load(Ordering::Acquire) != prior_rejected {
        return Ok(fail("Navigation left the configured browser origins"));
    }
    let (_, next_page_gen) = browser.sync_live_document(&committed)?;
    browser.record_agent_action(
        &input.action,
        pt_xy.map(|p| p.0),
        pt_xy.map(|p| p.1),
        lbl,
        "ok",
        None,
    );
    Ok(ToolResult::ok(serde_json::to_string(&json!({
        "action": input.action,
        "page_generation": next_page_gen,
        "origin": committed.origin(),
        "steps_used": steps_used,
        "max_steps": max_steps,
    }))?))
}
