//! Text chunking (heading carry, Markdown table header repetition, line overlap),
//! CJK-aware word counting, and HTML-to-text normalization for Notebook ingestion.

use octos_store::NewNotebookChunk;

pub(crate) const MAX_CHUNKS_PER_SOURCE: usize = 2_000;
const TARGET_CHUNK_CHARS: usize = 1_400;
const CHUNK_OVERLAP_CHARS: usize = 160;

/// Split plain text or Markdown into line-bounded chunks with Markdown heading carry,
/// table-header repetition across chunk splits, and line-aligned overlap.
pub fn chunk_plain_text(
    text: &str,
    page: Option<u32>,
    start_chunk_index: u32,
) -> Vec<NewNotebookChunk> {
    chunk_plain_text_with_heading(text, page, start_chunk_index, None).0
}

pub(crate) fn chunk_plain_text_with_heading(
    text: &str,
    page: Option<u32>,
    start_chunk_index: u32,
    initial_heading: Option<String>,
) -> (Vec<NewNotebookChunk>, Option<String>) {
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut chunks = Vec::new();
    let mut next_index = start_chunk_index;
    let mut current_heading: Option<String> = initial_heading;
    let mut active_table_header: Option<(String, String)> = None;
    let mut buf_lines: Vec<(u32, String)> = Vec::new();
    let mut buf_chars = 0usize;

    let flush_chunk = |chunks: &mut Vec<NewNotebookChunk>,
                       next_index: &mut u32,
                       buf_lines: &mut Vec<(u32, String)>,
                       buf_chars: &mut usize,
                       heading: &Option<String>,
                       keep_overlap: bool,
                       table_header: &Option<(String, String)>| {
        let joined: String = buf_lines
            .iter()
            .map(|(_, l)| l.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let trimmed = joined.trim();
        if !trimmed.is_empty() && chunks.len() < MAX_CHUNKS_PER_SOURCE {
            let line_start = buf_lines
                .iter()
                .find(|(_, l)| !l.trim().is_empty())
                .map(|(n, _)| *n);
            let line_end = buf_lines.last().map(|(n, _)| *n);
            chunks.push(NewNotebookChunk {
                chunk_index: *next_index,
                page,
                line_start,
                line_end,
                section_heading: heading.clone(),
                text: trimmed.to_string(),
            });
            *next_index = next_index.saturating_add(1);
        }
        if keep_overlap && !buf_lines.is_empty() {
            if let Some((hdr, sep)) = table_header {
                let first_no = buf_lines.last().map(|(n, _)| *n).unwrap_or(1);
                buf_lines.clear();
                buf_lines.push((first_no, hdr.clone()));
                buf_lines.push((first_no, sep.clone()));
                *buf_chars = hdr.chars().count() + sep.chars().count() + 2;
                return;
            }
            let mut tail = Vec::new();
            let mut tail_chars = 0usize;
            for item in buf_lines.iter().rev() {
                let len = item.1.chars().count() + 1;
                if tail_chars + len > CHUNK_OVERLAP_CHARS && !tail.is_empty() {
                    break;
                }
                tail.push(item.clone());
                tail_chars += len;
            }
            tail.reverse();
            *buf_lines = tail;
            *buf_chars = tail_chars;
        } else {
            buf_lines.clear();
            *buf_chars = 0;
        }
    };

    for (idx, line) in lines.iter().enumerate() {
        let line_no = (idx + 1) as u32;
        let trimmed = line.trim();

        // Track active Markdown table header (`| a | b |` followed by `| --- | --- |`).
        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            if let Some(next_line) = lines.get(idx + 1).map(|l| l.trim())
                && is_markdown_table_sep(next_line)
            {
                active_table_header = Some(((*line).to_string(), next_line.to_string()));
            }
        } else if !trimmed.is_empty() {
            active_table_header = None;
        }

        if let Some(heading) = parse_markdown_heading(trimmed) {
            if !buf_lines.is_empty() {
                flush_chunk(
                    &mut chunks,
                    &mut next_index,
                    &mut buf_lines,
                    &mut buf_chars,
                    &current_heading,
                    false,
                    &None,
                );
            }
            current_heading = Some(heading);
        }

        let line_chars = line.chars().count();
        if line_chars > TARGET_CHUNK_CHARS {
            flush_chunk(
                &mut chunks,
                &mut next_index,
                &mut buf_lines,
                &mut buf_chars,
                &current_heading,
                false,
                &None,
            );
            let chars: Vec<char> = line.chars().collect();
            for piece in chars.chunks(TARGET_CHUNK_CHARS) {
                if chunks.len() >= MAX_CHUNKS_PER_SOURCE {
                    break;
                }
                let text_piece: String = piece.iter().collect();
                let clean = text_piece.trim();
                if !clean.is_empty() {
                    chunks.push(NewNotebookChunk {
                        chunk_index: next_index,
                        page,
                        line_start: Some(line_no),
                        line_end: Some(line_no),
                        section_heading: current_heading.clone(),
                        text: clean.to_string(),
                    });
                    next_index = next_index.saturating_add(1);
                }
            }
            continue;
        }

        if !buf_lines.is_empty() && buf_chars + line_chars + 1 > TARGET_CHUNK_CHARS {
            flush_chunk(
                &mut chunks,
                &mut next_index,
                &mut buf_lines,
                &mut buf_chars,
                &current_heading,
                true,
                &active_table_header,
            );
        }
        buf_lines.push((line_no, (*line).to_string()));
        buf_chars += line_chars + 1;
    }

    flush_chunk(
        &mut chunks,
        &mut next_index,
        &mut buf_lines,
        &mut buf_chars,
        &current_heading,
        false,
        &None,
    );
    (chunks, current_heading)
}

