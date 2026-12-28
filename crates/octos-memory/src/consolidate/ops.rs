//! Model output schema + machine-enforced authority gates.
//!
//! `parse_model_output` handles SHAPE (strict JSON / schema — the only
//! failure class that earns the single corrective re-ask). `validate`
//! handles SEMANTICS: id resolution, authority, freezing, INIT 0-loss, the
//! entry-loss guard and consumed/dropped completeness. Every gate trusts
//! only host-written metadata (note frontmatter, extraction
//! `evidence_kind`); nothing the model claims is ever sufficient on its own.
//! Any semantic violation rejects the WHOLE merge — no partial apply.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use serde::Deserialize;

use super::entry::{Entry, UpdatedStamp, content_folded_lines};
use super::staging::{EvidenceKind, ExtractionItem, NoteFile, NoteKind, NoteOrigin};

/// One raw op proposed by the model.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Op {
    Add {
        #[serde(default)]
        section: Option<String>,
        text: String,
        #[serde(default)]
        sources: Vec<String>,
    },
    Update {
        id: String,
        new_text: String,
        #[serde(default)]
        sources: Vec<String>,
    },
    Supersede {
        id: String,
        #[serde(default)]
        replacement: Option<String>,
        reason: String,
        #[serde(default)]
        sources: Vec<String>,
    },
    Archive {
        id: String,
        reason: String,
        #[serde(default)]
        sources: Vec<String>,
    },
    HardDelete {
        id: String,
        authorized_by: String,
    },
}

impl Op {
    fn sources(&self) -> &[String] {
        match self {
            Op::Add { sources, .. }
            | Op::Update { sources, .. }
            | Op::Supersede { sources, .. }
            | Op::Archive { sources, .. } => sources,
            Op::HardDelete { .. } => &[],
        }
    }
}

/// A staging item the model dropped, with its reason.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dropped {
    pub id: String,
    pub reason: String,
}

/// Model-suggested extra candidates for a pending note (may only ADD
/// candidates that also pass the Rust-side binding check).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingSuggestion {
    pub note_id: String,
    #[serde(default)]
    pub entry_ids: Vec<String>,
}

/// Parsed model reply.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelOutput {
    pub ops: Vec<Op>,
    #[serde(default)]
    pub consumed_ids: Vec<String>,
    #[serde(default)]
    pub dropped: Vec<Dropped>,
    #[serde(default)]
    pub pending: Vec<PendingSuggestion>,
}

/// Strip one layer of markdown code fences if the reply is fenced.
fn strip_code_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let rest = rest
        .strip_prefix("json")
        .unwrap_or(rest)
        .trim_start_matches(['\r', '\n']);
    rest.strip_suffix("```").map_or(rest, str::trim_end)
}

/// Parse the model reply into a [`ModelOutput`]. Errors are `String`s meant
/// to be echoed back in the single corrective re-ask.
pub fn parse_model_output(raw: &str) -> Result<ModelOutput, String> {
    serde_json::from_str(strip_code_fences(raw))
        .map_err(|e| format!("reply is not the required JSON object: {e}"))
}

/// Everything `validate` needs to judge a [`ModelOutput`].
pub struct ValidationCtx<'a> {
    pub entries: &'a [Entry],
    pub interim: &'a HashMap<String, String>,
    pub frozen: &'a HashSet<String>,
    pub notes: &'a HashMap<String, &'a NoteFile>,
    pub items: &'a HashMap<String, &'a ExtractionItem>,
    pub usage: &'a std::collections::BTreeMap<String, crate::UsageStat>,
    /// This run performed INIT — only `add` ops are allowed (0-loss).
    pub init_mode: bool,
    pub today: NaiveDate,
    pub unused_days: u32,
}

/// A validated op with sanitized text, ready to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckedOp {
    Add {
        text: String,
        unverified: bool,
    },
    Update {
        id: String,
        new_text: String,
    },
    Supersede {
        id: String,
        replacement: Option<String>,
        reason: String,
    },
    Archive {
        id: String,
        reason: String,
    },
    HardDelete {
        id: String,
        authorized_by: String,
    },
}

