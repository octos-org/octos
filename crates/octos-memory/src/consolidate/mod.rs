//! Memory consolidation engine (memory-refresh design, PR-4).
//!
//! Merges staging notes (`memory/staging/notes/`) and extraction files
//! (`memory/staging/extract/`) into `MEMORY.md` through ONE LLM merge call,
//! under machine-enforced authority gates: the model proposes ops, Rust
//! decides what is allowed based exclusively on host-written metadata.
//!
//! The engine is a leaf: everything arrives as parameters, all file IO stays
//! under the profile's memory directory. Wiring into schedulers/CLI lands in
//! a later integration PR (the PR-3 `memory_refresh` service is the caller).
//!
//! Run shape:
//! 1. load staging + MEMORY.md (INIT-migrate a legacy file in place);
//! 2. cancel expired pending-confirm notes (restore interim archives);
//! 3. skip early when there is nothing consumable — zero provider calls;
//! 4. bind free-text host forget notes to candidate entries (Rust-side);
//! 5. one `provider.chat()` (strict JSON; one corrective re-ask max). A
//!    failed call fails the merge and counts against the batch's asks;
//! 6. validate every op against the authority gates — any violation rejects
//!    the WHOLE merge, staging stays intact;
//! 7. apply in the sensitive-safe order (`apply.rs`), then delete consumed
//!    staging files.

pub mod apply;
pub mod direct;
pub mod entry;
pub mod ops;
pub mod pending;
pub mod prompt;
pub mod staging;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, Utc};
use eyre::{Result, WrapErr};
use futures::StreamExt;
use octos_llm::{Block, Event, LlmProvider, Message, Options, Request, Role, Usage};

use apply::{ApplyPlan, ScrubTarget, find_archive_block_by_hash};
use entry::{Entry, ParsedMemory, estimate_tokens, render_memory_md};
use ops::{CheckedOp, ValidationCtx};
use staging::{NoteFile, NoteKind, NoteOrigin, PendingCandidate, StagingBatch};

/// A staging file that participated in this many consecutive failed batches
/// is signalled for quarantine (the CALLER moves it; host/user_request notes
/// are never signalled).
const QUARANTINE_THRESHOLD: u32 = 2;
/// Failure-count sidecar (not `.md`, so staging scans ignore it).
const FAILURE_TRACKER_FILE: &str = ".consolidate_failures.json";
/// An ask the model must honor (a host note other than a forget, or any
/// user_request) is never quarantined: after this many consecutive failed
/// merges it is parked in `staging/failed/` with a reason its requester can
/// read (#3253). Retrying it forever spent provider tokens on every pass and
/// told nobody.
pub const STUCK_ASK_THRESHOLD: u32 = 3;
/// Where a stuck ask is parked, beside its reason (`<stem>.json`).
const FAILED_ASKS_DIR: &str = "failed";

/// Parameters for one consolidation run.
#[derive(Debug, Clone)]
pub struct ConsolidateParams {
    pub memory_dir: PathBuf,
    pub max_memory_file_tokens: usize,
    pub unused_days: u32,
    pub pending_confirm_days: u32,
    pub allow_merge: bool,
    pub today: NaiveDate,
    pub now: DateTime<Utc>,
}

// Preserve the conservative background default unless explicitly configured.
fn consolidation_budget(value: Option<&str>) -> u32 {
    value
        .and_then(|raw| raw.trim().parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(4096)
}

#[test]
fn consolidation_budget_accepts_large_overrides() {
    assert_eq!(consolidation_budget(Some(" 100000 ")), 100000);
    for invalid in [None, Some("0"), Some("-1"), Some("invalid")] {
        assert_eq!(consolidation_budget(invalid), 4096);
    }
}

impl ConsolidateParams {
    pub fn new(memory_dir: PathBuf) -> Self {
        Self {
            memory_dir,
            max_memory_file_tokens: 8000,
            unused_days: 30,
            pending_confirm_days: 7,
            allow_merge: true,
            today: chrono::Local::now().date_naive(),
            now: Utc::now(),
        }
    }
}

/// Lifecycle state of a pending-confirm note as surfaced in the outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingState {
    Created,
    Waiting,
    Confirmed,
    Expired,
    HashMismatch,
}

/// One pending note surfaced in the outcome. Content is intentionally NOT
/// carried (sensitive notes stay scrubbed); only ids and metadata.
#[derive(Debug, Clone)]
pub struct PendingStatus {
    pub note_id: String,
    pub state: PendingState,
    pub candidate_ids: Vec<String>,
    pub sensitive: bool,
    pub expires_at: Option<DateTime<FixedOffset>>,
}

/// What one consolidation run did.
#[derive(Debug, Default)]
pub struct ConsolidateOutcome {
    pub skipped_clean: bool,
    pub init_performed: bool,
    pub merge_applied: bool,
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub superseded: Vec<String>,
    pub archived: Vec<String>,
    pub hard_deleted: Vec<String>,
    pub dropped: Vec<(String, String)>,
    pub consumed_staging_files: usize,
    pub scrub_deleted_staging: Vec<PathBuf>,
    pub pending_notes: Vec<PendingStatus>,
    pub quarantine_candidates: Vec<PathBuf>,
    pub failed_asks: Vec<PathBuf>,
    pub held_back_asks: usize,
    pub token_usage: Usage,
    pub provider_attempts: u32,
    pub errors: Vec<String>,
}

/// A parked ask's state as its requester sees it (#3253).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailedAsk {
    pub reason: String,
    pub attempts: u32,
    pub failed_at: DateTime<Utc>,
}

/// A merge that did not happen, and what it is held against.
enum MergeFailure {
    /// The model answered, unusably: every staged file of the batch.
    Rejected(String),
    /// The model call itself failed (#3257 review): only the asks, which back
    /// off and are parked like any failing ask. The rest of staging is not at
    /// fault, so an outage never quarantines it; the refresh budget, charged
    /// for the call, bounds its retries.
    CallFailed(String),
}

fn cands_of(note: &NoteFile) -> &[PendingCandidate] {
    note.candidates.as_deref().unwrap_or_default()
}

fn is_host_forget(note: &NoteFile) -> bool {
    note.origin == NoteOrigin::Host && note.kind == NoteKind::Forget
}

/// An ask the model must honor: a host note other than a forget (forgets
/// are executed or parked Rust-side), or any user_request.
fn is_must_honor(note: &NoteFile) -> bool {
    (note.origin == NoteOrigin::Host && note.kind != NoteKind::Forget)
        || note.kind == NoteKind::UserRequest
}

