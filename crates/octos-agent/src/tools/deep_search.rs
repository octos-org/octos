//! Deep search tool: web search + parallel crawl, saving results to disk.
//!
//! Saves each crawled page as a markdown file under `.octos/research/<query-slug>/`.
//! Returns a concise index so the LLM can selectively read files for synthesis,
//! or (`output: "items"`) the structured items document, which is also always
//! written as `items.json` next to the pages.
//!
//! Pages are read politely through the shared `octos_research::reader`: an
//! identifiable User-Agent, at least 1s between requests to one host, one
//! backoff on 429/503 honouring `Retry-After`, a body-size cap, SSRF checks
//! with DNS pinning on every hop, and a real browser only to render JS-heavy
//! pages (private destinations blocked inside it, result re-validated).
//! robots.txt is an operator setting (`OCTOS_RESPECT_ROBOTS=1`), off by
//! default.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use eyre::{Result, WrapErr};
use serde::Deserialize;

use crate::harness_events::emit_registered_progress_event;
use crate::tools::TOOL_CTX;

use super::web_search::WebSearchTool;
use super::{Tool, ToolResult};

/// Page-fetch timeout.
const DEEP_SEARCH_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Largest page body read.
const MAX_PAGE_BYTES: usize = 3 * 1024 * 1024;

/// Minimum spacing between requests to one host.
const HOST_INTERVAL: Duration = Duration::from_secs(1);

pub struct DeepSearchTool {
    search: WebSearchTool,
    /// Research output base directory (e.g. ~/.octos/research/ or a sub-agent's research_dir).
    research_base: PathBuf,
}

impl DeepSearchTool {
    pub fn new(research_base: impl Into<PathBuf>) -> Self {
        Self {
            search: WebSearchTool::new(),
            research_base: research_base.into(),
        }
    }

    pub fn with_provider_keys(mut self, provider_keys: HashMap<String, String>) -> Self {
        self.search = self.search.with_provider_keys(provider_keys);
        self
    }

    /// Directory where research results are saved.
    fn research_dir(&self, slug: &str) -> PathBuf {
        self.research_base.join(slug)
    }
}

#[derive(Deserialize)]
struct Input {
    query: String,
    #[serde(default = "default_count")]
    count: u8,
    #[serde(default = "default_max_chars_per_page")]
    max_chars_per_page: usize,
    /// `index` (default) or `items`.
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    lang: octos_research::OneOrMany,
    #[serde(default)]
    query_by_lang: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    max_per_domain: Option<usize>,
    #[serde(default)]
    domains_allow: Vec<String>,
    #[serde(default)]
    domains_deny: Vec<String>,
}

/// A page read for the research index.
#[derive(Debug)]
struct PageRead {
    /// Main text (readability), or the Markdown of the whole page when no
    /// article was found.
    content: String,
    final_url: String,
    meta: octos_research::extract::PageMeta,
    rendered: bool,
    fetched_at: String,
}

fn default_count() -> u8 {
    5
}

fn default_max_chars_per_page() -> usize {
    20_000
}

#[async_trait]
impl Tool for DeepSearchTool {
    fn name(&self) -> &str {
        "search"
    }

    fn description(&self) -> &str {
        "Search the web (free news sources first) and read the result pages in parallel (honest User-Agent, polite per-host rate). Saves each page's main text as a markdown file under .octos/research/<query>/ plus items.json (title, url, source, lang, published, summary). Returns an index of saved files (or the items with output=items) — use read_file to examine specific pages for synthesis."
    }