/// The validated plan (ops in model order, semantics enforced).
#[derive(Debug, Clone, Default)]
pub struct ValidatedOps {
    pub ops: Vec<CheckedOp>,
    pub dropped: Vec<Dropped>,
    pub pending_suggestions: Vec<PendingSuggestion>,
}

impl<'a> ValidationCtx<'a> {
    /// Resolve the entry op `i` targets, refusing unknown ids, a second op
    /// on the same entry, and entries frozen by a pending forget note.
    fn claim(
        &self,
        targeted: &mut HashSet<&'a str>,
        i: usize,
        id: &str,
    ) -> Result<&'a Entry, String> {
        let entry = self
            .entry(id)
            .ok_or_else(|| format!("ops[{i}]: unknown entry id '{id}'"))?;
        if !targeted.insert(&entry.id) {
            return Err(format!("ops[{i}]: duplicate op targeting '{id}'"));
        }
        if self.frozen.contains(id) {
            return Err(format!(
                "ops[{i}]: entry '{id}' is frozen by an unresolved pending forget note"
            ));
        }
        Ok(entry)
    }

    fn entry(&self, id: &str) -> Option<&'a Entry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// A source qualifies as validated authority when it is a host note or
    /// an extraction item whose host-computed evidence is `user_said` /
    /// `tool_showed`. Model notes and `assistant_claimed` items never do —
    /// and neither does a free-text host forget note: it is parked as
    /// pending-confirm and carries no authority until the user confirms.
    fn source_qualifies(&self, source: &str) -> bool {
        if let Some(note) = self.notes.get(source) {
            // Forget notes carry hard-delete-only authority over their
            // NAMED ids (checked at the hard_delete gate); they must never
            // qualify as edit authority for update/supersede/archive — a
            // bad reply could otherwise cite a delete confirmation to
            // rewrite unrelated entries.
            return note.origin == NoteOrigin::Host && note.kind != NoteKind::Forget;
        }
        self.items.get(source).is_some_and(|item| {
            matches!(
                item.evidence_kind,
                EvidenceKind::UserSaid | EvidenceKind::ToolShowed
            )
        })
    }

    fn source_known(&self, source: &str) -> bool {
        self.notes.contains_key(source) || self.items.contains_key(source)
    }

    /// Whether `entry` was cited via `record_memory_use` within the
    /// `unused_days` window — a keep-alive signal (#1586).
    fn recently_used(&self, entry: &Entry) -> bool {
        self.usage
            .get(&entry.id)
            .filter(|stat| !stat.last_used.is_empty())
            .and_then(|stat| NaiveDate::parse_from_str(&stat.last_used, "%Y-%m-%d").ok())
            .is_some_and(|used| (self.today - used).num_days() <= i64::from(self.unused_days))
    }

    /// Age-based auto-archive eligibility: REAL `(updated:)` stamp strictly
    /// older than `unused_days`; `unknown` NEVER auto-archives.
    fn age_qualifies(&self, entry: &Entry) -> bool {
        !self.recently_used(entry)
            && matches!(
                entry.updated_stamp(),
                Some(UpdatedStamp::Real(date)) if (self.today - date).num_days() > i64::from(self.unused_days)
            )
    }
}

/// Sanitize model-provided entry text: normalize line ends, drop blank lines
/// (an entry is ONE block — a blank line would corrupt the file structure).
/// Errors on effectively-empty text.
fn sanitize_text(kind: &str, text: &str) -> Result<String, String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return Err(format!("{kind} text is empty"));
    }
    // Defense-in-depth for the write-time threat gate (#1585): ingress
    // scanning covers staged notes and extraction items, but the
    // consolidation model SYNTHESIZES entry text — a hostile note that
    // slipped a rephrase past ingress must still not reach MEMORY.md.
    // Every entry-text path (add/update) funnels through here.
    if let Some(threat) = crate::screen::first_threat(text) {
        return Err(format!(
            "{kind} text rejected by the memory content guard ({threat}); \
             drop this content or restate it as a plain fact"
        ));
    }
    Ok(lines.join("\n"))
}

