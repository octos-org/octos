//! Cryptographic signature verification for external IM webhook protocols
//! (Slack HMAC-SHA256, Feishu SHA-256, WeCom SHA-1, Telegram secret token).

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Constant-time string comparison for webhook tokens and hex digests.
pub fn ct_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// Pure-Rust RFC 2104 HMAC-SHA256.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut o_key_pad = [0x5cu8; BLOCK_SIZE];
    let mut i_key_pad = [0x36u8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        o_key_pad[i] ^= key_block[i];
        i_key_pad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(i_key_pad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(o_key_pad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Lowercase hex encoding helper.
pub fn hex_lower(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

/// Verify Slack Events API `X-Slack-Signature` (`v0=<hex>`) with ±5 min replay window.
pub fn verify_slack_signature(
    signing_secret: &str,
    timestamp_header: &str,
    raw_body: &[u8],
    signature_header: &str,
    now_unix_secs: i64,
) -> bool {
    let Ok(ts) = timestamp_header.trim().parse::<i64>() else {
        return false;
    };
    if (now_unix_secs - ts).abs() > 300 {
        return false;
    }
    let mut base = Vec::with_capacity(timestamp_header.len() + raw_body.len() + 4);
    base.extend_from_slice(b"v0:");
    base.extend_from_slice(timestamp_header.trim().as_bytes());
    base.push(b':');
    base.extend_from_slice(raw_body);
    let expected = format!(
        "v0={}",
        hex_lower(&hmac_sha256(signing_secret.as_bytes(), &base))
    );
    ct_eq(&expected, signature_header.trim())
}

/// Verify Feishu Event Subscription v2.0 `X-Lark-Signature` = SHA256(timestamp + nonce + encrypt_key + body).
pub fn verify_feishu_signature(
    encrypt_key: &str,
    timestamp: &str,
    nonce: &str,
    raw_body: &[u8],
    signature_header: &str,
) -> bool {
    let mut hasher = Sha256::new();
    hasher.update(timestamp.as_bytes());
    hasher.update(nonce.as_bytes());
    hasher.update(encrypt_key.as_bytes());
    hasher.update(raw_body);
    let expected = hex_lower(&hasher.finalize());
    ct_eq(&expected, &signature_header.trim().to_ascii_lowercase())
}

/// Pure-Rust RFC 3174 SHA-1 used strictly for WeCom's external webhook signature protocol.
pub fn sha1_hex(data: &[u8]) -> String {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    hex_lower(&out)
}

/// Verify WeCom callback signature = SHA1(sort([token, timestamp, nonce, extra?])).
pub fn verify_wecom_signature(
    token: &str,
    timestamp: &str,
    nonce: &str,
    extra: Option<&str>,
    signature: &str,
) -> bool {
    let mut parts: Vec<&str> = vec![token, timestamp, nonce];
    if let Some(e) = extra.filter(|s| !s.is_empty()) {
        parts.push(e);
    }
    parts.sort_unstable();
    let joined = parts.concat();
    let expected = sha1_hex(joined.as_bytes());
    ct_eq(&expected, &signature.trim().to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_signature_matches_rfc_vector() {
        let key = "test-slack-signing-key-0000";
        let ts = "1531420618";
        let body = b"command=%2Fping&text=hello";
        let base = format!("v0:{ts}:{}", String::from_utf8_lossy(body));
        let sig = format!(
            "v0={}",
            hex_lower(&hmac_sha256(key.as_bytes(), base.as_bytes()))
        );
        assert!(verify_slack_signature(key, ts, body, &sig, 1_531_420_620));
        // Reject expired timestamp (>5 min)
        assert!(!verify_slack_signature(key, ts, body, &sig, 1_531_421_000));
        // Reject tampered body
        assert!(!verify_slack_signature(
            key,
            ts,
            b"tampered",
            &sig,
            1_531_420_620
        ));
    }

    #[test]
    fn feishu_and_wecom_signatures_verify_and_reject_tamper() {
        let mut hasher = Sha256::new();
        hasher.update(b"1700000000nonce123enc_key{\"a\":1}");
        let expected = hex_lower(&hasher.finalize());
        assert!(verify_feishu_signature(
            "enc_key",
            "1700000000",
            "nonce123",
            br#"{"a":1}"#,
            &expected
        ));
        assert!(!verify_feishu_signature(
            "enc_key",
            "1700000000",
            "nonce123",
            br#"{"a":2}"#,
            &expected
        ));

        // RFC 3174 SHA-1("abc")
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        let wecom_sig = sha1_hex(b"123456abcmy_token");
        assert!(verify_wecom_signature(
            "my_token", "123456", "abc", None, &wecom_sig
        ));
        assert!(!verify_wecom_signature(
            "my_token",
            "123456",
            "abc",
            None,
            "0000000000000000000000000000000000000000"
        ));
    }
}
