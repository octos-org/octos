//! Staging input parsers: capture notes and extraction files.
//!
//! Formats are FIXED by their writers (`MemoryStore::write_staging_note` for
//! notes, the PR-3 extraction writer for extract files); the parsers here are
//! module-local on purpose — the engine must not grow a dependency on
//! octos-memory internals. Frontmatter is host-written and therefore trusted
//! metadata; every content body is untrusted DATA.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, NaiveDate};
use eyre::{Result, WrapErr, bail, eyre};
use serde::{Deserialize, Serialize};

use super::entry::is_id_token;

/// Who authored a staging note. Host notes are the only destruction-capable
/// authority; the shipped `memory_note` tool always stamps `model`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteOrigin {
    Model,
    Host,
}

/// What a staging note captures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    UserRequest,
    Correction,
    Fact,
    Forget,
}

impl NoteKind {
    pub fn as_str(self) -> &'static str {
        match self {
            NoteKind::UserRequest => "user_request",
            NoteKind::Correction => "correction",
            NoteKind::Fact => "fact",
            NoteKind::Forget => "forget",
        }
    }
}

/// One hash-bound pending-confirm candidate (stored in pending note
/// frontmatter as a JSON array).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingCandidate {
    pub entry_id: String,
    pub content_hash: String,
    pub interim_archived: bool,
}

/// A parsed staging note file.
#[derive(Debug, Clone)]
pub struct NoteFile {
    pub id: String,
    pub path: PathBuf,
    pub origin: NoteOrigin,
    pub kind: NoteKind,
    pub created_at: DateTime<FixedOffset>,
    pub session_key: Option<String>,
    pub sensitive: bool,
    pub replaces_id: Option<String>,
    pub content: String,
    pub candidates: Option<Vec<PendingCandidate>>,
    pub expires_at: Option<DateTime<FixedOffset>>,
    frontmatter_lines: Vec<String>,
    body_raw: String,
}

impl NoteFile {
    /// A note is pending-confirm once the engine stamped candidates and an
    /// expiry into its frontmatter.
    pub fn is_pending(&self) -> bool {
        self.candidates.is_some() && self.expires_at.is_some()
    }

    /// Entry ids named by an `id:^m…` token in the note content. Host forget
    /// notes with at least one named id are *id-bound* (direct hard-delete
    /// authority / pending confirmation); with none they are *free-text* and
    /// only ever start the pending-confirm flow.
    pub fn named_entry_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        let mut rest = self.content.as_str();
        while let Some(pos) = rest.find("id:") {
            let after = rest[pos + 3..].trim_start();
            let token_end = after.find(char::is_whitespace).unwrap_or(after.len());
            let token = after[..token_end].trim_end_matches([',', '.', ')', ';']);
            if is_id_token(token) && !ids.iter().any(|existing| existing == token) {
                ids.push(token.to_string());
            }
            rest = &rest[pos + 3..];
        }
        ids
    }

    /// True for a host forget note whose content names no entry id — the
    /// pending-confirm path.
    pub fn is_free_text_forget(&self) -> bool {
        self.origin == NoteOrigin::Host
            && self.kind == NoteKind::Forget
            && self.named_entry_ids().is_empty()
    }

    /// Render the note with pending-confirm state stamped into frontmatter.
    /// Any previous `candidates:`/`expires_at:` lines are replaced; original
    /// host-written frontmatter and the body are preserved verbatim.
    pub fn render_pending(
        &self,
        candidates: &[PendingCandidate],
        expires_at: &DateTime<FixedOffset>,
    ) -> String {
        let mut out = String::from("---\n");
        for line in &self.frontmatter_lines {
            if !line.starts_with("candidates:") && !line.starts_with("expires_at:") {
                let _ = writeln!(out, "{line}");
            }
        }
        let _ = writeln!(
            out,
            "candidates: {}",
            serde_json::to_string(candidates).expect("candidates serialize")
        );
        let _ = writeln!(out, "expires_at: {}", expires_at.to_rfc3339());
        out.push_str("---");
        out.push_str(&self.body_raw);
        out
    }
}

/// Host-computed evidence class of an extraction item — trusted metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceKind {
    UserSaid,
    ToolShowed,
    AssistantClaimed,
}

impl EvidenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EvidenceKind::UserSaid => "user_said",
            EvidenceKind::ToolShowed => "tool_showed",
            EvidenceKind::AssistantClaimed => "assistant_claimed",
        }
    }
}

/// One item from an extraction file body.
#[derive(Debug, Clone)]
pub struct ExtractionItem {
    pub id: String,
    pub kind: String,
    pub content: String,
    pub evidence_kind: EvidenceKind,
    pub evidence_idx: Vec<u64>,
    pub date: Option<NaiveDate>,
}