    fn tags(&self) -> &[&str] {
        &["web"]
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query"
                },
                "count": {
                    "type": "integer",
                    "description": "Number of results to search and crawl (1-10, default: 5)"
                },
                "max_chars_per_page": {
                    "type": "integer",
                    "description": "Max characters to extract per page (default: 20000)"
                },
                "output": {
                    "type": "string",
                    "enum": ["index", "items"],
                    "description": "index (default): text index with previews. items: the structured items JSON (also saved as items.json)"
                },
                "lang": {
                    "description": "BCP-47 language(s), e.g. \"en\" or [\"en\", \"es\"]",
                    "anyOf": [
                        {"type": "string"},
                        {"type": "array", "items": {"type": "string"}}
                    ]
                },
                "query_by_lang": {
                    "type": "object",
                    "additionalProperties": {"type": "string"},
                    "description": "The query in each language's own words, keyed by BCP-47 tag, e.g. {\"zh\": \"人工智能 监管\"}; each language is searched with its own query. Translate the query yourself when searching several languages."
                },
                "region": {
                    "type": "string",
                    "description": "ISO 3166-1 alpha-2 region, e.g. US"
                },
                "since": {
                    "type": "string",
                    "description": "Only results published since an ISO date or a span: 24h, 7d, 2w, 3m, 1y"
                },
                "category": {
                    "type": "string",
                    "enum": ["auto", "news", "general", "science", "it", "social"],
                    "description": "Metasearch engines to use: news (GDELT, Hacker News, Mastodon), general (DuckDuckGo, Bing, Brave and Google results pages, Wikipedia, Wikidata), science (arXiv, OpenAlex), it (Hacker News, GitHub, Stack Exchange), social (Mastodon). auto (default) = news when since <= 31 days or the query mentions news/latest/today, else general."
                },
                "max_per_domain": {
                    "type": "integer",
                    "description": "At most this many pages per domain"
                },
                "domains_allow": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Only read these domains (subdomains included)"
                },
                "domains_deny": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Never read these domains (subdomains included)"
                }
            },
            "required": ["query"]
        })
    }

    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let input: Input = serde_json::from_value(args.clone()).wrap_err("invalid search input")?;

        let count = input.count.clamp(1, 10);
        let max_chars = input.max_chars_per_page.clamp(1000, 200_000);
        let items_mode = match input.output.as_deref().map(str::trim) {
            None | Some("") | Some("index") | Some("report") => false,
            Some("items") => true,
            Some(other) => {
                return Ok(invalid_input(&format!(
                    "invalid output {other:?} (use \"index\" or \"items\")"
                )));
            }
        };
        let filters = match build_filters(&input) {
            Ok(f) => f,
            Err(e) => return Ok(invalid_input(&e)),
        };

        // Step 1: Search (free news sources first inside web_search)
        emit_deep_research_progress(
            "search",
            &format!("Searching: \"{}\"", input.query),
            Some(0.1),
        );
        let mut search_args = serde_json::json!({
            "query": input.query,
            "count": count
        });
        for (key, value) in [
            (
                "lang",
                serde_json::to_value(&input.lang).unwrap_or_default(),
            ),
            ("region", serde_json::json!(input.region)),
            ("since", serde_json::json!(input.since)),
            ("category", serde_json::json!(input.category)),
            (
                "query_by_lang",
                if input.query_by_lang.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::json!(input.query_by_lang)
                },
            ),
        ] {
            if !value.is_null() {
                search_args[key] = value;
            }
        }
        let search_result = self.search.execute(&search_args).await?;

        if !search_result.success {
            return Ok(search_result);
        }

        // Extract URLs from search results, then apply the domain controls.
        let mut skipped: Vec<octos_research::SkippedUrl> = Vec::new();
        let mut cap = octos_research::DomainCap::new(filters.max_per_domain);
        let mut urls = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for url in extract_urls(&search_result.output) {
            if !seen.insert(octos_research::urls::dedup_key(&url)) {
                continue;
            }
            if let Err(reason) = filters.check_domain(&url) {
                skipped.push(skip(&url, reason));
            } else if !cap.admit(&url) {
                skipped.push(skip(&url, "per_domain_cap"));
            } else {
                urls.push(url);
            }
        }

        if urls.is_empty() {
            emit_deep_research_progress("completion", "Deep search complete", Some(1.0));
            return Ok(search_result);
        }

        // Create output directory
        let slug = slugify(&input.query);
        let dir = self.research_dir(&slug);
        tokio::fs::create_dir_all(&dir)
            .await
            .wrap_err("failed to create research directory")?;

        // Step 2: Parallel, polite reads of all URLs
        emit_deep_research_progress(
            "fetch",
            &format!("Reading {} pages in parallel...", urls.len()),
            Some(0.4),
        );
        let reader = research_reader();
        let fetches: Vec<_> = urls
            .iter()
            .map(|url| read_page(&reader, url, max_chars))
            .collect();

        let pages = futures::future::join_all(fetches).await;

        // Step 3: Save search results summary
        let search_file = dir.join("_search_results.md");
        tokio::fs::write(&search_file, &search_result.output)
            .await
            .wrap_err("failed to write search results")?;

        // Step 4: Save full content to disk, return truncated preview inline
        // This keeps the LLM context small while full data is on disk.
        emit_deep_research_progress("report_build", "Building research index...", Some(0.8));
        const INLINE_CHARS_PER_PAGE: usize = 3000;

        let mut output = search_result.output;
        output.push_str("\n---\n\n");

        let mut saved_count = 0u32;
        let mut saved_files = Vec::new();
        let mut failed_files: Vec<String> = Vec::new();
        let mut items: Vec<octos_research::ResearchItem> = Vec::new();
        for (i, (url, page)) in urls.iter().zip(pages.iter()).enumerate() {
            let filename = format!("{:02}_{}.md", i + 1, host_slug(url));
            let filepath = dir.join(&filename);

            match page {
                Ok(page) if !page.content.is_empty() => {
                    let item = page_item(url, page, i + 1, &filename);
                    if let Err(reason) =
                        filters.check(&item.url, item.lang.as_deref(), item.published.as_deref())
                    {
                        skipped.push(skip(url, reason));
                        continue;
                    }
                    // Save full content to disk
                    let page_content = format!(
                        "---\nurl: {url}\ncanonical: {}\ntitle: {}\nsource: {}\nlang: {}\npublished: {}\n---\n\n{}",
                        item.url,
                        one_line(&item.title),
                        one_line(&item.source),
                        item.lang.as_deref().unwrap_or(""),
                        item.published.as_deref().unwrap_or(""),
                        page.content
                    );
                    persist_page_content(
                        &filepath,
                        &page_content,
                        url,
                        &mut saved_count,
                        &mut saved_files,
                    )
                    .await?;

                    // Return truncated preview inline to keep context small
                    output.push_str(&format!("## Source [{}]: {}\n", i + 1, url));
                    output.push_str(&format!(
                        "_{} — {}{}{}_\n",
                        one_line(&item.title),
                        one_line(&item.source),
                        item.published
                            .as_deref()
                            .map(|p| format!(" · {p}"))
                            .unwrap_or_default(),
                        item.lang
                            .as_deref()
                            .map(|l| format!(" · {l}"))
                            .unwrap_or_default(),
                    ));
                    output.push_str(&format!("_Full content: {}_\n\n", filepath.display()));
                    let preview = octos_research::text::truncate_chars(
                        &page.content,
                        INLINE_CHARS_PER_PAGE,
                        "\n... (truncated, use read_file for full content)",
                    );
                    output.push_str(&preview);
                    output.push_str("\n\n---\n\n");
                    items.push(item);
                }
                Ok(_) => {}
                Err(e) => {
                    // `read_page` propagates robots.txt refusals (when enabled), 403/500,
                    // transport, and body-read failures. Persist the error
                    // artifact AND surface it in the returned index —
                    // otherwise a failed (or all-failed) crawl hands the agent
                    // an index that silently omits the source, with no path
                    // or reason to inspect.
                    let display = {
                        use octos_research::ReadFailure::{Robots, RobotsUnreachable};
                        if matches!(e.reason, Robots | RobotsUnreachable) {
                            format!("skipped: {e} (robots.txt)")
                        } else {
                            e.to_string()
                        }
                    };
                    let err_content = format!("---\nurl: {url}\nerror: {display}\n---\n");
                    write_research_artifact(&filepath, &err_content, "fetch error artifact")
                        .await?;
                    failed_files.push(format!("  - {} ({url}): {display}", filepath.display()));
                    output.push_str(&format!("## Source [{}]: {url} — FETCH FAILED\n", i + 1));
                    output.push_str(&format!(
                        "_Error: {display}. Saved error artifact: {}_\n\n---\n\n",
                        filepath.display()
                    ));
                    // Same skipped-row shape as the app skill: structured
                    // reason and the redirect's final_url survive.
                    skipped.push(octos_research::SkippedUrl::read_failed(url, e));
                }
            }
        }

        // Structured items (always written).
        let items_path = dir.join("items.json");
        let mut doc = octos_research::ItemsDocument::new(&input.query, filters.to_json());
        doc.items = items;
        doc.skipped = skipped;
        doc.items_file = Some(items_path.display().to_string());
        let items_json = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into());
        write_research_artifact(&items_path, &items_json, "structured items").await?;

        output.push_str(&format!(
            "{saved_count} pages crawled and saved to: {}\n\nSaved files:\n{}\n\n\
            Structured items: {}\n\n\
            Use read_file to get full content from specific sources for detailed synthesis.\n",
            dir.display(),
            saved_files.join("\n"),
            items_path.display()
        ));
        output.push_str(&render_failed_sources_block(&failed_files));

        emit_deep_research_progress("completion", "Deep search complete", Some(1.0));

        Ok(ToolResult::ok(if items_mode { items_json } else { output }))
    }
}