fn is_markdown_table_sep(line: &str) -> bool {
    line.starts_with('|')
        && line.contains("---")
        && line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn parse_markdown_heading(line: &str) -> Option<String> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = line[hashes..].trim();
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    None
}

pub fn count_words(text: &str) -> usize {
    let mut words = 0usize;
    let mut in_latin_word = false;
    for ch in text.chars() {
        if is_cjk(ch) {
            if in_latin_word {
                words += 1;
                in_latin_word = false;
            }
            words += 1;
        } else if ch.is_alphanumeric() {
            in_latin_word = true;
        } else if in_latin_word {
            words += 1;
            in_latin_word = false;
        }
    }
    if in_latin_word {
        words += 1;
    }
    words
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

pub(crate) fn derive_title_from_text(text: &str) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Untitled Note")
        .trim_start_matches('#')
        .trim();
    let chars: Vec<char> = first_line.chars().take(60).collect();
    if chars.is_empty() {
        "Untitled Note".into()
    } else {
        chars.into_iter().collect()
    }
}

pub(crate) fn guess_mime(ext: &str) -> &'static str {
    match ext {
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "json" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "pdf" => "application/pdf",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "text/plain",
    }
}

pub(crate) fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after_open = html[start..].find('>')? + start + 1;
    let end = lower[after_open..].find("</title>")? + after_open;
    let raw = html[after_open..end].trim();
    let decoded = decode_html_entities(raw);
    let clean: String = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    (!clean.is_empty()).then_some(clean)
}

