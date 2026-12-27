//! Small UTF-8 and filename helpers used by `octos-memory`.

use sha2::{Digest, Sha256};

const SAFE_FILENAME_STEM_BYTES: usize = 120;

/// Return a truncated copy of `s` at a UTF-8 safe boundary with `suffix` appended.
pub(crate) fn truncated_utf8(s: &str, max_len: usize, suffix: &str) -> String {
    if s.len() <= max_len {
        return s.to_string();
    }
    let mut limit = max_len;
    while limit > 0 && !s.is_char_boundary(limit) {
        limit -= 1;
    }
    format!("{}{}", &s[..limit], suffix)
}

/// Encode an arbitrary identifier into a portable, collision-resistant filename stem.
pub(crate) fn safe_filename(name: &str) -> String {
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

    // Clamp without splitting a %XX triplet.
    let mut cut = SAFE_FILENAME_STEM_BYTES;
    let bytes = encoded.as_bytes();
    while cut > 0 && ((cut >= 1 && bytes[cut - 1] == b'%') || (cut >= 2 && bytes[cut - 2] == b'%'))
    {
        cut -= 1;
    }
    encoded.truncate(cut);

    let digest = Sha256::digest(name.as_bytes());
    let mut suffix = String::with_capacity(9);
    suffix.push('-');
    for byte in digest.iter().take(4) {
        suffix.push_str(&format!("{byte:02x}"));
    }
    encoded.push_str(&suffix);
    encoded
}
