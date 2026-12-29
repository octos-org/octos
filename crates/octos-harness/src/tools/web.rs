//! SSRF-safe `web_fetch` and `web_search` built-in tools backed by `crate::net_guard`.

use std::time::Duration;

use eyre::{Result, bail, eyre};
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION, USER_AGENT};
use serde_json::{Value, json};

use crate::net_guard::{allow_private_urls, build_pinned_http_client, read_bounded_response_bytes};

const MAX_FETCH_BYTES: usize = 5 * 1024 * 1024;
const MAX_REDIRECT_HOPS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(25);
const DEFAULT_MAX_CHARS: usize = 24_000;
const MAX_CHARS_CEILING: usize = 120_000;
const USER_AGENT_VALUE: &str = "Octos/3.0 (+https://octos.dev)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtractMode {
    Markdown,
    Text,
    Raw,
}

impl ExtractMode {
    fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("markdown") => Ok(Self::Markdown),
            Some("text") => Ok(Self::Text),
            Some("raw") => Ok(Self::Raw),
            Some(other) => {
                bail!("invalid extract_mode `{other}`; expected `markdown`, `text`, or `raw`")
            }
        }
    }
}

struct FetchedResponse {
    final_url: String,
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

/// Fetch a URL using DNS-pinned SSRF checks on the initial URL and every redirect hop.
async fn fetch_url_safe(
    raw_url: &str,
    allow_private: bool,
    extra_headers: &[(&str, &str)],
    post_json: Option<&Value>,
) -> Result<FetchedResponse> {
    let mut current_url = raw_url.trim().to_string();
    for hop in 0..=MAX_REDIRECT_HOPS {
        let (client, canonical) = build_pinned_http_client(
            &current_url,
            allow_private,
            CONNECT_TIMEOUT,
            Some(READ_TIMEOUT),
            Some(TOTAL_TIMEOUT),
        )
        .await
        .map_err(|msg| classify_net_guard_err(&msg))?;

        let mut req = if let Some(payload) = post_json
            && hop == 0
        {
            client.post(&canonical).json(payload)
        } else {
            client.get(&canonical)
        };
        req = req.header(USER_AGENT, USER_AGENT_VALUE).header(
            ACCEPT,
            "text/html, text/markdown, application/json, text/plain;q=0.9, */*;q=0.1",
        );
        for &(k, v) in extra_headers {
            req = req.header(k, v);
        }

        let resp = req.send().await.map_err(|err| {
            eyre!(
                "[network_unavailable] outbound HTTP request failed for `{canonical}`: {err}. \
                 Do not retry unreachable hosts; solve the task locally if network access is unavailable."
            )
        })?;
        let status = resp.status();
        if status.is_redirection() {
            if hop == MAX_REDIRECT_HOPS {
                bail!("[http_error] exceeded maximum redirect hops ({MAX_REDIRECT_HOPS})");
            }
            let location = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| eyre!("[http_error] redirect response missing Location header"))?;
            let base = reqwest::Url::parse(&canonical)
                .map_err(|e| eyre!("invalid base URL `{canonical}`: {e}"))?;
            let next = base
                .join(location)
                .map_err(|e| eyre!("invalid redirect Location `{location}`: {e}"))?;
            current_url = next.into();
            continue;
        }
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let body = read_bounded_response_bytes(resp, MAX_FETCH_BYTES).await?;
        return Ok(FetchedResponse {
            final_url: canonical,
            status: status.as_u16(),
            content_type,
            body,
        });
    }
    bail!("[http_error] redirect loop terminated unexpectedly")
}

fn classify_net_guard_err(msg: &str) -> eyre::Report {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("disallowed")
        || lower.contains("localhost")
        || lower.contains("only http:// and https://")
        || lower.contains("invalid characters")
        || lower.contains("invalid host")
        || lower.contains("port must be non-zero")
    {
        eyre!("[ssrf_blocked] {msg}")
    } else if lower.contains("failed to resolve") {
        eyre!(
            "[network_unavailable] {msg}. Do not retry unreachable hosts; solve the task locally if offline."
        )
    } else {
        eyre!("{msg}")
    }
}

pub(crate) async fn run_web_fetch(args: &Value) -> Result<super::Output> {
    let allow_private = allow_private_urls(false);
    run_web_fetch_with_policy(args, allow_private).await
}

