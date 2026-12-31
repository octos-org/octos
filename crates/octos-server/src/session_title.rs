//! Automatic session naming so sidebar titles reflect the conversation's real
//! subject and intent instead of staying `"New Session"`.
//!
//! Two-stage naming without adding an extra LLM call:
//! 1. On first `turn/start`, derive an immediate concise title from the user's
//!    prompt plus active Notebook sources or attached filenames (catching
//!    referential prompts like `"详细核查事实"` on an uploaded PDF).
//! 2. On `TURN_COMPLETED`, refine from a semantic Markdown heading (`# ...` /
//!    `## ...`) when the assistant opens with one — while never overwriting a
//!    title the user explicitly set via `session/title.set`.

use octos_store::Store;

const MAX_TITLE_CHARS: usize = 44;
const MAX_HEADING_CHARS: usize = 48;

const PLACEHOLDER_TITLES: &[&str] = &[
    "",
    "new session",
    "new chat",
    "untitled",
    "新会话",
    "新对话",
];

const GENERIC_HEADINGS: &[&str] = &[
    "summary",
    "executive summary",
    "overview",
    "conclusion",
    "introduction",
    "answer",
    "response",
    "result",
    "results",
    "tl;dr",
    "tldr",
    "abstract",
    "table of contents",
    "contents",
    "摘要",
    "总结",
    "结论",
    "核心结论",
    "概览",
    "概述",
    "简介",
    "引言",
    "前言",
    "回答",
    "结果",
    "目录",
];

/// Return `true` when `title` is still an unset default placeholder.
pub(crate) fn is_placeholder_title(title: &str) -> bool {
    let norm = title.trim().to_ascii_lowercase();
    PLACEHOLDER_TITLES.iter().any(|p| *p == norm)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut head: String = trimmed.chars().take(keep).collect();
    // Avoid breaking in the middle of an ASCII word when a clean space is nearby.
    if let Some(last_ws) = head.rfind(char::is_whitespace)
        && last_ws >= head.len() / 2
        && head[last_ws..].is_ascii()
    {
        head.truncate(last_ws);
    }
    let clean = head.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, ',' | '，' | '、' | ';' | '；' | ':' | '：' | '-' | '·')
    });
    format!("{clean}…")
}

