//! Safe recovery for legacy frozen sessions whose active metadata omits
//! `sealed_segments` and `base_seq` while sealed segments exist on disk.
//!
//! Only a complete, contiguous, schema-valid segment chain whose rows are
//! demonstrably disjoint from the active file is recovered; any overlap,
//! corruption, or ambiguity leaves disk untouched and fails closed.

use std::collections::HashSet;
use std::fmt;
use std::io::Write;
use std::path::Path;

use chrono::{DateTime, Utc};
use eyre::Result;
use metrics::counter;
use octos_core::{Message, MessageRole, SessionKey};
use tracing::warn;

use super::{
    ActiveFileStamp, CURRENT_SESSION_SCHEMA, Session, SessionMeta, SessionTimelineItem,
    active_meta_records_sealed_segments, committed_watermark_for, fold_session_timeline,
    fold_session_timeline_tracking_spill, fsync_dir, parse_timeline_row, read_session_meta,
    replay_session_timeline, rewrite_tmp_path, segment_path, segments_dir,
};

/// Counter emitted when a frozen legacy session state is observed, recovered,
/// or refused. Labels: `path` (`load` | `append` | `rewrite`), `outcome`
/// (`detected` | `recovered` | `refused`).
pub const OCTOS_SESSION_FROZEN_STATE_TOTAL: &str = "octos_session_frozen_state_total";

/// Typed error returned when a legacy frozen session cannot be safely
/// recovered (overlap, ambiguity, non-monotonic timestamps, corrupt rows) or
/// when a stale rewrite would drop committed rows from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyFrozenSessionError {
    pub session_key: String,
    pub path: &'static str,
    pub reason: &'static str,
}

impl fmt::Display for LegacyFrozenSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.path {
            "append" => write!(
                f,
                "session {} has sealed segments its meta line does not name ({}); refusing to append until the segments directory is reconciled",
                self.session_key, self.reason
            ),
            "rewrite" if self.reason.starts_with("stale_") => write!(
                f,
                "refusing to overwrite rolled session {} with stale window ({})",
                self.session_key, self.reason
            ),
            _ => write!(
                f,
                "session {} has sealed segments its meta line does not name ({}); reconcile the segments directory before rewriting",
                self.session_key, self.reason
            ),
        }
    }
}

impl std::error::Error for LegacyFrozenSessionError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RecoveredLegacy {
    pub(super) sealed_segments: u32,
    pub(super) base_seq: usize,
    pub(super) pre_append_seq: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AppendOutcome {
    pub(super) rolled: bool,
    pub(super) recovered: Option<RecoveredLegacy>,
}

impl AppendOutcome {
    pub(super) fn committed_seq(&self, fallback_next_seq: usize) -> usize {
        self.recovered
            .map_or(fallback_next_seq, |info| info.pre_append_seq)
    }