async fn write_research_artifact(path: &Path, contents: &str, artifact: &str) -> Result<()> {
    tokio::fs::write(path, contents)
        .await
        .wrap_err_with(|| format!("failed to write {artifact}: {}", path.display()))?;
    Ok(())
}

async fn persist_page_content(
    filepath: &Path,
    page_content: &str,
    url: &str,
    saved_count: &mut u32,
    saved_files: &mut Vec<String>,
) -> Result<()> {
    write_research_artifact(filepath, page_content, "page content").await?;
    *saved_count += 1;
    saved_files.push(format!("  - {} ({})", filepath.display(), url));
    Ok(())
}

fn invalid_input(msg: &str) -> ToolResult {
    ToolResult::fail(format!("Invalid search input: {msg}"))
}

fn skip(url: &str, reason: &str) -> octos_research::SkippedUrl {
    octos_research::SkippedUrl::new(url, reason)
}

fn one_line(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("---", "—")
}

fn build_filters(input: &Input) -> std::result::Result<octos_research::Filters, String> {
    let since = match input.since.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(s) => Some(octos_research::date::Since::parse(s, chrono::Utc::now())?),
    };
    octos_research::Filters::new(
        input.lang.clone().into_vec(),
        since,
        input.domains_allow.clone(),
        input.domains_deny.clone(),
        input.max_per_domain,
    )
}

