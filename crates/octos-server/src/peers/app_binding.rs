//! Host-owned app peers and bound request-context invariants.
//!
//! Preserves all security boundaries:
//! - 256-bit minted host token stored as SHA-256 digest and checked in constant time.
//! - Rejects overlapping workspaces or overlapping `memory_namespace`s across host-owned peers.
//! - Verifies canonical workspace (`verify_bound_dir`) on every turn/open so symlink swaps or
//!   moved directories fail closed.
//! - Request contexts (`#peerctx-<slug>.<context_id>`) are separate sessions (not new peers)
//!   with child workspace `<peer_cwd>/contexts/<context_id>` and child memory namespace
//!   `<peer_ns>/ctx-<context_id>`. Closed or purged bindings fail closed.
//! - `read_parent` grants read-only visibility into the peer's root EXCEPT `<peer_cwd>/contexts/`
//!   so sibling request contexts can never leak to each other.

use std::path::{Path, PathBuf};

use octos_store::peers::{PeerKind, PeerRecord, PeerStatus};
use octos_store::{Store, ct_eq, generate_token, sha256_hex};

use super::{peer_slug_is_safe, session_topic};

pub const PEER_CONTEXT_TOPIC_PREFIX: &str = "peerctx-";
pub const CONTEXT_ID_MAX_BYTES: usize = 48;
pub const MEMORY_NAMESPACE_MAX_BYTES: usize = 128;

/// Mint a fresh 256-bit host token and its SHA-256 hex digest.
pub fn mint_host_token() -> (String, String) {
    let token = generate_token();
    let digest = sha256_hex(&token);
    (token, digest)
}

/// Constant-time verification of a presented host token against a stored SHA-256 digest.
pub fn host_token_matches(expected_sha256: Option<&str>, presented: Option<&str>) -> bool {
    let (Some(expected), Some(token)) = (expected_sha256, presented) else {
        return false;
    };
    if expected.is_empty() || token.is_empty() {
        return false;
    }
    let digest = sha256_hex(token);
    ct_eq(&digest, expected)
}

/// Validate a request context ID: `[a-z0-9][a-z0-9-]{0,47}`.
pub fn validate_context_id(raw: &str) -> Result<String, String> {
    let id = raw.trim();
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > CONTEXT_ID_MAX_BYTES {
        return Err(format!(
            "context_id must be 1..={CONTEXT_ID_MAX_BYTES} bytes"
        ));
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err("context_id may only contain [a-z0-9-] and must start with [a-z0-9]".into());
    }
    Ok(id.to_owned())
}

/// Validate an app/account memory namespace (`[a-z0-9][a-z0-9_.-]*(/[a-z0-9][a-z0-9_.-]*)*`).
pub fn validate_memory_namespace(raw: &str) -> Result<String, String> {
    let ns = raw.trim().trim_matches('/');
    if ns.is_empty() || ns.len() > MEMORY_NAMESPACE_MAX_BYTES {
        return Err(format!(
            "memory_namespace must be 1..={MEMORY_NAMESPACE_MAX_BYTES} bytes"
        ));
    }
    for segment in ns.split('/') {
        let bytes = segment.as_bytes();
        if bytes.is_empty()
            || segment == "."
            || segment == ".."
            || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
            || !bytes.iter().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
        {
            return Err(format!(
                "invalid memory_namespace segment `{segment}` in `{ns}`"
            ));
        }
    }
    Ok(ns.to_owned())
}