    pub(super) fn apply_to_session(&self, session: &mut Session) {
        if let Some(info) = self.recovered
            && session.sealed_segments == 0
            && session.loaded_sealed == 0
            && session.base_seq == 0
        {
            session.sealed_segments = info.sealed_segments;
            session.base_seq = info.base_seq;
        }
        if self.rolled {
            // The rows that were just sealed are all in memory, so the new
            // segment counts as loaded: a later rewrite folds it back.
            session.sealed_segments += 1;
            session.loaded_sealed += 1;
        }
    }
}

pub(super) fn record_frozen_state(path: &'static str, outcome: &'static str) {
    counter!(
        OCTOS_SESSION_FROZEN_STATE_TOTAL,
        "path" => path,
        "outcome" => outcome
    )
    .increment(1);
}

pub(super) fn record_frozen_load(active: &Path) {
    if !active_meta_records_sealed_segments(active) {
        record_frozen_state("load", "detected");
    }
}

/// Inspect and, when demonstrably disjoint, repair a legacy frozen active file
/// before any write occurs on append. Returns `Ok(None)` when the session is
/// not frozen, `Ok(Some((sealed_segments, base_seq)))` when repaired, or a
/// typed `LegacyFrozenSessionError` without modifying disk on any refusal.
pub(super) fn recover_for_append(active: &Path, key: &SessionKey) -> Result<Option<(u32, usize)>> {
    if active_meta_records_sealed_segments(active) {
        return Ok(None);
    }
    let dir = segments_dir(active);
    let count = match inspect_segments_dir(&dir) {
        Ok(None) => return Ok(None),
        Ok(Some(count)) => count,
        Err(reason) => return Err(refuse_append(key, reason)),
    };
    let (sealed, candidate) = match check_sealed_chain(&dir, count, key)
        .and_then(|sealed| verify_active_disjoint(active, key, &sealed).map(|act| (sealed, act)))
    {
        Ok(pair) => pair,
        Err(reason) => return Err(refuse_append(key, reason)),
    };
    let repaired = SessionMeta {
        schema_version: CURRENT_SESSION_SCHEMA,
        sealed_segments: count,
        base_seq: sealed.visible_len,
        ..candidate.meta
    };
    write_repaired_active_meta(active, &repaired, &candidate.body)?;
    warn!(
        key = %key,
        sealed_segments = count,
        base_seq = sealed.visible_len,
        "recovered legacy frozen session metadata before append"
    );
    record_frozen_state("append", "recovered");
    Ok(Some((count, sealed.visible_len)))
}

/// Reconcile owned segment counts for `rewrite_active_from_window`. Returns
/// `Ok(true)` when a frozen legacy session was recovered so the caller can
/// record the recovery metric once the atomic rewrite commits.
pub(super) fn reconcile_for_rewrite(
    active: &Path,
    session: &Session,
    remaining_sealed: &mut u32,
    base_seq: &mut usize,
) -> Result<bool> {
    let dir = segments_dir(active);
    if !active_meta_records_sealed_segments(active) {
        let count = match inspect_segments_dir(&dir) {
            Ok(None) => return Ok(false),
            Ok(Some(count)) => count,
            Err(reason) => return Err(refuse_rewrite(&session.key, reason)),
        };
        if session.sealed_segments != 0 || session.loaded_sealed != 0 || session.base_seq != 0 {
            return Err(refuse_rewrite(&session.key, "inconsistent_session_window"));
        }
        let sealed = match check_sealed_chain(&dir, count, &session.key).and_then(|sealed| {
            let candidate = verify_active_disjoint(active, &session.key, &sealed)?;
            verify_messages_disjoint(&session.messages, &sealed)?;
            let disk_folded = fold_session_timeline(candidate.timeline);
            if !messages_equal_exact(&disk_folded, &session.messages) {
                return Err("stale_active_timeline");
            }
            verify_watermark_not_ahead(
                active,
                &session.key,
                sealed.visible_len + session.messages.len(),
            )?;
            Ok(sealed)
        }) {
            Ok(sealed) => sealed,
            Err(reason) => return Err(refuse_rewrite(&session.key, reason)),
        };
        *remaining_sealed = count;
        *base_seq = sealed.visible_len;
        return Ok(true);
    }

    // A pre-recovery `&self` handle (`0/0/0`) may call `rewrite()` again after
    // disk already recovered owned counts. Allow it ONLY when disk's active
    // timeline and committed watermark still match `session.messages` verbatim
    // (no new commits on disk would be lost).
    if session.sealed_segments == 0
        && session.loaded_sealed == 0
        && session.base_seq == 0
        && let Some(latest) = read_session_meta(active)
        && latest.sealed_segments > 0
    {
        let sealed = check_sealed_chain(&dir, latest.sealed_segments, &session.key)
            .and_then(|sealed| {
                if sealed.visible_len != latest.base_seq {
                    return Err("invalid_active_base_seq");
                }
                verify_messages_disjoint(&session.messages, &sealed)?;
                verify_current_active_matches_window(
                    active,
                    &session.key,
                    &sealed,
                    &session.messages,
                )?;
                verify_watermark_not_ahead(
                    active,
                    &session.key,
                    latest.base_seq + session.messages.len(),
                )?;
                Ok(sealed)
            })
            .map_err(|reason| {
                eyre::Report::new(LegacyFrozenSessionError {
                    session_key: session.key.0.clone(),
                    path: "rewrite",
                    reason,
                })
            })?;
        *remaining_sealed = latest.sealed_segments;
        *base_seq = sealed.visible_len;
    }
    Ok(false)
}

fn refuse_append(key: &SessionKey, reason: &'static str) -> eyre::Report {
    warn!(
        key = %key,
        reason,
        "refusing legacy frozen session recovery on append"
    );
    record_frozen_state("append", "refused");
    eyre::Report::new(LegacyFrozenSessionError {
        session_key: key.0.clone(),
        path: "append",
        reason,
    })
}

fn refuse_rewrite(key: &SessionKey, reason: &'static str) -> eyre::Report {
    warn!(
        key = %key,
        reason,
        "refusing to rewrite: the active meta does not name its sealed count while sealed segments are on disk"
    );
    record_frozen_state("rewrite", "refused");
    eyre::Report::new(LegacyFrozenSessionError {
        session_key: key.0.clone(),
        path: "rewrite",
        reason,
    })
}

fn verify_watermark_not_ahead(
    active: &Path,
    key: &SessionKey,
    window_next_seq: usize,
) -> std::result::Result<(), &'static str> {
    if let Some(watermark) = committed_watermark_for(key)
        && ActiveFileStamp::capture(active)
            .ok()
            .is_some_and(|current| current == watermark.stamp)
        && watermark.next_seq != window_next_seq
    {
        return Err("stale_committed_watermark");
    }
    Ok(())
}

