//! AES-256-GCM encryption at rest for persisted secrets (`llm_routes.api_key`,
//! `mcp_connectors.transport_json`).
//!
//! Ciphertext encoding: `enc:v1:<base64_standard(nonce_12 || ciphertext_with_tag)>`.
//! Legacy unprefixed rows are returned unchanged on read and encrypted on next write.

use std::fmt;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::Path;

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use eyre::{Result, WrapErr, bail, eyre};
use rand::RngCore;

use crate::set_private_file_mode;

pub const ENV_MASTER_KEY: &str = "OCTOS_MASTER_KEY";
pub const CIPHERTEXT_PREFIX: &str = "enc:v1:";
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

/// Symmetric AES-256-GCM key used to protect secrets stored in SQLite.
pub struct MasterKey {
    key: LessSafeKey,
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey([REDACTED])")
    }
}

impl MasterKey {
    /// Load the master key from `OCTOS_MASTER_KEY` (if set and non-empty),
    /// or load/create `<data_dir>/master.key`.
    pub fn load_or_create(data_dir: &Path) -> Result<Self> {
        let env_val = match std::env::var(ENV_MASTER_KEY) {
            Ok(val) => Some(val),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                bail!("{ENV_MASTER_KEY} is not valid UTF-8");
            }
        };
        Self::load_from_env_or_dir(env_val.as_deref(), data_dir)
    }

    pub(crate) fn load_from_env_or_dir(env_val: Option<&str>, data_dir: &Path) -> Result<Self> {
        if let Some(raw) = env_val
            && !raw.is_empty()
        {
            return Self::from_encoded(raw).with_context(|| format!("invalid {ENV_MASTER_KEY}"));
        }
        Self::load_or_create_file(&data_dir.join("master.key"))
    }

    /// Construct a master key from a 32-byte base64 or 64-char hex string.
    pub fn from_encoded(raw: &str) -> Result<Self> {
        let bytes = parse_master_key_bytes(raw)?;
        Self::from_bytes(&bytes)
    }

    /// Construct a master key from raw 32-byte key material.
    pub fn from_bytes(bytes: &[u8; KEY_LEN]) -> Result<Self> {
        let unbound = UnboundKey::new(&AES_256_GCM, bytes)
            .map_err(|_| eyre!("failed to initialize AES-256-GCM key"))?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
        })
    }

    fn load_or_create_file(key_path: &Path) -> Result<Self> {
        match std::fs::read_to_string(key_path) {
            Ok(raw) => {
                set_private_file_mode(key_path);
                return Self::from_encoded(&raw)
                    .with_context(|| format!("invalid master key in {}", key_path.display()));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to read master key at {}", key_path.display())
                });
            }
        }

        let mut bytes = [0u8; KEY_LEN];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        let payload = format!("{}\n", encode_hex(&bytes));

        let mut tmp_nonce = [0u8; 8];
        rand::rngs::OsRng.fill_bytes(&mut tmp_nonce);
        let tmp_name = format!(
            ".master.key.{}.{}.tmp",
            std::process::id(),
            encode_hex(&tmp_nonce)
        );
        let tmp_path = key_path.with_file_name(tmp_name);

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        // Write and sync a complete 0600 sibling temp file first, then publish
        // atomically via hard_link so concurrent readers never observe an empty
        // or partially written `master.key` and mid-write crashes leave no
        // 0-byte `master.key` behind.
        let mut tmp_file = opts.open(&tmp_path).with_context(|| {
            format!("failed to create temp master key at {}", tmp_path.display())
        })?;
        if let Err(err) = tmp_file
            .write_all(payload.as_bytes())
            .and_then(|()| tmp_file.sync_all())
        {
            drop(tmp_file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err).with_context(|| {
                format!("failed to write temp master key at {}", tmp_path.display())
            });
        }
        drop(tmp_file);
        set_private_file_mode(&tmp_path);

        match std::fs::hard_link(&tmp_path, key_path) {
            Ok(()) => {
                let _ = std::fs::remove_file(&tmp_path);
                set_private_file_mode(key_path);
                Self::from_bytes(&bytes)
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                let _ = std::fs::remove_file(&tmp_path);
                let raw = std::fs::read_to_string(key_path).with_context(|| {
                    format!(
                        "failed to read existing master key at {}",
                        key_path.display()
                    )
                })?;
                set_private_file_mode(key_path);
                Self::from_encoded(&raw)
                    .with_context(|| format!("invalid master key in {}", key_path.display()))
            }
            Err(err) if err.kind() == ErrorKind::Unsupported => {
                let _ = std::fs::remove_file(&tmp_path);
                match opts.open(key_path) {
                    Ok(mut file) => {
                        if let Err(write_err) = file
                            .write_all(payload.as_bytes())
                            .and_then(|()| file.sync_all())
                        {
                            drop(file);
                            let _ = std::fs::remove_file(key_path);
                            return Err(write_err).with_context(|| {
                                format!("failed to write master key at {}", key_path.display())
                            });
                        }
                        set_private_file_mode(key_path);
                        Self::from_bytes(&bytes)
                    }
                    Err(open_err) if open_err.kind() == ErrorKind::AlreadyExists => {
                        let raw = std::fs::read_to_string(key_path).with_context(|| {
                            format!(
                                "failed to read existing master key at {}",
                                key_path.display()
                            )
                        })?;
                        set_private_file_mode(key_path);
                        Self::from_encoded(&raw).with_context(|| {
                            format!("invalid master key in {}", key_path.display())
                        })
                    }
                    Err(open_err) => Err(open_err).with_context(|| {
                        format!("failed to create master key at {}", key_path.display())
                    }),
                }
            }
            Err(err) => {
                let _ = std::fs::remove_file(&tmp_path);
                Err(err).with_context(|| {
                    format!("failed to publish master key at {}", key_path.display())
                })
            }
        }
    }

    /// Encrypt `plaintext` using AES-256-GCM with a fresh random 12-byte nonce.
    pub fn encrypt(&self, plaintext: &str) -> Result<String> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let mut in_out = plaintext.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(nonce, Aad::empty(), &mut in_out)
            .map_err(|_| eyre!("AES-256-GCM encryption failed"))?;

        let mut combined = Vec::with_capacity(NONCE_LEN + in_out.len());
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&in_out);
        Ok(format!("{CIPHERTEXT_PREFIX}{}", STANDARD.encode(&combined)))
    }

    /// Decrypt `stored` if it carries the `enc:v1:` prefix; otherwise return it unchanged.
    ///
    /// Any tampered, truncated, or wrong-key `enc:v1:` payload returns an error.
    pub fn decrypt_if_encrypted(&self, stored: &str) -> Result<String> {
        let Some(encoded) = stored.strip_prefix(CIPHERTEXT_PREFIX) else {
            return Ok(stored.to_owned());
        };
        let decoded = STANDARD
            .decode(encoded)
            .wrap_err("encrypted secret is not valid base64")?;
        let min_len = NONCE_LEN + AES_256_GCM.tag_len();
        if decoded.len() < min_len {
            bail!(
                "encrypted secret payload is truncated (got {} bytes, need at least {min_len})",
                decoded.len()
            );
        }
        let (nonce_slice, ct_slice) = decoded.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce_slice)
            .map_err(|_| eyre!("invalid AES-256-GCM nonce length"))?;
        let mut buf = ct_slice.to_vec();
        let plaintext = self
            .key
            .open_in_place(nonce, Aad::empty(), &mut buf)
            .map_err(|_| {
                eyre!("failed to decrypt secret (wrong master key or tampered ciphertext)")
            })?;
        String::from_utf8(plaintext.to_vec()).wrap_err("decrypted secret is not valid UTF-8")
    }
}

