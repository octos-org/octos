//! Viewport observation for controlled browser agent input (`UPCR-2026-N188`).
//! Captures a bounded JPEG via `view::capture`, attaches it to
//! `ToolResult.model_media`, and extracts a sanitized interactive element list
//! (piercing open Shadow DOM, never reading input values).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine;
use chromiumoxide::Page;
use eyre::{Result, WrapErr};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::managed::SessionBrowser;
use super::view::{self, FrameViewport};
use crate::tools::{TOOL_CTX, ToolResult};

const MAX_OBSERVED_ELEMENTS: usize = 60;
const MAX_LABEL_CHARS: usize = 48;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObservedElement {
    pub ref_id: String,
    pub tag: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_type: Option<String>,
    pub sensitive: bool,
    pub effect: String,
    pub label: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug)]
pub struct ObservedSnapshot {
    pub browser_generation: u64,
    pub page_generation: u64,
    pub loader: String,
    pub origin: Option<String>,
    pub viewport: FrameViewport,
    pub elements: HashMap<String, ObservedElement>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AgentActionSnapshot {
    pub sequence: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<chrono::DateTime<chrono::Utc>>,
    pub steps_used: u32,
    pub max_steps: u32,
}

#[derive(Deserialize)]
struct RawObserveDom {
    scroll_x: f64,
    scroll_y: f64,
    scroll_width: f64,
    scroll_height: f64,
    elements: Vec<RawObservedElement>,
}

#[derive(Deserialize)]
struct RawObservedElement {
    tag: String,
    role: String,
    input_type: Option<String>,
    sensitive: bool,
    effect: String,
    label: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// Shared JS helpers for sensitive-field and side-effect detection across
/// `observe` and `agent_input` (piercing open Shadow DOM, never reading `.value`).
pub(super) const SENSITIVE_AND_EFFECT_JS: &str = "\
const isSensitiveField=(el)=>{if(!el||!el.tagName)return false;\
const tag=String(el.tagName).toUpperCase();if(tag!=='INPUT'&&tag!=='TEXTAREA')return false;\
if((el.getAttribute('type')||'').toLowerCase()==='password')return true;\
const ac=(el.getAttribute('autocomplete')||'').toLowerCase();\
if(/(password|one-time-code|cc-number|cc-csc|cc-exp|webauthn)/.test(ac))return true;\
const h=[el.getAttribute('name')||'',el.getAttribute('id')||'',el.getAttribute('aria-label')||'',el.getAttribute('placeholder')||''].join(' ').toLowerCase();\
return /(password|passwd|passcode|otp|totp|2fa|mfa|verification.?code|cvv|cvc|card.?number|security.?code|secret.?key|api.?key)/.test(h);};\
const isSubmitControl=(n)=>{if(!n||!n.closest)return false;\
const b=n.closest('button,input[type=\"submit\"],input[type=\"image\"],[formaction]');if(!b)return false;\
const t=(b.tagName||'').toUpperCase(),ty=(b.getAttribute('type')||'').toLowerCase();\
if(t==='INPUT'&&(ty==='submit'||ty==='image'))return true;\
if(t==='BUTTON'&&(ty===''||ty==='submit')&&(b.form||b.closest('form')||b.hasAttribute('formaction')))return true;\
return !!(b.hasAttribute&&b.hasAttribute('formaction'));};\
const isDownloadControl=(n)=>!!(n&&n.closest&&n.closest('a[download]'));";

const COLLECT_ELEMENTS_JS: &str = "\
((maxItems,vpW,vpH)=>{\
const roles=new Set(['button','link','tab','menuitem','checkbox','radio','switch','textbox','combobox','option']);\
const isInteractive=(el)=>{\
const tag=String(el.tagName||'').toUpperCase();\
if(['BUTTON','A','INPUT','TEXTAREA','SELECT','SUMMARY'].includes(tag)){\
if(tag==='INPUT'&&(el.getAttribute('type')||'').toLowerCase()==='hidden')return false;\
if(tag==='A'&&!el.hasAttribute('href')&&!el.hasAttribute('download'))return false;return true;}\
if(roles.has((el.getAttribute('role')||'').toLowerCase()))return true;\
const ti=el.getAttribute('tabindex');if(ti!==null&&ti!=='-1')return true;\
if(el.isContentEditable||el.hasAttribute('onclick')||el.hasAttribute('data-action'))return true;\
try{const st=getComputedStyle(el),txt=(el.innerText||'').trim();\
if(st&&st.cursor==='pointer'&&(el.childElementCount===0||(txt.length>0&&txt.length<=60)))return true;}catch(_){}\
return false;};\
const labelFor=(el,s)=>{\
if(s)return 'sensitive field';\
const tag=String(el.tagName||'').toUpperCase();\
const aria=(el.getAttribute('aria-label')||'').trim();if(aria)return aria;\
if(el.labels&&el.labels.length){const lt=(el.labels[0].innerText||'').trim();if(lt)return lt;}\
const ph=(el.getAttribute('placeholder')||'').trim();if(ph)return ph;\
const tt=(el.getAttribute('title')||'').trim();if(tt)return tt;\
if(['INPUT','TEXTAREA','SELECT'].includes(tag))return el.getAttribute('name')||el.getAttribute('type')||tag.toLowerCase();\
return (el.innerText||'').trim();};\
const out=[],seen=new Set();\
const walk=(root)=>{if(!root||out.length>=maxItems*2)return;\
for(const el of (root.querySelectorAll?root.querySelectorAll('*'):[])){\
if(seen.has(el))continue;seen.add(el);if(el.shadowRoot)walk(el.shadowRoot);\
if(!isInteractive(el))continue;\
const st=getComputedStyle(el);\
if(!st||st.display==='none'||st.visibility==='hidden'||Number(st.opacity)===0)continue;\
const r=el.getBoundingClientRect();\
if(!r||r.width<2||r.height<2||r.bottom<=0||r.right<=0||r.top>=vpH||r.left>=vpW)continue;\
const cx=Math.max(0,Math.min(vpW-1,Math.round(r.left+r.width/2)));\
const cy=Math.max(0,Math.min(vpH-1,Math.round(r.top+r.height/2)));\
const sensitive=isSensitiveField(el),tag=String(el.tagName||'').toLowerCase();\
out.push({tag,role:(el.getAttribute('role')||tag).toLowerCase(),\
input_type:tag==='input'?(el.getAttribute('type')||'text').toLowerCase():null,\
sensitive,effect:isDownloadControl(el)?'download':(isSubmitControl(el)?'submit':'none'),\
label:labelFor(el,sensitive),x:cx,y:cy,width:Math.round(r.width),height:Math.round(r.height)});}};\
walk(document);out.sort((a,b)=>(a.y-b.y)||(a.x-b.x));\
return{scroll_x:Math.round(scrollX||0),scroll_y:Math.round(scrollY||0),\
scroll_width:Math.round((document.documentElement&&document.documentElement.scrollWidth)||vpW),\
scroll_height:Math.round((document.documentElement&&document.documentElement.scrollHeight)||vpH),\
elements:out.slice(0,maxItems)};})";

pub(super) fn sanitize_short_label(raw: &str) -> String {
    let mut cleaned = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    octos_core::truncate_utf8(&mut cleaned, MAX_LABEL_CHARS, "...");
    cleaned
}

async fn save_observe_jpeg(browser: &SessionBrowser, jpeg_bytes: &[u8]) -> Result<PathBuf> {
    let ws_dir = TOOL_CTX
        .try_with(|ctx| {
            ctx.session_scope
                .as_ref()
                .map(|s| s.workspace().join(".octos").join("screenshots"))
        })
        .ok()
        .flatten()
        .or_else(|| {
            let ws = browser.workspace_root();
            (!ws.as_os_str().is_empty()).then(|| ws.join(".octos").join("screenshots"))
        });
    if let Some(dir) = ws_dir {
        tokio::fs::create_dir_all(&dir)
            .await
            .wrap_err("failed to create session screenshot directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = dir.join(format!("octos-observe-{}.jpg", uuid::Uuid::now_v7()));
        tokio::fs::write(&path, jpeg_bytes)
            .await
            .wrap_err("failed to write observe viewport image")?;
        return Ok(path);
    }
    let tmp = tempfile::Builder::new()
        .prefix("octos-observe-")
        .suffix(".jpg")
        .tempfile()
        .wrap_err("failed to create observe temp file")?;
    let path = tmp.path().to_path_buf();
    tokio::fs::write(&path, jpeg_bytes)
        .await
        .wrap_err("failed to write observe viewport image")?;
    tmp.keep()
        .map_err(|e| eyre::eyre!("failed to persist observe image: {}", e.error))?;
    Ok(path)
}

async fn collect_elements(page: &Page, vp: &FrameViewport) -> Result<RawObserveDom> {
    let script = format!(
        "(()=>{{{SENSITIVE_AND_EFFECT_JS} return ({COLLECT_ELEMENTS_JS})({MAX_OBSERVED_ELEMENTS},{},{});}})()",
        vp.width, vp.height
    );
    page.evaluate(script)
        .await
        .wrap_err("failed to collect interactive browser elements")?
        .into_value::<RawObserveDom>()
        .wrap_err("failed to decode interactive browser elements")
}

pub(super) async fn run_managed_observe(browser: &Arc<SessionBrowser>) -> Result<ToolResult> {
    if !browser.config.agent_input_enabled {
        return Ok(ToolResult::fail(
            "Session browser agent observation and input are disabled on this server",
        ));
    }
    if browser.is_paused_for_human() {
        return Ok(ToolResult::fail(
            "Session browser is paused for owner handoff; wait for the owner to resume",
        ));
    }
    if browser.has_unknown_outcome() {
        return Ok(ToolResult::fail(
            "Previous browser action outcome is unknown; ask the owner to check the page state before continuing",
        ));
    }
    let _action = browser.action.lock().await;
    if browser.is_paused_for_human() {
        return Ok(ToolResult::fail(
            "Session browser is paused for owner handoff; wait for the owner to resume",
        ));
    }
    let page = browser.tool_page().await?;
    let doc = view::document(&page).await?;
    if doc.address != "about:blank" && !browser.config.allows(&doc.address) {
        let _ = page.goto("about:blank").await;
        return Ok(ToolResult::fail(
            "Navigation left the configured browser origins",
        ));
    }
    let (browser_gen, page_gen) = browser.sync_live_document(&doc)?;
    let Some((capture_vp, b64_jpeg)) = view::capture(&page, &browser.config, &doc).await? else {
        return Ok(ToolResult::fail(
            "Failed to capture bounded viewport image (page changed or exceeded frame byte limit)",
        ));
    };
    let jpeg_bytes = base64::engine::general_purpose::STANDARD
        .decode(&b64_jpeg)
        .wrap_err("failed to decode captured viewport JPEG")?;
    let media_path = save_observe_jpeg(browser, &jpeg_bytes).await?;
    let css_vp = FrameViewport {
        width: browser.config.limits.max_frame_width,
        height: browser.config.limits.max_frame_height,
    };
    let raw = collect_elements(&page, &css_vp).await?;
    let mut list = Vec::with_capacity(raw.elements.len());
    let mut map = HashMap::with_capacity(raw.elements.len());
    for (idx, item) in raw.elements.into_iter().enumerate() {
        let ref_id = format!("e{}", idx + 1);
        let el = ObservedElement {
            ref_id: ref_id.clone(),
            tag: item.tag,
            role: item.role,
            input_type: item.input_type,
            sensitive: item.sensitive,
            effect: item.effect,
            label: sanitize_short_label(&item.label),
            x: item.x,
            y: item.y,
            width: item.width,
            height: item.height,
        };
        map.insert(ref_id, el.clone());
        list.push(el);
    }
    let origin = doc.origin();
    browser.set_observed(ObservedSnapshot {
        browser_generation: browser_gen,
        page_generation: page_gen,
        loader: doc.loader,
        origin: origin.clone(),
        viewport: css_vp.clone(),
        elements: map,
    });
    let (steps_used, max_steps) = browser.agent_step_status();
    browser.record_agent_action("observe", None, None, None, "ok", None);
    let payload = json!({
        "browser_generation": browser_gen,
        "page_generation": page_gen,
        "origin": origin,
        "viewport": css_vp,
        "image_viewport": capture_vp,
        "scroll": {
            "x": raw.scroll_x, "y": raw.scroll_y,
            "width": raw.scroll_width, "height": raw.scroll_height,
        },
        "steps_used": steps_used,
        "max_steps": max_steps,
        "elements": list,
    });
    let mut res = ToolResult::ok(serde_json::to_string_pretty(&payload)?);
    res.model_media.push(media_path);
    Ok(res)
}