fn verify_current_active_matches_window(
    active: &Path,
    key: &SessionKey,
    sealed: &SealedSummary,
    messages: &[Message],
) -> std::result::Result<(), &'static str> {
    let file_meta = std::fs::symlink_metadata(active).map_err(|_| "missing_active_file")?;
    if !file_meta.file_type().is_file() {
        return Err("active_not_regular_file");
    }
    let bytes = std::fs::read(active).map_err(|_| "active_unreadable")?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "active_invalid_utf8")?;
    let (_, header, timeline) = parse_strict_jsonl(text)?;
    let meta: SessionMeta = serde_json::from_str(header).map_err(|_| "invalid_active_meta")?;
    if meta.schema_version > CURRENT_SESSION_SCHEMA {
        return Err("unsupported_active_schema");
    }
    if meta.session_key != key.0 {
        return Err("session_key_mismatch");
    }
    if !timeline.is_empty() {
        check_timeline_monotonic(&timeline, Some(sealed.max_ts))?;
    }
    let mut disk_messages = Vec::with_capacity(timeline.len());
    for item in timeline {
        if sealed.rows.overlaps_item(&item) {
            return Err("overlapping_rows");
        }
        match item {
            SessionTimelineItem::Message(msg) => disk_messages.push(*msg),
            SessionTimelineItem::Rollback { .. } => return Err("stale_active_timeline"),
        }
    }
    if !messages_equal_exact(&disk_messages, messages) {
        return Err("stale_active_timeline");
    }
    Ok(())
}

fn messages_equal_exact(left: &[Message], right: &[Message]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter().zip(right.iter()).all(|(a, b)| {
        matches!(
            (serde_json::to_value(a), serde_json::to_value(b)),
            (Ok(va), Ok(vb)) if va == vb
        )
    })
}

fn inspect_segments_dir(dir: &Path) -> std::result::Result<Option<u32>, &'static str> {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("segments_dir_unreadable"),
    };
    if !meta.file_type().is_dir() {
        return Err("segments_dir_not_directory");
    }
    let entries = std::fs::read_dir(dir).map_err(|_| "segments_dir_unreadable")?;
    let mut indices = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| "segments_dir_unreadable")?;
        let path = entry.path();
        let entry_meta = std::fs::symlink_metadata(&path).map_err(|_| "segment_stat_failed")?;
        if !entry_meta.file_type().is_file() {
            return Err("non_regular_segment_entry");
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            return Err("unexpected_segment_entry");
        };
        let Some(stem) = name_str.strip_suffix(".jsonl") else {
            return Err("unexpected_segment_entry");
        };
        if stem.len() != 6 || !stem.bytes().all(|b| b.is_ascii_digit()) {
            return Err("unexpected_segment_entry");
        }
        let Ok(index) = stem.parse::<u32>() else {
            return Err("unexpected_segment_entry");
        };
        if index == 0 || name_str != format!("{index:06}.jsonl") {
            return Err("unexpected_segment_entry");
        }
        indices.push(index);
    }
    if indices.is_empty() {
        return Ok(None);
    }
    indices.sort_unstable();
    let count = u32::try_from(indices.len()).map_err(|_| "too_many_segments")?;
    for (pos, index) in indices.into_iter().enumerate() {
        if index != (pos as u32) + 1 {
            return Err("non_contiguous_segments");
        }
    }
    Ok(Some(count))
}

#[derive(Default)]
struct SealedRowIndex {
    messages: HashSet<(u8, String, DateTime<Utc>)>,
    client_message_ids: HashSet<String>,
    tool_call_ids: HashSet<(u8, String)>,
    rollbacks: HashSet<(u32, DateTime<Utc>)>,
}

impl SealedRowIndex {
    fn insert_item(&mut self, item: &SessionTimelineItem) {
        match item {
            SessionTimelineItem::Message(msg) => self.insert_message(msg),
            SessionTimelineItem::Rollback { num_turns, at } => {
                self.rollbacks.insert((*num_turns, *at));
            }
        }
    }