/// Strip a trailing echo of the target entry's own id token (models often
/// copy the id back since they see it in the file). Only the entry's OWN id
/// is stripped; the canonical token is re-appended at render time.
fn strip_id_echo<'a>(text: &'a str, id: &str) -> &'a str {
    let trimmed = text.trim_end();
    trimmed.strip_suffix(id).map_or(trimmed, str::trim_end)
}

/// Append engine-enforced markers and the id token to sanitized entry text:
/// `(unverified)` when required, `(updated: <today>)` when the model did not
/// stamp one itself, and the immutable id token last.
pub fn finalize_entry_text(text: &str, unverified: bool, today: NaiveDate, id: &str) -> String {
    let mut out = text.trim_end().to_string();
    if unverified && !out.contains("(unverified)") {
        out.push_str(" (unverified)");
    }
    if !out.contains("(updated:") {
        out.push_str(&format!(" (updated: {})", today.format("%Y-%m-%d")));
    }
    out.push(' ');
    out.push_str(id);
    out
}

/// Validate a parsed model output against the authority gates. Any failure
/// rejects the whole merge — the error string is surfaced, never re-asked.
pub fn validate(output: &ModelOutput, ctx: &ValidationCtx) -> Result<ValidatedOps, String> {
    let mut checked = Vec::with_capacity(output.ops.len());
    let mut targeted: HashSet<&str> = HashSet::new();
    let mut removed_from_memory = 0usize;

    for (i, op) in output.ops.iter().enumerate() {
        // INIT is 0-loss: nothing but adds may touch a restructured file.
        if ctx.init_mode && !matches!(op, Op::Add { .. }) {
            return Err(format!(
                "ops[{i}]: INIT runs are 0-loss — only 'add' ops are allowed"
            ));
        }
        for src in op.sources() {
            if !ctx.source_known(src) {
                return Err(format!(
                    "ops[{i}]: unknown source id '{src}' (not a batch note or extraction item)"
                ));
            }
        }

        match op {
            Op::Add { text, sources, .. } => {
                let text = sanitize_text("add", text)?;
                // A forget note may NEVER feed an add: a bad reply could
                // otherwise write the very content the user asked to forget
                // back into MEMORY.md while the request stays pending.
                for src in sources {
                    if ctx
                        .notes
                        .get(src)
                        .is_some_and(|n| n.kind == NoteKind::Forget)
                    {
                        return Err(format!(
                            "ops[{i}]: add cites forget note '{src}' — forget requests \
                             cannot source new memory"
                        ));
                    }
                }
                let unverified = !sources.iter().any(|s| ctx.source_qualifies(s));
                checked.push(CheckedOp::Add { text, unverified });
            }
            Op::Update {
                id,
                new_text,
                sources,
            } => {
                ctx.claim(&mut targeted, i, id)?;
                if !sources.iter().any(|s| ctx.source_qualifies(s)) {
                    return Err(format!(
                        "ops[{i}]: update of '{id}' lacks validated authority (needs a host \
                         note or user_said/tool_showed evidence)"
                    ));
                }
                let text = sanitize_text("update", strip_id_echo(new_text, id))?;
                checked.push(CheckedOp::Update {
                    id: id.clone(),
                    new_text: text,
                });
            }
            Op::Supersede {
                id,
                replacement,
                reason,
                sources,
            } => {
                ctx.claim(&mut targeted, i, id)?;
                if !sources.iter().any(|s| ctx.source_qualifies(s)) {
                    return Err(format!(
                        "ops[{i}]: supersede of '{id}' lacks validated authority (needs a host \
                         note or user_said/tool_showed evidence)"
                    ));
                }
                let replacement = replacement
                    .as_deref()
                    .map(|r| sanitize_text("supersede replacement", strip_id_echo(r, id)))
                    .transpose()?;
                if replacement.is_none() {
                    removed_from_memory += 1;
                }
                checked.push(CheckedOp::Supersede {
                    id: id.clone(),
                    replacement,
                    reason: reason.clone(),
                });
            }
            Op::Archive {
                id,
                reason,
                sources,
            } => {
                let entry = ctx.claim(&mut targeted, i, id)?;
                if !sources.iter().any(|s| ctx.source_qualifies(s)) && !ctx.age_qualifies(entry) {
                    return Err(format!(
                        "ops[{i}]: archive of '{id}' lacks authority — needs validated \
                         sources or a real (updated:) stamp older than {} days",
                        ctx.unused_days
                    ));
                }
                removed_from_memory += 1;
                checked.push(CheckedOp::Archive {
                    id: id.clone(),
                    reason: reason.clone(),
                });
            }
            Op::HardDelete { id, authorized_by } => {
                let in_memory = ctx.entry(id).is_some();
                if !in_memory && !ctx.interim.contains_key(id) {
                    return Err(format!("ops[{i}]: unknown entry id '{id}'"));
                }
                // Interim-archived targets are tracked too: two ops on one
                // id are a conflict wherever the entry lives.
                if !targeted.insert(id.as_str()) {
                    return Err(format!("ops[{i}]: duplicate op targeting '{id}'"));
                }
                // Machine-enforced hard-delete gate: the authorizing note
                // must be a HOST-authored forget note in THIS batch whose
                // content names exactly this entry id. The model's claim is
                // never sufficient.
                // NOTE: a valid id-bound hard_delete is exempt from freezing
                // — it IS the confirmation path for pending candidates.
                let Some(note) = ctx.notes.get(authorized_by) else {
                    return Err(format!(
                        "ops[{i}]: hard_delete of '{id}' cites unknown authorizing note \
                         '{authorized_by}'"
                    ));
                };
                if note.origin != NoteOrigin::Host || note.kind != NoteKind::Forget {
                    return Err(format!(
                        "ops[{i}]: hard_delete of '{id}' not authorized — '{authorized_by}' \
                         is not a host forget note"
                    ));
                }
                if !note.named_entry_ids().iter().any(|n| n == id) {
                    return Err(format!(
                        "ops[{i}]: hard_delete of '{id}' not authorized — note \
                         '{authorized_by}' does not name id:{id}"
                    ));
                }
                if in_memory {
                    removed_from_memory += 1;
                }
                checked.push(CheckedOp::HardDelete {
                    id: id.clone(),
                    authorized_by: authorized_by.clone(),
                });
            }
        }
    }

    // Entry-loss guard: ops may not remove >50% of entries unless the file
    // is tiny (previous count ≤ 6). INIT already enforced 0 removals above.
    let prev = ctx.entries.len();
    if prev > 6 && removed_from_memory * 2 > prev {
        return Err(format!(
            "entry-loss guard: ops remove {removed_from_memory} of {prev} entries (>50%)"
        ));
    }

    // Add-back guard: a bad or prompt-injected reply must not survive a
    // hard delete by copying the deleted entry's text into an add/update/
    // supersede under a new id. Any folded line of new text matching a
    // hard-deleted target's folded lines rejects the whole merge.
    let mut deleted_lines: HashSet<String> = HashSet::new();
    for op in &checked {
        if let CheckedOp::HardDelete { id, .. } = op {
            if let Some(entry) = ctx.entry(id) {
                deleted_lines.extend(content_folded_lines(&entry.text));
            } else if let Some(text) = ctx.interim.get(id) {
                deleted_lines.extend(content_folded_lines(text));
            }
        }
    }
    if !deleted_lines.is_empty() {
        for (i, op) in checked.iter().enumerate() {
            let new_text = match op {
                CheckedOp::Add { text, .. } => Some(text.as_str()),
                CheckedOp::Update { new_text, .. } => Some(new_text.as_str()),
                CheckedOp::Supersede { replacement, .. } => replacement.as_deref(),
                _ => None,
            };
            if let Some(new_text) = new_text
                && content_folded_lines(new_text)
                    .iter()
                    .any(|f| deleted_lines.contains(f))
            {
                return Err(format!(
                    "ops[{i}]: new text repeats a line of a hard-deleted entry — \
                     deleted content may not be re-added in the same merge"
                ));
            }
        }
    }

    validate_consumption(output, ctx)?;
    Ok(ValidatedOps {
        ops: checked,
        dropped: output.dropped.clone(),
        pending_suggestions: output.pending.clone(),
    })
}

