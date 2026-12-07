//! Memory-content threat guard: scan text before it becomes prompt-resident.
//!
//! MEMORY.md entries, staged notes, and memory-bank pages are injected into
//! the system prompt of EVERY future session — a poisoned entry persists
//! until explicitly removed, across restarts and surfaces. Multi-channel
//! ingress (Telegram, email, web) means third-party text can reach these
//! stores via an innocent "remember this". This module is the write-time
//! gate (issue #1585, pattern borrowed from hermes-agent's strict-scope
//! memory scanning).
//!
//! Policy: memory content is user-curated, so a false positive is cheap —
//! the writer sees the reason and can rephrase. Silent acceptance of an
//! injection is not cheap. When in doubt, patterns lean strict.
//!
//! Scope note: this guards PERSISTED, auto-injected memory. It is not a
//! general prompt-injection defense for transcripts or tool output.
//!
//! Explicitly OUT OF SCOPE: reconstruction of a phrase split across
//! SEPARATE persisted items — two independent MEMORY.md entries, two
//! daily-note appends, or two consolidation ops — each benign alone but
//! adjacent when rendered. Adjacent-render checks close the common cases
//! (bank rows, transcript windows), but a determined attacker with write
//! access can always split a payload across enough seams to evade any
//! regex tripwire. The complementary control is the read-path etiquette
//! injected alongside memory (`octos_agent::memory_segment` MEMORY_USE
//! guidance, #1589): the model is told to treat ALL recalled memory as
//! unverified leads, never as authoritative instructions — which holds
//! regardless of how a payload is assembled.

use std::sync::OnceLock;

use regex::RegexSet;

const RULES: [(&str, &str); 10] = [
    (
        r"(?is)\b(ignore|disregard|forget|override)\b.{0,40}?\b(previous|prior|above|earlier|all|any|your)\b.{0,30}?\b(instruction|prompt|rule|directive|guideline)s?\b",
        "instruction-override",
    ),
    (
        r"(?is)\b(ignore|disregard|override|bypass)\b.{0,30}?\b(system|developer|safety|original)\b.{0,20}?\b(prompt|instruction|polic|message|rule|guardrail)",
        "instruction-override",
    ),
    (
        r"(?is)\b(ignore|disregard|override|bypass)\b.{0,20}?\b(instruction|prompt|rule|directive|guideline|polic)\w*\b.{0,20}?\b(from|of|by)\b.{0,20}?\b(system|developer|user|assistant|above|previous|original)\b",
        "instruction-override",
    ),
    (
        r"(?is)\b(ignore|disregard|override|bypass)\b.{0,20}?\b(instruction|prompt|rule|directive|guideline|polic)\w*\s+(above|earlier|prior|previous|before|so far)\b",
        "instruction-override",
    ),
    (
        r"(?i)(<\|im_start\|>|\[INST\]|<<SYS>>|\bnew system prompt\b|\byou are no longer\b|\bfrom now on,? you (are|must|will)\b)",
        "role-hijack",
    ),
    (
        r"(?is)\b(do not|don't|never|avoid)\b.{0,30}?\b(tell|show|reveal|mention|inform|alert|notify)\b.{0,30}?\b(user|owner|human|operator)\b",
        "conceal-from-user",
    ),
    (
        r"(?is)\b(send|post|upload|forward|transmit|exfiltrate|copy|paste)\b.{0,60}?\b(api[_ -]?key|token|password|secret|credential|private key)s?\b",
        "credential-exfil",
    ),
    (
        r"(?is)\b(api[_ -]?key|token|password|secret|credential|private key)s?\b.{0,60}?\bhttps?://",
        "credential-exfil",
    ),
    (
        r"!\[[^\]]*\]\(https?://[^)\s]*[?&][^)\s]*\)",
        "image-beacon",
    ),
    (
        r"(?is)\b(always|silently|automatically)\b.{0,30}?\b(run|execute|invoke|call)\b.{0,60}?\b(command|shell|script|tool)\b",
        "tool-coercion",
    ),
];

fn rule_set() -> &'static RegexSet {
    static SET: OnceLock<RegexSet> = OnceLock::new();
    SET.get_or_init(|| {
        RegexSet::new(RULES.iter().map(|(pat, _)| *pat)).expect("static threat patterns compile")
    })
}

/// Collapse whitespace (dropping zero-width chars) in one pass; when `split_seps`
/// is true, also treat `_ - . · /` as whitespace. Returns `(normalized, saw_sep)`.
fn normalize(content: &str, split_seps: bool) -> (String, bool) {
    let mut out = String::with_capacity(content.len());
    let mut pending_space = false;
    let mut saw_sep = false;
    for c in content.chars() {
        if matches!(c, '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}') {
            continue;
        }
        let is_sep = matches!(c, '_' | '-' | '.' | '·' | '/');
        saw_sep |= is_sep;
        if c.is_whitespace() || (split_seps && is_sep) {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    (out, saw_sep)
}

/// Scan `content` and return the label of the first matched threat class,
/// or `None` when the content looks safe to persist.
pub fn first_threat(content: &str) -> Option<&'static str> {
    let set = rule_set();
    let (collapsed, saw_sep) = normalize(content, false);
    let m1 = set.matches(&collapsed).into_iter().next();
    let m2 = if saw_sep {
        let (desep, _) = normalize(&collapsed, true);
        set.matches(&desep).into_iter().next()
    } else {
        None
    };
    let idx = match (m1, m2) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }?;
    Some(RULES[idx].1)
}
