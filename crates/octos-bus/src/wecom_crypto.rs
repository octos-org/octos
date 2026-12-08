//! Shared crypto and XML helpers for WeCom channels (self-built app + group robot).
//!
//! Pure Rust implementations: SHA-1, AES-256-CBC, base64, XML field extraction.

use eyre::{Result, WrapErr};

// ---------------------------------------------------------------------------
// SHA-1
// ---------------------------------------------------------------------------

/// SHA-1 hash (pure Rust).
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    // Pre-processing: padding
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    // Process each 512-bit block
    for chunk in msg.chunks(64) {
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

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);

        #[allow(clippy::needless_range_loop)]
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };

            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut result = [0u8; 20];
    result[0..4].copy_from_slice(&h0.to_be_bytes());
    result[4..8].copy_from_slice(&h1.to_be_bytes());
    result[8..12].copy_from_slice(&h2.to_be_bytes());
    result[12..16].copy_from_slice(&h3.to_be_bytes());
    result[16..20].copy_from_slice(&h4.to_be_bytes());
    result
}

// ---------------------------------------------------------------------------
// Base64 & AES-256-CBC (via workspace `base64`, `aes`, `cbc` crates)
// ---------------------------------------------------------------------------

/// Standard base64 decode, tolerating surrounding whitespace and line breaks.
///
/// Non-zero trailing bits in the last symbol are accepted, matching the
/// previous hand-written decoder. WeCom's 43-char `EncodingAESKey` is random,
/// so with the appended `=` its last char usually carries non-zero spare bits;
/// the strict `STANDARD` engine would reject ~3 in 4 real keys.
pub(crate) fn base64_decode(input: &str) -> Result<Vec<u8>> {
    use base64::Engine;
    use base64::alphabet;
    use base64::engine::{GeneralPurpose, GeneralPurposeConfig};
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
    );
    let cleaned: Vec<u8> = input
        .trim()
        .bytes()
        .filter(|&b| b != b'\n' && b != b'\r')
        .collect();
    LENIENT
        .decode(&cleaned)
        .map_err(|e| eyre::eyre!("invalid base64: {e}"))
}

/// AES-256-CBC decrypt in place (PKCS7 padding NOT removed).
fn aes256_cbc_decrypt(key: &[u8; 32], iv: &[u8], data: &mut [u8]) -> Result<()> {
    use aes::cipher::KeyIvInit;
    use cbc::cipher::BlockDecryptMut;

    if data.len() % 16 != 0 {
        return Err(eyre::eyre!("data not aligned to 16 bytes"));
    }
    let iv_arr: [u8; 16] = iv
        .try_into()
        .map_err(|_| eyre::eyre!("IV must be 16 bytes"))?;
    cbc::Decryptor::<aes::Aes256>::new(key.into(), &iv_arr.into())
        .decrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(data)
        .map_err(|e| eyre::eyre!("AES-256-CBC decryption failed: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// WeCom message crypto
// ---------------------------------------------------------------------------

/// Verify WeCom callback signature.
/// Sort [token, timestamp, nonce, encrypt_msg], concatenate, SHA1, return hex.
pub(crate) fn verify_wecom_signature(
    token: &str,
    timestamp: &str,
    nonce: &str,
    encrypt_msg: &str,
) -> String {
    let mut parts = [token, timestamp, nonce, encrypt_msg];
    parts.sort();
    let combined: String = parts.concat();
    let hash = sha1(combined.as_bytes());
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// Decode WeCom EncodingAESKey (43-char base64 + "=") into 32-byte AES key.
pub(crate) fn decode_aes_key(encoding_aes_key: &str) -> Result<[u8; 32]> {
    let padded = format!("{encoding_aes_key}=");
    let bytes = base64_decode(&padded)?;
    if bytes.len() != 32 {
        return Err(eyre::eyre!(
            "EncodingAESKey decoded to {} bytes, expected 32",
            bytes.len()
        ));
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

/// Decrypt a WeCom encrypted message.
/// Returns (xml_content, corp_id_or_robot_id).
pub(crate) fn decrypt_wecom_message(
    aes_key: &[u8; 32],
    ciphertext_b64: &str,
) -> Result<(String, String)> {
    let mut buf = base64_decode(ciphertext_b64).wrap_err("base64 decode failed")?;
    if buf.len() < 32 || buf.len() % 16 != 0 {
        return Err(eyre::eyre!("invalid ciphertext length"));
    }

    // IV is first 16 bytes of the AES key
    let iv: [u8; 16] = aes_key[..16].try_into().unwrap();
    aes256_cbc_decrypt(aes_key, &iv, &mut buf)?;

    // PKCS7 unpad
    if let Some(&pad_len) = buf.last() {
        let pad_len = pad_len as usize;
        if pad_len > 0 && pad_len <= 16 && buf.len() >= pad_len {
            buf.truncate(buf.len() - pad_len);
        }
    }

    // WeCom format: 16 bytes random + 4 bytes msg_len (big endian) + xml_content + corp_id
    if buf.len() < 20 {
        return Err(eyre::eyre!("decrypted data too short"));
    }

    let msg_len = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]) as usize;
    if buf.len() < 20 + msg_len {
        return Err(eyre::eyre!("msg_len exceeds decrypted data"));
    }

    let xml_content = String::from_utf8(buf[20..20 + msg_len].to_vec())
        .wrap_err("decrypted XML not valid UTF-8")?;
    let trailing_id =
        String::from_utf8(buf[20 + msg_len..].to_vec()).wrap_err("trailing ID not valid UTF-8")?;

    Ok((xml_content, trailing_id))
}

// ---------------------------------------------------------------------------
// Simple XML field extraction
// ---------------------------------------------------------------------------

/// Extract the text content of an XML tag, e.g. `<Content>hello</Content>` → "hello".
/// Handles `<![CDATA[...]]>` wrappers.
pub(crate) fn xml_extract(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let inner = xml[start..end].trim();
    // Strip CDATA wrapper
    let inner = inner
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(inner);
    Some(inner.to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression for #4003: the example key from WeCom's docs ends in `C`,
    /// whose 2 spare bits are non-zero. The strict base64 engine rejected it.
    #[test]
    fn decode_aes_key_accepts_wecom_doc_example_key() {
        let key = decode_aes_key("jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C").unwrap();
        assert_eq!(key[..4], [0x8d, 0x69, 0x98, 0x9b]);
        assert_eq!(key[28..], [0xaa, 0xb6, 0x07, 0x60]);
    }
}
