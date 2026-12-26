//! Disk mutation layer — the sensitive-safe, id-exact apply order.
//!
//! For a validated merge:
//! 1. hard-delete scrub: delete authorizing/originating note files, delete
//!    `.bak`/`.prev` backups outright (never scrub-edit them), scrub
//!    LINE-EXACT matches from archive and bank entity files, whole-file
//!    delete any staging file containing an exact entry line;
//! 2. atomically write the new MEMORY.md (temp + fsync + rename, same dir;
//!    `.bak` copy of the previous file ONLY on merges without hard deletes);
//! 3. append archived entries to `memory/archive/YYYY-MM.md`;
//! 4. delete consumed staging files and write pending-note rewrites.
//!
//! A crash anywhere leaves staging intact until step 4, so a re-run is safe.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use eyre::{Result, WrapErr};

use super::entry::{Entry, content_folded_lines, render_memory_md, sha256_hex, split_blocks};
use super::staging::{NoteFile, list_md_files};

/// One hard-deleted entry's scrub set.
#[derive(Debug, Clone)]
pub struct ScrubTarget {
    pub entry_id: String,
    pub folded_lines: Vec<String>,
    pub authorizing_note: PathBuf,
    pub originating_pending: Vec<PathBuf>,
}

impl ScrubTarget {
    fn line_matches(&self, line: &str) -> bool {
        line.contains(&self.entry_id)
            || content_folded_lines(line)
                .first()
                .is_some_and(|folded| self.folded_lines.contains(folded))
    }
}

/// The full validated plan, resolved down to file operations.
#[derive(Debug, Default)]
pub struct ApplyPlan {
    pub final_entries: Vec<Entry>,
    pub archive_appends: Vec<String>,
    pub hard_deletes: Vec<ScrubTarget>,
    pub archive_block_removals: Vec<String>,
    pub consumed_files: Vec<PathBuf>,
    pub pending_rewrites: Vec<(PathBuf, String)>,
    pub pending_deletes: Vec<PathBuf>,
}

/// What the apply pass actually did (informational).
#[derive(Debug, Default)]
pub struct ApplyReport {
    pub scrub_deleted_staging: Vec<PathBuf>,
}

/// Atomically write `content` to `path`: same-dir temp file, fsync, rename.
pub fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| eyre::eyre!("no parent dir for {}", path.display()))?;
    std::fs::create_dir_all(dir).wrap_err_with(|| format!("failed to create {}", dir.display()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .wrap_err_with(|| format!("failed to create temp file in {}", dir.display()))?;
    tmp.write_all(content.as_bytes())
        .wrap_err("failed to write temp file")?;
    tmp.as_file().sync_all().wrap_err("failed to fsync")?;
    tmp.persist(path)
        .wrap_err_with(|| format!("failed to rename into {}", path.display()))?;
    Ok(())
}

/// Write MEMORY.md atomically. When `backup` is set, the previous file is
/// copied to `MEMORY.md.bak` first (merges without hard deletes).
pub fn write_memory_md(memory_dir: &Path, entries: &[Entry], backup: bool) -> Result<()> {
    let path = memory_dir.join("MEMORY.md");
    if backup && path.exists() {
        std::fs::copy(&path, memory_dir.join("MEMORY.md.bak"))
            .wrap_err("failed to copy MEMORY.md.bak")?;
    }
    atomic_write(&path, &render_memory_md(entries))
}

pub(super) fn remove_file_if_exists(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).wrap_err_with(|| format!("failed to delete {}", path.display())),
    }
}

fn read_text(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).wrap_err_with(|| format!("failed to read {}", path.display()))
}

fn delete_backups(dir: &Path) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).wrap_err_with(|| format!("failed to list {}", dir.display())),
    };
    for entry in entries {
        let path = entry?.path();
        let file_type = std::fs::symlink_metadata(&path)
            .wrap_err_with(|| format!("failed to stat {}", path.display()))?
            .file_type();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            delete_backups(&path)?;
        } else if path.extension().is_some_and(|e| e == "bak" || e == "prev") {
            remove_file_if_exists(&path)?;
        }
    }
    Ok(())
}

/// All archive month files.
pub fn archive_files(memory_dir: &Path) -> Result<Vec<PathBuf>> {
    list_md_files(&memory_dir.join("archive"))
}

/// Find a block in any archive file whose exact text hashes to
/// `content_hash`. Byte-identical restore starts here.
pub fn find_archive_block_by_hash(
    memory_dir: &Path,
    content_hash: &str,
) -> Result<Option<(PathBuf, String)>> {
    for path in archive_files(memory_dir)? {
        for block in split_blocks(&read_text(&path)?) {
            if sha256_hex(&block) == content_hash {
                return Ok(Some((path, block)));
            }
        }
    }
    Ok(None)
}

