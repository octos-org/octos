//! High-precision FTS5 + CJK bigram search, multi-source diversity, and chunk
//! context navigation for Notebook mode (`notebook.v1`).

use std::collections::{HashMap, HashSet};

use eyre::Result;
use octos_ui_protocol::NotebookChunkHit;
use rusqlite::{OptionalExtension, params};

use crate::Store;

/// Page-ordered or citation-centered chunk window returned for Source Verifier & Inspector.
#[derive(Debug, Clone)]
pub struct NotebookSourceChunkWindow {
    pub source_id: String,
    pub source_title: String,
    pub total_chunks: usize,
    pub highlight_chunk_id: Option<String>,
    pub chunks: Vec<NotebookChunkHit>,
}

const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "been", "by", "can", "did", "do", "does", "for",
    "from", "had", "has", "have", "how", "in", "is", "it", "its", "of", "on", "or", "that", "the",
    "their", "these", "this", "those", "to", "was", "were", "what", "when", "where", "which",
    "who", "why", "will", "with", "about", "into", "over", "under", "between", "through",
];

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

/// Augment raw text with space-delimited CJK character bigrams so SQLite FTS5
/// `unicode61` delivers O(log N) BM25 recall on Chinese/Japanese/Korean phrases
/// (e.g. `"本地部署"` matches `"本地化部署"` via `"本地"` + `"部署"`).
pub(crate) fn index_text_for_fts(raw: &str) -> String {
    let mut bigrams = Vec::new();
    let mut run: Vec<char> = Vec::new();
    for ch in raw.chars() {
        if is_cjk(ch) {
            run.push(ch);
        } else if !run.is_empty() {
            push_cjk_bigrams(&run, &mut bigrams);
            run.clear();
        }
    }
    if !run.is_empty() {
        push_cjk_bigrams(&run, &mut bigrams);
    }
    if bigrams.is_empty() {
        raw.to_string()
    } else {
        let mut out = String::with_capacity(raw.len() + 1 + bigrams.len() * 7);
        out.push_str(raw);
        out.push(' ');
        for (idx, bg) in bigrams.iter().enumerate() {
            if idx > 0 {
                out.push(' ');
            }
            out.push_str(bg);
        }
        out
    }
}

fn push_cjk_bigrams(run: &[char], out: &mut Vec<String>) {
    if run.len() == 1 {
        out.push(run[0].to_string());
        return;
    }
    for pair in run.windows(2) {
        let mut s = String::with_capacity(pair[0].len_utf8() + pair[1].len_utf8());
        s.push(pair[0]);
        s.push(pair[1]);
        out.push(s);
    }
}

struct QueryTerms {
    fts_terms: Vec<String>,
    signal_terms: Vec<String>,
    exact_substrings: Vec<String>,
}

fn analyze_query(raw: &str) -> QueryTerms {
    let mut raw_tokens: Vec<String> = Vec::new();
    let mut exact_substrings: Vec<String> = Vec::new();
    let mut current_latin = String::new();
    let mut current_cjk: Vec<char> = Vec::new();

    for piece in raw.split_whitespace() {
        let cleaned = piece.trim_matches(|c: char| {
            !c.is_alphanumeric() && !matches!(c, '$' | '%' | '.' | '-' | '_')
        });
        if cleaned.chars().count() >= 2
            && cleaned
                .chars()
                .any(|c| matches!(c, '$' | '%' | '.' | '-' | '_'))
            && cleaned.chars().any(char::is_alphanumeric)
        {
            exact_substrings.push(cleaned.to_string());
        }
    }

    for ch in raw.chars() {
        if is_cjk(ch) {
            if !current_latin.is_empty() {
                raw_tokens.push(std::mem::take(&mut current_latin));
            }
            current_cjk.push(ch);
        } else if ch.is_alphanumeric() {
            if !current_cjk.is_empty() {
                push_cjk_bigrams(&current_cjk, &mut raw_tokens);
                current_cjk.clear();
            }
            current_latin.push(ch);
        } else {
            if !current_latin.is_empty() {
                raw_tokens.push(std::mem::take(&mut current_latin));
            }
            if !current_cjk.is_empty() {
                push_cjk_bigrams(&current_cjk, &mut raw_tokens);
                current_cjk.clear();
            }
        }
    }
    if !current_latin.is_empty() {
        raw_tokens.push(current_latin);
    }
    if !current_cjk.is_empty() {
        push_cjk_bigrams(&current_cjk, &mut raw_tokens);
    }

    // Deduplicate while preserving order.
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for tok in raw_tokens {
        let key = tok.to_lowercase();
        if seen.insert(key) {
            deduped.push(tok);
        }
    }

    let non_stop: Vec<String> = deduped
        .iter()
        .filter(|tok| {
            let lower = tok.to_lowercase();
            !STOP_WORDS.contains(&lower.as_str())
        })
        .cloned()
        .collect();
    let mut fts_terms = if non_stop.is_empty() {
        deduped
    } else {
        non_stop
    };
    fts_terms.truncate(16);

    let mut signal_terms = exact_substrings.clone();
    signal_terms.extend(fts_terms.iter().cloned());
    signal_terms.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    signal_terms.truncate(12);
    exact_substrings.truncate(6);

    QueryTerms {
        fts_terms,
        signal_terms,
        exact_substrings,
    }
}

