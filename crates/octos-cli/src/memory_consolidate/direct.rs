//! Synchronous, model-free direct operations on MEMORY.md entries
//! (T-0548, UPCR-2026-RD1002E7E).
//!
//! The `memory/entries`, `memory/edit` and `memory/delete` RPCs land here.
//! Unlike `memory/request` (which only ADMITS a note for the background
//! consolidator), these operations read, mutate and republish MEMORY.md in
//! the caller's request — no model call, and no dependency on the
//! memory-refresh toggle or worker.
//!
//! Mutual exclusion with background consolidation: every writer — a direct
//! edit/delete here AND [`super::run_consolidation`] — holds the profile
//! memory dir's `.write.lock` flock for its whole read-modify-publish
//! critical section. A direct edit therefore runs entirely before or
//! entirely after a consolidation run; a consolidation plan built from a
//! pre-edit snapshot can never be published over the edit (no lost edit, no
//! resurrected entry). The `.refresh.lock` stays the service-ownership
//! lock; `.write.lock` is the per-mutation lock and is held only for the
//! duration of one pass.
//!
//! Ordering with already-queued `memory/request` notes on the same id:
//! staged notes are NOT rewritten by a direct operation. A queued `forget`
//! for a directly deleted id is consumed by the next consolidation's
//! already-satisfied pre-pass (no-op); a queued `correct` whose target a
//! direct delete removed is retired by the engine's orphan-correction rule;
//! a queued `correct` whose target a direct edit rewrote still rides the
//! next merge — user asks apply in submission order, the direct edit first.
//! All of those are pre-existing engine behaviors; the direct operation
//! only guarantees the file state they start from.

use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use eyre::{Result, WrapErr};
use fs2::FileExt;

use super::apply::{self, ApplyPlan, ScrubTarget};
use super::entry::{self, Entry, ParsedMemory, sha256_hex};
use super::ops::finalize_entry_text;

/// Name of the per-profile memory write lock file (inside the memory dir).
const WRITE_LOCK_FILE: &str = ".write.lock";

/// Held flock on `memory/.write.lock`. Releases on drop.
#[derive(Debug)]
pub struct MemoryWriteLock {
    file: std::fs::File,
}

impl Drop for MemoryWriteLock {
    fn drop(&mut self) {
        if let Err(error) = FileExt::unlock(&self.file) {
            tracing::warn!(%error, "failed to release memory write lock");
        }
    }
}

/// Blocking variant of [`lock_memory_writes`] for callers already on a
/// blocking thread (the direct RPC handlers run the whole mutation in one
/// `spawn_blocking` closure).
pub fn lock_memory_writes_blocking(memory_dir: &Path) -> Result<MemoryWriteLock> {
    std::fs::create_dir_all(memory_dir)
        .wrap_err_with(|| format!("failed to create {}", memory_dir.display()))?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(memory_dir.join(WRITE_LOCK_FILE))
        .wrap_err("failed to open memory write lock")?;
    // Block until the current holder (a consolidation pass or another
    // direct mutation) publishes and releases. Waiting — instead of
    // failing — is what makes a direct edit/delete during an in-progress
    // consolidation land on the PUBLISHED state rather than error out or,
    // worse, interleave with the apply.
    file.lock_exclusive().wrap_err("memory write lock failed")?;
    Ok(MemoryWriteLock { file })
}

/// Acquire the profile memory dir's write lock without blocking the async
/// executor (consolidation entry point).
pub async fn lock_memory_writes(memory_dir: &Path) -> Result<MemoryWriteLock> {
    let memory_dir = memory_dir.to_path_buf();
    tokio::task::spawn_blocking(move || lock_memory_writes_blocking(&memory_dir))
        .await
        .wrap_err("memory write lock task panicked")?
}

/// How a direct edit/delete can fail. The RPC layer maps these onto honest
/// wire errors; the engine changes NOTHING unless it returns `Ok`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectError {
    /// The id is not a live MEMORY.md entry in this profile — unknown id,
    /// wrong profile, or a file without id-addressable entries (legacy).
    NotFound,
    /// The caller's `version` precondition does not match the stored entry.
    /// Carries the CURRENT version so the caller can refresh and retry.
    VersionConflict { current_version: String },
    /// The content cannot be represented as one MEMORY.md entry block.
    InvalidContent(String),
}

impl std::fmt::Display for DirectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "memory entry not found"),
            Self::VersionConflict { .. } => write!(f, "memory entry version conflict"),
            Self::InvalidContent(reason) => write!(f, "invalid entry content: {reason}"),
        }
    }
}

impl std::error::Error for DirectError {}

/// Read and parse MEMORY.md into entries. A missing file or a LEGACY file
/// (no id-bearing blocks — INIT has not run yet) yields an empty list: no
/// id-addressable entries exist either way. A mixed/duplicate-id file fails
/// closed, exactly as the consolidation engine refuses to guess.
pub fn list_entries(memory_dir: &Path) -> Result<Vec<Entry>> {
    let content = match std::fs::read_to_string(memory_dir.join("MEMORY.md")) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).wrap_err("failed to read MEMORY.md"),
    };
    match entry::parse_memory_md(&content)? {
        ParsedMemory::Entries(entries) => Ok(entries),
        ParsedMemory::Legacy(_) => Ok(Vec::new()),
    }
}