/// Structured item for a read page (`citation` = its `Source [N]`).
fn page_item(
    url: &str,
    page: &PageRead,
    citation: usize,
    file: &str,
) -> octos_research::ResearchItem {
    let canonical = octos_research::urls::canonicalize(
        page.meta.canonical.as_deref().unwrap_or(&page.final_url),
    );
    let domain = octos_research::urls::domain_of(&canonical).unwrap_or_default();
    let summary = octos_research::item::extractive_summary(&page.content, 400);
    octos_research::ResearchItem {
        title: page.meta.title.clone().unwrap_or_else(|| url.to_string()),
        source: page
            .meta
            .site_name
            .clone()
            .unwrap_or_else(|| domain.clone()),
        domain,
        lang: page.meta.lang.clone(),
        published: page.meta.published.clone(),
        summary_kind: if summary.is_empty() {
            octos_research::SummaryKind::None
        } else {
            octos_research::SummaryKind::Extractive
        },
        summary,
        snippet: page.meta.excerpt.clone().unwrap_or_default(),
        fetched_at: Some(page.fetched_at.clone()),
        provider: "web_search".to_string(),
        engines: Vec::new(),
        score: None,
        kind: octos_research::ItemKind::Article,
        read: true,
        rendered: page.rendered,
        citation: Some(citation),
        cited: false,
        file: Some(file.to_string()),
        url: canonical,
    }
}

fn emit_deep_research_progress(phase: &str, message: &str, progress: Option<f64>) {
    if let Ok(Some(sink)) = TOOL_CTX.try_with(|ctx| ctx.harness_event_sink.clone()) {
        let _ =
            emit_registered_progress_event(sink, Some("deep_research"), phase, message, progress);
    }
}

/// The shared polite reader (`octos_research::reader`): SSRF check + DNS
/// pinning on every hop, per-host spacing, 429/503 backoff, size caps,
/// robots.txt when the operator enabled it, and
/// post-render SSRF re-validation. The browser renderer (feature `browser`)
/// also blocks private destinations inside Chrome.
fn research_reader() -> octos_research::reader::Reader {
    #[cfg(feature = "browser")]
    let renderer: Option<octos_research::reader::Renderer> = Some(std::sync::Arc::new(
        |url: String| -> octos_research::reader::RenderFuture {
            Box::pin(async move {
                render_page(&url, RENDER_BOUND)
                    .await
                    .map_err(|e| e.to_string())
            })
        },
    ));
    #[cfg(not(feature = "browser"))]
    let renderer: Option<octos_research::reader::Renderer> = None;
    octos_research::reader::Reader::new(octos_research::reader::ReaderConfig {
        host_interval: HOST_INTERVAL,
        timeout: DEEP_SEARCH_FETCH_TIMEOUT,
        max_page_bytes: MAX_PAGE_BYTES,
        keep_html: false,
        // Operator setting, default off (maintainer decision: personal
        // assistant reads on the person's behalf).
        respect_robots: octos_research::respect_robots(|k| std::env::var(k).ok()),
        fallback_text: Some(html_to_markdown),
        renderer,
        ..Default::default()
    })
}

