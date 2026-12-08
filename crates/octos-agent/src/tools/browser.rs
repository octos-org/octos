//! Browser automation tool using chromiumoxide (Chrome DevTools Protocol).
//!
//! Launches headless Chrome on first use via `chromiumoxide::Browser`.
//! Feature-gated behind `browser`.

mod agent_input;
pub mod downloads;
mod effect_download;
mod effect_submit;
pub mod effects;
pub mod handoff;
pub mod managed;
mod nav_filter;
pub mod observe;
pub mod profiles;
pub mod view;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chromiumoxide::Page;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::page::ScreenshotParams;
use eyre::{Result, WrapErr};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{Tool, ToolResult};
use crate::sandbox::BLOCKED_ENV_VARS;

const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_ACTION_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_OUTPUT_CHARS: usize = 50_000;

use super::ssrf::check_ssrf;

// --- Browser session ---

enum ProfileDir {
    Temp(tempfile::TempDir),
    Persistent(std::path::PathBuf),
}

impl ProfileDir {
    fn path(&self) -> &std::path::Path {
        match self {
            Self::Temp(d) => d.path(),
            Self::Persistent(p) => p.as_path(),
        }
    }
}

struct BrowserSession {
    browser: Arc<tokio::sync::RwLock<Browser>>,
    page: Page,
    last_used: Instant,
    _handler: tokio::task::JoinHandle<()>,
    _nav_filter: tokio::task::JoinHandle<()>,
    storage: ProfileDir,
}

impl BrowserSession {
    async fn launch(
        limits: Option<&view::BrowserViewLimits>,
        persistent_dir: Option<std::path::PathBuf>,
        managed_filter: Option<nav_filter::ManagedFilterContext>,
    ) -> Result<Self> {
        let storage = match persistent_dir {
            Some(dir) => {
                std::fs::create_dir_all(&dir)
                    .wrap_err("failed to create persistent dir for Chrome")?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
                }
                for lock in ["SingletonLock", "SingletonCookie", "SingletonSocket"] {
                    let _ = std::fs::remove_file(dir.join(lock));
                }
                ProfileDir::Persistent(dir)
            }
            None => ProfileDir::Temp(
                tempfile::Builder::new()
                    .prefix("octos-browser-")
                    .tempdir()
                    .wrap_err("failed to create temp dir for Chrome")?,
            ),
        };

        let builder = BrowserConfig::builder().user_data_dir(storage.path());
        let mut builder = if let Some(limits) = limits {
            builder
                .new_headless_mode()
                .arg(("remote-debugging-address", "127.0.0.1"))
                .arg("disable-dev-shm-usage")
                .arg("disable-extensions")
                .arg("disable-background-networking")
                .viewport(chromiumoxide::handler::viewport::Viewport {
                    width: limits.max_frame_width,
                    height: limits.max_frame_height,
                    device_scale_factor: Some(1.0),
                    ..Default::default()
                })
        } else {
            builder
                .arg("--headless=new")
                .arg("--disable-dev-shm-usage")
                .arg("--disable-extensions")
                .arg("--disable-background-networking")
        };
        // Sanitize environment: clear injection vars and inherited secret env vars.
        for var in BLOCKED_ENV_VARS {
            builder = builder.env(*var, "");
        }
        for (name, _) in std::env::vars_os() {
            if let Some(name_str) = name.to_str()
                && (octos_runtime_support::is_secret_env_name(name_str)
                    || octos_runtime_support::is_registered_secret_env_name(name_str))
            {
                builder = builder.env(name_str, "");
            }
        }

        let config = builder
            .build()
            .map_err(|e| eyre::eyre!("failed to build browser config: {e}"))?;

        let (browser, mut handler) = Browser::launch(config)
            .await
            .map_err(|e| eyre::eyre!("failed to launch Chrome: {e}"))?;

        let handle = tokio::spawn(async move { while handler.next().await.is_some() {} });