fn quote_fts_terms(terms: &[String], op: &str) -> Option<String> {
    if terms.is_empty() {
        return None;
    }
    let quoted: Vec<String> = terms
        .iter()
        .map(|tok| format!("\"{}\"", tok.replace('"', "\"\"")))
        .collect();
    Some(quoted.join(op))
}

fn escape_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn row_to_chunk_hit(
    row: &rusqlite::Row<'_>,
    signal_terms: &[String],
) -> rusqlite::Result<NotebookChunkHit> {
    let chunk_index: i64 = row.get(3)?;
    let page: Option<i64> = row.get(4)?;
    let line_start: Option<i64> = row.get(5)?;
    let line_end: Option<i64> = row.get(6)?;
    let text: String = row.get(8)?;
    let score: f64 = row.get(9)?;
    let snippet = build_excerpt(&text, signal_terms, 130);
    Ok(NotebookChunkHit {
        chunk_id: row.get(0)?,
        source_id: row.get(1)?,
        source_title: row.get(2)?,
        chunk_index: chunk_index.max(0) as u32,
        page: page.and_then(|v| u32::try_from(v).ok()),
        line_start: line_start.and_then(|v| u32::try_from(v).ok()),
        line_end: line_end.and_then(|v| u32::try_from(v).ok()),
        section_heading: row.get(7)?,
        text,
        snippet,
        score,
    })
}

/// Coverage ratio of query signal terms found in `title + section_heading + text`.
fn coverage_boost(hit: &NotebookChunkHit, terms: &[String]) -> f64 {
    if terms.is_empty() {
        return 0.0;
    }
    let haystack = format!(
        "{}\n{}\n{}",
        hit.source_title,
        hit.section_heading.as_deref().unwrap_or(""),
        hit.text
    )
    .to_lowercase();
    let matched = terms
        .iter()
        .filter(|term| haystack.contains(&term.to_lowercase()))
        .count();
    (matched as f64) / (terms.len() as f64)
}

/// Apply mild multi-source diversity so one huge document cannot starve other matching sources.
fn diversify_hits(mut candidates: Vec<NotebookChunkHit>, limit: usize) -> Vec<NotebookChunkHit> {
    candidates.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.chunk_index.cmp(&b.chunk_index))
    });
    let distinct_sources: HashSet<&str> = candidates.iter().map(|h| h.source_id.as_str()).collect();
    if distinct_sources.len() <= 1 || candidates.len() <= limit {
        candidates.truncate(limit);
        return candidates;
    }
    let max_per_source = (limit.div_ceil(distinct_sources.len()) + 1).max(2);
    let mut selected = Vec::with_capacity(limit);
    let mut overflow = Vec::new();
    let mut per_source: HashMap<String, usize> = HashMap::new();
    for hit in candidates {
        let count = per_source.entry(hit.source_id.clone()).or_insert(0);
        if *count < max_per_source && selected.len() < limit {
            *count += 1;
            selected.push(hit);
        } else {
            overflow.push(hit);
        }
    }
    for hit in overflow {
        if selected.len() >= limit {
            break;
        }
        selected.push(hit);
    }
    selected
}

/// Extract a readable excerpt centered on the highest-signal matched term, safe under
/// Unicode case expansion (never indexing `chars` with mismatched lowercase offsets).
pub(crate) fn build_excerpt(text: &str, signal_terms: &[String], radius: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= radius * 2 {
        return text.trim().to_string();
    }
    let mut match_span: Option<(usize, usize)> = None;
    for term in signal_terms {
        if let Some(span) = find_case_insensitive_char_span(&chars, term) {
            match_span = Some(span);
            break;
        }
    }
    let Some((idx, len)) = match_span else {
        let prefix: String = chars.iter().take(radius * 2).collect();
        return format!("{}…", prefix.trim());
    };
    let start = idx.saturating_sub(radius / 2);
    let end = (idx + len + radius).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out.trim().to_string()
}

