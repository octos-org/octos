//! Approved external effects (form submission and file download inspection)
//! for a managed session browser (UPCR-2026-R9B3E5C12).

use std::path::Path;

use chromiumoxide::Page;
use eyre::{Result, WrapErr, bail};
use serde::Deserialize;
use url::Url;

use super::view::{BrowserViewConfig, display_origin, document};
use crate::tools::ssrf::check_ssrf;

const MAX_LABEL_CHARS: usize = 64;
const MAX_FILENAME_BYTES: usize = 120;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BrowserEffectOutcome {
    #[default]
    Idle,
    Pending,
    Completed,
    Denied,
    Cancelled,
    Failed,
    Unknown,
}

impl BrowserEffectOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Pending => "pending",
            Self::Completed => "completed",
            Self::Denied => "denied",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowserEffectSnapshot {
    pub pending_action_id: Option<String>,
    pub pending_kind: Option<String>,
    pub downloading: bool,
    pub download_filename: Option<String>,
    pub download_received_bytes: u64,
    pub download_total_bytes: Option<u64>,
    pub outcome: BrowserEffectOutcome,
    pub outcome_detail: Option<String>,
    pub unknown_outcome_origin: Option<String>,
    pub unknown_outcome_summary: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickEffectKind {
    Normal,
    Submit,
    Download,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmitTarget {
    pub origin: String,
    pub destination_origin: String,
    pub http_method: String,
    pub field_count: u32,
    pub button_label: Option<String>,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadTarget {
    pub origin: String,
    pub destination_origin: String,
    pub download_url: String,
    pub suggested_filename: Option<String>,
    pub advertised_bytes: Option<u64>,
    pub summary: String,
}

fn sanitize_label(raw: &str) -> Option<String> {
    let mut out = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if out.is_empty() {
        return None;
    }
    octos_core::truncate_utf8(&mut out, MAX_LABEL_CHARS, "...");
    Some(out)
}

pub fn sanitize_download_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| c.is_whitespace() || c == '.');
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c == ' ');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "download.bin".to_owned();
    }
    let mut bounded = trimmed.to_owned();
    if bounded.len() > MAX_FILENAME_BYTES {
        let ext = Path::new(&bounded)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| e.len() <= 16)
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        octos_core::truncate_utf8(
            &mut bounded,
            MAX_FILENAME_BYTES.saturating_sub(ext.len()),
            "",
        );
        bounded.push_str(&ext);
    }
    bounded
}

const TARGET_RESOLVER_JS: &str = r#"
const deepQuery = (sel, root = document) => {
  const hit = root && root.querySelector ? root.querySelector(sel) : null;
  if (hit) return hit;
  if (!root || !root.querySelectorAll) return null;
  for (const n of root.querySelectorAll('*')) {
    if (n.shadowRoot) {
      const inner = deepQuery(sel, n.shadowRoot);
      if (inner) return inner;
    }
  }
  return null;
};
const isSubmitEl = (node) => {
  if (!node || !node.closest) return false;
  const b = node.closest('button,input[type="submit"],input[type="image"],[formaction]');
  if (!b) return false;
  const t = (b.tagName || '').toUpperCase();
  const ty = (b.getAttribute('type') || '').toLowerCase();
  if (t === 'INPUT' && (ty === 'submit' || ty === 'image')) return true;
  // `b.type` is the browser's resolved state: a missing or unknown type attribute is a submit button.
  if (t === 'BUTTON' && b.type === 'submit' && (b.form || b.closest('form') || b.hasAttribute('formaction'))) return true;
  return !!(b.hasAttribute && b.hasAttribute('formaction'));
};
const isDownloadEl = (node) => !!(node && node.closest && node.closest('a[download]'));
const isJsLinkEl = (node) => {
  const a = node && node.closest ? node.closest('a[href]') : null;
  if (!a) return false;
  const raw = (a.getAttribute('href') || a.href || '').trim().toLowerCase();
  return raw.startsWith('javascript:');
};
const resolveLabelTargets = (start) => {
  const targets = [];
  const seen = new Set();
  let unresolved = false;
  let cur = start && start.closest ? start.closest('label') : null;
  while (cur && !seen.has(cur)) {
    seen.add(cur);
    const hasFor = !!(cur.hasAttribute && cur.hasAttribute('for'));
    const htmlFor = (cur.htmlFor || (hasFor ? cur.getAttribute('for') : '') || '').trim();
    const ctrl = cur.control || null;
    let byId = null;
    if (htmlFor) {
      const root = cur.getRootNode ? cur.getRootNode() : document;
      byId = (root && typeof root.getElementById === 'function' ? root.getElementById(htmlFor) : null)
        || document.getElementById(htmlFor);
    }
    if (ctrl) targets.push(ctrl);
    if (byId && byId !== ctrl) {
      if ((byId.tagName || '').toUpperCase() === 'LABEL') unresolved = true;
      else targets.push(byId);
    }
    if (!hasFor && cur.querySelectorAll) {
      for (const d of cur.querySelectorAll('button,input[type="submit"],input[type="image"],[formaction],a[download]')) {
        if (!targets.includes(d)) targets.push(d);
      }
    }
    if (!ctrl && !byId) unresolved = true;
    cur = cur.parentElement && cur.parentElement.closest ? cur.parentElement.closest('label') : null;
  }
  return { targets, unresolved };
};
"#;

