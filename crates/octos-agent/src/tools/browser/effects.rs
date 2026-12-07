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

pub async fn classify_click_target(page: &Page, selector: &str) -> Result<ClickEffectKind> {
    let sel = serde_json::to_string(selector)?;
    let script = format!(
        "(()=>{{const e=document.querySelector({sel});if(!e)return'missing';\
        if(e.closest('a[download]'))return'download';\
        const b=e.closest('button,input[type=\"submit\"],input[type=\"image\"],[formaction]');\
        if(b){{\
        const t=(b.tagName||'').toUpperCase(),ty=(b.getAttribute('type')||'').toLowerCase();\
        if(t==='INPUT'&&(ty==='submit'||ty==='image'))return'submit';\
        if(t==='BUTTON'&&(ty===''||ty==='submit')&&(b.form||b.closest('form')||b.hasAttribute('formaction')))return'submit';\
        if(b.hasAttribute&&b.hasAttribute('formaction'))return'submit';}}\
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
        "(()=>{{const e=document.querySelector({sel});\
        if(!e)return{{found:false,ok:false,method:'',action:'',fields:0,label:''}};\
        const t=(e.tagName||'').toUpperCase(),f=t==='FORM'?e:(e.form||e.closest('form'));\
        const ty=(e.getAttribute('type')||'').toLowerCase();\
        const sub=t==='FORM'||(t==='INPUT'&&(ty==='submit'||ty==='image'))\
        ||(t==='BUTTON'&&(ty===''||ty==='submit')&&!!f)||e.hasAttribute('formaction');\
        if(!f&&!sub)return{{found:true,ok:false,method:'',action:'',fields:0,label:''}};\
        const method=(e.getAttribute('formmethod')||(f&&f.getAttribute('method'))||'GET').toUpperCase();\
        const action=e.getAttribute('formaction')||(f&&f.getAttribute('action'))||'';\
        let fields=0;\
        if(f&&f.elements)for(const c of Array.from(f.elements)){{\
        const ct=(c.tagName||'').toUpperCase(),cy=(c.getAttribute('type')||'').toLowerCase();\
        if(['INPUT','TEXTAREA','SELECT'].includes(ct)&&!['submit','button','reset','image'].includes(cy))fields++;}}\
        const label=t==='FORM'?'':(e.innerText||e.getAttribute('value')||e.getAttribute('aria-label')||'');\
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
            "(()=>{{const e=document.querySelector({sel});\
            if(!e)return{{found:false,is_submit:false,is_link:false,href:'',dl:'',label:''}};\
            const b=e.closest('button,input[type=\"submit\"],input[type=\"image\"],[formaction]');\
            let is_submit=false;\
            if(b){{const t=(b.tagName||'').toUpperCase(),ty=(b.getAttribute('type')||'').toLowerCase();\
            is_submit=(t==='INPUT'&&(ty==='submit'||ty==='image'))\
            ||(t==='BUTTON'&&(ty===''||ty==='submit')&&!!(b.form||b.closest('form')||b.hasAttribute('formaction')))\
            ||b.hasAttribute('formaction');}}\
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
            "(()=>{{const e=document.querySelector({sel});return e?(e.tagName||'').toUpperCase():'';}})()"
        ))
        .await?
        .into_value::<String>()
        .unwrap_or_default();
    if tag.is_empty() {
        bail!("submit target no longer exists on the page");
    }
    if tag == "FORM" {
        page.evaluate(format!(
            "(()=>{{const f=document.querySelector({sel});if(!f)throw new Error('missing form');\
            if(typeof f.requestSubmit==='function')f.requestSubmit();else f.submit();}})()"
        ))
        .await?;
        return Ok(());
    }
    let el = page
        .find_element(selector)
        .await
        .map_err(|_| eyre::eyre!("submit target no longer exists on the page"))?;
    el.click()
        .await
        .map_err(|e| eyre::eyre!("submit click failed: {e}"))?;
    Ok(())
}