    fn insert_message(&mut self, msg: &Message) {
        let role = role_tag(&msg.role);
        self.messages
            .insert((role, msg.content.clone(), msg.timestamp));
        if let Some(cmid) = msg.client_message_id.as_deref().filter(|s| !s.is_empty()) {
            self.client_message_ids.insert(cmid.to_owned());
        }
        if let Some(tcid) = msg.tool_call_id.as_deref().filter(|s| !s.is_empty()) {
            self.tool_call_ids.insert((role, tcid.to_owned()));
        }
        if let Some(calls) = &msg.tool_calls {
            for call in calls {
                if !call.id.is_empty() {
                    self.tool_call_ids.insert((role, call.id.clone()));
                }
            }
        }
    }

    fn overlaps_item(&self, item: &SessionTimelineItem) -> bool {
        match item {
            SessionTimelineItem::Message(msg) => self.overlaps_message(msg),
            SessionTimelineItem::Rollback { num_turns, at } => {
                self.rollbacks.contains(&(*num_turns, *at))
            }
        }
    }

    fn overlaps_message(&self, msg: &Message) -> bool {
        let role = role_tag(&msg.role);
        if self
            .messages
            .contains(&(role, msg.content.clone(), msg.timestamp))
        {
            return true;
        }
        if let Some(cmid) = msg.client_message_id.as_deref().filter(|s| !s.is_empty())
            && self.client_message_ids.contains(cmid)
        {
            return true;
        }
        if let Some(tcid) = msg.tool_call_id.as_deref().filter(|s| !s.is_empty())
            && self.tool_call_ids.contains(&(role, tcid.to_owned()))
        {
            return true;
        }
        if let Some(calls) = &msg.tool_calls
            && calls.iter().any(|call| {
                !call.id.is_empty() && self.tool_call_ids.contains(&(role, call.id.clone()))
            })
        {
            return true;
        }
        false
    }
}

struct SealedSummary {
    visible_len: usize,
    max_ts: DateTime<Utc>,
    rows: SealedRowIndex,
}

struct ActiveCandidate {
    meta: SessionMeta,
    timeline: Vec<SessionTimelineItem>,
    body: Vec<u8>,
}

fn check_sealed_chain(
    dir: &Path,
    count: u32,
    key: &SessionKey,
) -> std::result::Result<SealedSummary, &'static str> {
    let mut visible = Vec::new();
    let mut rows = SealedRowIndex::default();
    let mut prev_max_ts: Option<DateTime<Utc>> = None;

    for index in 1..=count {
        let path = segment_path(dir, index);
        let text = std::fs::read_to_string(&path).map_err(|_| "segment_unreadable")?;
        let (_, header, timeline) = parse_strict_jsonl(&text)?;
        let raw: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(header).map_err(|_| "invalid_segment_meta")?;
        let meta: SessionMeta = serde_json::from_str(header).map_err(|_| "invalid_segment_meta")?;
        if meta.schema_version > CURRENT_SESSION_SCHEMA {
            return Err("unsupported_segment_schema");
        }
        if meta.session_key != key.0 {
            return Err("session_key_mismatch");
        }
        if meta.sealed_segments != index - 1 {
            return Err("invalid_segment_chain");
        }
        if index >= 2 && !raw.get("sealed_segments").is_some_and(|v| v.is_u64()) {
            return Err("invalid_segment_chain");
        }
        if meta.base_seq != visible.len() {
            return Err("invalid_segment_base_seq");
        }
        if !timeline
            .iter()
            .any(|item| matches!(item, SessionTimelineItem::Message(_)))
        {
            return Err("empty_sealed_segment");
        }
        prev_max_ts = Some(check_timeline_monotonic(&timeline, prev_max_ts)?);
        for item in &timeline {
            rows.insert_item(item);
        }
        replay_session_timeline(&mut visible, timeline);
    }

    Ok(SealedSummary {
        visible_len: visible.len(),
        max_ts: prev_max_ts.ok_or("empty_sealed_segment")?,
        rows,
    })
}