pub async fn classify_click_target(page: &Page, selector: &str) -> Result<ClickEffectKind> {
    let sel = serde_json::to_string(selector)?;
    let script = format!(
        "(()=>{{{TARGET_RESOLVER_JS}\
        const e=deepQuery({sel});if(!e)return'missing';\
        e.scrollIntoView({{block:'center',inline:'center'}});\
        const b=e.getBoundingClientRect();let x=b.left+b.width/2,y=b.top+b.height/2;\
        let h=document.elementFromPoint(x,y);\
        for(;;){{let i=null;\
          if(h&&h.shadowRoot)i=h.shadowRoot.elementFromPoint(x,y);\
          else{{let d=null;try{{d=h&&h.contentDocument;}}catch(_){{}}\
            if(d){{const r=h.getBoundingClientRect();x-=r.left+h.clientLeft;y-=r.top+h.clientTop;i=d.elementFromPoint(x,y);}}}}\
          if(!i||i===h)break;h=i;}}\
        for(const n of [e,h]){{\
          if(!n)continue;\
          if(isDownloadEl(n))return'download';\
          if(isJsLinkEl(n))return'javascript_link';\
          if(isSubmitEl(n))return'submit';\
          if(n.closest('label')){{\
            const r=resolveLabelTargets(n);\
            if(r.targets.some(isSubmitEl))return'submit';\
            if(r.targets.some(isDownloadEl))return'download';\
            if(r.targets.some(isJsLinkEl))return'javascript_link';\
            if(r.unresolved)return'unresolved_label';\
          }}\
        }}\
        return'normal';}})()"
    );
    let kind = page
        .evaluate(script)
        .await
        .wrap_err("failed to evaluate click target classification")?
        .into_value::<String>()
        .wrap_err("failed to decode click target classification")?;
    match kind.as_str() {
        "submit" => Ok(ClickEffectKind::Submit),
        "download" => Ok(ClickEffectKind::Download),
        "normal" => Ok(ClickEffectKind::Normal),
        "missing" => Err(eyre::eyre!("element not found for selector: {selector}")),
        "unresolved_label" => Err(eyre::eyre!(
            "cannot resolve label activation target for selector: {selector}"
        )),
        "javascript_link" => Err(eyre::eyre!(
            "javascript: links are refused when browser effects approval is enabled"
        )),
        other => Err(eyre::eyre!(
            "unexpected click target classification: {other}"
        )),
    }
}

#[derive(Deserialize)]
struct RawSubmitInfo {
    found: bool,
    ok: bool,
    method: String,
    action: String,
    fields: u32,
    label: String,
}

