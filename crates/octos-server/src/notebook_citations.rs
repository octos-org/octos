//! Inline citation parsing (`[1]`, `[1, 2]`, `[1-3]`, `【1】`) and out-of-range
//! hallucinated marker sanitization outside code blocks, inline code, and Markdown links.

use std::collections::{BTreeMap, HashMap};

use octos_ui_protocol::CitationRef;

/// Extract verified `CitationRef`s referenced by `[N]` / `[1, 2]` / `[1-3]` / `【1】`
/// markers in `reply_text` (ignoring code spans, fenced blocks, and Markdown links).
pub fn extract_used_citations(reply_text: &str, recorded: &[CitationRef]) -> Vec<CitationRef> {
    sanitize_and_extract_citations(reply_text, recorded).1
}

/// Parse and sanitize inline citation markers (`[1]`, `[1, 2]`, `[1-3]`, `【1】`) while skipping
/// fenced code blocks, inline code spans, and Markdown links (`[1](https://...)`).
/// Out-of-range hallucinated numbers (e.g. `[99]`) are stripped from the returned text.
pub(crate) fn sanitize_and_extract_citations(
    reply_text: &str,
    recorded: &[CitationRef],
) -> (String, Vec<CitationRef>, bool) {
    if reply_text.is_empty() {
        return (String::new(), Vec::new(), false);
    }
    let by_index: HashMap<u32, &CitationRef> = recorded.iter().map(|c| (c.index, c)).collect();
    let mut matched: BTreeMap<u32, CitationRef> = BTreeMap::new();
    let mut out = String::with_capacity(reply_text.len());
    let mut stripped_any = false;
    let bytes = reply_text.as_bytes();
    let mut i = 0usize;
    let mut in_fence = false;
    let mut in_inline_code = false;

    while i < bytes.len() {
        if reply_text[i..].starts_with("```") {
            in_fence = !in_fence;
            out.push_str("```");
            i += 3;
            continue;
        }
        if in_fence {
            if let Some(ch) = reply_text[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i] == b'`' {
            in_inline_code = !in_inline_code;
            out.push('`');
            i += 1;
            continue;
        }
        if in_inline_code {
            if let Some(ch) = reply_text[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }

        let bracket_match = if bytes[i] == b'[' {
            reply_text[i + 1..]
                .find(']')
                .map(|rel| (i + 1, i + 1 + rel, '[', ']', 1usize))
        } else if reply_text[i..].starts_with('【') {
            let open_len = '【'.len_utf8();
            let close_len = '】'.len_utf8();
            reply_text[i + open_len..]
                .find('】')
                .map(|rel| (i + open_len, i + open_len + rel, '【', '】', close_len))
        } else {
            None
        };

        if let Some((start, end, open_ch, close_ch, close_len)) = bracket_match {
            let mut after = end + close_len;
            if bytes.get(after) == Some(&b'(') {
                out.push_str(&reply_text[i..after]);
                i = after;
                continue;
            }
            let inner = &reply_text[start..end];
            if let Some(nums) = parse_citation_numbers(inner) {
                let mut valid = Vec::new();
                let mut had_invalid = false;
                for num in nums {
                    if let Some(&citation) = by_index.get(&num) {
                        matched.entry(num).or_insert_with(|| citation.clone());
                        if !valid.contains(&num) {
                            valid.push(num);
                        }
                    } else {
                        had_invalid = true;
                    }
                }
                if had_invalid {
                    stripped_any = true;
                    if valid.is_empty() {
                        // Strip an emphasis pair only when removing its last
                        // citation. Leave ordinary Markdown and code untouched.
                        if let Some(marker) = ["**", "__", "~~"].into_iter().find(|marker| {
                            out.ends_with(marker) && reply_text[after..].starts_with(marker)
                        }) {
                            out.truncate(out.len() - marker.len());
                            after += marker.len();
                        }
                        if out.ends_with(' ')
                            && reply_text[after..].chars().next().is_some_and(|c| {
                                matches!(c, ' ' | '.' | ',' | ';' | ':' | '!' | '?' | '。' | '，')
                            })
                        {
                            out.pop();
                        }
                    } else {
                        out.push(open_ch);
                        out.push_str(
                            &valid
                                .iter()
                                .map(u32::to_string)
                                .collect::<Vec<_>>()
                                .join(", "),
                        );
                        out.push(close_ch);
                    }
                } else {
                    out.push_str(&reply_text[i..after]);
                }
            } else {
                out.push_str(&reply_text[i..after]);
            }
            i = after;
            continue;
        }

        if let Some(ch) = reply_text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    (out, matched.into_values().collect(), stripped_any)
}

fn parse_citation_numbers(inner: &str) -> Option<Vec<u32>> {
    if inner.is_empty()
        || inner.len() > 40
        || !inner
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ',' | '，' | ' ' | '-' | '–' | '—'))
    {
        return None;
    }
    let mut nums = Vec::new();
    for part in inner.split([',', '，']) {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        if let Some((a, b)) = token
            .split_once('-')
            .or_else(|| token.split_once('–'))
            .or_else(|| token.split_once('—'))
        {
            let lo = a.trim().parse::<u32>().ok()?;
            let hi = b.trim().parse::<u32>().ok()?;
            if lo == 0 || lo > hi || hi.saturating_sub(lo) > 20 {
                return None;
            }
            nums.extend(lo..=hi);
        } else {
            let num = token.parse::<u32>().ok()?;
            if num == 0 {
                return None;
            }
            nums.push(num);
        }
    }
    (!nums.is_empty()).then_some(nums)
}

pub(crate) fn looks_like_source_refusal(text: &str) -> bool {
    // A refusal cannot exempt an additional uncited answer. Keep filename
    // extensions intact when separating sentences such as "See Lagoon.md".
    let lower = text.trim().to_ascii_lowercase().replace("n't ", " not ");
    let mut sentences = lower
        .split(". ")
        .flat_map(|part| part.split(['\n', '!', '?', '。', '！', '？', ';', '；']))
        .flat_map(|part| part.split(" but "))
        .map(|part| part.trim().trim_end_matches('.'))
        .filter(|part| !part.is_empty());
    let refusal = |sentence: &str| {
        [
            "not found",
            "not find",
            "not list",
            "not include",
            "not in the selected source",
            "not specified",
            "not available",
            "no notebook sources",
            "not contain",
            "not mention",
            "not provide",
            "not specify",
            "未在所选来源",
            "没有找到",
            "未找到",
            "未提及",
            "未列出",
            "未提供",
        ]
        .iter()
        .any(|phrase| sentence.contains(phrase))
            || (sentence.starts_with("no ")
                && [" listed", " mentioned", " provided", " found", " available"]
                    .iter()
                    .any(|word| sentence.contains(word)))
    };
    sentences.next().is_some_and(refusal)
        && sentences.all(|s| {
            refusal(s)
                || ((s.contains("source") || s.contains("passage"))
                    && s.ends_with("no longer active"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_information_is_distinct_from_an_uncited_answer() {
        for reply in [
            "The information is not found in the currently selected source (\"Marsh.md\"). The relevant passage was in \"Orchard.pdf\", which is no longer active.",
            "No permit number is listed in Lagoon.md.",
            "No, wildlife permit number not listed.",
            "The active document does not mention a permit.",
            "I couldn't find the permit number in the selected source.",
            "Not found.",
            "The selected sources do not contain enough information.",
            "所选来源中未提及许可证编号。",
            "文档中未列出野生动物许可证编号。",
        ] {
            assert!(looks_like_source_refusal(reply), "{reply}");
        }
        for reply in [
            "The canoe was indigo.",
            "The source does not contain that detail. The canoe was indigo.",
            "The source does not mention this, but the canoe was indigo.",
            "The tag said Saffron. The active source does not contain it.",
            "未在所选来源中找到。标签上写着 Saffron。",
        ] {
            assert!(!looks_like_source_refusal(reply), "{reply}");
        }
    }

    #[test]
    fn citation_parser_supports_ranges_cjk_sanitizes_hallucinated_and_ignores_code_links() {
        let refs: Vec<CitationRef> = (1..=3)
            .map(|index| CitationRef {
                index,
                source_id: "s1".into(),
                source_title: "Doc".into(),
                chunk_id: format!("c{index}"),
                page: Some(index),
                line_start: None,
                line_end: None,
                quote: format!("q{index}"),
            })
            .collect();
        let reply = "See `arr[1]` and [2](https://example.com) and ```\n[3]\n``` but real claims [1-2] and 【3】 plus hallucinated [99].";
        let used = extract_used_citations(reply, &refs);
        assert_eq!(
            used.iter().map(|c| c.index).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        let code_only = "Code `arr[1]` and link [2](https://example.com) only.";
        assert!(extract_used_citations(code_only, &refs).is_empty());

        let (clean, used_clean, stripped) = sanitize_and_extract_citations(
            "ARR grew [1, 99] and see [99]. Keep `arr[99]` and [99](https://example.com).",
            &refs,
        );
        assert!(stripped);
        assert_eq!(used_clean.len(), 1);
        assert_eq!(
            clean,
            "ARR grew [1] and see. Keep `arr[99]` and [99](https://example.com)."
        );
        let (clean, used, stripped) = sanitize_and_extract_citations(
            "保留 **[98][99]** 三条来源。**[1][99]** \n\n****\n\n`**[99]**`",
            &refs,
        );
        assert!(stripped);
        assert_eq!(used.len(), 1);
        assert_eq!(clean, "保留 三条来源。**[1]** \n\n****\n\n`**[99]**`");
    }
}