fn pending_status(note: &NoteFile, state: PendingState) -> PendingStatus {
    PendingStatus {
        note_id: note.id.clone(),
        state,
        candidate_ids: cands_of(note).iter().map(|c| c.entry_id.clone()).collect(),
        sensitive: note.sensitive,
        expires_at: note.expires_at,
    }
}

fn bind_candidates(note_content: &str, entries: &[Entry]) -> Vec<PendingCandidate> {
    pending::compute_candidates(note_content, entries)
        .into_iter()
        .filter_map(|(entry_id, _)| {
            let e = entries.iter().find(|e| e.id == entry_id)?;
            Some(PendingCandidate {
                entry_id,
                content_hash: e.content_hash(),
                interim_archived: false,
            })
        })
        .collect()
}

fn push_hard_delete(
    plan: &mut ApplyPlan,
    outcome: &mut ConsolidateOutcome,
    entry_id: String,
    text: String,
    authorizing_note: PathBuf,
    originating_pending: Vec<PathBuf>,
) {
    let folded_lines = Entry {
        id: entry_id.clone(),
        text,
    }
    .folded_lines();
    plan.hard_deletes.push(ScrubTarget {
        entry_id: entry_id.clone(),
        folded_lines,
        authorizing_note,
        originating_pending,
    });
    outcome.hard_deleted.push(entry_id);
}

fn verify_candidates(
    memory_dir: &Path,
    cands: &[PendingCandidate],
    entries: &[Entry],
    is_confirmed: impl Fn(&str) -> bool,
    interim_texts: &mut HashMap<String, String>,
    restores: &mut HashMap<String, String>,
) -> Result<Option<String>> {
    for cand in cands {
        let confirmed = is_confirmed(&cand.entry_id);
        if cand.interim_archived {
            match find_archive_block_by_hash(memory_dir, &cand.content_hash)? {
                Some((_, block)) => {
                    let target = if confirmed {
                        &mut *interim_texts
                    } else {
                        &mut *restores
                    };
                    target.insert(cand.entry_id.clone(), block);
                }
                None => return Ok(Some(cand.entry_id.clone())),
            }
        } else if confirmed
            && entries
                .iter()
                .find(|e| e.id == cand.entry_id)
                .is_none_or(|e| e.content_hash() != cand.content_hash)
        {
            return Ok(Some(cand.entry_id.clone()));
        }
    }
    Ok(None)
}

fn apply_restores(
    restores: &HashMap<String, String>,
    working: &mut Vec<Entry>,
    plan: &mut ApplyPlan,
    mut taken_ids: Option<&mut HashSet<String>>,
) {
    for (entry_id, block) in restores {
        plan.archive_block_removals.push(block.clone());
        if !working.iter().any(|e| e.id == *entry_id) {
            working.push(Entry {
                id: entry_id.clone(),
                text: block.clone(),
            });
            if let Some(taken) = taken_ids.as_deref_mut() {
                taken.insert(entry_id.clone());
            }
        }
    }
}

fn park_note_into_plan(
    note: &NoteFile,
    mut candidates: Vec<PendingCandidate>,
    pending_confirm_days: u32,
    working: &mut Vec<Entry>,
    plan: &mut ApplyPlan,
    outcome: &mut ConsolidateOutcome,
) -> (Vec<PendingCandidate>, DateTime<FixedOffset>) {
    if note.sensitive {
        for cand in &mut candidates {
            if let Some(pos) = working.iter().position(|e| e.id == cand.entry_id) {
                plan.archive_appends.push(working.remove(pos).text);
                cand.interim_archived = true;
            }
        }
    }
    let expires_at = note.created_at + Duration::days(i64::from(pending_confirm_days));
    plan.pending_rewrites.push((
        note.path.clone(),
        note.render_pending(&candidates, &expires_at),
    ));
    outcome.pending_notes.push(PendingStatus {
        note_id: note.id.clone(),
        state: PendingState::Created,
        candidate_ids: candidates.iter().map(|c| c.entry_id.clone()).collect(),
        sensitive: note.sensitive,
        expires_at: Some(expires_at),
    });
    (candidates, expires_at)
}

/// Internal per-run state container that avoids threading 6 parameters through
/// every consolidation phase and eliminates redundant `entries` clones.
struct Consolidator<'a> {
    dir: &'a Path,
    params: &'a ConsolidateParams,
    batch: StagingBatch,
    entries: Vec<Entry>,
    waiting: Vec<NoteFile>,
    taken_ids: HashSet<String>,
    outcome: ConsolidateOutcome,
}

impl<'a> Consolidator<'a> {
    fn prune_scrubbed(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let scrubbed: HashSet<&PathBuf> = paths.iter().collect();
        self.batch.notes.retain(|n| !scrubbed.contains(&n.path));
        self.batch
            .extractions
            .retain(|e| !scrubbed.contains(&e.path));
        self.batch
            .parse_failures
            .retain(|(p, _, _)| !scrubbed.contains(p));
    }

    fn reload_entries(&mut self, what: &str) -> Result<()> {
        let published = std::fs::read_to_string(self.dir.join("MEMORY.md"))
            .wrap_err_with(|| format!("failed to re-read MEMORY.md after {what}"))?;
        if let ParsedMemory::Entries(parsed) = entry::parse_memory_md(&published)? {
            self.entries = parsed;
        }
        Ok(())
    }