/// The version precondition an edit/delete advertises: SHA-256 hex of the
/// stored entry text (id token included) — same digest the consolidation
/// engine uses for hash-bound restores.
pub fn entry_version(entry: &Entry) -> String {
    entry.content_hash()
}

/// Validate direct-edit content into the stored entry text: the caller's
/// body verbatim, with the kernel's standard stamp/id finalization
/// (`(updated: <today>)` appended only when the body carries no stamp — the
/// same rule a merge `update` op follows). Rejects blank content and any
/// content containing a blank line: a blank line would split the block, and
/// the tail block would lack an id — the next parse would fail closed on a
/// "mixed" file.
pub fn build_edited_text(
    content: &str,
    today: NaiveDate,
    entry_id: &str,
) -> Result<String, DirectError> {
    if content.trim().is_empty() {
        return Err(DirectError::InvalidContent(
            "content must be non-blank".to_string(),
        ));
    }
    if content.lines().any(|line| line.trim().is_empty()) {
        return Err(DirectError::InvalidContent(
            "content must be a single block: empty lines would split the entry".to_string(),
        ));
    }
    Ok(finalize_entry_text(content, false, today, entry_id))
}

/// Find the live entry and check the caller's version precondition.
/// Shared by edit and delete so both fail identically on stale views.
fn find_versioned<'e>(
    entries: &'e [Entry],
    entry_id: &str,
    expected_version: &str,
) -> Result<(usize, &'e Entry), DirectError> {
    let (index, entry) = entries
        .iter()
        .enumerate()
        .find(|(_, e)| e.id == entry_id)
        .ok_or(DirectError::NotFound)?;
    let current_version = entry_version(entry);
    if current_version != expected_version {
        return Err(DirectError::VersionConflict { current_version });
    }
    Ok((index, entry))
}

/// What a direct edit stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditReceipt {
    pub entry_id: String,
    /// The entry's NEW version — SHA-256 of the stored text after the
    /// stamp/id finalization.
    pub version: String,
}

/// Synchronously replace one entry's body with `content`, verbatim.
/// The id and position are unchanged; the freshness stamp follows the
/// kernel's existing `finalize_entry_text` rule. The previous file is kept
/// as `MEMORY.md.bak`, matching a merge without hard deletes.
///
/// The CALLER holds the write lock. On `Err` the file is untouched
/// (the publish itself is atomic temp+rename).
pub fn edit_entry(
    memory_dir: &Path,
    entry_id: &str,
    expected_version: &str,
    content: &str,
    today: NaiveDate,
) -> Result<Result<EditReceipt, DirectError>> {
    let new_text = match build_edited_text(content, today, entry_id) {
        Ok(text) => text,
        Err(error) => return Ok(Err(error)),
    };
    let mut entries = list_entries(memory_dir)?;
    let (index, _) = match find_versioned(&entries, entry_id, expected_version) {
        Ok(found) => found,
        Err(error) => return Ok(Err(error)),
    };
    let version = sha256_hex(&new_text);
    entries[index] = Entry {
        id: entry_id.to_string(),
        text: new_text,
    };
    apply::write_memory_md(memory_dir, &entries, true)?;
    Ok(Ok(EditReceipt {
        entry_id: entry_id.to_string(),
        version,
    }))
}

/// What a direct delete removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteReceipt {
    pub entry_id: String,
    /// The version (SHA-256 of the stored text) that was deleted.
    pub version: String,
}

/// Synchronously delete one entry with the SAME effect as a completed
/// id-bound forget: the entry leaves MEMORY.md, archived blocks naming the
/// id are removed whole, bank/daily-note copies are line-scrubbed,
/// `.bak`/`.prev` backups are deleted, and untrusted staging copies are
/// removed — nothing of the entry is left. Host-authored staging notes are
/// preserved by the apply layer and retire on the next consolidation (see
/// the module docs for the ordering contract).
///
/// The CALLER holds the write lock. A partial failure (e.g. an archive
/// rewrite succeeds and the MEMORY.md publish then fails) is reported as
/// `Err` — never as success; the error message from the RPC layer says so.
pub fn delete_entry(
    memory_dir: &Path,
    entry_id: &str,
    expected_version: &str,
    today: NaiveDate,
) -> Result<Result<DeleteReceipt, DirectError>> {
    let entries = list_entries(memory_dir)?;
    let (index, entry) = match find_versioned(&entries, entry_id, expected_version) {
        Ok(found) => found,
        Err(error) => return Ok(Err(error)),
    };
    let version = entry_version(entry);
    let mut remaining = entries.clone();
    remaining.remove(index);
    let plan = ApplyPlan {
        final_entries: remaining,
        hard_deletes: vec![ScrubTarget {
            entry_id: entry_id.to_string(),
            folded_lines: entry.folded_lines(),
            // No authorizing note: the RPC caller IS the authority. The
            // apply layer treats an empty path as a no-op delete and still
            // runs the full scrub pipeline.
            authorizing_note: PathBuf::new(),
            originating_pending: Vec::new(),
        }],
        ..ApplyPlan::default()
    };
    apply::apply_plan(memory_dir, today, &plan)?;
    Ok(Ok(DeleteReceipt {
        entry_id: entry_id.to_string(),
        version,
    }))
}