/// Inspect a form or submit control without reading field values or secrets.
pub async fn inspect_submit_target(
    page: &Page,
    selector: &str,
    config: &BrowserViewConfig,
) -> Result<SubmitTarget> {
    let doc = document(page).await?;
    let origin = display_origin(&doc.address)
        .filter(|_| config.allows(&doc.address))
        .ok_or_else(|| eyre::eyre!("current page origin is outside the configured allowlist"))?;
    let sel = serde_json::to_string(selector)?;
    let script = format!(
        "(()=>{{{TARGET_RESOLVER_JS}\
        const raw=deepQuery({sel});\
        if(!raw)return{{found:false,ok:false,method:'',action:'',fields:0,label:''}};\
        let e=raw;\
        const rt=(raw.tagName||'').toUpperCase();\
        if(rt!=='FORM'){{\
          const direct=raw.closest('button,input[type=\"submit\"],input[type=\"image\"],[formaction]');\
          if(direct&&isSubmitEl(direct)){{e=direct;}}\
          else if(raw.closest('label')){{\
            const r=resolveLabelTargets(raw);\
            const hit=r.targets.find(isSubmitEl);\
            if(hit)e=hit;\
          }}\
        }}\
        const t=(e.tagName||'').toUpperCase(),f=t==='FORM'?e:(e.form||e.closest('form'));\
        const sub=t==='FORM'||isSubmitEl(e);\
        if(!sub||(!f&&!e.hasAttribute('formaction')))return{{found:true,ok:false,method:'',action:'',fields:0,label:''}};\
        const method=(e.getAttribute('formmethod')||(f&&f.getAttribute('method'))||'GET').toUpperCase();\
        const action=e.getAttribute('formaction')||(f&&f.getAttribute('action'))||'';\
        let fields=0;\
        if(f&&f.elements)for(const c of Array.from(f.elements)){{\
        const ct=(c.tagName||'').toUpperCase(),cy=(c.getAttribute('type')||'').toLowerCase();\
        if(['INPUT','TEXTAREA','SELECT'].includes(ct)&&!['submit','button','reset','image'].includes(cy))fields++;}}\
        const label=t==='FORM'?'':(e.innerText||e.getAttribute('value')||e.getAttribute('aria-label')||raw.innerText||'');\
        return{{found:true,ok:true,method,action,fields,label}};}})()"
    );
    let info: RawSubmitInfo = page
        .evaluate(script)
        .await?
        .into_value()
        .wrap_err("failed to inspect submit target")?;
    if !info.found {
        bail!("element not found for selector: {selector}");
    }
    if !info.ok {
        bail!("selector does not target a form or submit control: {selector}");
    }
    let base = Url::parse(&doc.address).wrap_err("invalid active page URL")?;
    let dest = if info.action.trim().is_empty() {
        base
    } else {
        base.join(info.action.trim())
            .wrap_err("invalid form action URL")?
    };
    let destination_origin = display_origin(dest.as_str())
        .filter(|_| config.allows(dest.as_str()))
        .ok_or_else(|| eyre::eyre!("form destination is outside the configured allowlist"))?;
    let http_method = match info.method.trim() {
        "" => "GET".to_owned(),
        m => m.chars().take(12).collect(),
    };
    let button_label = sanitize_label(&info.label);
    let noun = if info.fields == 1 { "field" } else { "fields" };
    let summary = match &button_label {
        Some(lbl) => format!(
            "Submit {http_method} form ({} {noun}) via \"{lbl}\"",
            info.fields
        ),
        None => format!("Submit {http_method} form ({} {noun})", info.fields),
    };
    Ok(SubmitTarget {
        origin,
        destination_origin,
        http_method,
        field_count: info.fields,
        button_label,
        summary,
    })
}

#[derive(Deserialize)]
struct RawDownloadInfo {
    found: bool,
    is_submit: bool,
    is_link: bool,
    href: String,
    dl: String,
    label: String,
}