        let page = browser
            .new_page("about:blank")
            .await
            .map_err(|e| eyre::eyre!("failed to create page: {e}"))?;

        let _ = downloads::set_download_behavior_deny(&browser).await;
        let browser = Arc::new(tokio::sync::RwLock::new(browser));
        let nav_filter_handle = nav_filter::install(&browser, &page, managed_filter)
            .await
            .wrap_err("failed to install browser navigation filter")?;

        Ok(Self {
            browser,
            page,
            last_used: Instant::now(),
            _handler: handle,
            _nav_filter: nav_filter_handle,
            storage,
        })
    }

    fn is_idle(&self) -> bool {
        self.last_used.elapsed() > IDLE_TIMEOUT
    }

    fn touch(&mut self) {
        self.last_used = Instant::now();
    }

    async fn shutdown(self) {
        self._nav_filter.abort();
        let mut browser = self.browser.write().await;
        if tokio::time::timeout(Duration::from_secs(2), browser.close())
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(2), browser.wait()).await;
        }
        let _ = browser.kill().await;
        drop(browser);
        self._handler.abort();
    }
}

/// Defense-in-depth: if the session is dropped without calling `shutdown()`
/// (e.g., the owning future was cancelled by a timeout), abort the handler
/// task so Chrome is not left orphaned. `Browser::drop` sends a kill signal
/// to the child process, and aborting the handler ensures the event loop
/// task is cleaned up.
impl Drop for BrowserSession {
    fn drop(&mut self) {
        self._nav_filter.abort();
        self._handler.abort();
    }
}

// --- Input ---

#[derive(Debug, Deserialize)]
pub(super) struct Input {
    pub(super) action: String,
    #[serde(default)]
    pub(super) url: Option<String>,
    #[serde(default)]
    pub(super) selector: Option<String>,
    #[serde(default)]
    pub(super) text: Option<String>,
    #[serde(default)]
    pub(super) expression: Option<String>,
    #[serde(default)]
    pub(super) x: Option<f64>,
    #[serde(default)]
    pub(super) y: Option<f64>,
    #[serde(default)]
    pub(super) ref_id: Option<String>,
    #[serde(default)]
    pub(super) page_generation: Option<u64>,
    #[serde(default)]
    pub(super) button: Option<String>,
    #[serde(default)]
    pub(super) click_count: Option<i64>,
    #[serde(default)]
    pub(super) delta_x: Option<f64>,
    #[serde(default)]
    pub(super) delta_y: Option<f64>,
    #[serde(default)]
    pub(super) key: Option<String>,
    #[serde(default)]
    pub(super) modifiers: Option<i64>,
}

// --- Tool ---

pub struct BrowserTool {
    managed: Option<Arc<managed::SessionBrowser>>,
    session: Arc<Mutex<Option<BrowserSession>>>,
    /// Per-action timeout. If any single `execute()` call exceeds this, it returns
    /// a timeout error and kills the browser session to avoid blocking the agent.
    action_timeout: Duration,
    config: Option<Arc<super::tool_config::ToolConfigStore>>,
}

impl BrowserTool {
    pub fn new() -> Self {
        Self {
            managed: None,
            session: Arc::new(Mutex::new(None)),
            action_timeout: DEFAULT_ACTION_TIMEOUT,
            config: None,
        }
    }

    /// Create a browser tool with a custom per-action timeout.
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            managed: None,
            session: Arc::new(Mutex::new(None)),
            action_timeout: timeout,
            config: None,
        }
    }

    pub fn with_session_browser(mut self, browser: Arc<managed::SessionBrowser>) -> Self {
        self.managed = Some(browser);
        self
    }

    pub fn with_config(mut self, config: Arc<super::tool_config::ToolConfigStore>) -> Self {
        self.config = Some(config);
        self
    }

    async fn ensure_session(guard: &mut Option<BrowserSession>) -> Result<()> {
        if let Some(session) = guard.as_ref() {
            if !session.is_idle() {
                return Ok(());
            }
            // Session is idle, recycle it
            if let Some(s) = guard.take() {
                s.shutdown().await;
            }
        }
        *guard = Some(BrowserSession::launch(None, None, None).await?);
        Ok(())
    }
}