/// Rewrite one block file: drop exact blocks in `block_removals`, drop lines
/// matching any scrub target, delete the file entirely when nothing is left.
///
/// `drop_blocks_naming_id`: for ARCHIVE files, any block carrying a
/// hard-deleted entry's `^m…` id token is an archived VERSION of that
/// entry — older versions have lines that differ from the current entry
/// text, so line-exact scrubbing would leave sensitive remnants. Such
/// blocks are removed whole. Bank entity pages keep line-exact scrubbing
/// (their blocks are not entry versions; whole-block removal would be
/// collateral).
fn rewrite_block_file(
    path: &Path,
    block_removals: &[String],
    scrubs: &[ScrubTarget],
    drop_blocks_naming_id: bool,
) -> Result<()> {
    let content = read_text(path)?;
    let mut kept_blocks = Vec::new();
    for block in split_blocks(&content) {
        if block_removals.contains(&block)
            || (drop_blocks_naming_id && scrubs.iter().any(|s| block.contains(&s.entry_id)))
        {
            continue;
        }
        let kept: Vec<&str> = block
            .lines()
            .filter(|line| !scrubs.iter().any(|s| s.line_matches(line)))
            .collect();
        if !kept.is_empty() {
            kept_blocks.push(kept.join("\n"));
        }
    }
    if kept_blocks.is_empty() {
        remove_file_if_exists(path)?;
        return Ok(());
    }
    let mut out = kept_blocks.join("\n\n");
    out.push('\n');
    if out != content {
        atomic_write(path, &out)?;
    }
    Ok(())
}

/// Injectable daily-note files (`YYYY-MM-DD.md`) in the memory root —
/// they feed `get_injectable_context` and must honor hard-delete scrubs.
fn daily_note_files(memory_dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(memory_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).wrap_err("failed to read memory dir"),
    };
    Ok(entries
        .flatten()
        .map(|e| e.path())
        .filter(|path| {
            path.extension().is_some_and(|e| e == "md")
                && path.file_stem().and_then(|s| s.to_str()).is_some_and(|s| {
                    s.len() == 10
                        && s.bytes().enumerate().all(|(i, b)| match i {
                            4 | 7 => b == b'-',
                            _ => b.is_ascii_digit(),
                        })
                })
        })
        .collect())
}

/// Line-scrub one daily-note file; delete it when nothing is left.
fn scrub_daily_note(path: &Path, scrubs: &[ScrubTarget]) -> Result<()> {
    let content = read_text(path)?;
    let kept: Vec<&str> = content
        .lines()
        .filter(|line| !scrubs.iter().any(|s| s.line_matches(line)))
        .collect();
    let mut out = kept.join("\n");
    if out.trim().is_empty() {
        remove_file_if_exists(path)?;
        return Ok(());
    }
    out.push('\n');
    if out != content {
        atomic_write(path, &out)?;
    }
    Ok(())
}

/// True when the file's FRONTMATTER declares `origin: host`. Only the
/// fenced header counts — untrusted note bodies could contain the literal
/// and must not gain scrub immunity.
pub(super) fn frontmatter_declares_host(content: &str) -> bool {
    let Some(rest) = content
        .strip_prefix("---")
        .and_then(|s| s.strip_prefix("\r\n").or_else(|| s.strip_prefix('\n')))
    else {
        return false;
    };
    for line in rest.lines() {
        if line.trim_end() == "---" {
            return false;
        }
        if line.trim() == "origin: host" {
            return true;
        }
    }
    false
}

/// Does this staging file contain an exact (whitespace-folded) line of any
/// hard-deleted entry? Whole-file-delete if so — staging bodies are
/// untrusted and cannot be safely partially edited.
fn staging_file_matches(content: &str, scrubs: &[ScrubTarget]) -> bool {
    content
        .lines()
        .any(|line| scrubs.iter().any(|s| s.line_matches(line)))
}