    fn all_named_gone(&self, named: &[String], frozen_ids: &HashSet<String>) -> Result<bool> {
        for id in named {
            if frozen_ids.contains(id)
                || self.entries.iter().any(|e| &e.id == id)
                || apply::archive_names_id(self.dir, id)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Staging paths that must NEVER be signalled for quarantine: host notes and
    /// user_request notes (parsed), plus parse failures whose raw content claims
    /// either.
    fn protected_paths(&self) -> HashSet<PathBuf> {
        self.batch
            .notes
            .iter()
            .filter(|n| n.origin == NoteOrigin::Host || n.kind == NoteKind::UserRequest)
            .map(|n| n.path.clone())
            .chain(
                self.batch
                    .parse_failures
                    .iter()
                    .filter(|(_, _, protected)| *protected)
                    .map(|(p, _, _)| p.clone()),
            )
            .collect()
    }

    fn parse_failed_paths(&self) -> Vec<PathBuf> {
        self.batch
            .parse_failures
            .iter()
            .map(|(p, _, _)| p.clone())
            .collect()
    }

    /// Rust-only parking of free-text host forget notes (no provider): bind
    /// candidates, interim-archive sensitive ones, persist the pending note.
    /// Used by the budget-exhausted path and by merge-FAILURE paths so a
    /// sensitive ask hides its data even when the merge never succeeds.
    fn park_free_text_forgets(&mut self, sensitive_only: bool, record_parked: bool) -> Result<()> {
        let mut plan = ApplyPlan::default();
        let mut parked_out = Vec::new();
        for note in &self.batch.notes {
            if !note.is_free_text_forget()
                || (sensitive_only && !note.sensitive)
                || self
                    .outcome
                    .pending_notes
                    .iter()
                    .any(|p| p.note_id == note.id && p.state == PendingState::Created)
            {
                continue;
            }
            let candidates = bind_candidates(&note.content, &self.entries);
            let (candidates, expires_at) = park_note_into_plan(
                note,
                candidates,
                self.params.pending_confirm_days,
                &mut self.entries,
                &mut plan,
                &mut self.outcome,
            );
            let mut parked = note.clone();
            parked.candidates = Some(candidates);
            parked.expires_at = Some(expires_at);
            parked_out.push(parked);
        }
        if !parked_out.is_empty() {
            plan.final_entries = self.entries.clone();
            apply::apply_plan(self.dir, self.params.today, &plan)?;
            if record_parked {
                let ids: HashSet<String> = parked_out.iter().map(|n| n.id.clone()).collect();
                self.batch.notes.retain(|n| !ids.contains(&n.id));
                self.waiting.extend(parked_out);
            }
        }
        Ok(())
    }

    /// Rust-side execution of id-bound host forgets on live, unfrozen entries
    /// (full scrub pipeline, no provider). `sensitive_only` gates the
    /// sensitive-first isolation pass; the budget-exhausted pass runs it for
    /// every id-bound host forget. Fully honored notes are consumed; partially
    /// honored ones survive as the confirmation for their frozen ids.
    fn execute_id_bound_forgets(&mut self, sensitive_only: bool) -> Result<()> {
        let frozen_ids: HashSet<String> = self
            .waiting
            .iter()
            .flat_map(cands_of)
            .map(|c| c.entry_id.clone())
            .collect();
        let mut plan = ApplyPlan::default();
        let mut executed = Vec::new();
        let mut satisfied_no_op = Vec::new();

        for (i, note) in self.batch.notes.iter().enumerate() {
            if !is_host_forget(note) {
                continue;
            }
            let named = note.named_entry_ids();
            if named.is_empty() {
                continue;
            }
            if sensitive_only && !note.sensitive {
                if self.all_named_gone(&named, &frozen_ids)? {
                    satisfied_no_op.push(i);
                }
                continue;
            }
            let mut targets: Vec<usize> = named
                .iter()
                .filter(|id| !frozen_ids.contains(*id))
                .filter_map(|id| self.entries.iter().position(|e| &e.id == id))
                .collect();
            targets.sort_unstable_by(|a, b| b.cmp(a));
            targets.dedup();
            if targets.is_empty() {
                if self.all_named_gone(&named, &frozen_ids)? {
                    satisfied_no_op.push(i);
                }
                continue;
            }
            let mut all_covered = true;
            for id in &named {
                if frozen_ids.contains(id)
                    || (!self.entries.iter().any(|e| &e.id == id)
                        && apply::archive_names_id(self.dir, id)?)
                {
                    all_covered = false;
                    break;
                }
            }
            let authorizing = if all_covered {
                note.path.clone()
            } else {
                PathBuf::new()
            };
            for pos in targets {
                let entry = self.entries.remove(pos);
                push_hard_delete(
                    &mut plan,
                    &mut self.outcome,
                    entry.id,
                    entry.text,
                    authorizing.clone(),
                    Vec::new(),
                );
            }
            if all_covered {
                executed.push(i);
            }
        }

        if plan.hard_deletes.is_empty() && satisfied_no_op.is_empty() {
            return Ok(());
        }
        let mut consumed: Vec<(PathBuf, String, bool)> = executed
            .iter()
            .map(|&i| {
                (
                    self.batch.notes[i].path.clone(),
                    self.batch.notes[i].id.clone(),
                    false,
                )
            })
            .chain(satisfied_no_op.iter().map(|&i| {
                (
                    self.batch.notes[i].path.clone(),
                    self.batch.notes[i].id.clone(),
                    true,
                )
            }))
            .collect();
        consumed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        consumed.dedup_by(|a, b| a.0 == b.0);

        if !plan.hard_deletes.is_empty() {
            plan.final_entries = self.entries.clone();
            let report = apply::apply_plan(self.dir, self.params.today, &plan)?;
            self.prune_scrubbed(&report.scrub_deleted_staging);
            self.reload_entries("Rust-side apply")?;
        }
        for (path, note_id, delete_file) in consumed {
            self.batch.notes.retain(|n| n.path != path);
            if delete_file {
                apply::remove_file_if_exists(&path)?;
            }
            self.outcome.dropped.push((
                note_id,
                "executed Rust-side (id-bound host authority)".to_string(),
            ));
        }
        Ok(())
    }

    /// Rust-side confirmation of pending forgets (no provider): an id-bound
    /// host forget naming a FROZEN id is the user's hash-bound confirmation of
    /// a parked pending note. Deterministic, so an exhausted merge budget must
    /// not defer it. Mirrors section 7's semantics: verify EVERY candidate of
    /// an affected pending note, hard-delete the confirmed ids, restore the
    /// unconfirmed interim ones byte-identically, delete the pending + confirm
    /// notes. Any hash mismatch → no destructive action (left for a merged
    /// run, which also recomputes bindings).
    fn confirm_pending_rust_side(&mut self, sensitive_only: bool) -> Result<()> {
        let mut plan = ApplyPlan::default();
        let mut consumed_confirms = Vec::new();
        let mut confirmed_pending_ids = HashSet::new();

        for note in &self.batch.notes {
            if !is_host_forget(note) || (sensitive_only && !note.sensitive) {
                continue;
            }
            let named = note.named_entry_ids();
            if named.is_empty() {
                continue;
            }
            let affected: Vec<usize> = self
                .waiting
                .iter()
                .enumerate()
                .filter(|(_, w)| {
                    cands_of(w)
                        .iter()
                        .any(|c| named.iter().any(|n| n == &c.entry_id))
                })
                .map(|(idx, _)| idx)
                .collect();
            if affected.is_empty() {
                continue;
            }
            let (mut interim_texts, mut restores) = (HashMap::new(), HashMap::new());
            let mut verified = true;
            for &wi in &affected {
                if verify_candidates(
                    self.dir,
                    cands_of(&self.waiting[wi]),
                    &self.entries,
                    |id| named.iter().any(|n| n == id),
                    &mut interim_texts,
                    &mut restores,
                )?
                .is_some()
                {
                    verified = false;
                    break;
                }
            }
            if !verified {
                continue;
            }
            restores.retain(|id, _| !named.iter().any(|n| n == id));

            let affected_paths: Vec<PathBuf> = affected
                .iter()
                .map(|&wi| self.waiting[wi].path.clone())
                .collect();
            for id in &named {
                let text = match self.entries.iter().position(|e| &e.id == id) {
                    Some(pos) => self.entries.remove(pos).text,
                    None => match interim_texts.get(id) {
                        Some(t) => t.clone(),
                        None => continue,
                    },
                };
                push_hard_delete(
                    &mut plan,
                    &mut self.outcome,
                    id.clone(),
                    text,
                    note.path.clone(),
                    affected_paths.clone(),
                );
            }
            apply_restores(&restores, &mut self.entries, &mut plan, None);
            for &wi in &affected {
                let w = &self.waiting[wi];
                plan.pending_deletes.push(w.path.clone());
                self.outcome
                    .pending_notes
                    .push(pending_status(w, PendingState::Confirmed));
                confirmed_pending_ids.insert(w.id.clone());
            }
            consumed_confirms.push((note.path.clone(), note.id.clone()));
        }

        if plan.hard_deletes.is_empty() {
            return Ok(());
        }
        plan.final_entries = self.entries.clone();
        let report = apply::apply_plan(self.dir, self.params.today, &plan)?;
        self.prune_scrubbed(&report.scrub_deleted_staging);
        for (path, note_id) in consumed_confirms {
            self.batch.notes.retain(|n| n.path != path);
            self.outcome.dropped.push((
                note_id,
                "confirmed pending forget Rust-side (id-bound host authority)".to_string(),
            ));
        }
        self.waiting
            .retain(|w| !confirmed_pending_ids.contains(&w.id));
        self.reload_entries("Rust-side confirmation")
    }

    async fn call_chat(
        &mut self,
        provider: &Arc<dyn LlmProvider>,
        system: &str,
        messages: &[Message],
        options: &Options,
    ) -> std::result::Result<String, MergeFailure> {
        self.outcome.provider_attempts += 1;
        let req = Request {
            system: system.to_string(),
            messages: messages.to_vec(),
            tools: Vec::new(),
            options: options.clone(),
            context_id: None,
        };
        let mut stream = provider.stream(req);
        let mut text = String::new();
        let mut usage = Usage::default();
        while let Some(item) = stream.next().await {
            match item
                .map_err(|e| MergeFailure::CallFailed(format!("memory model call failed: {e}")))?
            {
                Event::TextDelta(delta) => text.push_str(&delta),
                Event::Reset => text.clear(),
                Event::Usage(u) => usage = u,
                Event::Done { blocks, .. } => {
                    if text.is_empty() {
                        for block in blocks {
                            if let Block::Text { text: t } = block {
                                text.push_str(&t);
                            }
                        }
                    }
                }
                Event::ReasoningDelta(_) | Event::ToolCall(_) | Event::Telemetry(_) => {}
            }
        }
        self.outcome.token_usage += usage;
        Ok(text)
    }

    /// Common tail for every rejected merge: record the failure for quarantine
    /// tracking, hide sensitive free-text forgets Rust-side, and surface the
    /// still-waiting pending notes.
    fn finish_failed(
        &mut self,
        failure: MergeFailure,
        exclude_waiting_id: Option<&str>,
    ) -> Result<()> {
        let (reason, asks_only) = match failure {
            MergeFailure::Rejected(r) => (r, false),
            MergeFailure::CallFailed(r) => (r, true),
        };
        self.outcome.errors.push(reason);
        self.outcome.merge_applied = false;
        // A sensitive ask must hide its data even when the merge failed — park
        // it now (Rust-only) instead of leaving the candidates live until some
        // later successful run.
        self.park_free_text_forgets(true, false)?;
        for note in &self.waiting {
            if exclude_waiting_id != Some(note.id.as_str()) {
                self.outcome
                    .pending_notes
                    .push(pending_status(note, PendingState::Waiting));
            }
        }
        let failed: Vec<PathBuf> = if asks_only {
            self.batch
                .notes
                .iter()
                .filter(|n| is_must_honor(n))
                .map(|n| n.path.clone())
                .collect()
        } else {
            self.batch
                .notes
                .iter()
                .map(|n| n.path.clone())
                .chain(self.batch.extractions.iter().map(|e| e.path.clone()))
                .chain(self.batch.parse_failures.iter().map(|(p, _, _)| p.clone()))
                .collect()
        };
        let protected = self.protected_paths();
        let error = self.outcome.errors.last().cloned().unwrap_or_default();
        self.outcome.quarantine_candidates =
            record_failures(self.dir, &failed, &[], &protected, self.params.now, &error)?;
        self.outcome.failed_asks = park_stuck_asks(self.dir, &self.batch, self.params.now)?;
        Ok(())
    }
}

/// Run one consolidation pass. Every failure mode is fail-closed.
pub async fn run_consolidation(
    provider: Arc<dyn LlmProvider>,
    params: &ConsolidateParams,
) -> Result<ConsolidateOutcome> {
    let memory_dir = params.memory_dir.as_path();
    std::fs::create_dir_all(memory_dir)
        .wrap_err_with(|| format!("failed to create {}", memory_dir.display()))?;
    // Mutual exclusion with direct `memory/edit` / `memory/delete` RPCs
    // (UPCR-2026-RD1002E7E): hold the profile's write lock for the WHOLE
    // run — from the MEMORY.md snapshot below through the final apply — so
    // a direct mutation can never land between the read and the publish
    // (which would lose the edit or resurrect a deleted entry).
    let _write_guard = direct::lock_memory_writes(memory_dir).await?;

    let mut batch = staging::load_staging(memory_dir)?;
    let mut outcome = ConsolidateOutcome {
        held_back_asks: hold_back_failing_asks(memory_dir, &mut batch, params.now)?,
        ..Default::default()
    };
    for (path, err, _) in &batch.parse_failures {
        outcome
            .errors
            .push(format!("staging parse failure {}: {err}", path.display()));
    }

    let memory_content = match std::fs::read_to_string(memory_dir.join("MEMORY.md")) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).wrap_err("failed to read MEMORY.md"),
    };
    let mut taken_ids = HashSet::new();
    let mut init_mode = false;
    let entries = match entry::parse_memory_md(&memory_content)? {
        ParsedMemory::Entries(entries) => entries,
        ParsedMemory::Legacy(blocks) => {
            let entries = entry::init_entries(&blocks, params.today, &mut taken_ids);
            apply::write_memory_md(memory_dir, &entries, true)?;
            init_mode = true;
            entries
        }
    };
    taken_ids.extend(entries.iter().map(|e| e.id.clone()));
    outcome.init_performed = init_mode;