fn failed_action(message: &str) -> ToolResult {
    ToolResult::fail(message.to_owned())
}

impl Default for BrowserTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for BrowserTool {
    fn name(&self) -> &str {
        "browser"
    }

    fn description(&self) -> &str {
        "Interact with web pages using a headless browser. Supports navigation, \
         text/HTML extraction, clicking, typing, screenshots, JS evaluation, \
         element discovery, and link extraction."
    }

    fn tags(&self) -> &[&str] {
        &["web", "interactive"]
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["navigate", "get_text", "get_html", "click", "type", "screenshot", "observe", "click_at", "hover", "scroll", "press_key", "evaluate", "find_elements", "get_links", "submit", "download", "close"],
                    "description": "Action to perform"
                },
                "url": {
                    "type": "string",
                    "description": "URL to navigate to or download from (for 'navigate' and 'download' actions)"
                },
                "selector": {
                    "type": "string",
                    "description": "CSS selector (for 'click', 'type', 'find_elements', 'submit', and 'download' actions)"
                },
                "text": {
                    "type": "string",
                    "description": "Text to type (for 'type' action)"
                },
                "expression": {
                    "type": "string",
                    "description": "JavaScript expression (for 'evaluate' action)"
                },
                "x": { "type": "number", "description": "Viewport X coordinate (for 'click_at', 'hover', 'scroll')" },
                "y": { "type": "number", "description": "Viewport Y coordinate (for 'click_at', 'hover', 'scroll')" },
                "ref_id": { "type": "string", "description": "Element ref_id from observe (for 'click_at', 'hover')" },
                "page_generation": { "type": "integer", "description": "Required page_generation from observe for 'click_at', 'hover', 'scroll', 'press_key', or selectorless 'type'" },
                "button": { "type": "string", "enum": ["left", "right", "middle"] },
                "click_count": { "type": "integer", "minimum": 1, "maximum": 2 },
                "delta_x": { "type": "number", "description": "Horizontal wheel scroll delta" },
                "delta_y": { "type": "number", "description": "Vertical wheel scroll delta" },
                "key": { "type": "string", "description": "Key name for 'press_key' (e.g. Tab, Enter, Escape, ArrowDown)" },
                "modifiers": { "type": "integer", "minimum": 0, "maximum": 15 }
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: Input =
            serde_json::from_value(args.clone()).wrap_err("invalid browser tool input")?;

        // Validate action before launching Chrome
        const VALID_ACTIONS: &[&str] = &[
            "navigate",
            "get_text",
            "get_html",
            "click",
            "type",
            "screenshot",
            "observe",
            "click_at",
            "hover",
            "scroll",
            "press_key",
            "evaluate",
            "find_elements",
            "get_links",
            "submit",
            "download",
            "close",
        ];
        if !VALID_ACTIONS.contains(&input.action.as_str()) {
            return Ok(ToolResult::fail(format!(
                "Unknown action: {}. Valid: {}",
                input.action,
                VALID_ACTIONS.join(", ")
            )));
        }

        // Close action doesn't need a session
        if input.action == "close" {
            if let Some(browser) = &self.managed {
                if browser.is_paused_for_human() {
                    return Ok(failed_action(
                        "Session browser is paused for owner handoff; wait for the owner to resume",
                    ));
                }
                let _action = browser.action.lock().await;
                if browser.is_paused_for_human() {
                    return Ok(failed_action(
                        "Session browser is paused for owner handoff; wait for the owner to resume",
                    ));
                }
                browser.stop(None, None).await;
            } else if let Some(session) = self.session.lock().await.take() {
                session.shutdown().await;
            }
            return Ok(ToolResult::ok("Browser session closed"));
        }