fn verify_active_disjoint(
    active: &Path,
    key: &SessionKey,
    sealed: &SealedSummary,
) -> std::result::Result<ActiveCandidate, &'static str> {
    let file_meta = std::fs::symlink_metadata(active).map_err(|_| "missing_active_file")?;
    if !file_meta.file_type().is_file() {
        return Err("active_not_regular_file");
    }
    let bytes = std::fs::read(active).map_err(|_| "active_unreadable")?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "active_invalid_utf8")?;
    let (rows_start, header, timeline) = parse_strict_jsonl(text)?;
    let raw: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(header).map_err(|_| "invalid_active_meta")?;
    if raw.contains_key("sealed_segments") {
        return Err("invalid_sealed_segments_field");
    }
    if raw.contains_key("base_seq") {
        return Err("partial_meta_fields");
    }
    match raw.get("schema_version") {
        None => {}
        Some(v) if v.as_u64() == Some(1) => {}
        _ => return Err("non_legacy_schema"),
    }
    let meta: SessionMeta = serde_json::from_str(header).map_err(|_| "invalid_active_meta")?;
    if meta.session_key != key.0 {
        return Err("session_key_mismatch");
    }
    if !timeline
        .iter()
        .any(|item| matches!(item, SessionTimelineItem::Message(_)))
    {
        return Err("empty_active");
    }
    let (_, spilled) = fold_session_timeline_tracking_spill(timeline.clone());
    if spilled {
        return Err("spilling_rollback");
    }
    check_timeline_monotonic(&timeline, Some(sealed.max_ts))?;
    for item in &timeline {
        if sealed.rows.overlaps_item(item) {
            return Err("overlapping_rows");
        }
    }
    Ok(ActiveCandidate {
        meta,
        timeline,
        body: bytes[rows_start..].to_vec(),
    })
}

fn verify_messages_disjoint(
    messages: &[Message],
    sealed: &SealedSummary,
) -> std::result::Result<(), &'static str> {
    check_messages_monotonic(messages, sealed.max_ts)?;
    for msg in messages {
        if sealed.rows.overlaps_message(msg) {
            return Err("overlapping_rows");
        }
    }
    Ok(())
}

fn check_timeline_monotonic(
    timeline: &[SessionTimelineItem],
    min_allowed: Option<DateTime<Utc>>,
) -> std::result::Result<DateTime<Utc>, &'static str> {
    let mut prev = min_allowed;
    let mut last = None;
    for item in timeline {
        let ts = timeline_item_ts(item);
        if let Some(prev_ts) = prev
            && ts < prev_ts
        {
            return Err("non_monotonic_timestamps");
        }
        prev = Some(ts);
        last = Some(ts);
    }
    last.ok_or("empty_sealed_segment")
}

fn check_messages_monotonic(
    messages: &[Message],
    min_allowed: DateTime<Utc>,
) -> std::result::Result<(), &'static str> {
    let mut prev = min_allowed;
    for msg in messages {
        if msg.timestamp < prev {
            return Err("non_monotonic_timestamps");
        }
        prev = msg.timestamp;
    }
    Ok(())
}

fn parse_strict_jsonl(
    text: &str,
) -> std::result::Result<(usize, &str, Vec<SessionTimelineItem>), &'static str> {
    let rows_start = text
        .find('\n')
        .map_or(text.len(), |newline| newline.saturating_add(1));
    let header = text[..rows_start].trim_end_matches(['\r', '\n']);
    if header.is_empty() {
        return Err("missing_meta");
    }
    let mut timeline = Vec::new();
    for line in text[rows_start..].lines() {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.trim().is_empty() {
            continue;
        }
        let item = parse_timeline_row(trimmed).ok_or("invalid_row")?;
        timeline.push(item);
    }
    Ok((rows_start, header, timeline))
}

fn timeline_item_ts(item: &SessionTimelineItem) -> DateTime<Utc> {
    match item {
        SessionTimelineItem::Message(msg) => msg.timestamp,
        SessionTimelineItem::Rollback { at, .. } => *at,
    }
}

fn role_tag(role: &MessageRole) -> u8 {
    match role {
        MessageRole::System => 0,
        MessageRole::User => 1,
        MessageRole::Assistant => 2,
        MessageRole::Tool => 3,
    }
}

fn write_repaired_active_meta(active: &Path, meta: &SessionMeta, body: &[u8]) -> Result<()> {
    let header = serde_json::to_string(meta)?;
    let tmp = rewrite_tmp_path(active);
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(header.as_bytes())?;
        file.write_all(b"\n")?;
        file.write_all(body)?;
        if !body.is_empty() && !body.ends_with(b"\n") {
            file.write_all(b"\n")?;
        }
        file.sync_all()?;
        std::fs::rename(&tmp, active)?;
        if let Some(parent) = active.parent() {
            fsync_dir(parent);
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(error.into());
    }
    Ok(())
}