/// Whether two memory namespaces share stores: equal, or one nested inside the other.
pub fn namespaces_overlap(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

/// Whether two canonical workspaces nest (either contains the other).
pub fn workspaces_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Return the first existing host-owned peer (other than `except_slug`) whose workspace or
/// memory namespace overlaps the candidate `(namespace, canonical_cwd)`.
pub fn check_binding_conflict(
    store: &Store,
    namespace: &str,
    canonical_cwd: &Path,
    except_slug: Option<&str>,
) -> Result<Option<String>, String> {
    let peers = store
        .list_host_bound_peers()
        .map_err(|e| format!("failed to inspect host bindings: {e}"))?;
    for other in peers {
        if except_slug == Some(other.slug.as_str()) {
            continue;
        }
        if let Some(other_ns) = other.memory_namespace.as_deref()
            && namespaces_overlap(namespace, other_ns)
        {
            return Ok(Some(format!(
                "binding_conflict: memory namespace `{namespace}` overlaps peer `{}`'s `{other_ns}`",
                other.slug
            )));
        }
        let other_cwd = PathBuf::from(&other.cwd);
        if workspaces_overlap(canonical_cwd, &other_cwd) {
            return Ok(Some(format!(
                "binding_conflict: workspace `{}` overlaps peer `{}`'s `{}`",
                canonical_cwd.display(),
                other.slug,
                other_cwd.display()
            )));
        }
    }
    Ok(None)
}

/// Folder where every request context of a host-owned peer lives.
/// `read_parent` must never grant read access into this subtree so sibling contexts stay isolated.
pub fn contexts_folder(peer_root: &Path) -> PathBuf {
    peer_root.join("contexts")
}

/// Child memory namespace for a request context.
pub fn context_memory_namespace(peer_namespace: &str, context_id: &str) -> String {
    format!("{peer_namespace}/ctx-{context_id}")
}

/// Parse `(slug, context_id)` from a `peerctx-<slug>.<context_id>` topic.
pub fn parse_context_topic(topic: &str) -> Option<(&str, &str)> {
    let rest = topic.strip_prefix(PEER_CONTEXT_TOPIC_PREFIX)?;
    let (slug, ctx_id) = rest.rsplit_once('.')?;
    if peer_slug_is_safe(slug) && validate_context_id(ctx_id).is_ok() {
        Some((slug, ctx_id))
    } else {
        None
    }
}

/// Verify that a bound workspace directory still canonicalizes to itself (no symlink swap,
/// symlinked ancestor, or moved folder). Recreates a missing directory first, then verifies.
pub fn verify_bound_dir(expected_canonical: &Path) -> Result<(), String> {
    if std::fs::symlink_metadata(expected_canonical).is_err() {
        std::fs::create_dir_all(expected_canonical).map_err(|err| {
            format!(
                "bound workspace {} is no longer usable: {err}",
                expected_canonical.display()
            )
        })?;
    }
    // Reject if the path itself is a symlink (even if it happens to resolve somewhere).
    let meta = std::fs::symlink_metadata(expected_canonical).map_err(|err| {
        format!(
            "bound workspace {} cannot be inspected: {err}",
            expected_canonical.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "bound workspace {} was replaced by a symlink",
            expected_canonical.display()
        ));
    }
    match std::fs::canonicalize(expected_canonical) {
        Ok(real) if real == expected_canonical && real.is_dir() => Ok(()),
        Ok(real) => Err(format!(
            "bound workspace {} no longer resolves to itself (resolved to {}): moved or symlinked",
            expected_canonical.display(),
            real.display()
        )),
        Err(err) => Err(format!(
            "bound workspace {} is no longer usable: {err}",
            expected_canonical.display()
        )),
    }
}

/// Canonicalize a candidate directory (creating it if missing) and ensure it is a real directory.
pub fn canonicalize_and_prepare_dir(raw: &Path) -> Result<PathBuf, String> {
    if std::fs::symlink_metadata(raw).is_err() {
        std::fs::create_dir_all(raw)
            .map_err(|err| format!("failed to create workspace {}: {err}", raw.display()))?;
    }
    let canon = std::fs::canonicalize(raw)
        .map_err(|err| format!("failed to canonicalize workspace {}: {err}", raw.display()))?;
    if !canon.is_dir() {
        return Err(format!("workspace {} is not a directory", canon.display()));
    }
    Ok(canon)
}

/// Enforceable binding resolved for a peer or request-context session before opening or running a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionBindingPolicy {
    pub peer_slug: String,
    pub context_id: Option<String>,
    pub is_host_owned: bool,
    pub cwd: PathBuf,
    pub memory_namespace: Option<String>,
    /// Additional read-only directories allowed for a `read_parent` request context.
    /// Explicitly excludes `<peer_cwd>/contexts/` so sibling contexts can never be read.
    pub extra_read_roots: Vec<PathBuf>,
}