/// A parsed extraction file (`memory/staging/extract/`).
#[derive(Debug, Clone)]
pub struct ExtractionFile {
    pub id: String,
    pub path: PathBuf,
    pub session_key: Option<String>,
    pub extracted_at: DateTime<FixedOffset>,
    pub model: String,
    pub items: Vec<ExtractionItem>,
}

/// Everything found under `staging/` for one run.
#[derive(Debug, Default)]
pub struct StagingBatch {
    pub notes: Vec<NoteFile>,
    pub pending: Vec<NoteFile>,
    pub extractions: Vec<ExtractionFile>,
    pub parse_failures: Vec<(PathBuf, String, bool)>,
}

impl StagingBatch {
    /// True when there is nothing consumable — no batch notes, no extraction
    /// items, no parse failures — and no pending notes either.
    pub fn is_clean(&self) -> bool {
        self.notes.is_empty()
            && self.pending.is_empty()
            && self.extractions.is_empty()
            && self.parse_failures.is_empty()
    }
}

/// Split `---` fenced frontmatter. Returns (frontmatter lines, raw body after
/// the closing fence).
fn split_frontmatter(content: &str) -> Result<(Vec<String>, String)> {
    let rest = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))
        .ok_or_else(|| eyre!("missing frontmatter opener '---'"))?;
    let mut fm = Vec::new();
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed == "---" {
            return Ok((fm, rest[offset + line.len()..].to_string()));
        }
        fm.push(trimmed.to_string());
        offset += line.len();
    }
    bail!("missing frontmatter closer '---'")
}

fn for_each_kv(lines: &[String], mut f: impl FnMut(&str, &str) -> Result<()>) -> Result<()> {
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            bail!("malformed frontmatter line: {line}");
        };
        f(k.trim(), v.trim())?;
    }
    Ok(())
}

/// Parse a JSON-encoded string value (the writers JSON-encode string values
/// so multi-line / CJK / quote-bearing content can't corrupt the header).
fn json_string(key: &str, value: &str) -> Result<String> {
    serde_json::from_str::<String>(value)
        .wrap_err_with(|| format!("frontmatter key '{key}' is not a JSON string: {value}"))
}

fn rfc3339(key: &str, value: &str) -> Result<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(value)
        .wrap_err_with(|| format!("frontmatter key '{key}' is not RFC 3339: {value}"))
}

/// Body = raw body with a single leading blank line stripped, trimmed at the
/// end. The writer emits `---\n\n<content>\n`.
fn body_content(body_raw: &str) -> String {
    body_raw
        .strip_prefix("\r\n")
        .or_else(|| body_raw.strip_prefix('\n'))
        .unwrap_or(body_raw)
        .trim_end()
        .to_string()
}

/// Parse one staging note file.
pub fn parse_note(path: &Path, content: &str) -> Result<NoteFile> {
    let id = file_stem(path)?;
    let (fm_lines, body_raw) = split_frontmatter(content)?;
    let (mut origin, mut kind, mut created_at) = (None, None, None);
    let (mut session_key, mut sensitive, mut replaces_id) = (None, false, None);
    let (mut candidates, mut expires_at) = (None, None);

    for_each_kv(&fm_lines, |key, value| {
        match key {
            "origin" => {
                origin = Some(match value {
                    "model" => NoteOrigin::Model,
                    "host" => NoteOrigin::Host,
                    other => bail!("unknown origin '{other}'"),
                });
            }
            "kind" => {
                kind = Some(match value {
                    "user_request" => NoteKind::UserRequest,
                    "correction" => NoteKind::Correction,
                    "fact" => NoteKind::Fact,
                    "forget" => NoteKind::Forget,
                    other => bail!("unknown kind '{other}'"),
                });
            }
            "created_at" => created_at = Some(rfc3339(key, value)?),
            "session_key" => session_key = Some(json_string(key, value)?),
            "sensitive" => sensitive = value == "true",
            "replaces_id" => replaces_id = Some(json_string(key, value)?),
            "candidates" => {
                candidates = Some(
                    serde_json::from_str::<Vec<PendingCandidate>>(value)
                        .wrap_err("frontmatter key 'candidates' is not a candidate array")?,
                );
            }
            "expires_at" => expires_at = Some(rfc3339(key, value)?),
            _ => {}
        }
        Ok(())
    })?;

    let origin = origin.ok_or_else(|| eyre!("note missing 'origin'"))?;
    let kind = kind.ok_or_else(|| eyre!("note missing 'kind'"))?;
    let created_at = created_at.ok_or_else(|| eyre!("note missing 'created_at'"))?;
    if candidates.is_some() != expires_at.is_some() {
        bail!("note has partial pending state (candidates/expires_at mismatch)");
    }
    Ok(NoteFile {
        id,
        path: path.to_path_buf(),
        origin,
        kind,
        created_at,
        session_key,
        sensitive,
        replaces_id,
        content: body_content(&body_raw),
        candidates,
        expires_at,
        frontmatter_lines: fm_lines,
        body_raw,
    })
}