/// Consumed/dropped completeness: every staging item is consumed or dropped
/// with a reason; host asks can never be silently dropped; free-text host
/// forget notes must stay pending.
fn validate_consumption(output: &ModelOutput, ctx: &ValidationCtx) -> Result<(), String> {
    let mut consumed = HashSet::new();
    for id in &output.consumed_ids {
        if !ctx.source_known(id) {
            return Err(format!("consumed_ids contains unknown id '{id}'"));
        }
        if !consumed.insert(id.as_str()) {
            return Err(format!("consumed_ids contains duplicate id '{id}'"));
        }
    }
    let mut dropped = HashSet::new();
    for d in &output.dropped {
        if !ctx.source_known(&d.id) {
            return Err(format!("dropped contains unknown id '{}'", d.id));
        }
        if consumed.contains(d.id.as_str()) {
            return Err(format!("id '{}' is both consumed and dropped", d.id));
        }
        if !dropped.insert(d.id.as_str()) {
            return Err(format!("dropped contains duplicate id '{}'", d.id));
        }
    }

    for (id, note) in ctx.notes {
        let id = id.as_str();
        if note.is_free_text_forget() {
            if consumed.contains(id) || dropped.contains(id) {
                return Err(format!(
                    "free-text host forget note '{id}' must be left pending, not \
                     consumed/dropped"
                ));
            }
            continue;
        }
        // HOST-authored notes are the hard-protected class. A MODEL-captured
        // user_request (memory_note tool) is durable against quarantine but
        // must stay consumable: it carries no delete authority, so a
        // forget-phrased ask could otherwise never be validly consumed and
        // would spin the fast lane forever. Dropping it requires a reason,
        // which the outcome surfaces (the host CLI is the delete path).
        if note.origin == NoteOrigin::Host {
            if !consumed.contains(id) {
                return Err(format!(
                    "host/user_request note '{id}' was not consumed — a user ask may never \
                     be silently dropped"
                ));
            }
            // Consumption must be BACKED by an accepted op: `ops: []` with
            // the note in consumed_ids would delete the request file while
            // changing nothing — silently dropping an explicit user ask.
            let applied = output.ops.iter().any(|op| match op {
                Op::HardDelete {
                    id: target,
                    authorized_by,
                } => {
                    authorized_by == id
                        || (note.kind == NoteKind::Forget
                            && note.named_entry_ids().iter().any(|n| n == target))
                }
                other => other.sources().iter().any(|s| s == id),
            });
            if !applied {
                return Err(format!(
                    "host/user_request note '{id}' is consumed but no op cites it — \
                     a user ask may not be consumed without being applied"
                ));
            }
        } else if !consumed.contains(id) && !dropped.contains(id) {
            return Err(format!(
                "staging note '{id}' is neither consumed nor dropped-with-reason"
            ));
        }

        if note.origin == NoteOrigin::Host && note.kind == NoteKind::Forget {
            for named in note.named_entry_ids() {
                if ctx.entry(&named).is_none() && !ctx.interim.contains_key(&named) {
                    continue;
                }
                let honored = output.ops.iter().any(|op| {
                    matches!(op, Op::HardDelete { id: target, authorized_by: auth }
                    if *target == named
                        && ctx.notes.get(auth.as_str()).is_some_and(|a| {
                            a.origin == NoteOrigin::Host
                                && a.kind == NoteKind::Forget
                                && a.named_entry_ids().contains(&named)
                        }))
                });
                if !honored {
                    return Err(format!(
                        "id-bound forget note '{id}' names {named} but no hard_delete op \
                         honors it"
                    ));
                }
            }
        }
    }

    for id in ctx.items.keys() {
        if !consumed.contains(id.as_str()) && !dropped.contains(id.as_str()) {
            return Err(format!(
                "extraction item '{id}' is neither consumed nor dropped-with-reason"
            ));
        }
    }
    Ok(())
}