fn find_case_insensitive_char_span(chars: &[char], needle: &str) -> Option<(usize, usize)> {
    let lower_needle: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if lower_needle.is_empty() {
        return None;
    }
    // Map every lowercased char back to its original index in `chars`.
    let mut lowered = Vec::with_capacity(chars.len());
    let mut orig_idx = Vec::with_capacity(chars.len());
    for (idx, &ch) in chars.iter().enumerate() {
        for lc in ch.to_lowercase() {
            lowered.push(lc);
            orig_idx.push(idx);
        }
    }
    let pos = lowered
        .windows(lower_needle.len())
        .position(|w| w == lower_needle.as_slice())?;
    let start = orig_idx[pos];
    let end_exclusive = orig_idx[pos + lower_needle.len() - 1] + 1;
    Some((start, end_exclusive.saturating_sub(start)))
}

impl Store {
    /// Search indexed chunks strictly within `session_id` and `allowed_source_ids`.
    ///
    /// Uses 2-tier SQLite FTS5 BM25 ranking (`title=2.5, section_heading=1.8, text=1.0`,
    /// with CJK bigrams indexed into FTS5), query-term coverage re-scoring, multi-source
    /// diversity, and a scoped fallback for punctuation-heavy identifiers (`$48.5M`, `Q3-2026`).
    pub fn search_notebook_chunks(
        &self,
        session_id: &str,
        allowed_source_ids: &[String],
        query: &str,
        limit: usize,
    ) -> Result<Vec<NotebookChunkHit>> {
        if allowed_source_ids.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 50);
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.list_notebook_chunks_for_sources(session_id, allowed_source_ids, limit);
        }

        let analyzed = analyze_query(trimmed);
        let conn = self.read_conn();
        let placeholders = vec!["?"; allowed_source_ids.len()].join(", ");
        let candidate_limit = (limit * 3).clamp(15, 120);
        let mut by_chunk: HashMap<String, NotebookChunkHit> = HashMap::new();

        // Columns in `notebook_chunks_fts`:
        // 0: chunk_id (UNINDEXED), 1: source_id (UNINDEXED), 2: session_id (UNINDEXED),
        // 3: title (2.5), 4: section_heading (1.8), 5: text (1.0).
        let fts_sql = format!(
            "SELECT c.id, c.source_id, s.title, c.chunk_index, c.page, c.line_start, c.line_end,
                    c.section_heading, c.text, -bm25(notebook_chunks_fts, 0.0, 0.0, 0.0, 2.5, 1.8, 1.0) AS score
             FROM notebook_chunks_fts
             JOIN notebook_chunks c ON c.id = notebook_chunks_fts.chunk_id
             JOIN notebook_sources s ON s.id = c.source_id
             WHERE notebook_chunks_fts MATCH ?
               AND c.session_id = ?
               AND c.source_id IN ({placeholders})
             ORDER BY score DESC, c.chunk_index ASC
             LIMIT ?"
        );

        // Tier 1: conjunctive AND (when >= 2 terms) for high precision.
        if analyzed.fts_terms.len() >= 2
            && let Some(and_query) = quote_fts_terms(&analyzed.fts_terms, " AND ")
        {
            let mut stmt = conn.prepare(&fts_sql)?;
            let mut values: Vec<rusqlite::types::Value> =
                Vec::with_capacity(allowed_source_ids.len() + 3);
            values.push(and_query.into());
            values.push(session_id.to_string().into());
            for id in allowed_source_ids {
                values.push(id.clone().into());
            }
            values.push((candidate_limit as i64).into());
            let rows = stmt
                .query_map(rusqlite::params_from_iter(values), |row| {
                    row_to_chunk_hit(row, &analyzed.signal_terms)
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for mut hit in rows {
                hit.score += 10.0 + 4.0 * coverage_boost(&hit, &analyzed.signal_terms);
                by_chunk.insert(hit.chunk_id.clone(), hit);
            }
        }

        // Tier 2: disjunctive OR + coverage re-scoring.
        if by_chunk.len() < candidate_limit
            && let Some(or_query) = quote_fts_terms(&analyzed.fts_terms, " OR ")
        {
            let mut stmt = conn.prepare(&fts_sql)?;
            let mut values: Vec<rusqlite::types::Value> =
                Vec::with_capacity(allowed_source_ids.len() + 3);
            values.push(or_query.into());
            values.push(session_id.to_string().into());
            for id in allowed_source_ids {
                values.push(id.clone().into());
            }
            values.push((candidate_limit as i64).into());
            let rows = stmt
                .query_map(rusqlite::params_from_iter(values), |row| {
                    row_to_chunk_hit(row, &analyzed.signal_terms)
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for mut hit in rows {
                hit.score += 4.0 * coverage_boost(&hit, &analyzed.signal_terms);
                by_chunk.entry(hit.chunk_id.clone()).or_insert(hit);
            }
        }

        // Tier 3: exact identifier / punctuation fallback over title + heading + text.
        let fallback_terms: Vec<String> = if !analyzed.exact_substrings.is_empty() {
            analyzed.exact_substrings.clone()
        } else if by_chunk.is_empty() {
            analyzed.signal_terms.iter().take(4).cloned().collect()
        } else {
            Vec::new()
        };
        if !fallback_terms.is_empty() && by_chunk.len() < candidate_limit {
            let like_clauses = vec![
                "(LOWER(s.title) LIKE LOWER(?) ESCAPE '\\' OR LOWER(COALESCE(c.section_heading, '')) LIKE LOWER(?) ESCAPE '\\' OR LOWER(c.text) LIKE LOWER(?) ESCAPE '\\')";
                fallback_terms.len()
            ]
            .join(" OR ");
            let sql = format!(
                "SELECT c.id, c.source_id, s.title, c.chunk_index, c.page, c.line_start, c.line_end,
                        c.section_heading, c.text, 1.0 AS score
                 FROM notebook_chunks c
                 JOIN notebook_sources s ON s.id = c.source_id
                 WHERE c.session_id = ?
                   AND c.source_id IN ({placeholders})
                   AND ({like_clauses})
                 ORDER BY c.chunk_index ASC
                 LIMIT ?"
            );
            let mut values: Vec<rusqlite::types::Value> =
                Vec::with_capacity(allowed_source_ids.len() + fallback_terms.len() * 3 + 2);
            values.push(session_id.to_string().into());
            for id in allowed_source_ids {
                values.push(id.clone().into());
            }
            for term in &fallback_terms {
                let pat = format!("%{}%", escape_like(term));
                values.push(pat.clone().into());
                values.push(pat.clone().into());
                values.push(pat.into());
            }
            values.push((candidate_limit as i64).into());
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(values), |row| {
                    row_to_chunk_hit(row, &analyzed.signal_terms)
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for mut hit in rows {
                let boost = 5.0 * coverage_boost(&hit, &analyzed.signal_terms);
                if let Some(existing) = by_chunk.get_mut(&hit.chunk_id) {
                    existing.score += boost;
                } else {
                    hit.score += boost;
                    by_chunk.insert(hit.chunk_id.clone(), hit);
                }
            }
        }

        let candidates: Vec<NotebookChunkHit> = by_chunk.into_values().collect();
        Ok(diversify_hits(candidates, limit))
    }

    /// Return leading chunks interleaved round-robin across `allowed_source_ids` so broad
    /// summary/comparison queries cover every selected source instead of starving sources 2..N.
    pub fn list_notebook_chunks_for_sources(
        &self,
        session_id: &str,
        allowed_source_ids: &[String],
        limit: usize,
    ) -> Result<Vec<NotebookChunkHit>> {
        if allowed_source_ids.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 50);
        let conn = self.read_conn();
        let placeholders = vec!["?"; allowed_source_ids.len()].join(", ");
        let per_source_cap = limit.div_ceil(allowed_source_ids.len()).max(2) as i64;
        let sql = format!(
            "SELECT c.id, c.source_id, s.title, c.chunk_index, c.page, c.line_start, c.line_end,
                    c.section_heading, c.text, 0.1 AS score
             FROM notebook_chunks c
             JOIN notebook_sources s ON s.id = c.source_id
             WHERE c.session_id = ?
               AND c.source_id IN ({placeholders})
               AND c.chunk_index < ?
             ORDER BY s.created_at_ms ASC, s.id ASC, c.chunk_index ASC"
        );
        let mut values: Vec<rusqlite::types::Value> =
            Vec::with_capacity(allowed_source_ids.len() + 2);
        values.push(session_id.to_string().into());
        for id in allowed_source_ids {
            values.push(id.clone().into());
        }
        values.push(per_source_cap.into());
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), |row| {
                row_to_chunk_hit(row, &[])
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut buckets: Vec<std::collections::VecDeque<NotebookChunkHit>> = Vec::new();
        let mut idx_by_source: HashMap<String, usize> = HashMap::new();
        for hit in rows {
            let bucket_idx = match idx_by_source.get(&hit.source_id) {
                Some(&i) => i,
                None => {
                    let i = buckets.len();
                    idx_by_source.insert(hit.source_id.clone(), i);
                    buckets.push(std::collections::VecDeque::new());
                    i
                }
            };
            buckets[bucket_idx].push_back(hit);
        }

        let mut interleaved = Vec::with_capacity(limit);
        while interleaved.len() < limit {
            let mut progressed = false;
            for bucket in &mut buckets {
                if let Some(hit) = bucket.pop_front() {
                    interleaved.push(hit);
                    progressed = true;
                    if interleaved.len() >= limit {
                        break;
                    }
                }
            }
            if !progressed {
                break;
            }
        }
        Ok(interleaved)
    }

    /// Read chunks for a source either centered on `around_chunk_id` (`±window`) or in
    /// reading order (`offset`, `limit`) for Source Verifier context and Source Inspector.
    pub fn read_notebook_source_chunks(
        &self,
        session_id: &str,
        source_id: Option<&str>,
        around_chunk_id: Option<&str>,
        window: usize,
        offset: usize,
        limit: usize,
    ) -> Result<Option<NotebookSourceChunkWindow>> {
        let conn = self.read_conn();
        let (resolved_source_id, resolved_title, center_index, highlight_chunk_id) =
            if let Some(cid) = around_chunk_id.map(str::trim).filter(|s| !s.is_empty()) {
                let Some((sid, title, cidx)) = conn
                    .query_row(
                        "SELECT c.source_id, s.title, c.chunk_index
                         FROM notebook_chunks c
                         JOIN notebook_sources s ON s.id = c.source_id
                         WHERE c.session_id = ?1 AND c.id = ?2",
                        params![session_id, cid],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, i64>(2)?,
                            ))
                        },
                    )
                    .optional()?
                else {
                    return Ok(None);
                };
                if let Some(req_sid) = source_id.map(str::trim).filter(|s| !s.is_empty())
                    && req_sid != sid
                {
                    return Ok(None);
                }
                (sid, title, Some(cidx.max(0)), Some(cid.to_string()))
            } else if let Some(sid) = source_id.map(str::trim).filter(|s| !s.is_empty()) {
                let Some(title) = conn
                    .query_row(
                        "SELECT title FROM notebook_sources WHERE session_id = ?1 AND id = ?2",
                        params![session_id, sid],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                else {
                    return Ok(None);
                };
                (sid.to_string(), title, None, None)
            } else {
                return Ok(None);
            };

        let total_chunks: i64 = conn.query_row(
            "SELECT COUNT(*) FROM notebook_chunks WHERE session_id = ?1 AND source_id = ?2",
            params![session_id, resolved_source_id],
            |r| r.get(0),
        )?;

        let chunks = if let Some(center) = center_index {
            let w = window.min(5) as i64;
            let start = (center - w).max(0);
            let end = center + w;
            let mut stmt = conn.prepare(
                "SELECT c.id, c.source_id, s.title, c.chunk_index, c.page, c.line_start, c.line_end,
                        c.section_heading, c.text, 1.0 AS score
                 FROM notebook_chunks c
                 JOIN notebook_sources s ON s.id = c.source_id
                 WHERE c.session_id = ?1 AND c.source_id = ?2
                   AND c.chunk_index >= ?3 AND c.chunk_index <= ?4
                 ORDER BY c.chunk_index ASC",
            )?;
            stmt.query_map(params![session_id, resolved_source_id, start, end], |row| {
                row_to_chunk_hit(row, &[])
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let cap = limit.clamp(1, 50) as i64;
            let mut stmt = conn.prepare(
                "SELECT c.id, c.source_id, s.title, c.chunk_index, c.page, c.line_start, c.line_end,
                        c.section_heading, c.text, 1.0 AS score
                 FROM notebook_chunks c
                 JOIN notebook_sources s ON s.id = c.source_id
                 WHERE c.session_id = ?1 AND c.source_id = ?2
                 ORDER BY c.chunk_index ASC
                 LIMIT ?3 OFFSET ?4",
            )?;
            stmt.query_map(
                params![session_id, resolved_source_id, cap, offset as i64],
                |row| row_to_chunk_hit(row, &[]),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
        };

        Ok(Some(NotebookSourceChunkWindow {
            source_id: resolved_source_id,
            source_title: resolved_title,
            total_chunks: total_chunks.max(0) as usize,
            highlight_chunk_id,
            chunks,
        }))
    }
}
