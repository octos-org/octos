//! Shared utility functions.

/// Truncate a string in-place at a UTF-8 safe boundary, appending a suffix.
///
/// Does nothing if `s.len() <= max_len`.
pub fn truncate_utf8(s: &mut String, max_len: usize, suffix: &str) {
    if s.len() <= max_len {
        return;
    }
    let mut limit = max_len;
    while limit > 0 && !s.is_char_boundary(limit) {
        limit -= 1;
    }
    s.truncate(limit);
    s.push_str(suffix);
}

/// Return a truncated copy of `s` at a UTF-8 safe boundary with suffix appended.
///
/// Returns the original string unchanged if `s.len() <= max_len`.
pub fn truncated_utf8(s: &str, max_len: usize, suffix: &str) -> String {
    if s.len() <= max_len {
        return s.to_string();
    }
    let mut limit = max_len;
    while limit > 0 && !s.is_char_boundary(limit) {
        limit -= 1;
    }
    format!("{}{}", &s[..limit], suffix)
}

/// Structured result of a head/tail truncation.
///
/// [`truncate_head_tail`] keeps only [`TruncationReport::content`] and throws
/// the rest away; callers that need to advise the model about the cut use
/// [`truncate_head_tail_report`] and read `omitted_bytes` directly instead of
/// re-deriving it from string lengths (which undercounts by the elision
/// marker's own length).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncationReport {
    /// The (possibly truncated) output. When truncated this embeds the
    /// `\n\n... [N bytes omitted] ...\n\n` elision marker between the kept
    /// head and tail.
    pub content: String,
    /// Whether any input bytes were dropped.
    pub truncated: bool,
    /// Exact number of input bytes dropped between head and tail — the same
    /// `N` printed in the elision marker. `0` when not truncated.
    pub omitted_bytes: usize,
}

/// Truncate output with head/tail split, preserving both ends.
///
/// When `s` exceeds `max_len`, keeps `head_ratio` fraction from the start and
/// the remainder from the end, joined by a separator line showing omitted bytes.
/// Both split points are UTF-8 safe.
///
/// Thin wrapper over [`truncate_head_tail_report`] keeping the legacy
/// `String` surface — one implementation, two surfaces.
pub fn truncate_head_tail(s: &str, max_len: usize, head_ratio: f32) -> String {
    truncate_head_tail_report(s, max_len, head_ratio).content
}

/// [`truncate_head_tail`] returning a structured [`TruncationReport`]
/// instead of a bare `String`.
///
/// The `content` field is byte-identical to what [`truncate_head_tail`]
/// returns for the same inputs; `truncated` and `omitted_bytes` report the
/// exact cut without re-deriving it from string lengths.
pub fn truncate_head_tail_report(s: &str, max_len: usize, head_ratio: f32) -> TruncationReport {
    let total_bytes = s.len();
    let head_ratio = head_ratio.clamp(0.1, 0.9);

    if total_bytes <= max_len {
        return TruncationReport {
            content: s.to_string(),
            truncated: false,
            omitted_bytes: 0,
        };
    }

    // Estimate separator overhead conservatively (handles large omitted counts)
    // "\n\n... [99999 bytes omitted] ...\n\n" is ~40 bytes max
    let sep_overhead = 50;
    let available = max_len.saturating_sub(sep_overhead);
    let head_budget = ((available as f32 * head_ratio) as usize).min(available);
    let tail_budget = available - head_budget;

    // Snap both sides inward. Their combined budget is below the input length.
    let mut head_end = head_budget;
    while head_end > 0 && !s.is_char_boundary(head_end) {
        head_end -= 1;
    }

    let mut tail_start = total_bytes - tail_budget;
    while tail_start < s.len() && !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }

    let omitted = tail_start - head_end;
    let sep = format!("\n\n... [{omitted} bytes omitted] ...\n\n");
    let content = format!("{}{}{}", &s[..head_end], sep, &s[tail_start..]);
    TruncationReport {
        content,
        truncated: true,
        omitted_bytes: omitted,
    }
}

