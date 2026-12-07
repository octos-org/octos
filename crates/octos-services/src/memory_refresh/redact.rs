//! Secret-shaped string redaction for extraction inputs.
//!
//! Session transcripts leave the process when the extraction model is
//! remote, so anything that looks like a credential is masked BEFORE the
//! call. Heuristic by design: prefer over-masking noise to leaking a key.

/// Redact secret-shaped substrings, replacing each with `[redacted]`.
///
/// Catches: common key prefixes (`sk-`, `ghp_`, `xoxb-`, `AKIA…`),
/// `Bearer <token>`, `KEY=value` / `TOKEN: value` assignments, and long
/// unbroken base64/hex runs (32+ chars with at least one digit).
pub(crate) fn redact_secrets(text: &str) -> String {
    // Delegate known key prefixes, PEM blocks, JWTs, URL credentials, and
    // header patterns to the canonical workspace redactor first, normalizing
    // its marker to `[redacted]`, then apply extraction-specific masking for
    // generic `KEY=value` assignments and 32+ char high-entropy runs.
    let canonical = octos_core::secret_redaction::redact_secrets_in_text(text)
        .replace("[REDACTED]", "[redacted]");
    let mut out = String::with_capacity(canonical.len());
    for line in canonical.split_inclusive('\n') {
        redact_line_into(line, &mut out);
    }
    out
}

/// Strip surrounding quote characters so `KEY="value"` and `'value'`
/// expose the inner token for both the tokenish check and the replace.
fn unquote(value: &str) -> &str {
    value.trim_matches(['"', '\''])
}

/// Write `token` into `out`, replacing all occurrences of `needle` with
/// `[redacted]` without allocating an intermediate `String`.
fn push_redacted(out: &mut String, mut token: &str, needle: &str) {
    if needle.is_empty() {
        out.push_str(token);
        return;
    }
    while let Some(pos) = token.find(needle) {
        out.push_str(&token[..pos]);
        out.push_str("[redacted]");
        token = &token[pos + needle.len()..];
    }
    out.push_str(token);
}

fn redact_line_into(line: &str, out: &mut String) {
    let mut tokens = line.split(' ').peekable();
    // Set when the NEXT token is a value to mask: after "Bearer", after a
    // sensitive "password:" with the value in the following token, or
    // after a spaced separator ("PASSWORD = hunter2").
    let mut value_pending = false;
    // Set right after a bare sensitive key ("PASSWORD"); a following
    // "="/":" token promotes it to value_pending.
    let mut sep_pending = false;
    while let Some(token) = tokens.next() {
        // Runs of spaces produce empty tokens; they carry no content and
        // must NOT reset the pending-assignment state ("PASSWORD  =  x").
        if token.is_empty() {
            if tokens.peek().is_some() {
                out.push(' ');
            }
            continue;
        }
        let mut mask_needle: Option<&str> = None;
        let bare = token.trim_end_matches(['\n', '\r', ',', ';', '"', '\'', ')']);
        let inner = unquote(bare);

        if value_pending && looks_tokenish(inner) {
            mask_needle = Some(inner);
        }
        value_pending = token.eq_ignore_ascii_case("bearer");

        if sep_pending {
            sep_pending = false;
            if bare == "=" || bare == ":" {
                // Spaced assignment: the NEXT token is the value.
                value_pending = true;
            } else if let Some(rest) = bare.strip_prefix(['=', ':']) {
                // "PASSWORD =hunter2" — value glued to the separator.
                let rest = unquote(rest);
                if mask_needle.is_none() && looks_tokenish(rest) {
                    mask_needle = Some(rest);
                }
            }
        }

        if mask_needle.is_none() {
            if let Some((key, value)) = split_assignment(bare) {
                if key_is_sensitive(key) {
                    let value = unquote(value);
                    if looks_tokenish(value) {
                        mask_needle = Some(value);
                    } else if value.is_empty() {
                        // "password:" / "token=" with the value as the
                        // next token.
                        value_pending = true;
                    }
                }
            } else if key_is_sensitive(bare) && !bare.is_empty() {
                // Bare sensitive key: watch for a spaced "=" / ":" next.
                sep_pending = true;
            } else if is_long_token_run(inner) {
                mask_needle = Some(inner);
            }
        }

        match mask_needle {
            Some(needle) => push_redacted(out, token, needle),
            None => out.push_str(token),
        }
        if tokens.peek().is_some() {
            out.push(' ');
        }
    }
}

fn split_assignment(token: &str) -> Option<(&str, &str)> {
    let idx = token.find(['=', ':'])?;
    let (key, rest) = token.split_at(idx);
    (!key.is_empty()).then_some((key, rest[1..].trim()))
}

fn contains_ascii_icase(haystack: &str, needle: &[u8]) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn key_is_sensitive(key: &str) -> bool {
    const PATTERNS: &[&[u8]] = &[
        b"key",
        b"token",
        b"secret",
        b"password",
        b"passwd",
        b"credential",
        b"auth",
    ];
    PATTERNS.iter().any(|p| contains_ascii_icase(key, p))
}

fn looks_tokenish(value: &str) -> bool {
    value.len() >= 8
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'+' | b'=')
        })
}

/// 32+ chars of unbroken base64/hex alphabet containing at least one digit
/// — the shape of raw keys, signatures, and session cookies.
fn is_long_token_run(token: &str) -> bool {
    token.len() >= 32
        && token.bytes().any(|b| b.is_ascii_digit())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
}