fn clean_prompt_line(prompt: &str) -> String {
    let first = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```"))
        .unwrap_or("");
    let collapsed = first
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_start_matches(['#', '>', '-', '*', '•', ' '])
        .to_string();
    strip_filler_prefix(&collapsed)
}

fn strip_filler_prefix(text: &str) -> String {
    const CN_PREFIXES: &[&str] = &[
        "请你帮我",
        "请帮我",
        "帮我",
        "麻烦帮我",
        "麻烦你",
        "麻烦",
        "请你",
        "请",
    ];
    for prefix in CN_PREFIXES {
        if let Some(rest) = text.strip_prefix(prefix) {
            let trimmed = rest.trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, '，' | ',' | '：' | ':')
            });
            if trimmed.chars().count() >= 4 {
                return trimmed.to_string();
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    const EN_PREFIXES: &[&str] = &[
        "please help me ",
        "can you help me ",
        "could you please ",
        "could you ",
        "can you ",
        "help me ",
        "please ",
        "i want you to ",
        "i need you to ",
    ];
    for prefix in EN_PREFIXES {
        if lower.starts_with(prefix) && text.len() > prefix.len() {
            let trimmed = text[prefix.len()..].trim();
            if trimmed.chars().count() >= 4 {
                return capitalize_ascii_first(trimmed);
            }
        }
    }
    text.to_string()
}

fn capitalize_ascii_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {
            let mut out = String::with_capacity(text.len());
            out.push(c.to_ascii_uppercase());
            out.push_str(chars.as_str());
            out
        }
        _ => text.to_string(),
    }
}

fn is_opaque_filename_stem(stem: &str) -> bool {
    let trimmed = stem.trim();
    if trimmed.is_empty() {
        return true;
    }
    // Reject hex hashes (MD5/SHA/content-addressed upload names) and UUIDs.
    let stripped: String = trimmed
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .collect();
    if stripped.len() >= 12 && stripped.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    // Reject opaque camera / screenshot / chat-image stems like IMG_1234, WechatIMG99, Screenshot_2026...
    let lower = trimmed.to_ascii_lowercase();
    for prefix in [
        "img_",
        "img-",
        "dsc_",
        "pxl_",
        "wechatimg",
        "wx_camera_",
        "screenshot",
        "screen shot",
        "cleanShot",
        "cleanshot",
        "image",
        "photo",
        "clip",
        "paste",
        "截屏",
        "截图",
    ] {
        if let Some(rest) = lower.strip_prefix(&prefix.to_ascii_lowercase())
            && rest.chars().all(|c| {
                c.is_ascii_digit()
                    || matches!(c, '_' | '-' | ' ' | '.' | ':' | '(' | ')' | 'a'..='f')
            })
        {
            return true;
        }
    }
    false
}

fn clean_document_stem(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    const EXTS: &[&str] = &[
        ".pdf",
        ".docx",
        ".doc",
        ".pptx",
        ".ppt",
        ".xlsx",
        ".xls",
        ".md",
        ".markdown",
        ".txt",
        ".csv",
        ".tsv",
        ".json",
        ".html",
        ".htm",
        ".wav",
        ".mp3",
        ".m4a",
        ".png",
        ".jpg",
        ".jpeg",
        ".webp",
        ".heic",
        ".gif",
    ];
    let lower = base.to_ascii_lowercase();
    let stem = EXTS
        .iter()
        .find_map(|ext| {
            lower
                .ends_with(ext)
                .then(|| &base[..base.len() - ext.len()])
        })
        .unwrap_or(base);
    let normalized = stem.split_whitespace().collect::<Vec<_>>().join(" ");
    if is_opaque_filename_stem(&normalized) {
        return String::new();
    }
    normalized
}

fn prompt_mentions_doc(prompt: &str, doc_stem: &str) -> bool {
    let p_lower = prompt.to_ascii_lowercase();
    let d_lower = doc_stem.to_ascii_lowercase();
    if d_lower.chars().count() >= 3 && p_lower.contains(&d_lower) {
        return true;
    }
    // Check whether any substantial segment (≥ 3 chars) of the document title appears in the prompt.
    for token in d_lower.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ',' | '，'
                    | '。'
                    | '.'
                    | '_'
                    | '-'
                    | ':'
                    | '：'
                    | '《'
                    | '》'
                    | '('
                    | ')'
                    | '（'
                    | '）'
            )
    }) {
        if token.chars().count() >= 3 && p_lower.contains(token) {
            return true;
        }
    }
    false
}

/// Derive an immediate provisional session title on `turn/start` from the user
/// prompt plus active Notebook sources or attached filenames.
pub(crate) fn derive_title_from_turn_start(
    prompt: &str,
    source_titles: &[String],
    attachment_names: &[String],
) -> Option<String> {
    let cleaned_prompt = clean_prompt_line(prompt);
    let primary_doc = source_titles
        .iter()
        .chain(attachment_names.iter())
        .map(|s| clean_document_stem(s))
        .find(|s| !s.is_empty());

    match (cleaned_prompt.is_empty(), primary_doc) {
        (true, Some(doc)) => Some(truncate_chars(&doc, MAX_TITLE_CHARS)),
        (true, None) => None,
        (false, Some(doc)) if !prompt_mentions_doc(&cleaned_prompt, &doc) => {
            let short_doc = truncate_chars(&doc, 22);
            let short_intent = truncate_chars(&cleaned_prompt, 18);
            Some(truncate_chars(
                &format!("{short_doc} · {short_intent}"),
                MAX_TITLE_CHARS,
            ))
        }
        (false, _) => Some(truncate_chars(&cleaned_prompt, MAX_TITLE_CHARS)),
    }
}

/// Sanitize an LLM-generated session title into a single crisp plain-text line.
pub(crate) fn sanitize_llm_session_title(raw: &str) -> Option<String> {
    let first_line = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut cleaned = first_line
        .trim_start_matches(['#', '>', '-', '*', '•', ' '])
        .replace("**", "")
        .replace("__", "")
        .replace('`', "");
    for prefix in [
        "标题：",
        "标题:",
        "主题：",
        "主题:",
        "会话标题：",
        "会话标题:",
        "Title:",
        "title:",
        "Session Title:",
        "Session title:",
    ] {
        if let Some(rest) = cleaned.strip_prefix(prefix) {
            cleaned = rest.trim().to_string();
        }
    }
    cleaned = cleaned
        .trim_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '“' | '”' | '‘' | '’' | '「' | '」' | '《' | '》'
                )
        })
        .trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '。' | '.' | '！' | '!' | '；' | ';' | '：' | ':')
        })
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let count = cleaned.chars().count();
    if count < 3 || is_placeholder_title(&cleaned) || is_opaque_filename_stem(&cleaned) {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    if GENERIC_HEADINGS.iter().any(|g| *g == lower) {
        return None;
    }
    Some(truncate_chars(&cleaned, MAX_HEADING_CHARS))
}