/// Collect immediate non-`contexts` entries inside `peer_root` so a `read_parent` request
/// context can read parent files/directories without ever traversing `<peer_root>/contexts/`.
pub fn parent_read_roots_excluding_contexts(peer_root: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let Ok(entries) = std::fs::read_dir(peer_root) else {
        return roots;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == "contexts" {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && let Ok(canon) = std::fs::canonicalize(&path)
            && canon.starts_with(peer_root)
        {
            roots.push(canon);
        }
    }
    roots
}

/// Resolve and fail-closed verify the binding policy for any session ID.
///
/// Returns:
/// - `Ok(None)` for ordinary (non-peer, non-context) sessions.
/// - `Ok(Some(policy))` for valid active peer / request-context sessions whose workspace passes `verify_bound_dir`.
/// - `Err(reason)` whenever a `#peer-` or `#peerctx-` session is missing, closed, purged, or tampered!
pub fn resolve_session_binding(
    store: &Store,
    session_id: &str,
) -> Result<Option<SessionBindingPolicy>, String> {
    let Some(topic) = session_topic(session_id) else {
        return Ok(None);
    };

    if topic.starts_with(PEER_CONTEXT_TOPIC_PREFIX) {
        let Some((slug, context_id)) = parse_context_topic(topic) else {
            return Err(format!("malformed peer context session `{session_id}`"));
        };
        let peer = store
            .get_peer(slug)
            .map_err(|e| format!("failed to look up peer `{slug}`: {e}"))?
            .ok_or_else(|| format!("peer `{slug}` does not exist"))?;
        if peer.status == PeerStatus::Closed || peer.status == PeerStatus::Purged {
            return Err(format!(
                "peer `{slug}` is {} and cannot run request context `{context_id}`",
                peer.status.as_str()
            ));
        }
        let ctx = store
            .get_peer_context(slug, context_id)
            .map_err(|e| format!("failed to look up context `{context_id}`: {e}"))?
            .ok_or_else(|| {
                format!("request context `{context_id}` of peer `{slug}` does not exist")
            })?;
        if ctx.closed {
            return Err(format!(
                "request context `{context_id}` of peer `{slug}` is closed"
            ));
        }
        if ctx.session_id != session_id {
            return Err(format!(
                "session `{session_id}` does not match bound context session `{}`",
                ctx.session_id
            ));
        }
        let peer_cwd = PathBuf::from(&peer.cwd);
        let ctx_cwd = PathBuf::from(&ctx.cwd);
        verify_bound_dir(&peer_cwd)?;
        verify_bound_dir(&ctx_cwd)?;
        if !ctx_cwd.starts_with(contexts_folder(&peer_cwd)) {
            return Err(format!(
                "request context workspace {} escapes peer contexts folder",
                ctx_cwd.display()
            ));
        }
        let extra_read_roots = if ctx.read_parent {
            parent_read_roots_excluding_contexts(&peer_cwd)
        } else {
            Vec::new()
        };
        return Ok(Some(SessionBindingPolicy {
            peer_slug: slug.to_string(),
            context_id: Some(context_id.to_string()),
            is_host_owned: peer.kind == PeerKind::HostApp,
            cwd: ctx_cwd,
            memory_namespace: Some(ctx.memory_namespace),
            extra_read_roots,
        }));
    }

    if let Some(slug) = topic.strip_prefix("peer-") {
        if !peer_slug_is_safe(slug) {
            return Err(format!("malformed peer session `{session_id}`"));
        }
        let peer = store
            .get_peer(slug)
            .map_err(|e| format!("failed to look up peer `{slug}`: {e}"))?
            .ok_or_else(|| format!("peer `{slug}` does not exist"))?;
        if peer.status == PeerStatus::Closed || peer.status == PeerStatus::Purged {
            return Err(format!(
                "peer `{slug}` is {} and cannot execute turns",
                peer.status.as_str()
            ));
        }
        if peer.peer_session_id != session_id {
            return Err(format!(
                "session `{session_id}` does not match bound peer session `{}`",
                peer.peer_session_id
            ));
        }
        let cwd = PathBuf::from(&peer.cwd);
        verify_bound_dir(&cwd)?;
        if peer.kind == PeerKind::HostApp
            && peer.host_token_sha256.as_deref().unwrap_or("").is_empty()
        {
            return Err(format!(
                "host-owned peer `{slug}` has a torn host token binding (fail-closed)"
            ));
        }
        return Ok(Some(SessionBindingPolicy {
            peer_slug: slug.to_string(),
            context_id: None,
            is_host_owned: peer.kind == PeerKind::HostApp,
            cwd,
            memory_namespace: peer.memory_namespace,
            extra_read_roots: Vec::new(),
        }));
    }

    Ok(None)
}

/// Fail-closed check whether `peer` is a host-owned app peer (ADR 0007).
/// Used to refuse `peer_respond` by the owning system agent so only the person
/// in the app UI may answer tool approvals for host-owned peers.
pub fn is_host_owned_peer(peer: &PeerRecord) -> bool {
    peer.kind == PeerKind::HostApp || peer.host_token_sha256.is_some()
}