    let mut c = Consolidator {
        dir: memory_dir,
        params,
        batch,
        entries,
        waiting: Vec::new(),
        taken_ids,
        outcome,
    };

    // 2. Expiry pre-pass
    let now = params
        .today
        .and_hms_opt(0, 0, 0)
        .expect("midnight exists")
        .and_utc()
        .fixed_offset();
    for note in std::mem::take(&mut c.batch.pending) {
        let cands = cands_of(&note);
        let mut all_dead = !cands.is_empty();
        for cand in cands {
            if c.entries.iter().any(|e| e.id == cand.entry_id)
                || (cand.interim_archived
                    && find_archive_block_by_hash(memory_dir, &cand.content_hash)?.is_some())
            {
                all_dead = false;
                break;
            }
        }
        if all_dead {
            apply::remove_file_if_exists(&note.path)?;
            c.outcome
                .pending_notes
                .push(pending_status(&note, PendingState::Confirmed));
            tracing::info!(note = %note.path.display(), "pending forget completed by a prior run; note self-healed");
            continue;
        }
        let expires_at = note.expires_at.expect("pending notes carry expires_at");
        if now > expires_at || expires_at.date_naive() <= params.today {
            let result = apply::apply_expiry(memory_dir, &note, &mut c.entries)?;
            c.outcome.errors.extend(result.errors);
            c.taken_ids.extend(result.restored);
            if result.note_deleted {
                c.outcome
                    .pending_notes
                    .push(pending_status(&note, PendingState::Expired));
                continue;
            }
            c.outcome
                .pending_notes
                .push(pending_status(&note, PendingState::Waiting));
        }
        c.waiting.push(note);
    }