/// Shared hard-delete scrub across backups, archives, bank entities, daily
/// notes, and untrusted staging files. Returns whole-file-deleted staging paths.
fn scrub_surfaces(
    memory_dir: &Path,
    targets: &[ScrubTarget],
    skip_request_notes: bool,
) -> Result<Vec<PathBuf>> {
    delete_backups(memory_dir)?;
    for path in archive_files(memory_dir)? {
        rewrite_block_file(&path, &[], targets, true)?;
    }
    for path in list_md_files(&memory_dir.join("bank").join("entities"))? {
        rewrite_block_file(&path, &[], targets, false)?;
    }
    for path in daily_note_files(memory_dir)? {
        scrub_daily_note(&path, targets)?;
    }
    let mut deleted_staging = Vec::new();
    for dir in ["notes", "extract"] {
        for path in list_md_files(&memory_dir.join("staging").join(dir))? {
            if skip_request_notes
                && targets
                    .iter()
                    .any(|t| t.authorizing_note == path || t.originating_pending.contains(&path))
            {
                continue;
            }
            let content = read_text(&path)?;
            if dir == "notes" && frontmatter_declares_host(&content) {
                continue;
            }
            if staging_file_matches(&content, targets) {
                remove_file_if_exists(&path)?;
                deleted_staging.push(path);
            }
        }
    }
    Ok(deleted_staging)
}

/// Execute the apply order.
///
/// Crash-safety invariants the ordering guarantees:
/// - Archived/interim content is appended (step 2) BEFORE the pending
///   binding claims `interim_archived` (step 2.5) and BEFORE the entries
///   leave MEMORY.md (step 3) — the confirmation path resolves interim
///   candidates by hash in the archive, so the copy must exist first;
///   content is never in neither place, and re-runs skip identical
///   blocks instead of duplicating.
/// - The hash-bound pending metadata (step 2.5) is durable BEFORE any
///   entry is hidden from MEMORY.md — a crash can never orphan
///   interim-archived candidates without their binding record; the
///   orchestrator re-hides still-live interim candidates on recovery.
/// - The authorizing forget note (step 4) outlives the MEMORY.md write —
///   a crash before publication leaves the durable request in staging and
///   the next run re-plans the delete; a re-run whose target id is
///   already gone treats the note as satisfied (see the orchestrator).
/// - Restored blocks leave the archive (step 4) only AFTER they are back
///   in MEMORY.md.
pub fn apply_plan(memory_dir: &Path, today: NaiveDate, plan: &ApplyPlan) -> Result<ApplyReport> {
    let mut report = ApplyReport::default();
    let has_hard_deletes = !plan.hard_deletes.is_empty();
    if !has_hard_deletes && !plan.archive_block_removals.is_empty() {
        eyre::bail!("archive block removals without hard deletes");
    }

    if has_hard_deletes {
        report.scrub_deleted_staging = scrub_surfaces(memory_dir, &plan.hard_deletes, true)?;
    }

    if !plan.archive_appends.is_empty() {
        let dir = memory_dir.join("archive");
        std::fs::create_dir_all(&dir)
            .wrap_err_with(|| format!("failed to create {}", dir.display()))?;
        let path = dir.join(format!("{}.md", today.format("%Y-%m")));
        let existing = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).wrap_err_with(|| format!("failed to read {}", path.display())),
        };
        let mut blocks = split_blocks(&existing);
        for block in &plan.archive_appends {
            if plan
                .hard_deletes
                .iter()
                .any(|t| block.contains(&t.entry_id))
            {
                continue;
            }
            let cleaned: Vec<&str> = block
                .lines()
                .filter(|line| !plan.hard_deletes.iter().any(|t| t.line_matches(line)))
                .collect();
            if cleaned.is_empty() {
                continue;
            }
            let cleaned = cleaned.join("\n");
            if !blocks.contains(&cleaned) {
                blocks.push(cleaned);
            }
        }
        let mut out = blocks.join("\n\n");
        out.push('\n');
        atomic_write(&path, &out)?;
    }

    let scrubbed_so_far: HashSet<&PathBuf> = report.scrub_deleted_staging.iter().collect();
    for (path, content) in &plan.pending_rewrites {
        if !scrubbed_so_far.contains(path) {
            atomic_write(path, content)?;
        }
    }

    let final_entries: Vec<Entry> = if has_hard_deletes {
        plan.final_entries
            .iter()
            .filter_map(|entry| {
                let kept: Vec<&str> = entry
                    .text
                    .lines()
                    .filter(|line| !plan.hard_deletes.iter().any(|t| t.line_matches(line)))
                    .collect();
                if kept.is_empty() {
                    return None;
                }
                let mut text = kept.join("\n");
                if super::pending::strippable_entry_text(&Entry {
                    id: entry.id.clone(),
                    text: text.clone(),
                })
                .trim()
                .is_empty()
                {
                    return None;
                }
                if !text.contains(&entry.id) {
                    text.push_str(&format!(
                        "\n(updated: {}) {}",
                        today.format("%Y-%m-%d"),
                        entry.id
                    ));
                }
                Some(Entry {
                    id: entry.id.clone(),
                    text,
                })
            })
            .collect()
    } else {
        plan.final_entries.clone()
    };
    write_memory_md(memory_dir, &final_entries, !has_hard_deletes)?;

    if has_hard_deletes {
        for target in &plan.hard_deletes {
            remove_file_if_exists(&target.authorizing_note)?;
            for pending in &target.originating_pending {
                remove_file_if_exists(pending)?;
            }
        }
        if !plan.archive_block_removals.is_empty() {
            for path in archive_files(memory_dir)? {
                rewrite_block_file(&path, &plan.archive_block_removals, &[], false)?;
            }
        }
    }
    for path in &plan.pending_deletes {
        remove_file_if_exists(path)?;
    }
    for path in &plan.consumed_files {
        if !scrubbed_so_far.contains(path) {
            remove_file_if_exists(path)?;
        }
    }
    Ok(report)
}