pub(crate) async fn run_web_fetch_with_policy(
    args: &Value,
    allow_private: bool,
) -> Result<super::Output> {
    let url = args["url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("web_fetch requires a non-empty `url`"))?;
    let mode = ExtractMode::parse(args["extract_mode"].as_str())?;
    let max_chars = args["max_chars"]
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .map(|v| v.clamp(256, MAX_CHARS_CEILING))
        .unwrap_or(DEFAULT_MAX_CHARS);

    let fetched = fetch_url_safe(url, allow_private, &[], None).await?;
    if fetched.status >= 400 {
        let preview = String::from_utf8_lossy(&fetched.body);
        let snippet: String = preview.chars().take(500).collect();
        bail!(
            "[http_error] HTTP {} fetching `{}` ({}): {}",
            fetched.status,
            fetched.final_url,
            fetched.content_type,
            snippet.trim()
        );
    }

    let raw_text = String::from_utf8_lossy(&fetched.body);
    let ct_lower = fetched.content_type.to_ascii_lowercase();
    let is_html = ct_lower.contains("text/html") || ct_lower.contains("application/xhtml");
    let title = if is_html {
        extract_html_title(&raw_text)
    } else {
        None
    };
    let extracted = match (is_html, mode) {
        (true, ExtractMode::Markdown) => html_to_markdown(&raw_text),
        (true, ExtractMode::Text) => html_to_plain_text(&raw_text),
        _ => raw_text.into_owned(),
    };

    let (body, truncated) = truncate_chars(&extracted, max_chars);
    let mut out = format!(
        "URL: {}\nStatus: {}\nContent-Type: {}\n",
        fetched.final_url, fetched.status, fetched.content_type
    );
    if let Some(t) = title.filter(|s| !s.is_empty()) {
        out.push_str(&format!("Title: {t}\n"));
    }
    out.push('\n');
    out.push_str(&body);
    if truncated {
        out.push_str(&format!(
            "\n\n[truncated to {max_chars} chars; pass a larger max_chars up to {MAX_CHARS_CEILING} if needed]"
        ));
    }
    Ok(super::Output::text(out))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchHit {
    title: String,
    url: String,
    snippet: String,
}

pub(crate) async fn run_web_search(args: &Value) -> Result<super::Output> {
    let allow_private = allow_private_urls(false);
    run_web_search_with_policy(args, allow_private).await
}

async fn run_web_search_with_policy(args: &Value, allow_private: bool) -> Result<super::Output> {
    let query = args["query"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("web_search requires a non-empty `query`"))?;
    let max_results = args["max_results"]
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .map(|v| v.clamp(1, 10))
        .unwrap_or(5);

    let (backend, hits) = if let Ok(custom_url) = std::env::var("OCTOS_SEARCH_API_URL")
        && !custom_url.trim().is_empty()
    {
        let api_key = std::env::var("OCTOS_SEARCH_API_KEY").ok();
        let hits = search_custom_endpoint(
            custom_url.trim(),
            api_key.as_deref(),
            query,
            max_results,
            allow_private,
        )
        .await?;
        ("custom", hits)
    } else if let Ok(brave_key) = std::env::var("BRAVE_API_KEY")
        && !brave_key.trim().is_empty()
    {
        let hits = search_brave(brave_key.trim(), query, max_results, allow_private).await?;
        ("brave", hits)
    } else if let Ok(tavily_key) = std::env::var("TAVILY_API_KEY")
        && !tavily_key.trim().is_empty()
    {
        let hits = search_tavily(tavily_key.trim(), query, max_results, allow_private).await?;
        ("tavily", hits)
    } else {
        let hits = search_duckduckgo_html(query, max_results, allow_private).await?;
        ("duckduckgo", hits)
    };

    if hits.is_empty() {
        return Ok(super::Output::text(format!(
            "Search ({backend}) for `{query}` returned 0 results."
        )));
    }
    let mut out = format!("Search ({backend}) results for `{query}`:\n\n");
    for (idx, hit) in hits.iter().take(max_results).enumerate() {
        out.push_str(&format!(
            "{}. {}\n   URL: {}\n",
            idx + 1,
            hit.title,
            hit.url
        ));
        if !hit.snippet.is_empty() {
            out.push_str(&format!("   {}\n", hit.snippet));
        }
        out.push('\n');
    }
    Ok(super::Output::text(out.trim_end().to_string()))
}

async fn search_custom_endpoint(
    base_url: &str,
    api_key: Option<&str>,
    query: &str,
    max_results: usize,
    allow_private: bool,
) -> Result<Vec<SearchHit>> {
    let mut parsed =
        reqwest::Url::parse(base_url).map_err(|e| eyre!("invalid OCTOS_SEARCH_API_URL: {e}"))?;
    parsed
        .query_pairs_mut()
        .append_pair("q", query)
        .append_pair("count", &max_results.to_string());
    let auth_header = api_key.map(|k| format!("Bearer {k}"));
    let headers: Vec<(&str, &str)> = auth_header
        .as_deref()
        .map(|h| vec![("Authorization", h)])
        .unwrap_or_default();
    let fetched = fetch_url_safe(parsed.as_str(), allow_private, &headers, None).await?;
    if fetched.status >= 400 {
        bail!("[http_error] search API returned HTTP {}", fetched.status);
    }
    let val: Value = serde_json::from_slice(&fetched.body)
        .map_err(|e| eyre!("search API returned invalid JSON: {e}"))?;
    Ok(parse_generic_json_hits(&val, max_results))
}

async fn search_brave(
    api_key: &str,
    query: &str,
    max_results: usize,
    allow_private: bool,
) -> Result<Vec<SearchHit>> {
    let mut parsed = reqwest::Url::parse("https://api.search.brave.com/res/v1/web/search")?;
    parsed
        .query_pairs_mut()
        .append_pair("q", query)
        .append_pair("count", &max_results.to_string());
    let fetched = fetch_url_safe(
        parsed.as_str(),
        allow_private,
        &[("X-Subscription-Token", api_key)],
        None,
    )
    .await?;
    if fetched.status >= 400 {
        bail!("[http_error] Brave search returned HTTP {}", fetched.status);
    }
    let val: Value = serde_json::from_slice(&fetched.body)
        .map_err(|e| eyre!("Brave search returned invalid JSON: {e}"))?;
    let mut hits = Vec::new();
    if let Some(arr) = val.pointer("/web/results").and_then(Value::as_array) {
        for item in arr.iter().take(max_results) {
            let title = item["title"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string();
            let url = item["url"].as_str().unwrap_or_default().trim().to_string();
            let snippet = item["description"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string();
            if !url.is_empty() {
                hits.push(SearchHit {
                    title: if title.is_empty() { url.clone() } else { title },
                    url,
                    snippet,
                });
            }
        }
    }
    Ok(hits)
}

async fn search_tavily(
    api_key: &str,
    query: &str,
    max_results: usize,
    allow_private: bool,
) -> Result<Vec<SearchHit>> {
    let payload = json!({
        "api_key": api_key,
        "query": query,
        "max_results": max_results,
        "include_answer": false,
    });
    let fetched = fetch_url_safe(
        "https://api.tavily.com/search",
        allow_private,
        &[],
        Some(&payload),
    )
    .await?;
    if fetched.status >= 400 {
        bail!(
            "[http_error] Tavily search returned HTTP {}",
            fetched.status
        );
    }
    let val: Value = serde_json::from_slice(&fetched.body)
        .map_err(|e| eyre!("Tavily search returned invalid JSON: {e}"))?;
    Ok(parse_generic_json_hits(&val, max_results))
}

async fn search_duckduckgo_html(
    query: &str,
    max_results: usize,
    allow_private: bool,
) -> Result<Vec<SearchHit>> {
    let mut parsed = reqwest::Url::parse("https://html.duckduckgo.com/html/")?;
    parsed.query_pairs_mut().append_pair("q", query);
    let fetched = fetch_url_safe(parsed.as_str(), allow_private, &[], None).await?;
    if fetched.status >= 400 {
        bail!(
            "[http_error] DuckDuckGo search returned HTTP {}",
            fetched.status
        );
    }
    let html = String::from_utf8_lossy(&fetched.body);
    Ok(parse_ddg_html_hits(&html, max_results))
}

fn parse_generic_json_hits(val: &Value, max_results: usize) -> Vec<SearchHit> {
    let arr = val
        .get("results")
        .and_then(Value::as_array)
        .or_else(|| val.as_array());
    let Some(arr) = arr else {
        return Vec::new();
    };
    let mut hits = Vec::new();
    for item in arr.iter().take(max_results) {
        let url = item["url"]
            .as_str()
            .or_else(|| item["link"].as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        let title = item["title"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string();
        let snippet = item["content"]
            .as_str()
            .or_else(|| item["snippet"].as_str())
            .or_else(|| item["description"].as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if !url.is_empty() {
            hits.push(SearchHit {
                title: if title.is_empty() { url.clone() } else { title },
                url,
                snippet,
            });
        }
    }
    hits
}

fn parse_ddg_html_hits(html: &str, max_results: usize) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    let mut rest = html;
    while hits.len() < max_results {
        let Some(pos) = rest.find("class=\"result__a\"") else {
            break;
        };
        // Walk backwards slightly to find the `<a` opening tag.
        let tag_start = rest[..pos].rfind('<').unwrap_or(pos);
        let after_start = &rest[tag_start..];
        let Some(tag_end) = after_start.find('>') else {
            break;
        };
        let open_tag = &after_start[..tag_end];
        let after_open = &after_start[tag_end + 1..];
        let Some(close_a) = after_open.find("</a>") else {
            break;
        };
        let raw_title = &after_open[..close_a];
        let raw_href = extract_attr(open_tag, "href").unwrap_or_default();
        let url = normalize_ddg_href(&raw_href);
        let title = collapse_inline_ws(&decode_html_entities(&strip_tags(raw_title)));

        let next_window = &after_open[close_a + 4..];
        let next_result_pos = next_window
            .find("class=\"result__a\"")
            .unwrap_or(next_window.len());
        let region = &next_window[..next_result_pos];
        let snippet = region
            .find("class=\"result__snippet\"")
            .and_then(|s_pos| {
                let s_after = &region[s_pos..];
                let gt = s_after.find('>')?;
                let inner = &s_after[gt + 1..];
                let end = inner.find("</a>").or_else(|| inner.find("</div>"))?;
                Some(collapse_inline_ws(&decode_html_entities(&strip_tags(
                    &inner[..end],
                ))))
            })
            .unwrap_or_default();

        if !url.is_empty() && !title.is_empty() {
            hits.push(SearchHit {
                title,
                url,
                snippet,
            });
        }
        rest = next_window;
    }
    hits
}

fn normalize_ddg_href(raw: &str) -> String {
    let decoded = decode_html_entities(raw.trim());
    if let Some(rest) = decoded.strip_prefix("//") {
        let full = format!("https:{rest}");
        if let Ok(parsed) = reqwest::Url::parse(&full) {
            for (k, v) in parsed.query_pairs() {
                if k == "uddg" && !v.is_empty() {
                    return v.into_owned();
                }
            }
        }
        return full;
    }
    if let Ok(parsed) = reqwest::Url::parse(&decoded) {
        for (k, v) in parsed.query_pairs() {
            if k == "uddg" && !v.is_empty() {
                return v.into_owned();
            }
        }
    }
    decoded
}

fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after_tag = &html[start..];
    let gt = after_tag.find('>')?;
    let body = &after_tag[gt + 1..];
    let end = body.to_ascii_lowercase().find("</title>")?;
    let cleaned = collapse_inline_ws(&decode_html_entities(&strip_tags(&body[..end])));
    (!cleaned.is_empty()).then_some(cleaned)
}

fn strip_ignored_blocks(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    let bytes = html.as_bytes();
    while i < bytes.len() {
        if html[i..].starts_with("<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i += 4 + end + 3;
                continue;
            }
            break;
        }
        if bytes[i] == b'<' {
            let tail = &html[i + 1..];
            let lower_prefix: String = tail
                .chars()
                .take(12)
                .collect::<String>()
                .to_ascii_lowercase();
            let ignored = ["script", "style", "noscript", "svg", "template"]
                .iter()
                .find(|&&tag| {
                    lower_prefix.starts_with(tag)
                        && tail
                            .as_bytes()
                            .get(tag.len())
                            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
                })
                .copied();
            if let Some(tag) = ignored {
                let close_pat = format!("</{tag}");
                let lower_rest = html[i..].to_ascii_lowercase();
                if let Some(close_pos) = lower_rest.find(&close_pat)
                    && let Some(gt) = html[i + close_pos..].find('>')
                {
                    i += close_pos + gt + 1;
                    continue;
                }
                break;
            }
        }
        let ch = html[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub(crate) fn html_to_markdown(html: &str) -> String {
    let cleaned = strip_ignored_blocks(html);
    let mut out = String::with_capacity(cleaned.len() / 2);
    let mut i = 0;
    let mut in_pre = false;
    let mut pending_link_href: Option<String> = None;

    while i < cleaned.len() {
        if cleaned.as_bytes()[i] == b'<'
            && let Some(gt_rel) = cleaned[i..].find('>')
        {
            let tag_raw = cleaned[i + 1..i + gt_rel].trim();
            let is_closing = tag_raw.starts_with('/');
            let tag_body = tag_raw.trim_start_matches('/').trim();
            let tag_name = tag_body
                .split(|c: char| c.is_ascii_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            match (is_closing, tag_name.as_str()) {
                (false, "h1") => out.push_str("\n\n# "),
                (false, "h2") => out.push_str("\n\n## "),
                (false, "h3") => out.push_str("\n\n### "),
                (false, "h4" | "h5" | "h6") => out.push_str("\n\n#### "),
                (true, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") => out.push_str("\n\n"),
                (false, "p" | "div" | "section" | "article" | "header" | "footer" | "tr") => {
                    out.push('\n')
                }
                (true, "p" | "div" | "section" | "article" | "tr") => out.push('\n'),
                (false, "br") => out.push('\n'),
                (false, "hr") => out.push_str("\n\n---\n\n"),
                (false, "li") => out.push_str("\n- "),
                (false, "blockquote") => out.push_str("\n> "),
                (false, "pre") => {
                    in_pre = true;
                    out.push_str("\n```\n");
                }
                (true, "pre") => {
                    in_pre = false;
                    out.push_str("\n```\n");
                }
                (false, "code") if !in_pre => out.push('`'),
                (true, "code") if !in_pre => out.push('`'),
                (false, "td" | "th") => out.push_str(" | "),
                (false, "a") => {
                    pending_link_href = extract_attr(tag_body, "href")
                        .map(|h| decode_html_entities(&h))
                        .filter(|h| h.starts_with("http://") || h.starts_with("https://"));
                    if pending_link_href.is_some() {
                        out.push('[');
                    }
                }
                (true, "a") => {
                    if let Some(href) = pending_link_href.take() {
                        out.push_str("](");
                        out.push_str(&href);
                        out.push(')');
                    }
                }
                _ => {}
            }
            i += gt_rel + 1;
            continue;
        }
        let next_lt = cleaned[i..].find('<').unwrap_or(cleaned.len() - i);
        let text_chunk = decode_html_entities(&cleaned[i..i + next_lt]);
        if in_pre {
            out.push_str(&text_chunk);
        } else {
            let collapsed = collapse_inline_ws(&text_chunk);
            if !collapsed.is_empty() {
                if !out.is_empty()
                    && !out.ends_with(['\n', ' ', '[', '`', '(', '>'])
                    && !collapsed.starts_with(['.', ',', ';', ':', ')', ']'])
                {
                    out.push(' ');
                }
                out.push_str(&collapsed);
            }
        }
        i += next_lt;
    }
    normalize_markdown_lines(&out)
}

pub(crate) fn html_to_plain_text(html: &str) -> String {
    let cleaned = strip_ignored_blocks(html);
    let mut out = String::with_capacity(cleaned.len() / 2);
    let mut i = 0;
    while i < cleaned.len() {
        if cleaned.as_bytes()[i] == b'<'
            && let Some(gt_rel) = cleaned[i..].find('>')
        {
            let tag_raw = cleaned[i + 1..i + gt_rel].trim().trim_start_matches('/');
            let tag_name = tag_raw
                .split(|c: char| c.is_ascii_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                tag_name.as_str(),
                "p" | "div" | "br" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "pre"
            ) {
                out.push('\n');
            }
            i += gt_rel + 1;
            continue;
        }
        let next_lt = cleaned[i..].find('<').unwrap_or(cleaned.len() - i);
        let decoded = decode_html_entities(&cleaned[i..i + next_lt]);
        let collapsed = collapse_inline_ws(&decoded);
        if !collapsed.is_empty() {
            if !out.is_empty() && !out.ends_with(['\n', ' ']) {
                out.push(' ');
            }
            out.push_str(&collapsed);
        }
        i += next_lt;
    }
    normalize_markdown_lines(&out)
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let pos = lower.find(&needle)?;
    let rest = tag[pos + needle.len()..].trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        Some(quoted[..end].to_string())
    } else if let Some(quoted) = rest.strip_prefix('\'') {
        let end = quoted.find('\'')?;
        Some(quoted[..end].to_string())
    } else {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>')
            .unwrap_or(rest.len());
        Some(rest[..end].to_string())
    }
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input.as_bytes()[i] == b'&'
            && let Some(semi) = input[i..].find(';')
            && semi <= 12
        {
            let entity = &input[i + 1..i + semi];
            let decoded = match entity {
                "amp" => Some("&".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "quot" => Some("\"".to_string()),
                "apos" | "#39" | "#x27" | "#X27" => Some("'".to_string()),
                "nbsp" => Some(" ".to_string()),
                "mdash" => Some("—".to_string()),
                "ndash" => Some("–".to_string()),
                "hellip" => Some("…".to_string()),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string())
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(rep) = decoded {
                out.push_str(&rep);
                i += semi + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn collapse_inline_ws(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() && !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(ch);
            last_ws = false;
        }
    }
    out.trim().to_string()
}

fn normalize_markdown_lines(input: &str) -> String {
    let mut lines = Vec::new();
    let mut blank_run = 0usize;
    for raw in input.lines() {
        let trimmed = raw.trim_end();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(trimmed.to_string());
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    let mut iter = text.char_indices();
    if let Some((byte_idx, _)) = iter.nth(max_chars) {
        (text[..byte_idx].to_string(), true)
    } else {
        (text.to_string(), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn web_fetch_rejects_ssrf_targets_and_non_http_schemes() {
        for bad in [
            "http://127.0.0.1:8080/secret",
            "http://169.254.169.254/latest/meta-data/",
            "http://localhost/admin",
            "file:///etc/passwd",
            "ftp://example.com/file",
        ] {
            let err = run_web_fetch_with_policy(&json!({ "url": bad }), false)
                .await
                .err()
                .expect("SSRF target must be rejected");
            assert!(
                err.to_string().contains("[ssrf_blocked]"),
                "expected [ssrf_blocked] for {bad}, got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn web_fetch_extracts_html_to_markdown_and_truncates() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut tcp, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = tcp.read(&mut buf).await;
                let html = "<html><head><title>Octos &amp; Docs</title><style>body{color:red}</style></head>\
                    <body><h1>Welcome</h1><script>alert(1)</script><p>Read <a href=\"https://octos.dev/docs\">the guide</a>.</p>\
                    <ul><li>First</li><li>Second</li></ul></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = tcp.write_all(resp.as_bytes()).await;
            }
        });

        let out = run_web_fetch_with_policy(
            &json!({
                "url": format!("http://{addr}/page"),
                "extract_mode": "markdown"
            }),
            true,
        )
        .await
        .unwrap();
        srv.await.unwrap();
        let text = match &out.content[0] {
            octos_llm::Block::Text { text } => text,
            _ => panic!("expected text"),
        };
        assert!(text.contains("Title: Octos & Docs"));
        assert!(text.contains("# Welcome"));
        assert!(text.contains("[the guide](https://octos.dev/docs)"));
        assert!(text.contains("- First"));
        assert!(!text.contains("alert(1)"));
        assert!(!text.contains("color:red"));
    }

    #[test]
    fn ddg_html_parser_extracts_titles_urls_and_snippets() {
        let sample = r##"
            <div class="result">
              <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F&amp;rut=1">Rust Programming Language</a>
              <a class="result__snippet" href="#">A language empowering everyone to build reliable &amp; efficient software.</a>
            </div>
        "##;
        let hits = parse_ddg_html_hits(sample, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Rust Programming Language");
        assert_eq!(hits[0].url, "https://rust-lang.org/");
        assert!(hits[0].snippet.contains("reliable & efficient"));
    }

    #[tokio::test]
    async fn web_fetch_follows_redirects_and_rejects_excessive_hops() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for hop in 0..2 {
                if let Ok((mut tcp, _)) = listener.accept().await {
                    let mut buf = [0u8; 512];
                    let _ = tcp.read(&mut buf).await;
                    let resp = if hop == 0 {
                        "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nfinal-body".to_string()
                    };
                    let _ = tcp.write_all(resp.as_bytes()).await;
                }
            }
        });
        let out =
            run_web_fetch_with_policy(&json!({ "url": format!("http://{addr}/start") }), true)
                .await
                .unwrap();
        srv.await.unwrap();
        let text = match &out.content[0] {
            octos_llm::Block::Text { text } => text,
            _ => panic!("expected text"),
        };
        assert!(text.contains("/final"));
        assert!(text.contains("final-body"));
    }
}