/// Markdown of the whole page, the fallback when readability finds no
/// article (lists, docs pages).
fn html_to_markdown(html: &str) -> String {
    htmd::convert(html).unwrap_or_else(|_| extract_text_simple(html))
}

/// Read one page through the shared reader. Errors (robots.txt refusals,
/// SSRF blocks, 403/500, transport, no main text) propagate so the caller
/// records an error artifact for the skipped source.
async fn read_page(
    reader: &octos_research::reader::Reader,
    url: &str,
    max_chars: usize,
) -> Result<PageRead, octos_research::ReadError> {
    let page = reader.read(url).await?;
    // Characters, not bytes: a byte cap gives CJK pages a third of the room.
    let content = octos_research::text::truncate_chars(&page.text, max_chars, "\n... (truncated)");
    Ok(PageRead {
        content,
        final_url: page.final_url,
        meta: page.meta,
        rendered: page.rendered,
        fetched_at: page.fetched_at,
    })
}

/// Bound for one browser render (launch + navigation + settle).
#[cfg(feature = "browser")]
const RENDER_BOUND: Duration = Duration::from_secs(45);

/// Render one page in headless Chrome (the `browser` tool's chromiumoxide
/// machinery) for reading. No automation hiding: the browser's own UA plus
/// the `octos-research` token.
///
/// SSRF: every request Chrome makes (the document, each redirect hop,
/// subresources) is paused via the CDP Fetch domain and only continued if
/// its destination passes `octos_research::net::check_url` (no private,
/// loopback, link-local/metadata or reserved address; DNS fail-closed).
/// A blocked document request fails the render. The main-frame navigation
/// chain is returned so the shared reader re-validates it before any HTML
/// is extracted.
#[cfg(feature = "browser")]
async fn render_page(url: &str, bound: Duration) -> Result<octos_research::reader::Rendered> {
    use chromiumoxide::browser::{Browser, BrowserConfig};
    use chromiumoxide::cdp::browser_protocol::fetch::{
        ContinueRequestParams, EnableParams, EventRequestPaused, FailRequestParams, RequestPattern,
        RequestStage,
    };
    use chromiumoxide::cdp::browser_protocol::network::{ErrorReason, ResourceType};
    use chromiumoxide::cdp::browser_protocol::page::EventFrameNavigated;
    use futures::StreamExt;
    use std::sync::{Arc, Mutex};

    let executable = super::web_search::detect_browser_executable()
        .ok_or_else(|| eyre::eyre!("no Chrome/Chromium executable detected"))?;
    let temp_dir = tempfile::Builder::new()
        .prefix("octos-research-render-")
        .tempdir()
        .wrap_err("failed to create temp dir for Chrome")?;
    let mut builder = BrowserConfig::builder()
        .chrome_executable(&executable)
        .user_data_dir(temp_dir.path())
        .arg("--headless=new")
        .arg("--disable-dev-shm-usage")
        .arg("--disable-extensions")
        .arg("--disable-background-networking");
    for var in crate::sandbox::BLOCKED_ENV_VARS {
        builder = builder.env(*var, "");
    }
    let config = builder
        .build()
        .map_err(|e| eyre::eyre!("failed to build browser config: {e}"))?;

    let fut = async {
        let (mut browser, mut handler) = Browser::launch(config)
            .await
            .map_err(|e| eyre::eyre!("failed to launch Chrome: {e}"))?;
        let handler_task = tokio::spawn(async move { while handler.next().await.is_some() {} });
        let navigations: Arc<Mutex<Vec<String>>> = Arc::default();
        let blocked_documents: Arc<Mutex<Vec<String>>> = Arc::default();
        let mut tasks = Vec::new();
        let outcome = async {
            let page = browser
                .new_page("about:blank")
                .await
                .map_err(|e| eyre::eyre!("failed to open page: {e}"))?;
            super::web_search::set_identifiable_user_agent(&page).await;

            // In-browser SSRF guard: hold every request until checked.
            let mut paused = page
                .event_listener::<EventRequestPaused>()
                .await
                .map_err(|e| eyre::eyre!("failed to listen for requests: {e}"))?;
            let guard_page = page.clone();
            let blocked = blocked_documents.clone();
            tasks.push(tokio::spawn(async move {
                while let Some(ev) = paused.next().await {
                    let url = ev.request.url.clone();
                    if octos_research::net::check_url(&url).await.is_ok()
                        || url.starts_with("data:")
                        || url.starts_with("blob:")
                    {
                        let _ = guard_page
                            .execute(ContinueRequestParams::new(ev.request_id.clone()))
                            .await;
                    } else {
                        tracing::warn!(url = %url, "research render: blocked private/invalid request");
                        if ev.resource_type == ResourceType::Document {
                            blocked.lock().unwrap_or_else(|p| p.into_inner()).push(url);
                        }
                        let _ = guard_page
                            .execute(FailRequestParams::new(
                                ev.request_id.clone(),
                                ErrorReason::BlockedByClient,
                            ))
                            .await;
                    }
                }
            }));
            let mut navs = page
                .event_listener::<EventFrameNavigated>()
                .await
                .map_err(|e| eyre::eyre!("failed to listen for navigations: {e}"))?;
            let nav_log = navigations.clone();
            tasks.push(tokio::spawn(async move {
                while let Some(ev) = navs.next().await {
                    if ev.frame.parent_id.is_none() {
                        nav_log
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(ev.frame.url.clone());
                    }
                }
            }));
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
            .await
            .map_err(|e| eyre::eyre!("failed to enable request interception: {e}"))?;

            page.goto(url)
                .await
                .map_err(|e| eyre::eyre!("navigation failed: {e}"))?;
            let _ = page.wait_for_navigation().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let mut html = page
                .content()
                .await
                .map_err(|e| eyre::eyre!("failed to read HTML: {e}"))?;
            // A check that clears itself in a real browser ("Just a
            // moment…", "正在进行安全检测…"): wait for it, up to ~10 s.
            for _ in 0..5 {
                if !octos_research::access::is_interstitial(&html) {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Ok(h) = page.content().await {
                    html = h;
                }
            }
            let final_url = page
                .url()
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| url.to_string());
            Ok::<_, eyre::Report>((final_url, html))
        }
        .await;
        for t in tasks {
            t.abort();
        }
        let _ = browser.close().await;
        handler_task.abort();
        if let Some(b) = blocked_documents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .first()
        {
            eyre::bail!("ssrf_blocked: page tried to navigate to {b}");
        }
        let (final_url, html) = outcome?;
        if final_url.starts_with("chrome-error:") {
            eyre::bail!("browser error page (navigation failed or was refused)");
        }
        let navigations = navigations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        Ok(octos_research::reader::Rendered {
            final_url,
            html,
            navigations,
            status: None,
        })
    };
    tokio::time::timeout(bound, fut)
        .await
        .map_err(|_| eyre::eyre!("browser render timed out"))?
}