/// Extract a concise semantic title from the opening Markdown heading of an
/// assistant reply (when the assistant leads with a real topic heading rather
/// than generic boilerplate like `"Summary"` or `"结论"`).
pub(crate) fn extract_title_from_assistant_reply(reply: &str) -> Option<String> {
    for line in reply
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(6)
    {
        let heading = line
            .strip_prefix("# ")
            .or_else(|| line.strip_prefix("## "))
            .map(str::trim)?;
        let cleaned = heading
            .trim_end_matches('#')
            .replace("**", "")
            .replace("__", "")
            .replace('`', "")
            .trim()
            .to_string();
        let len = cleaned.chars().count();
        if len < 4 {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        if GENERIC_HEADINGS.iter().any(|g| *g == lower) {
            continue;
        }
        return Some(truncate_chars(&cleaned, MAX_HEADING_CHARS));
    }
    None
}

/// Backfill any existing sessions still carrying a placeholder title (such as
/// `"New Session"`) using their persisted first turn and notebook sources,
/// without modifying `updated_at_ms`.
pub(crate) fn backfill_placeholder_titles(store: &Store) -> usize {
    let Ok(sessions) = store.list_sessions(None, None, None, 500, 0) else {
        return 0;
    };
    let mut updated = 0usize;
    for sess in sessions {
        if !is_placeholder_title(&sess.title) || sess.message_count == 0 {
            continue;
        }
        let Ok(messages) = store.list_active_branch_messages(&sess.session_id) else {
            continue;
        };
        let first_assistant = messages
            .iter()
            .find(|m| m.role == "assistant" && !m.content.trim().is_empty())
            .map(|m| m.content.as_str());
        let first_user = messages
            .iter()
            .find(|m| m.role == "user" && !m.content.trim().is_empty())
            .map(|m| m.content.as_str());
        let source_titles: Vec<String> = store
            .list_notebook_sources(&sess.session_id)
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.title)
            .collect();

        let derived = first_assistant
            .and_then(extract_title_from_assistant_reply)
            .or_else(|| {
                first_user.and_then(|u| derive_title_from_turn_start(u, &source_titles, &[]))
            });
        if let Some(title) = derived
            && store
                .update_session_title_preserving_time(&sess.session_id, &title)
                .unwrap_or(false)
        {
            updated += 1;
        }
    }
    updated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_detection_handles_default_titles() {
        assert!(is_placeholder_title("New Session"));
        assert!(is_placeholder_title("  new chat  "));
        assert!(is_placeholder_title(""));
        assert!(!is_placeholder_title("潘张欣离岸信托个税核查"));
    }

    #[test]
    fn turn_start_combines_document_subject_with_referential_prompt() {
        let title = derive_title_from_turn_start(
            "详细核查事实，不偏不倚，事实论证，是逃税吗",
            &["真要这样，吓死潘张欣，拒不交税，后果来了.pdf".into()],
            &[],
        )
        .unwrap();
        assert!(title.contains("真要这样，吓死潘张欣"));
        assert!(title.contains("详细核查事实"));
        assert!(title.chars().count() <= MAX_TITLE_CHARS);
    }

    #[test]
    fn turn_start_strips_conversational_filler() {
        assert_eq!(
            derive_title_from_turn_start("Please help me fix OASP max output tokens", &[], &[])
                .as_deref(),
            Some("Fix OASP max output tokens")
        );
        assert_eq!(
            derive_title_from_turn_start("请帮我分析英伟达 2027 年数据中心营收", &[], &[])
                .as_deref(),
            Some("分析英伟达 2027 年数据中心营收")
        );
    }

    #[test]
    fn assistant_reply_heading_refines_topic_and_rejects_generic_headers() {
        let report = "# 潘张欣离岸信托个税事件：事实核查与不偏不倚的判断\n\n**核实对象**：...";
        assert_eq!(
            extract_title_from_assistant_reply(report).as_deref(),
            Some("潘张欣离岸信托个税事件：事实核查与不偏不倚的判断")
        );
        assert_eq!(
            extract_title_from_assistant_reply("# Summary\n\nHere are the details."),
            None
        );
        assert_eq!(
            extract_title_from_assistant_reply("## 核心结论\n\n1. ..."),
            None
        );
    }

    #[test]
    fn opaque_hash_filenames_are_ignored_in_provisional_titles() {
        let title = derive_title_from_turn_start(
            "对这个内容做深度的事实查证和分析",
            &[],
            &["b90293f9567e74f193932267ed6ad47d.jpg".into()],
        )
        .unwrap();
        assert!(!title.contains("b90293f9"));
        assert_eq!(title, "对这个内容做深度的事实查证和分析");
    }

    #[test]
    fn sanitize_llm_title_strips_decorations_and_rejects_boilerplate() {
        assert_eq!(
            sanitize_llm_session_title("标题：「OpenAI 722篇数学手稿事实核查。」\n多余说明")
                .as_deref(),
            Some("OpenAI 722篇数学手稿事实核查")
        );
        assert_eq!(
            sanitize_llm_session_title("\"Nvidia 2027 Datacenter Revenue Analysis.\"").as_deref(),
            Some("Nvidia 2027 Datacenter Revenue Analysis")
        );
        assert_eq!(sanitize_llm_session_title("Summary"), None);
        assert_eq!(sanitize_llm_session_title("New Session"), None);
    }
}
