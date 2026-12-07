//! Remote skill-binary provenance and registry-review checks.
//!
//! The trust root is deliberately out-of-band: registry JSON and download
//! bytes may be replaced together, so a public key embedded in the same
//! registry would prove nothing. Callers pass the operator-configured
//! `OCTOS_HUB_TRUSTED_ED25519_KEY` (base64-encoded 32-byte Ed25519 public key).
//! A signature covers package, platform, digest AND (for registry artifacts)
//! the reviewed source commit/review epoch. The digest then binds those signed
//! semantics to the exact downloaded archive bytes.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Duration, Utc};
use ed25519_dalek::{Signature, VerifyingKey};
use eyre::{Result, WrapErr, bail};
use sha2::{Digest, Sha256};

/// Environment variable containing the out-of-band hub trust root.
pub const HUB_TRUST_PUBLIC_KEY_ENV: &str = "OCTOS_HUB_TRUSTED_ED25519_KEY";
const SIGNING_DOMAIN: &str = "octos-hub-binary-v1";
const REGISTRY_REVIEW_MAX_AGE: Duration = Duration::days(30);
const REGISTRY_REVIEW_FUTURE_TOLERANCE: Duration = Duration::minutes(5);

/// Proof and identity context for one remote binary. `source_commit` and
/// `reviewed_at` are both `None` only for direct manifest downloads; registry
/// artifacts must carry both and have them covered by the signature.
#[derive(Clone, Copy)]
pub struct RemoteBinaryProof<'a> {
    pub sha256: Option<&'a str>,
    pub signature: Option<&'a str>,
    pub package: &'a str,
    pub platform: &'a str,
    pub source_commit: Option<&'a str>,
    pub reviewed_at: Option<&'a str>,
    pub trusted_public_key: Option<&'a str>,
}

/// Canonical bytes a hub publisher signs for one downloadable artifact.
/// The URL is intentionally excluded so a reviewed artifact may move to a
/// mirror. Direct manifest downloads use `-` for the two registry-only fields.
pub(crate) fn remote_binary_signing_message(
    package: &str,
    platform: &str,
    sha256: &str,
    source_commit: Option<&str>,
    reviewed_at: Option<&str>,
) -> Vec<u8> {
    format!(
        "{SIGNING_DOMAIN}\0{package}\0{platform}\0{}\0{}\0{}",
        sha256.to_lowercase(),
        source_commit.unwrap_or("-"),
        reviewed_at.unwrap_or("-"),
    )
    .into_bytes()
}

/// Verify signature, digest, signed review provenance and trust root BEFORE
/// any downloaded bytes are written. Missing/malformed proof is an error,
/// never a warning/fallback.
pub fn verify_remote_binary(bytes: &[u8], proof: RemoteBinaryProof<'_>) -> Result<()> {
    let expected = proof.sha256.ok_or_else(|| {
        eyre::eyre!("remote binary has no SHA-256 digest; refusing unsigned download")
    })?;
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("remote binary has an invalid SHA-256 digest");
    }
    match (proof.source_commit, proof.reviewed_at) {
        (None, None) => {}
        (Some(commit), Some(reviewed)) => {
            validate_registry_binary_provenance(Some(commit), Some(reviewed))?;
        }
        _ => {
            bail!("remote binary registry provenance is incomplete");
        }
    }
    let signature = proof.signature.ok_or_else(|| {
        eyre::eyre!("remote binary has no Ed25519 signature; refusing unsigned download")
    })?;
    let trusted_public_key = proof.trusted_public_key.ok_or_else(|| {
        eyre::eyre!("remote binary trust root is not configured; set {HUB_TRUST_PUBLIC_KEY_ENV}")
    })?;

    let key_bytes = BASE64
        .decode(trusted_public_key)
        .map_err(|_| eyre::eyre!("remote binary trust root is not valid base64"))?;
    let key_bytes: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| eyre::eyre!("remote binary trust root must be a 32-byte Ed25519 key"))?;
    let key = VerifyingKey::from_bytes(&key_bytes)
        .map_err(|_| eyre::eyre!("remote binary trust root is not a valid Ed25519 key"))?;
    let signature_bytes = BASE64
        .decode(signature)
        .map_err(|_| eyre::eyre!("remote binary signature is not valid base64"))?;
    let signature = Signature::from_slice(&signature_bytes)
        .map_err(|_| eyre::eyre!("remote binary signature must be 64 bytes"))?;
    let message = remote_binary_signing_message(
        proof.package,
        proof.platform,
        expected,
        proof.source_commit,
        proof.reviewed_at,
    );
    key.verify_strict(&message, &signature)
        .map_err(|_| eyre::eyre!("remote binary signature verification failed"))?;

    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual != expected.to_lowercase() {
        bail!("remote binary SHA-256 mismatch");
    }
    Ok(())
}

/// Require binary-bearing registry entries to name the reviewed upstream
/// commit and carry a recent review timestamp. Source-only entries are not
/// executable downloads and do not call this gate.
pub fn validate_registry_binary_provenance(
    source_commit: Option<&str>,
    reviewed_at: Option<&str>,
) -> Result<()> {
    validate_registry_binary_provenance_at(source_commit, reviewed_at, Utc::now())
}

fn validate_registry_binary_provenance_at(
    source_commit: Option<&str>,
    reviewed_at: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    let commit = source_commit
        .ok_or_else(|| eyre::eyre!("registry binary entry has no reviewed source commit"))?;
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("registry binary entry has an invalid source commit");
    }
    let reviewed_at =
        reviewed_at.ok_or_else(|| eyre::eyre!("registry binary entry has no review timestamp"))?;
    let reviewed = DateTime::parse_from_rfc3339(reviewed_at)
        .wrap_err("registry binary entry has an invalid review timestamp")?
        .with_timezone(&Utc);
    if reviewed > now + REGISTRY_REVIEW_FUTURE_TOLERANCE {
        bail!("registry binary entry has a future review timestamp");
    }
    if now - reviewed > REGISTRY_REVIEW_MAX_AGE {
        bail!("registry binary review is stale (older than 30 days)");
    }
    Ok(())
}