/// Remove HTML comments, `<script>`/`<style>`/`<svg>`/`<noscript>` blocks, and HTML tags
/// (case-insensitively) into clean plain text with full named & numeric entity decoding.
pub fn strip_html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut in_tag = false;
    let mut skip_tag: Option<&'static str> = None;

    while i < bytes.len() {
        if let Some(close_name) = skip_tag {
            let needle = format!("</{close_name}");
            let nb = needle.as_bytes();
            if bytes[i..].len() >= nb.len()
                && bytes[i..i + nb.len()].eq_ignore_ascii_case(nb)
                && let Some(gt) = html[i..].find('>')
            {
                i += gt + 1;
                skip_tag = None;
                continue;
            }
            if let Some(ch) = html[i..].chars().next() {
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        if html[i..].starts_with("<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i += 4 + end + 3;
            } else {
                break;
            }
            continue;
        }
        if bytes[i] == b'<' {
            in_tag = true;
            let rest = &html[i + 1..];
            let lower_head: String = rest
                .chars()
                .take(10)
                .collect::<String>()
                .to_ascii_lowercase();
            if lower_head.starts_with("script") {
                skip_tag = Some("script");
            } else if lower_head.starts_with("style") {
                skip_tag = Some("style");
            } else if lower_head.starts_with("svg") {
                skip_tag = Some("svg");
            } else if lower_head.starts_with("noscript") {
                skip_tag = Some("noscript");
            } else if lower_head.starts_with("br")
                || lower_head.starts_with("p>")
                || lower_head.starts_with("p ")
                || lower_head.starts_with("/p>")
                || lower_head.starts_with("/div>")
                || lower_head.starts_with("/li>")
                || lower_head.starts_with("/tr>")
                || lower_head.starts_with("/h")
            {
                out.push('\n');
            }
            i += 1;
            continue;
        }
        if in_tag {
            if bytes[i] == b'>' {
                in_tag = false;
                i += 1;
            } else if let Some(ch) = html[i..].chars().next() {
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        if let Some(ch) = html[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    let decoded = decode_html_entities(&out);
    decoded
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn decode_html_entities(s: &str) -> String {
    let basic = s
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&rsquo;", "’")
        .replace("&lsquo;", "‘")
        .replace("&ldquo;", "“")
        .replace("&rdquo;", "”");
    if !basic.contains("&#") {
        return basic;
    }
    let mut out = String::with_capacity(basic.len());
    let mut pos = 0usize;
    while let Some(rel) = basic[pos..].find("&#") {
        out.push_str(&basic[pos..pos + rel]);
        let start = pos + rel;
        if let Some(semi) = basic[start..].find(';')
            && semi <= 10
        {
            let body = &basic[start + 2..start + semi];
            let cp = if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                body.parse::<u32>().ok()
            };
            if let Some(ch) = cp.and_then(char::from_u32) {
                out.push(ch);
                pos = start + semi + 1;
                continue;
            }
        }
        out.push_str("&#");
        pos = start + 2;
    }
    out.push_str(&basic[pos..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notebook_office::{format_delimited_as_markdown_table, looks_like_binary};

    #[test]
    fn chunking_preserves_headings_tables_and_pages() {
        let md = "# Intro\nFirst paragraph.\n\n## Financials\nARR reached $48M.\nGrowth was 62%.";
        let chunks = chunk_plain_text(md, None, 0);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].section_heading.as_deref(), Some("Intro"));
        assert_eq!(chunks[1].section_heading.as_deref(), Some("Financials"));

        let csv_md = format_delimited_as_markdown_table("Region,ARR\nUS,$30M\nEU,$18M", ',');
        assert!(csv_md.contains("| Region | ARR |"));
        assert!(csv_md.contains("| US | $30M |"));
        assert!(looks_like_binary(&[0x89, b'P', b'N', b'G', 0, 1, 2]));
        assert!(!looks_like_binary(b"Hello enterprise notebook\n"));
    }

    #[test]
    fn html_stripping_handles_comments_svg_uppercase_utf8_and_numeric_entities() {
        let html = "<html><head><title>Q3 &#x2014; Brief</title><meta name=\"desc\" content=\"中文标题与属性\" /><script>var msg = \"中国税务公告\";</script><style>/* 样式中文 */ body{}</style></head><body><!-- 中文注释 secret --><svg>图标中文</svg><DIV>Alpha &#8217;26 中文正文</DIV><TR>Beta</TR></body></html>";
        assert_eq!(extract_html_title(html).as_deref(), Some("Q3 — Brief"));
        let text = strip_html_to_text(html);
        assert!(text.contains("Alpha ’26 中文正文"));
        assert!(text.contains("Beta"));
        assert!(!text.contains("secret"));
        assert!(!text.contains("中国税务公告"));
        assert!(!text.contains("图标中文"));
    }
}