/// Raw extraction body schema (ONE JSON object).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExtractBody {
    items: Vec<RawExtractItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExtractItem {
    kind: String,
    content: String,
    evidence_kind: String,
    #[serde(default)]
    evidence_idx: Vec<u64>,
    #[serde(default)]
    date: Option<String>,
}

/// Parse one extraction file.
pub fn parse_extraction(path: &Path, content: &str) -> Result<ExtractionFile> {
    let raw_stem = file_stem(path)?;
    let id = raw_stem
        .split_once('-')
        .map_or(raw_stem.clone(), |(uuid, _)| uuid.to_string());
    let (fm_lines, body_raw) = split_frontmatter(content)?;
    let (mut session_key, mut extracted_at, mut model) = (None, None, None);

    for_each_kv(&fm_lines, |key, value| {
        match key {
            "session_key" => session_key = Some(json_string(key, value)?),
            "extracted_at" => extracted_at = Some(rfc3339(key, value)?),
            "model" => model = Some(json_string(key, value)?),
            _ => {}
        }
        Ok(())
    })?;
    let extracted_at = extracted_at.ok_or_else(|| eyre!("extraction missing 'extracted_at'"))?;
    let model = model.ok_or_else(|| eyre!("extraction missing 'model'"))?;
    let body: RawExtractBody = serde_json::from_str(&body_content(&body_raw))
        .wrap_err("extraction body is not the expected JSON object")?;

    let mut items = Vec::with_capacity(body.items.len());
    for (idx, raw) in body.items.into_iter().enumerate() {
        let evidence_kind = match raw.evidence_kind.as_str() {
            "user_said" => EvidenceKind::UserSaid,
            "tool_showed" => EvidenceKind::ToolShowed,
            "assistant_claimed" => EvidenceKind::AssistantClaimed,
            other => bail!("unknown evidence_kind '{other}'"),
        };
        if !matches!(
            raw.kind.as_str(),
            "fact" | "preference" | "correction" | "landmine"
        ) {
            bail!("unknown extraction item kind '{}'", raw.kind);
        }
        let date = raw
            .date
            .map(|d| {
                NaiveDate::parse_from_str(&d, "%Y-%m-%d")
                    .wrap_err_with(|| format!("item date '{d}' is not YYYY-MM-DD"))
            })
            .transpose()?;
        items.push(ExtractionItem {
            id: format!("{id}#{idx}"),
            kind: raw.kind,
            content: raw.content,
            evidence_kind,
            evidence_idx: raw.evidence_idx,
            date,
        });
    }
    Ok(ExtractionFile {
        id,
        path: path.to_path_buf(),
        session_key,
        extracted_at,
        model,
        items,
    })
}

fn file_stem(path: &Path) -> Result<String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
        .ok_or_else(|| eyre!("staging file has no UTF-8 stem: {}", path.display()))
}

/// Quarantine protection sniff for files that fail to parse: if the raw
/// content claims host origin or a user request we must NOT signal
/// quarantine for it (never drop a user ask, even a corrupted one).
fn raw_is_protected(content: &str) -> bool {
    content
        .lines()
        .any(|l| matches!(l.trim(), "origin: host" | "kind: user_request"))
}

/// List `.md` files in a directory, sorted by filename (uuidv7 stems sort in
/// creation order). Missing directory = empty.
pub(super) fn list_md_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).wrap_err_with(|| format!("failed to list {}", dir.display())),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .wrap_err_with(|| format!("failed to list {}", dir.display()))?
            .path();
        if path.extension().is_some_and(|e| e == "md") && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Load the full staging state for one run.
pub fn load_staging(memory_dir: &Path) -> Result<StagingBatch> {
    let mut batch = StagingBatch::default();
    let staging_dir = memory_dir.join("staging");
    for path in list_md_files(&staging_dir.join("notes"))? {
        match std::fs::read_to_string(&path) {
            Err(e) => batch.parse_failures.push((path, e.to_string(), false)),
            Ok(content) => match parse_note(&path, &content) {
                Ok(note) if note.is_pending() => batch.pending.push(note),
                Ok(note) => batch.notes.push(note),
                Err(e) => {
                    let protected = raw_is_protected(&content);
                    batch.parse_failures.push((path, e.to_string(), protected));
                }
            },
        }
    }
    for path in list_md_files(&staging_dir.join("extract"))? {
        match std::fs::read_to_string(&path) {
            Err(e) => batch.parse_failures.push((path, e.to_string(), false)),
            Ok(content) => match parse_extraction(&path, &content) {
                Ok(extract) => batch.extractions.push(extract),
                Err(e) => batch.parse_failures.push((path, e.to_string(), false)),
            },
        }
    }
    Ok(batch)
}