/// Parse a 32-byte master key encoded as either 64-character hex or 32-byte base64.
pub(crate) fn parse_master_key_bytes(raw: &str) -> Result<[u8; KEY_LEN]> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("master key must not be empty");
    }
    if trimmed.len() == KEY_LEN * 2 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return decode_hex_32(trimmed);
    }
    let url_safe = trimmed.contains('-') || trimmed.contains('_');
    let padded = trimmed.ends_with('=');
    let decoded = match (url_safe, padded) {
        (false, true) => STANDARD.decode(trimmed),
        (false, false) => STANDARD_NO_PAD.decode(trimmed),
        (true, true) => URL_SAFE.decode(trimmed),
        (true, false) => URL_SAFE_NO_PAD.decode(trimmed),
    }
    .map_err(|_| eyre!("master key must be valid 32-byte base64 or 64-char hex"))?;

    decoded.try_into().map_err(|v: Vec<u8>| {
        eyre!(
            "master key must decode to {KEY_LEN} bytes (got {} bytes)",
            v.len()
        )
    })
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn decode_hex_32(hex: &str) -> Result<[u8; KEY_LEN]> {
    let raw = hex.as_bytes();
    if raw.len() != KEY_LEN * 2 {
        bail!("hex master key must be {} characters", KEY_LEN * 2);
    }
    let mut out = [0u8; KEY_LEN];
    for (i, pair) in raw.chunks_exact(2).enumerate() {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("invalid hex digit in master key"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_decrypt_roundtrip_tamper_wrong_key_and_legacy_plaintext() {
        let key_a = MasterKey::from_bytes(&[0x11; KEY_LEN]).unwrap();
        let key_b = MasterKey::from_bytes(&[0x22; KEY_LEN]).unwrap();

        // Round-trip for secret text and empty string
        for secret in [
            "sk-live-super-secret-token-987654",
            "",
            r#"{"type":"http","url":"https://mcp.example","headers":{"Authorization":"Bearer tok_123"}}"#,
            "密钥-unicode-🔑",
        ] {
            let ct1 = key_a.encrypt(secret).unwrap();
            let ct2 = key_a.encrypt(secret).unwrap();
            assert!(ct1.starts_with(CIPHERTEXT_PREFIX));
            assert_ne!(
                ct1, ct2,
                "fresh random nonce must produce distinct ciphertexts"
            );
            assert!(!ct1.contains("super-secret"));
            assert!(!ct1.contains("tok_123"));
            assert_eq!(key_a.decrypt_if_encrypted(&ct1).unwrap(), secret);
            assert_eq!(key_a.decrypt_if_encrypted(&ct2).unwrap(), secret);
        }

        // Wrong key must fail (never return garbage/plaintext)
        let ct = key_a.encrypt("sk-secret").unwrap();
        assert!(key_b.decrypt_if_encrypted(&ct).is_err());

        // Tampering with ciphertext/tag/nonce bytes must fail
        let mut raw = STANDARD
            .decode(ct.strip_prefix(CIPHERTEXT_PREFIX).unwrap())
            .unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        let tampered_tag = format!("{CIPHERTEXT_PREFIX}{}", STANDARD.encode(&raw));
        assert!(key_a.decrypt_if_encrypted(&tampered_tag).is_err());

        raw[last] ^= 0x01;
        raw[0] ^= 0x80;
        let tampered_nonce = format!("{CIPHERTEXT_PREFIX}{}", STANDARD.encode(&raw));
        assert!(key_a.decrypt_if_encrypted(&tampered_nonce).is_err());

        // Truncated and invalid base64 payloads must fail
        assert!(
            key_a
                .decrypt_if_encrypted("enc:v1:!!!not-base64!!!")
                .is_err()
        );
        let short = format!("{CIPHERTEXT_PREFIX}{}", STANDARD.encode([0u8; 10]));
        assert!(key_a.decrypt_if_encrypted(&short).is_err());

        // Legacy unencrypted rows pass through seamlessly
        assert_eq!(
            key_a.decrypt_if_encrypted("sk-legacy-plaintext").unwrap(),
            "sk-legacy-plaintext"
        );
        assert_eq!(
            key_a
                .decrypt_if_encrypted(r#"{"type":"stdio","command":"tool"}"#)
                .unwrap(),
            r#"{"type":"stdio","command":"tool"}"#
        );
    }

    #[test]
    fn parse_master_key_accepts_hex_and_base64_and_rejects_invalid() {
        let raw_bytes: [u8; KEY_LEN] = std::array::from_fn(|i| (i as u8).wrapping_mul(7));
        let hex_lower = encode_hex(&raw_bytes);
        let hex_upper = hex_lower.to_ascii_uppercase();
        let b64_std = STANDARD.encode(raw_bytes);
        let b64_nopad = STANDARD_NO_PAD.encode(raw_bytes);
        let b64_url = URL_SAFE_NO_PAD.encode(raw_bytes);

        assert_eq!(parse_master_key_bytes(&hex_lower).unwrap(), raw_bytes);
        assert_eq!(
            parse_master_key_bytes(&format!("  {hex_upper}\n")).unwrap(),
            raw_bytes
        );
        assert_eq!(parse_master_key_bytes(&b64_std).unwrap(), raw_bytes);
        assert_eq!(parse_master_key_bytes(&b64_nopad).unwrap(), raw_bytes);
        assert_eq!(parse_master_key_bytes(&b64_url).unwrap(), raw_bytes);

        // Reject invalid inputs (empty, short, long, non-hex/non-base64)
        assert!(parse_master_key_bytes("").is_err());
        assert!(parse_master_key_bytes("   ").is_err());
        assert!(parse_master_key_bytes("not-a-valid-key!").is_err());
        assert!(parse_master_key_bytes(&encode_hex(&[0u8; 16])).is_err());
        assert!(parse_master_key_bytes(&encode_hex(&[0u8; 33])).is_err());
        assert!(parse_master_key_bytes(&STANDARD.encode([0u8; 16])).is_err());
        assert!(parse_master_key_bytes(&STANDARD.encode([0u8; 40])).is_err());
        assert!(parse_master_key_bytes(&STANDARD.encode([0xFFu8; 48])).is_err());
    }

    #[test]
    fn load_from_env_fails_fast_on_invalid_and_creates_private_key_file() {
        let dir = tempfile::tempdir().unwrap();

        // Invalid OCTOS_MASTER_KEY must fail fast and NOT fall back to creating master.key
        assert!(MasterKey::load_from_env_or_dir(Some("bad-key"), dir.path()).is_err());
        assert!(!dir.path().join("master.key").exists());

        // Valid OCTOS_MASTER_KEY overrides file without writing master.key
        let env_hex = encode_hex(&[0xAB; KEY_LEN]);
        let from_env = MasterKey::load_from_env_or_dir(Some(&env_hex), dir.path()).unwrap();
        assert!(!dir.path().join("master.key").exists());
        let ct = from_env.encrypt("env-secret").unwrap();

        // Unset or empty env creates <data_dir>/master.key with 0600 permissions
        let from_file_1 = MasterKey::load_from_env_or_dir(None, dir.path()).unwrap();
        let key_path = dir.path().join("master.key");
        assert!(key_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "master.key must have 0600 permissions");
        }

        // File key differs from env key and persists across reloads
        assert!(from_file_1.decrypt_if_encrypted(&ct).is_err());
        let file_ct = from_file_1.encrypt("file-secret").unwrap();
        let from_file_2 = MasterKey::load_from_env_or_dir(Some(""), dir.path()).unwrap();
        assert_eq!(
            from_file_2.decrypt_if_encrypted(&file_ct).unwrap(),
            "file-secret"
        );
    }

    #[test]
    fn concurrent_load_or_create_file_is_atomic_and_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let threads = 8;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);

        for _ in 0..threads {
            let path = dir.path().to_path_buf();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                MasterKey::load_from_env_or_dir(None, &path).unwrap()
            }));
        }

        let keys: Vec<MasterKey> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let ct = keys[0].encrypt("shared-concurrent-secret").unwrap();
        for key in &keys[1..] {
            assert_eq!(
                key.decrypt_if_encrypted(&ct).unwrap(),
                "shared-concurrent-secret"
            );
        }

        let leftover_tmp: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmp.is_empty(),
            "temp master key files must be cleaned up: {leftover_tmp:?}"
        );
    }
}