        // Validate navigate parameters BEFORE launching Chrome (avoid expensive startup for bad URLs)
        if input.action == "navigate" {
            let url = match &input.url {
                Some(u) => u,
                None => {
                    return Ok(ToolResult::fail("'url' parameter is required for navigate"));
                }
            };
            let parsed_url = match reqwest::Url::parse(url) {
                Ok(u) => u,
                Err(_) => {
                    return Ok(ToolResult::fail("Invalid URL"));
                }
            };
            let scheme = parsed_url.scheme();
            if scheme != "http" && scheme != "https" {
                return Ok(ToolResult::fail(format!(
                    "Only http:// and https:// URLs are allowed, got {scheme}://"
                )));
            }
            let skip_ssrf = self
                .managed
                .as_ref()
                .is_some_and(|b| b.config.allows_explicit_loopback(url));
            if !skip_ssrf && let Some(msg) = check_ssrf(url).await {
                return Ok(ToolResult::fail(msg));
            }
            // Per-hop redirects (HTTP 30x, <meta refresh>, JS location=) and
            // subresources are also checked via CDP Fetch.enable in `nav_filter`.
        }

        if let Some(browser) = &self.managed
            && input.action == "navigate"
            && !input
                .url
                .as_deref()
                .is_some_and(|url| browser.config.allows(url))
        {
            return Ok(failed_action(
                "Navigation is outside the configured browser origins",
            ));
        }