/// Inspect a download link or URL without issuing unapproved network requests.
pub async fn inspect_download_target(
    page: &Page,
    selector: Option<&str>,
    explicit_url: Option<&str>,
    config: &BrowserViewConfig,
) -> Result<DownloadTarget> {
    let doc = document(page).await?;
    let origin = display_origin(&doc.address)
        .filter(|_| config.allows(&doc.address))
        .ok_or_else(|| eyre::eyre!("current page origin is outside the configured allowlist"))?;
    let (download_url, download_attr, label) = if let Some(sel_raw) = selector {
        let sel = serde_json::to_string(sel_raw)?;
        let script = format!(
            "(()=>{{{TARGET_RESOLVER_JS}\
            const e=deepQuery({sel});\
            if(!e)return{{found:false,is_submit:false,is_link:false,href:'',dl:'',label:''}};\
            const lbl=e.closest('label')?resolveLabelTargets(e):{{targets:[],unresolved:false}};\
            const is_submit=isSubmitEl(e)||lbl.targets.some(isSubmitEl)||lbl.unresolved;\
            const a=e.closest('a[href]');\
            return{{found:true,is_submit,is_link:!!a,\
            href:a?(a.href||a.getAttribute('href')||''):'',\
            dl:a?(a.getAttribute('download')||''):'',\
            label:a?(a.innerText||a.getAttribute('aria-label')||''):''}};}})()"
        );
        let info: RawDownloadInfo = page
            .evaluate(script)
            .await?
            .into_value()
            .wrap_err("failed to inspect download target")?;
        if !info.found {
            bail!("element not found for selector: {sel_raw}");
        }
        if info.is_submit {
            bail!("selector targets a form submit control, not a download link: {sel_raw}");
        }
        if !info.is_link {
            bail!("selector does not target a download link: {sel_raw}");
        }
        let base = Url::parse(&doc.address).wrap_err("invalid active page URL")?;
        let raw_href = info.href.trim();
        if raw_href.is_empty() {
            bail!("download target has no resolvable URL");
        }
        let resolved = base.join(raw_href).wrap_err("invalid download URL")?;
        (
            resolved.to_string(),
            (!info.dl.trim().is_empty()).then_some(info.dl),
            sanitize_label(&info.label),
        )
    } else if let Some(u) = explicit_url {
        (
            Url::parse(u.trim())
                .wrap_err("invalid download URL")?
                .to_string(),
            None,
            None,
        )
    } else {
        bail!("'selector' or 'url' parameter is required for download");
    };
    let parsed = Url::parse(&download_url).wrap_err("invalid download URL")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("only http:// and https:// downloads are allowed");
    }
    if !config.allows_explicit_loopback(&download_url)
        && let Some(msg) = check_ssrf(&download_url).await
    {
        bail!("{msg}");
    }
    let destination_origin = display_origin(&download_url)
        .filter(|_| config.allows(&download_url))
        .ok_or_else(|| eyre::eyre!("download destination is outside the configured allowlist"))?;
    let raw_name = download_attr.or_else(|| {
        parsed
            .path_segments()
            .and_then(|mut s| s.next_back())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    });
    let suggested_filename = raw_name.map(|n| sanitize_download_filename(&n));
    let summary = match (&suggested_filename, &label) {
        (Some(name), _) => format!("Download \"{name}\" from {destination_origin}"),
        (None, Some(lbl)) => format!("Download \"{lbl}\" from {destination_origin}"),
        (None, None) => format!("Download file from {destination_origin}"),
    };
    Ok(DownloadTarget {
        origin,
        destination_origin,
        download_url,
        suggested_filename,
        advertised_bytes: None,
        summary,
    })
}

pub async fn execute_submit(page: &Page, selector: &str) -> Result<()> {
    let sel = serde_json::to_string(selector)?;
    let tag = page
        .evaluate(format!(
            "(()=>{{{TARGET_RESOLVER_JS}const e=deepQuery({sel});return e?(e.tagName||'').toUpperCase():'';}})()"
        ))
        .await?
        .into_value::<String>()
        .unwrap_or_default();
    if tag.is_empty() {
        bail!("submit target no longer exists on the page");
    }
    if tag == "FORM" {
        page.evaluate(format!(
            "(()=>{{{TARGET_RESOLVER_JS}const f=deepQuery({sel});if(!f)throw new Error('missing form');\
            if(typeof f.requestSubmit==='function')f.requestSubmit();else f.submit();}})()"
        ))
        .await?;
        return Ok(());
    }
    if let Ok(el) = page.find_element(selector).await {
        el.click()
            .await
            .map_err(|e| eyre::eyre!("submit click failed: {e}"))?;
        return Ok(());
    }
    page.evaluate(format!(
        "(()=>{{{TARGET_RESOLVER_JS}const e=deepQuery({sel});if(!e)throw new Error('missing submit target');e.click();}})()"
    ))
    .await
    .map_err(|e| eyre::eyre!("submit click failed: {e}"))?;
    Ok(())
}

/// Click an approved download link/control, falling back to `deepQuery` so
/// targets inside open Shadow DOM roots execute cleanly after approval.
pub async fn execute_download_click(page: &Page, selector: &str) -> Result<()> {
    if let Ok(el) = page.find_element(selector).await {
        el.click()
            .await
            .map_err(|e| eyre::eyre!("download click failed: {e}"))?;
        return Ok(());
    }
    let sel = serde_json::to_string(selector)?;
    let clicked = page
        .evaluate(format!(
            "(()=>{{{TARGET_RESOLVER_JS}\
            const raw=deepQuery({sel});if(!raw)return false;\
            const a=raw.closest?raw.closest('a[href]'):null;\
            (a||raw).click();return true;}})()"
        ))
        .await
        .map_err(|e| eyre::eyre!("download click failed: {e}"))?
        .into_value::<bool>()
        .unwrap_or(false);
    if !clicked {
        bail!("download element missing: {selector}");
    }
    Ok(())
}