/// Convert a query string to a filesystem-safe slug.
fn slugify(s: &str) -> String {
    let mut slug = String::with_capacity(s.len());
    for ch in s.chars().take(60) {
        if ch.is_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if (ch == ' ' || ch == '-' || ch == '_') && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_string()
}

/// Render the "failed sources" tail appended to the research index when one or
/// more crawls fail. Each entry names the saved error-artifact path and the
/// failure reason so the agent can locate and read it. Empty when nothing
/// failed. Pure, so the failed-source surfacing is unit-testable without a
/// live crawl.
fn render_failed_sources_block(failed_files: &[String]) -> String {
    if failed_files.is_empty() {
        return String::new();
    }
    format!(
        "\n{} source(s) failed to fetch (error artifacts saved for inspection):\n{}\n",
        failed_files.len(),
        failed_files.join("\n")
    )
}

/// Extract a short slug from a URL's hostname.
fn host_slug(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.strip_prefix("www.").unwrap_or(h).replace('.', "-"))
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// Extract URLs from search result output.
fn extract_urls(output: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            urls.push(trimmed.to_string());
        }
        // "[N] url" format from Perplexity citations
        if let Some(rest) = trimmed.strip_prefix('[') {
            if let Some(after_bracket) = rest.find("] ") {
                let url = &rest[after_bracket + 2..];
                if url.starts_with("http") {
                    urls.push(url.to_string());
                }
            }
        }
    }
    urls
}

/// Simple text extraction fallback.
fn extract_text_simple(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        if c == '<' {
            in_tag = true;
            continue;
        }
        if c == '>' {
            in_tag = false;
            result.push(' ');
            continue;
        }
        if !in_tag {
            result.push(c);
        }
    }
    result.split_whitespace().collect::<Vec<_>>().join(" ")
}