    // 2.4 Recovery re-hide for interim-archived candidates left live after crash
    {
        let mut re_hidden = false;
        for note in &c.waiting {
            for cand in cands_of(note).iter().filter(|x| x.interim_archived) {
                if let Some(pos) = c
                    .entries
                    .iter()
                    .position(|e| e.id == cand.entry_id && e.content_hash() == cand.content_hash)
                {
                    tracing::info!(id = %cand.entry_id, "re-hiding interim-archived candidate left live by a crashed run");
                    c.entries.remove(pos);
                    re_hidden = true;
                }
            }
        }
        if re_hidden {
            apply::write_memory_md(memory_dir, &c.entries, true)?;
        }
    }

    // 2.5 Consume already-satisfied id-bound forgets & scrub archived-only targets
    let mut satisfied = Vec::new();
    let mut scrub_deleted_paths = Vec::new();
    for (i, note) in c.batch.notes.iter().enumerate() {
        if !is_host_forget(note) {
            continue;
        }
        let named = note.named_entry_ids();
        if named.is_empty() {
            continue;
        }
        let mut any_alive = false;
        for id in &named {
            let mut restorable = false;
            for w in &c.waiting {
                for cand in cands_of(w) {
                    if &cand.entry_id == id
                        && cand.interim_archived
                        && find_archive_block_by_hash(memory_dir, &cand.content_hash)?.is_some()
                    {
                        restorable = true;
                    }
                }
            }
            if c.entries.iter().any(|e| &e.id == id) || restorable {
                any_alive = true;
            } else if apply::archive_names_id(memory_dir, id)? {
                let (found, deleted_staging) = apply::scrub_archived_only_target(memory_dir, id)?;
                if found {
                    c.outcome.hard_deleted.push(id.clone());
                    tracing::info!(id, "archived-only forget target scrubbed");
                }
                scrub_deleted_paths.extend(deleted_staging);
            }
        }
        if !any_alive {
            satisfied.push(i);
        }
    }
    for i in satisfied.into_iter().rev() {
        let note = c.batch.notes.remove(i);
        apply::remove_file_if_exists(&note.path)?;
        c.outcome.dropped.push((
            note.id,
            "already satisfied: no named entry exists (completed by a prior run)".to_string(),
        ));
        tracing::info!(note = %note.path.display(), "satisfied forget note consumed");
    }
    c.prune_scrubbed(&scrub_deleted_paths);

    // 2.7 Sensitive-first (and budget-exhausted) Rust-side isolation
    for sensitive_only in [true, false] {
        if sensitive_only || !params.allow_merge {
            c.park_free_text_forgets(sensitive_only, true)?;
            c.execute_id_bound_forgets(sensitive_only)?;
            c.confirm_pending_rust_side(sensitive_only)?;
        }
    }
    c.batch.notes.retain(|n| {
        let defer = n.sensitive && is_host_forget(n);
        if defer {
            tracing::info!(note = %n.path.display(), "sensitive forget deferred (stale binding); excluded from this run's prompt");
        }
        !defer
    });

    // Retire host corrections whose explicit target no longer exists
    let mut obsolete = HashSet::new();
    for note in &c.batch.notes {
        if note.origin != NoteOrigin::Host || note.kind != NoteKind::Correction {
            continue;
        }
        let Some(target) = note.replaces_id.as_deref() else {
            continue;
        };
        let exists = c.entries.iter().any(|e| e.id == target)
            || c.waiting
                .iter()
                .flat_map(cands_of)
                .any(|cand| cand.entry_id == target)
            || apply::archive_names_id(memory_dir, target)?;
        if !exists {
            apply::remove_file_if_exists(&note.path)?;
            obsolete.insert(note.path.clone());
            c.outcome.dropped.push((
                note.id.clone(),
                "correction cancelled: target no longer exists".to_string(),
            ));
        }
    }
    c.batch.notes.retain(|n| !obsolete.contains(&n.path));

    // 3. Usage prune + quiet-run early exit
    let usage_store = crate::MemoryStore::at_memory_dir(memory_dir);
    match usage_store.list_entities().await {
        Ok(bank) => {
            let mut live: HashSet<String> = c.entries.iter().map(|e| e.id.clone()).collect();
            live.extend(bank.into_iter().map(|(slug, _)| slug));
            live.extend(
                c.waiting
                    .iter()
                    .flat_map(cands_of)
                    .map(|x| x.entry_id.clone()),
            );
            usage_store.prune_usage(&live).await;
        }
        Err(e) => tracing::warn!(error = %e, "skipping usage prune: bank listing failed"),
    }