/// Does any archive block name this entry id?
pub(super) fn archive_names_id(memory_dir: &Path, entry_id: &str) -> Result<bool> {
    for path in archive_files(memory_dir)? {
        if read_text(&path)?.contains(entry_id) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Scrub a hard-delete target that exists ONLY in the archive (the live
/// entry was archived/superseded earlier). Id-bound host authority is
/// complete without a merge: remove every archive block naming the id,
/// line-scrub bank copies, delete backups, and whole-file-delete staging
/// copies. Returns false when no archive block names the id.
/// Returns (found, disk-deleted staging paths). The caller must prune the
/// deleted paths from any in-memory batch or their content would still be
/// rendered into the merge prompt.
pub(super) fn scrub_archived_only_target(
    memory_dir: &Path,
    entry_id: &str,
) -> Result<(bool, Vec<PathBuf>)> {
    let mut folded_lines = Vec::new();
    let mut found = false;
    for path in archive_files(memory_dir)? {
        for block in split_blocks(&read_text(&path)?) {
            if block.contains(entry_id) {
                found = true;
                folded_lines.extend(content_folded_lines(&block));
            }
        }
    }
    if !found {
        return Ok((false, Vec::new()));
    }
    let targets = [ScrubTarget {
        entry_id: entry_id.to_string(),
        folded_lines,
        authorizing_note: PathBuf::new(),
        originating_pending: Vec::new(),
    }];
    Ok((true, scrub_surfaces(memory_dir, &targets, false)?))
}

/// Outcome of processing one expired pending note.
#[derive(Debug, Default)]
pub struct ExpiryResult {
    pub restored: Vec<String>,
    pub errors: Vec<String>,
    pub note_deleted: bool,
}

/// Expiry = cancel: restore every interim-archived candidate byte-identically
/// (hash-verified), then delete the pending note. `entries` is the live
/// MEMORY.md entry list — restored entries are appended to it and MEMORY.md
/// is written HERE, before the archive copies are removed, so a crash can
/// never leave a restored entry existing nowhere.
///
/// Idempotent across crashes: a candidate already present in MEMORY.md with
/// a matching hash counts as restored (its archive copy, if any, is still
/// removed).
pub fn apply_expiry(
    memory_dir: &Path,
    note: &NoteFile,
    entries: &mut Vec<Entry>,
) -> Result<ExpiryResult> {
    let mut result = ExpiryResult::default();
    let mut to_restore = Vec::new();
    let mut archive_removals = Vec::new();
    for cand in note
        .candidates
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|c| c.interim_archived)
    {
        if let Some(existing) = entries.iter().find(|e| e.id == cand.entry_id) {
            if existing.content_hash() == cand.content_hash {
                if let Some(found) = find_archive_block_by_hash(memory_dir, &cand.content_hash)? {
                    archive_removals.push(found);
                }
            } else {
                result.errors.push(format!(
                    "pending note {}: candidate {} exists with a different hash — not touching it",
                    note.id, cand.entry_id
                ));
            }
            continue;
        }
        match find_archive_block_by_hash(memory_dir, &cand.content_hash)? {
            Some((path, block)) => {
                to_restore.push(Entry {
                    id: cand.entry_id.clone(),
                    text: block.clone(),
                });
                archive_removals.push((path, block));
            }
            None => result.errors.push(format!(
                "pending note {}: no archive block matches candidate {} hash — cannot restore",
                note.id, cand.entry_id
            )),
        }
    }
    if !result.errors.is_empty() {
        return Ok(result);
    }
    if !to_restore.is_empty() {
        for entry in to_restore {
            result.restored.push(entry.id.clone());
            entries.push(entry);
        }
        write_memory_md(memory_dir, entries, true)?;
    }
    for (path, block) in archive_removals {
        rewrite_block_file(&path, std::slice::from_ref(&block), &[], false)?;
    }
    remove_file_if_exists(&note.path)?;
    result.note_deleted = true;
    Ok(result)
}