        // Resolve timeout from config, falling back to constructor value
        let timeout = match &self.config {
            Some(c) => {
                let secs = c.get_u64("browser", "action_timeout_secs").await;
                secs.map(Duration::from_secs).unwrap_or(self.action_timeout)
            }
            None => self.action_timeout,
        };
        // Wrap the entire session-holding section with a timeout to prevent
        // a stuck Chrome from blocking the agent indefinitely.
        if let Some(browser) = &self.managed {
            if input.action == "observe" {
                return observe::run_managed_observe(browser).await;
            }
            if matches!(
                input.action.as_str(),
                "click_at" | "hover" | "scroll" | "press_key"
            ) || (input.action == "type"
                && input.selector.is_none()
                && input.page_generation.is_some())
            {
                return agent_input::run_managed_agent_action(browser, &input, timeout).await;
            }
            if input.action == "submit" {
                return effect_submit::run_managed_submit(browser, input.selector.as_deref()).await;
            }
            if input.action == "download" {
                return effect_download::run_managed_download(
                    browser,
                    input.selector.as_deref(),
                    input.url.as_deref(),
                    timeout,
                )
                .await;
            }
            if browser.is_paused_for_human() {
                return Ok(failed_action(
                    "Session browser is paused for owner handoff; wait for the owner to resume",
                ));
            }
            if browser.config.effects_enabled && input.action == "evaluate" {
                return Ok(failed_action(
                    "Arbitrary JavaScript evaluation is disabled when browser effects approval is enabled",
                ));
            }
            if browser.config.effects_enabled
                && input.action == "type"
                && input
                    .text
                    .as_deref()
                    .is_some_and(|t| t.contains('\n') || t.contains('\r'))
            {
                return Ok(failed_action(
                    "Newlines in browser type are disabled when browser effects approval is enabled; use 'submit' to submit forms",
                ));
            }
            let _action = browser.action.lock().await;
            if browser.is_paused_for_human() {
                return Ok(failed_action(
                    "Session browser is paused for owner handoff; wait for the owner to resume",
                ));
            }
            if input.action == "click" {
                let Some(sel) = input.selector.as_deref() else {
                    return Ok(failed_action("'selector' parameter is required for click"));
                };
                let page = browser.tool_page().await?;
                let kind = match effects::classify_click_target(&page, sel).await {
                    Ok(kind) => kind,
                    Err(err) => {
                        return Ok(failed_action(&format!(
                            "Click refused: failed to verify click target ({err})"
                        )));
                    }
                };
                match kind {
                    effects::ClickEffectKind::Submit => {
                        drop(_action);
                        return effect_submit::run_managed_submit(browser, Some(sel)).await;
                    }
                    effects::ClickEffectKind::Download => {
                        drop(_action);
                        return effect_download::run_managed_download(
                            browser,
                            Some(sel),
                            None,
                            timeout,
                        )
                        .await;
                    }
                    effects::ClickEffectKind::Normal => {}
                }
            } else if input.action == "type" {
                let Some(sel) = input.selector.as_deref() else {
                    return Ok(failed_action("'selector' parameter is required for type"));
                };
                let page = browser.tool_page().await?;
                if agent_input::ensure_not_sensitive_selector(&page, sel)
                    .await
                    .unwrap_or(true)
                {
                    return Ok(failed_action(
                        "sensitive_input_refused: password or authentication fields cannot be filled by the agent; ask the owner to use private handoff to sign in",
                    ));
                }
                if browser.config.effects_enabled {
                    match effects::classify_click_target(&page, sel).await {
                        Ok(effects::ClickEffectKind::Normal) => {}
                        Ok(_) => {
                            return Ok(failed_action(
                                "Type refused: selector targets a form submit or download control",
                            ));
                        }
                        Err(err) => {
                            return Ok(failed_action(&format!(
                                "Type refused: failed to verify target ({err})"
                            )));
                        }
                    }
                }
            }
            let run = async {
                let page = browser.tool_page().await?;
                let prior = browser
                    .rejected_navigation
                    .load(std::sync::atomic::Ordering::Acquire);
                let result = Self::perform_action(&page, input).await?;
                let committed = view::document(&page).await?;
                if committed.address != "about:blank" && !browser.config.allows(&committed.address)
                {
                    page.goto("about:blank").await?;
                    return Ok(failed_action(
                        "Navigation left the configured browser origins",
                    ));
                }
                if browser
                    .rejected_navigation
                    .load(std::sync::atomic::Ordering::Acquire)
                    != prior
                {
                    return Ok(failed_action(
                        "Navigation left the configured browser origins",
                    ));
                }
                Ok(result)
            };
            return match tokio::time::timeout(timeout, run).await {
                Ok(result) => result,
                Err(_) => {
                    browser.stop(None, Some("crashed")).await;
                    Ok(failed_action("Session browser action timed out"))
                }
            };
        }
        if matches!(
            input.action.as_str(),
            "submit" | "download" | "observe" | "click_at" | "hover" | "scroll" | "press_key"
        ) {
            return Ok(failed_action(
                "Browser observe, controlled input, submit, and download require a managed session browser",
            ));
        }
        let session_arc = self.session.clone();
        match tokio::time::timeout(timeout, self.execute_action(input)).await {
            Ok(result) => result,
            Err(_) => {
                // Timeout: kill the browser session so the next call starts fresh
                let mut guard = session_arc.lock().await;
                if let Some(session) = guard.take() {
                    session.shutdown().await;
                }
                Ok(ToolResult::fail(format!(
                    "Browser action timed out after {}s. Session killed. \
                         Try a simpler approach or use web_fetch/web_search instead.",
                    timeout.as_secs()
                )))
            }
        }
    }
}

impl BrowserTool {
    async fn execute_action(&self, input: Input) -> Result<ToolResult> {
        let mut guard = self.session.lock().await;
        if let Err(e) = Self::ensure_session(&mut guard).await {
            return Ok(ToolResult::fail(format!("Failed to launch browser: {e}")));
        }
        let session = guard.as_mut().unwrap();
        session.touch();

        Self::perform_action(&session.page, input).await
    }