    if !params.allow_merge || (c.batch.notes.is_empty() && c.batch.extractions.is_empty()) {
        for note in &c.waiting {
            c.outcome
                .pending_notes
                .push(pending_status(note, PendingState::Waiting));
        }
        let parse_failed = c.parse_failed_paths();
        let protected = c.protected_paths();
        c.outcome.quarantine_candidates =
            record_failures(memory_dir, &parse_failed, &[], &protected, params.now, "")?;
        c.outcome.skipped_clean = c.batch.is_clean() && c.waiting.is_empty() && !init_mode;
        return Ok(c.outcome);
    }

    // 4. Bind free-text host forgets & 5. Merge call
    let mut new_pending: Vec<(usize, Vec<PendingCandidate>)> = c
        .batch
        .notes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.is_free_text_forget())
        .map(|(i, n)| (i, bind_candidates(&n.content, &c.entries)))
        .collect();
    let pending_for_prompt: Vec<(String, Vec<String>)> = c
        .waiting
        .iter()
        .map(|n| {
            (
                n.id.clone(),
                cands_of(n).iter().map(|x| x.entry_id.clone()).collect(),
            )
        })
        .chain(new_pending.iter().map(|(i, cands)| {
            (
                c.batch.notes[*i].id.clone(),
                cands.iter().map(|x| x.entry_id.clone()).collect(),
            )
        }))
        .collect();
    let mut frozen: HashSet<String> = pending_for_prompt
        .iter()
        .flat_map(|(_, ids)| ids.iter().cloned())
        .collect();
    let mut frozen_sorted: Vec<String> = frozen.iter().cloned().collect();
    frozen_sorted.sort();

    let user_message = prompt::build_user_message(&prompt::PromptInputs {
        entries: &c.entries,
        notes: &c.batch.notes,
        extractions: &c.batch.extractions,
        pending: &pending_for_prompt,
        frozen: &frozen_sorted,
        today: params.today,
        max_memory_file_tokens: params.max_memory_file_tokens,
        init_mode,
    });
    let options = Options {
        max_output_tokens: consolidation_budget(
            std::env::var("OCTOS_MEMORY_MAX_OUTPUT_TOKENS")
                .ok()
                .as_deref(),
        ),
        ..Default::default()
    };
    let mut messages = vec![Message::text(Role::User, user_message)];

    let content = match c
        .call_chat(
            &provider,
            prompt::MEMORY_CONSOLIDATION_PROMPT,
            &messages,
            &options,
        )
        .await
    {
        Ok(s) => s,
        Err(f) => {
            c.finish_failed(f, None)?;
            return Ok(c.outcome);
        }
    };
    let output = match ops::parse_model_output(&content) {
        Ok(o) => o,
        Err(first_err) => {
            messages.push(Message::text(Role::Assistant, content));
            messages.push(Message::text(
                Role::User,
                prompt::corrective_message(&first_err),
            ));
            let retry = match c
                .call_chat(
                    &provider,
                    prompt::MEMORY_CONSOLIDATION_PROMPT,
                    &messages,
                    &options,
                )
                .await
            {
                Ok(s) => s,
                Err(f) => {
                    c.finish_failed(f, None)?;
                    return Ok(c.outcome);
                }
            };
            match ops::parse_model_output(&retry) {
                Ok(o) => o,
                Err(e) => {
                    c.finish_failed(
                        MergeFailure::Rejected(format!(
                            "model output unparseable after one re-ask: {e}"
                        )),
                        None,
                    )?;
                    return Ok(c.outcome);
                }
            }
        }
    };

    for suggestion in &output.pending {
        let Some((idx, cands)) = new_pending
            .iter_mut()
            .find(|(i, _)| c.batch.notes[*i].id == suggestion.note_id)
            .map(|(i, v)| (*i, v))
        else {
            continue;
        };
        for entry_id in &suggestion.entry_ids {
            if !cands.iter().any(|x| x.entry_id == *entry_id)
                && let Some(e) = c.entries.iter().find(|e| e.id == *entry_id)
                && pending::binding_score(&c.batch.notes[idx].content, e).is_some()
            {
                cands.push(PendingCandidate {
                    entry_id: entry_id.clone(),
                    content_hash: e.content_hash(),
                    interim_archived: false,
                });
                frozen.insert(entry_id.clone());
            }
        }
    }

    // 6. Validate
    let notes_map: HashMap<String, &NoteFile> =
        c.batch.notes.iter().map(|n| (n.id.clone(), n)).collect();
    let items_map: HashMap<String, &staging::ExtractionItem> = c
        .batch
        .extractions
        .iter()
        .flat_map(|e| &e.items)
        .map(|i| (i.id.clone(), i))
        .collect();
    let mut interim = HashMap::new();
    for cand in c
        .waiting
        .iter()
        .flat_map(cands_of)
        .filter(|x| x.interim_archived)
    {
        let text = find_archive_block_by_hash(memory_dir, &cand.content_hash)?
            .map(|(_, b)| b)
            .unwrap_or_default();
        interim.insert(cand.entry_id.clone(), text);
    }
    let usage = usage_store.load_usage().await;
    let validated = match ops::validate(
        &output,
        &ValidationCtx {
            entries: &c.entries,
            interim: &interim,
            frozen: &frozen,
            notes: &notes_map,
            items: &items_map,
            usage: &usage.entries,
            init_mode,
            today: params.today,
            unused_days: params.unused_days,
        },
    ) {
        Ok(v) => v,
        Err(reason) => {
            c.finish_failed(
                MergeFailure::Rejected(format!("merge rejected: {reason}")),
                None,
            )?;
            return Ok(c.outcome);
        }
    };

    // 7. Hash-verified confirmations
    let confirmed_ids: HashSet<String> = validated
        .ops
        .iter()
        .filter_map(|op| match op {
            CheckedOp::HardDelete { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let mut confirmed_note_ids = HashSet::new();
    let mut originating: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let (mut interim_texts, mut restores) = (HashMap::new(), HashMap::new());

    for note in &c.waiting {
        let cands = cands_of(note);
        let confirmed_here: Vec<&PendingCandidate> = cands
            .iter()
            .filter(|x| confirmed_ids.contains(&x.entry_id))
            .collect();
        if confirmed_here.is_empty() {
            continue;
        }
        if let Some(bad_id) = verify_candidates(
            memory_dir,
            cands,
            &c.entries,
            |id| confirmed_ids.contains(id),
            &mut interim_texts,
            &mut restores,
        )? {
            let mut recomputed: Vec<PendingCandidate> = cands
                .iter()
                .filter(|x| x.interim_archived)
                .cloned()
                .collect();
            for cand in bind_candidates(&note.content, &c.entries) {
                if !recomputed.iter().any(|x| x.entry_id == cand.entry_id) {
                    recomputed.push(cand);
                }
            }
            let expires_at = note.expires_at.expect("pending note has expiry");
            apply::atomic_write(&note.path, &note.render_pending(&recomputed, &expires_at))?;
            let mut status = pending_status(note, PendingState::HashMismatch);
            status.candidate_ids = recomputed.iter().map(|x| x.entry_id.clone()).collect();
            c.outcome.pending_notes.push(status);
            let bad_note_id = note.id.clone();
            c.finish_failed(
                MergeFailure::Rejected(format!(
                    "confirmation hash mismatch on candidate {bad_id} of pending note {bad_note_id} — \
                     no destructive action taken, candidates recomputed"
                )),
                Some(&bad_note_id),
            )?;
            return Ok(c.outcome);
        }
        confirmed_note_ids.insert(note.id.clone());
        for cand in &confirmed_here {
            originating
                .entry(cand.entry_id.clone())
                .or_default()
                .push(note.path.clone());
        }
    }
    restores.retain(|id, _| !confirmed_ids.contains(id));

    // 8. Apply ops in memory
    let mut working = c.entries.clone();
    let mut plan = ApplyPlan::default();
    for op in &validated.ops {
        match op {
            CheckedOp::Add { text, unverified } => {
                let id = entry::generate_id(&c.taken_ids);
                c.taken_ids.insert(id.clone());
                let text = ops::finalize_entry_text(text, *unverified, params.today, &id);
                working.push(Entry {
                    id: id.clone(),
                    text,
                });
                c.outcome.added.push(id);
            }
            CheckedOp::Update { id, new_text } => {
                let entry = working
                    .iter_mut()
                    .find(|e| e.id == *id)
                    .expect("validated update target exists");
                entry.text = ops::finalize_entry_text(new_text, false, params.today, id);
                c.outcome.updated.push(id.clone());
            }
            CheckedOp::Supersede {
                id, replacement, ..
            } => {
                let pos = working
                    .iter()
                    .position(|e| e.id == *id)
                    .expect("validated supersede target exists");
                plan.archive_appends.push(working[pos].text.clone());
                match replacement {
                    Some(rep) => {
                        working[pos].text = ops::finalize_entry_text(rep, false, params.today, id);
                    }
                    None => {
                        working.remove(pos);
                    }
                }
                c.outcome.superseded.push(id.clone());
            }
            CheckedOp::Archive { id, .. } => {
                let pos = working
                    .iter()
                    .position(|e| e.id == *id)
                    .expect("validated archive target exists");
                plan.archive_appends.push(working.remove(pos).text);
                c.outcome.archived.push(id.clone());
            }
            CheckedOp::HardDelete { id, authorized_by } => {
                let text = match working.iter().position(|e| e.id == *id) {
                    Some(pos) => working.remove(pos).text,
                    None => interim_texts
                        .get(id)
                        .cloned()
                        .expect("interim hard-delete target resolved during confirmation"),
                };
                push_hard_delete(
                    &mut plan,
                    &mut c.outcome,
                    id.clone(),
                    text,
                    notes_map
                        .get(authorized_by)
                        .expect("validated authorizing note exists")
                        .path
                        .clone(),
                    originating.get(id).cloned().unwrap_or_default(),
                );
            }
        }
    }
    apply_restores(&restores, &mut working, &mut plan, Some(&mut c.taken_ids));
    for note in &c.waiting {
        let state = if confirmed_note_ids.contains(&note.id) {
            plan.pending_deletes.push(note.path.clone());
            PendingState::Confirmed
        } else {
            PendingState::Waiting
        };
        c.outcome.pending_notes.push(pending_status(note, state));
    }

    // 9. Park new free-text forgets
    for (idx, candidates) in &new_pending {
        let surviving: Vec<PendingCandidate> = candidates
            .iter()
            .filter(|x| working.iter().any(|e| e.id == x.entry_id))
            .cloned()
            .collect();
        park_note_into_plan(
            &c.batch.notes[*idx],
            surviving,
            params.pending_confirm_days,
            &mut working,
            &mut plan,
            &mut c.outcome,
        );
    }

    // 10. Budget gate
    let tokens = estimate_tokens(&render_memory_md(&working));
    if tokens > params.max_memory_file_tokens {
        c.outcome
            .pending_notes
            .retain(|p| p.state == PendingState::Expired);
        c.finish_failed(
            MergeFailure::Rejected(format!(
                "merge rejected: rendered MEMORY.md is {tokens} tokens (budget {})",
                params.max_memory_file_tokens
            )),
            None,
        )?;
        return Ok(c.outcome);
    }

    // 11. Apply to disk + 12. Failure tracking
    let free_text_paths: HashSet<&PathBuf> = new_pending
        .iter()
        .map(|(i, _)| &c.batch.notes[*i].path)
        .collect();
    plan.consumed_files = c
        .batch
        .notes
        .iter()
        .filter(|n| !free_text_paths.contains(&n.path))
        .map(|n| n.path.clone())
        .chain(c.batch.extractions.iter().map(|e| e.path.clone()))
        .collect();
    plan.final_entries = working;

    let report = apply::apply_plan(memory_dir, params.today, &plan)?;
    c.outcome.consumed_staging_files = plan.consumed_files.len();
    c.outcome.scrub_deleted_staging = report.scrub_deleted_staging;
    c.outcome.dropped = validated
        .dropped
        .into_iter()
        .map(|d| (d.id, d.reason))
        .collect();
    c.outcome.merge_applied = true;

    let parse_failed = c.parse_failed_paths();
    let succeeded: Vec<PathBuf> = c
        .batch
        .notes
        .iter()
        .map(|n| n.path.clone())
        .chain(c.batch.extractions.iter().map(|e| e.path.clone()))
        .collect();
    let protected = c.protected_paths();
    c.outcome.quarantine_candidates = record_failures(
        memory_dir,
        &parse_failed,
        &succeeded,
        &protected,
        params.now,
        "",
    )?;
    Ok(c.outcome)
}

fn tracker_path(memory_dir: &Path) -> PathBuf {
    memory_dir.join("staging").join(FAILURE_TRACKER_FILE)
}

fn tracker_key(memory_dir: &Path, path: &Path) -> String {
    path.strip_prefix(memory_dir.join("staging"))
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// One staging file's consecutive failed batches. Trackers written before
/// #3253 hold a bare count.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(from = "StoredFailure")]
struct Failure {
    count: u32,
    last_failed_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum StoredFailure {
    Count(u32),
    Full {
        count: u32,
        #[serde(default)]
        last_failed_at: Option<DateTime<Utc>>,
        #[serde(default)]
        last_error: Option<String>,
    },
}

impl From<StoredFailure> for Failure {
    fn from(s: StoredFailure) -> Self {
        match s {
            StoredFailure::Count(count) => Self {
                count,
                ..Self::default()
            },
            StoredFailure::Full {
                count,
                last_failed_at,
                last_error,
            } => Self {
                count,
                last_failed_at,
                last_error,
            },
        }
    }
}

fn read_tracker(memory_dir: &Path) -> Result<HashMap<String, Failure>> {
    match std::fs::read_to_string(tracker_path(memory_dir)) {
        Ok(raw) => Ok(serde_json::from_str(&raw).unwrap_or_default()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(e).wrap_err("failed to read failure tracker"),
    }
}

/// Update the consecutive-failure counts: increment `failed` (stamping when
/// and why), clear `succeeded`, prune entries whose files are gone. Returns
/// the quarantine candidates among `failed` (threshold reached, not
/// protected).
fn record_failures(
    memory_dir: &Path,
    failed: &[PathBuf],
    succeeded: &[PathBuf],
    protected: &HashSet<PathBuf>,
    now: DateTime<Utc>,
    error: &str,
) -> Result<Vec<PathBuf>> {
    if failed.is_empty() && succeeded.is_empty() {
        return Ok(Vec::new());
    }
    let mut counts = read_tracker(memory_dir)?;
    for p in succeeded {
        counts.remove(&tracker_key(memory_dir, p));
    }
    let mut quarantine = Vec::new();
    for p in failed {
        let f = counts.entry(tracker_key(memory_dir, p)).or_default();
        f.count += 1;
        f.last_failed_at = Some(now);
        f.last_error = (!error.is_empty()).then(|| error.to_owned());
        if f.count >= QUARANTINE_THRESHOLD && !protected.contains(p) {
            quarantine.push(p.clone());
        }
    }
    counts.retain(|key, _| memory_dir.join("staging").join(key).exists());
    apply::atomic_write(&tracker_path(memory_dir), &serde_json::to_string(&counts)?)?;
    Ok(quarantine)
}

/// Leave out of this run's batch every ask still waiting out its backoff, so
/// a failing ask costs at most [`STUCK_ASK_THRESHOLD`] merges and the other
/// staging can merge meanwhile. The backoff is read from the on-disk
/// tracker, so it holds across restarts.
fn hold_back_failing_asks(
    memory_dir: &Path,
    batch: &mut StagingBatch,
    now: DateTime<Utc>,
) -> Result<usize> {
    let counts = read_tracker(memory_dir)?;
    let before = batch.notes.len();
    batch.notes.retain(|note| {
        !is_must_honor(note)
            || !counts
                .get(&tracker_key(memory_dir, &note.path))
                .and_then(|f| {
                    let backoff = Duration::minutes(5 << f.count.saturating_sub(1).min(8));
                    Some(f.last_failed_at? + backoff)
                })
                .is_some_and(|retry_at| now < retry_at)
    });
    Ok(before - batch.notes.len())
}

/// Park every ask of this failed batch that has now failed
/// [`STUCK_ASK_THRESHOLD`] merges: move it to `staging/failed/` with a
/// client-safe reason beside it. The ask is kept, never silently dropped;
/// it is only no longer retried.
fn park_stuck_asks(
    memory_dir: &Path,
    batch: &StagingBatch,
    now: DateTime<Utc>,
) -> Result<Vec<PathBuf>> {
    let counts = read_tracker(memory_dir)?;
    let failed_dir = memory_dir.join("staging").join(FAILED_ASKS_DIR);
    let mut parked = Vec::new();
    for note in batch.notes.iter().filter(|n| is_must_honor(n)) {
        let Some(f) = counts.get(&tracker_key(memory_dir, &note.path)) else {
            continue;
        };
        if f.count < STUCK_ASK_THRESHOLD {
            continue;
        }
        let (Some(name), Some(stem)) = (note.path.file_name(), note.path.file_stem()) else {
            continue;
        };
        std::fs::create_dir_all(&failed_dir)
            .wrap_err_with(|| format!("failed to create {}", failed_dir.display()))?;
        let err_str = f.last_error.as_deref().unwrap_or_default();
        let cause = if err_str.contains("was not consumed") || err_str.contains("no op cites it") {
            "the memory model did not save it"
        } else if err_str.contains("unparseable") {
            "the memory model did not return a usable answer"
        } else if err_str.contains("model call failed") {
            "the memory model returned an error"
        } else {
            "the memory update was rejected"
        };
        let record = FailedAsk {
            reason: format!(
                "{cause} in {STUCK_ASK_THRESHOLD} attempts; the request is kept but no longer retried"
            ),
            attempts: f.count,
            failed_at: now,
        };
        apply::atomic_write(
            &failed_dir.join(stem).with_extension("json"),
            &serde_json::to_string(&record)?,
        )?;
        std::fs::rename(&note.path, failed_dir.join(name))
            .wrap_err_with(|| format!("failed to park {}", note.path.display()))?;
        tracing::warn!(
            note = %note.path.display(),
            attempts = f.count,
            error = err_str,
            "memory ask parked as failed; it is no longer retried"
        );
        parked.push(note.path.clone());
    }
    Ok(parked)
}

/// The parked state of an explicit `memory/request` note, if consolidation parked it.
pub async fn failed_request(store: &crate::MemoryStore, request_id: &str) -> Option<FailedAsk> {
    let stem = store.staging_request_note(request_id).await.ok()??;
    failed_ask(store.memory_md_path().parent()?, &stem)
}

/// The parked state of the staging note `note_stem`, if it was parked as a failed ask.
pub fn failed_ask(memory_dir: &Path, note_stem: &str) -> Option<FailedAsk> {
    if note_stem.is_empty() || note_stem.contains(['/', '\\', '.']) {
        return None;
    }
    let path = memory_dir
        .join("staging")
        .join(FAILED_ASKS_DIR)
        .join(format!("{note_stem}.json"));
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}