/// Default per-tool output limits (max chars). Tools not listed use the global default.
///
/// High-volume aggregation tools (`search` / `deep_search`) intentionally
/// exceed the 50K default: their JSON payloads bundle dozens of hits in a
/// single call. When their output is middle-elided the
/// LLM mistakes the elision marker for "incomplete results" and retries with
/// drifting arguments — see the `web-1779494658716-mxrxe8` diagnostic and PR
/// `fix/news-fetch-loop-and-detect-recovery`.
///
/// Note on `search` vs `deep_search`: the bundled deep-search skill exposes
/// its runtime tool as `search` (see `app-skills/deep-search/manifest.json`
/// — `"tool_name": "search"`). Execution looks limits up by the runtime tool
/// name, so the 200K budget MUST be keyed on `search` to take effect for the
/// shipping skill. `deep_search` is kept as a defensive alias / contract slot
/// for future variants and any external consumers that key on the contract
/// name rather than the runtime name.
pub fn tool_output_limit(tool_name: &str) -> usize {
    match tool_name {
        "read_file" => 50_000,
        "shell" => 30_000,
        "grep" => 30_000,
        "web_fetch" => 40_000,
        "web_search" => 20_000,
        // `search` is the runtime tool name of the bundled deep-search skill
        // (see `app-skills/deep-search/manifest.json`); `deep_search` is the
        // contract slot kept as a defensive alias for future variants.
        "search" => 200_000,
        "deep_search" => 200_000,
        _ => 50_000, // global default
    }
}

/// Byte budget for the encoded stem before the hash suffix kicks in.
const SAFE_FILENAME_STEM_BYTES: usize = 64;

/// Turn an arbitrary string into a filesystem-safe filename stem.
///
/// - ASCII alphanumerics, `-` and `_` pass through; every other byte is
///   percent-encoded (`%XX` of its UTF-8 bytes), which makes the mapping
///   injective for un-clamped names — distinct inputs can never collide.
/// - Results longer than [`SAFE_FILENAME_STEM_BYTES`] are clamped (never
///   splitting a `%XX` triplet) and suffixed with `-<8 hex>` of the
///   original name's SHA-256, so clamped names stay collision-resistant.
/// - The result never exceeds 80 bytes, contains no path separators or dots,
///   and is never empty.
///
/// Shared naming helper for memory artifacts (staging notes/extractions,
/// backups); callers append their own extension.
pub fn safe_filename(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len());
    for b in name.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' => encoded.push(b as char),
            _ => encoded.push_str(&format!("%{b:02X}")),
        }
    }

    if encoded.is_empty() {
        encoded.push('_');
    }
    if encoded.len() <= SAFE_FILENAME_STEM_BYTES {
        return encoded;
    }

    // Clamp without splitting a %XX triplet: back up while the cut point
    // lands inside one (a '%' at cut-1 or cut-2 started a triplet that
    // extends past the cut).
    let mut cut = SAFE_FILENAME_STEM_BYTES;
    let bytes = encoded.as_bytes();
    while cut > 0 && ((cut >= 1 && bytes[cut - 1] == b'%') || (cut >= 2 && bytes[cut - 2] == b'%'))
    {
        cut -= 1;
    }
    encoded.truncate(cut);

    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(name.as_bytes());
    let mut suffix = String::with_capacity(9);
    suffix.push('-');
    for byte in digest.iter().take(4) {
        suffix.push_str(&format!("{byte:02x}"));
    }
    encoded.push_str(&suffix);
    encoded
}

/// Constant-time byte comparison for auth tokens: the fold always runs over
/// the longer slice with no early exit, so the content never short-circuits
/// the compare (total time still scales with the longer length — the same
/// trade-off the crates.io `constant_time_eq` crate makes). The canonical
/// workspace copy for token compares (#2705, #2736).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len_eq = a.len() ^ b.len();
    let mut result = 0u8;
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        result |= x ^ y;
    }
    result == 0 && len_eq == 0
}