    async fn perform_action(page: &Page, input: Input) -> Result<ToolResult> {
        match input.action.as_str() {
            "navigate" => {
                // URL already validated above
                let url = input.url.as_ref().unwrap();
                match page.goto(url).await {
                    Ok(_) => {
                        // Best-effort wait for navigation
                        let _ = tokio::time::timeout(
                            Duration::from_secs(30),
                            page.wait_for_navigation(),
                        )
                        .await;
                        Ok(ToolResult::ok(format!("Navigated to {url}")))
                    }
                    Err(e) => Ok(ToolResult::fail(format!("Navigation failed: {e}"))),
                }
            }
            "get_text" => match page.evaluate("document.body.innerText").await {
                Ok(result) => {
                    let mut text = result.into_value::<String>().unwrap_or_default();
                    octos_core::truncate_utf8(&mut text, MAX_OUTPUT_CHARS, "\n\n... (truncated)");
                    Ok(ToolResult::ok(text))
                }
                Err(e) => Ok(ToolResult::fail(format!("Failed to get text: {e}"))),
            },
            "get_html" => match page.content().await {
                Ok(mut html) => {
                    octos_core::truncate_utf8(&mut html, MAX_OUTPUT_CHARS, "\n\n... (truncated)");
                    Ok(ToolResult::ok(html))
                }
                Err(e) => Ok(ToolResult::fail(format!("Failed to get HTML: {e}"))),
            },
            "click" => {
                let selector = match &input.selector {
                    Some(s) => s,
                    None => {
                        return Ok(ToolResult::fail(
                            "'selector' parameter is required for click",
                        ));
                    }
                };
                match page.find_element(selector).await {
                    Ok(element) => match element.click().await {
                        Ok(_) => Ok(ToolResult::ok("clicked")),
                        Err(e) => Ok(ToolResult::fail(format!("Click failed: {e}"))),
                    },
                    Err(_) => Ok(ToolResult::fail(format!(
                        "ERROR: element not found for selector: {selector}"
                    ))),
                }
            }
            "type" => {
                let selector = match &input.selector {
                    Some(s) => s,
                    None => {
                        return Ok(ToolResult::fail(
                            "'selector' parameter is required for type",
                        ));
                    }
                };
                let text = match &input.text {
                    Some(t) => t,
                    None => {
                        return Ok(ToolResult::fail("'text' parameter is required for type"));
                    }
                };
                match page.find_element(selector).await {
                    Ok(element) => {
                        // Click to focus, then type
                        if let Err(e) = element.click().await {
                            return Ok(ToolResult::fail(format!("Focus failed: {e}")));
                        }
                        match element.type_str(text).await {
                            Ok(_) => Ok(ToolResult::ok("typed")),
                            Err(e) => Ok(ToolResult::fail(format!("Type failed: {e}"))),
                        }
                    }
                    Err(_) => Ok(ToolResult::fail(format!(
                        "ERROR: element not found for selector: {selector}"
                    ))),
                }
            }
            "screenshot" => {
                let params = ScreenshotParams::builder().full_page(true).build();
                match page.screenshot(params).await {
                    Ok(bytes) => {
                        let screenshot_dir = super::TOOL_CTX
                            .try_with(|ctx| {
                                ctx.session_scope
                                    .as_ref()
                                    .map(|s| s.workspace().join(".octos").join("screenshots"))
                            })
                            .ok()
                            .flatten();
                        let tmp = if let Some(dir) = screenshot_dir {
                            tokio::fs::create_dir_all(&dir)
                                .await
                                .wrap_err("failed to create session screenshot directory")?;
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                let _ = std::fs::set_permissions(
                                    &dir,
                                    std::fs::Permissions::from_mode(0o700),
                                );
                            }
                            tempfile::Builder::new()
                                .prefix("octos-screenshot-")
                                .suffix(".png")
                                .tempfile_in(&dir)
                                .wrap_err("failed to create session screenshot file")?
                        } else {
                            tempfile::Builder::new()
                                .prefix("octos-screenshot-")
                                .suffix(".png")
                                .tempfile()
                                .wrap_err("failed to create screenshot temp file")?
                        };
                        let path = tmp.path().to_path_buf();
                        tokio::fs::write(&path, &bytes)
                            .await
                            .wrap_err("failed to write screenshot")?;
                        tmp.keep().map_err(|e| {
                            eyre::eyre!("failed to persist screenshot: {}", e.error)
                        })?;
                        Ok(ToolResult::ok(format!(
                            "Screenshot saved to {}",
                            path.display()
                        )))
                    }
                    Err(e) => Ok(ToolResult::fail(format!("Screenshot failed: {e}"))),
                }
            }
            "evaluate" => {
                let expr = match &input.expression {
                    Some(e) => e,
                    None => {
                        return Ok(ToolResult::fail(
                            "'expression' parameter is required for evaluate",
                        ));
                    }
                };
                match page.evaluate(expr.as_str()).await {
                    Ok(result) => {
                        let mut output = match result.value() {
                            Some(Value::String(s)) => s.clone(),
                            Some(v) => v.to_string(),
                            None => "undefined".to_string(),
                        };
                        octos_core::truncate_utf8(
                            &mut output,
                            MAX_OUTPUT_CHARS,
                            "\n\n... (truncated)",
                        );
                        Ok(ToolResult::ok(output))
                    }
                    Err(e) => Ok(ToolResult::fail(format!("JavaScript error: {e}"))),
                }
            }
            "find_elements" => {
                let selector = match &input.selector {
                    Some(s) => s,
                    None => {
                        return Ok(ToolResult::fail(
                            "'selector' parameter is required for find_elements",
                        ));
                    }
                };
                match page.find_elements(selector).await {
                    Ok(elements) => {
                        let count = elements.len();
                        let mut summaries = Vec::new();
                        for (i, el) in elements.iter().take(50).enumerate() {
                            let text = el.inner_text().await.ok().flatten().unwrap_or_default();
                            let truncated = truncate_browser_element_text(text);
                            summaries.push(format!("[{i}] {truncated}"));
                        }
                        let mut output = format!("Found {count} elements matching '{selector}':\n");
                        output.push_str(&summaries.join("\n"));
                        if count > 50 {
                            output.push_str(&format!("\n... and {} more", count - 50));
                        }
                        octos_core::truncate_utf8(
                            &mut output,
                            MAX_OUTPUT_CHARS,
                            "\n\n... (truncated)",
                        );
                        Ok(ToolResult::ok(output))
                    }
                    Err(e) => Ok(ToolResult::fail(format!("Find elements failed: {e}"))),
                }
            }
            "get_links" => {
                // Extract all <a> href + text from the page via JS
                let js = r#"
                    Array.from(document.querySelectorAll('a[href]')).map(a => ({
                        href: a.href,
                        text: (a.innerText || '').trim().substring(0, 200)
                    })).filter(l => l.href && !l.href.startsWith('javascript:'))
                "#;
                match page.evaluate(js).await {
                    Ok(result) => {
                        let mut output = match result.value() {
                            Some(Value::Array(links)) => {
                                let mut lines = Vec::new();
                                lines.push(format!("Found {} links:", links.len()));
                                for link in links.iter().take(200) {
                                    let href =
                                        link.get("href").and_then(|v| v.as_str()).unwrap_or("");
                                    let text =
                                        link.get("text").and_then(|v| v.as_str()).unwrap_or("");
                                    if text.is_empty() {
                                        lines.push(format!("  - {href}"));
                                    } else {
                                        lines.push(format!("  - [{text}]({href})"));
                                    }
                                }
                                if links.len() > 200 {
                                    lines.push(format!("  ... and {} more", links.len() - 200));
                                }
                                lines.join("\n")
                            }
                            _ => "No links found".to_string(),
                        };
                        octos_core::truncate_utf8(
                            &mut output,
                            MAX_OUTPUT_CHARS,
                            "\n\n... (truncated)",
                        );
                        Ok(ToolResult::ok(output))
                    }
                    Err(e) => Ok(ToolResult::fail(format!("Get links failed: {e}"))),
                }
            }
            // VALID_ACTIONS check above ensures we never reach here
            _ => unreachable!(),
        }
    }
}

fn truncate_browser_element_text(mut text: String) -> String {
    octos_core::truncate_utf8(&mut text, 200, "...");
    text
}
