//! Session management with JSONL persistence and LRU eviction.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr};
use lru::LruCache;
use metrics::counter;
use octos_core::{Message, MessageRole, SessionKey};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

#[cfg(unix)]
#[path = "session_delivery.rs"]
pub mod delivery;
#[path = "session_lifecycle.rs"]
mod lifecycle;
#[path = "session_mutations.rs"]
mod mutations;
#[path = "session_snapshot.rs"]
mod snapshot;
pub use snapshot::with_session_snapshot;

#[cfg(unix)]
type DeliveryWorkspaceHandle = (PathBuf, octos_core::gateway::DeliveryFileStamp);
#[cfg(not(unix))]
type DeliveryWorkspaceHandle = std::convert::Infallible;

/// Current schema version for session JSONL files. Version 2 is the sealed
/// segments era: every reader refuses a newer version, so a build from
/// before segments skips a version-2 file whole instead of rewriting it with
/// a meta line that erases `sealed_segments` (#2481).
const CURRENT_SESSION_SCHEMA: u32 = 2;

/// Observer callback invoked AFTER a successful durable commit by
/// [`SessionManager::add_message_with_seq`] (and the equivalent
/// `SessionHandle` path). Implements the post-commit hook UPCR-2026-012's
/// `message/persisted` notification dispatches through.
///
/// Strict-ordering invariant: `add_message_with_seq` calls observers
/// synchronously after the in-memory append. Two concurrent commits to the
/// same session key serialize on the per-key persist lock (see
/// `persist_lock_for`) — independent writers (separate `SessionHandle`s,
/// the canonical persist helper, a `SessionManager`) all contend on the
/// same lock, so observer fires preserve commit order per session.
///
/// The seq passed to the observer is the row's index in the durable
/// transcript: on the `SessionHandle` path it advances the shared on-disk
/// high-watermark under the persist lock (with a strict disk-read fallback);
/// on the `SessionManager` path it is the merged in-memory mirror's
/// `messages.len() - 1` after the append.
///
/// Errors raised by an observer are logged and dropped: the durable commit
/// has already happened, and the observer is best-effort fan-out for
/// downstream wire-protocol notifications. A failing observer must not roll
/// back the session row.
pub type MessageCommitObserver =
    std::sync::Arc<dyn Fn(&SessionKey, &Message, usize) + Send + Sync + 'static>;

static MESSAGE_COMMIT_OBSERVER: std::sync::OnceLock<
    std::sync::RwLock<Option<MessageCommitObserver>>,
> = std::sync::OnceLock::new();

fn observer_slot() -> &'static std::sync::RwLock<Option<MessageCommitObserver>> {
    MESSAGE_COMMIT_OBSERVER.get_or_init(|| std::sync::RwLock::new(None))
}

/// Install a process-global observer that fires after every successful
/// `add_message_with_seq` commit. Returns the previous observer if any,
/// allowing layered installs (e.g. tests can save / restore).
///
/// Wired by the AppUI server entry-point to dispatch
/// `message/persisted` notifications per UPCR-2026-012. Off-thread fan-out
/// happens inside the observer callback; this call is cheap and non-blocking.
pub fn set_message_commit_observer(
    observer: Option<MessageCommitObserver>,
) -> Option<MessageCommitObserver> {
    let slot = observer_slot();
    let mut guard = slot.write().expect("message commit observer poisoned");
    std::mem::replace(&mut *guard, observer)
}

/// Read-side accessor used by the durable-commit path. Cloned out so the
/// callback does not hold the global lock while it runs.
fn current_message_commit_observer() -> Option<MessageCommitObserver> {
    let slot = observer_slot();
    slot.read()
        .expect("message commit observer poisoned")
        .clone()
}

type ScopedCommitObservers = std::collections::HashMap<
    PathBuf,
    std::sync::Weak<dyn Fn(&SessionKey, &Message, usize) + Send + Sync>,
>;

fn scoped_commit_observers() -> &'static std::sync::Mutex<ScopedCommitObservers> {
    static OBSERVERS: std::sync::OnceLock<std::sync::Mutex<ScopedCommitObservers>> =
        std::sync::OnceLock::new();
    OBSERVERS.get_or_init(Default::default)
}

/// Bind an observer to a runtime's storage root. The runtime must retain the
/// supplied Arc; weak registration never keeps a closed runtime alive.
pub fn set_scoped_message_commit_observer(data_dir: &Path, observer: &MessageCommitObserver) {
    let root = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_owned());
    let mut observers = scoped_commit_observers().lock().unwrap();
    observers.retain(|_, observer| observer.strong_count() > 0);
    observers.insert(root, std::sync::Arc::downgrade(observer));
}

/// Fire the observer if installed. Panics inside the observer are caught
/// (best-effort) so a faulty subscriber cannot poison the commit path. The
/// commit has already succeeded by the time we get here — observer failure
/// is fan-out failure, not commit failure.
fn notify_message_commit(
    data_dir: &Path,
    key: &SessionKey,
    message: &Message,
    committed_seq: usize,
) {
    let root = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_owned());
    let scoped = scoped_commit_observers()
        .lock()
        .unwrap()
        .get(&root)
        .cloned();
    let observer = match scoped {
        Some(observer) => observer.upgrade(),
        None => current_message_commit_observer(),
    };
    let Some(observer) = observer else {
        return;
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        observer(key, message, committed_seq);
    }));
    if let Err(err) = result {
        warn!(
            session = %key.0,
            "message commit observer panicked: {:?}",
            err
        );
    }
}

/// Per-process counter for unique rewrite-temp-file names.
///
/// Two writers racing the same session file (e.g. fanout children of one
/// parent terminating in the same millisecond, both calling
/// `parent.upsert_child_contract → parent.rewrite()`) used to share a
/// single `<file>.jsonl.tmp` path. They'd both `File::create` it (the
/// second truncating the first), and only one `rename` would succeed —
/// the loser saw `ENOENT` and returned an error. In the spawn lifecycle
/// this manifested as the unlucky child being marked `Orphaned` instead
/// of `Joined` despite both terminal states being `Completed`.
static REWRITE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Build a unique temp-file path for atomic rewrite of a session JSONL.
///
/// PID + monotonic counter make the suffix collision-free across:
/// - Concurrent rewrites of the same parent file from different tokio tasks
///   (counter ticks)
/// - Concurrent rewrites from different processes sharing a data dir
///   (PID disambiguates)
fn rewrite_tmp_path(target: &Path) -> PathBuf {
    let pid = std::process::id();
    let seq = REWRITE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    target.with_extension(format!("jsonl.{pid}-{seq}.tmp"))
}

#[path = "session_search.rs"]
pub mod search;

#[path = "session_tail.rs"]
mod tail;

/// Seal a torn tail before appending: if the file is non-empty and does
/// not end in a newline (a crash split an earlier write), write the
/// missing terminator first so the next row can never fuse with the torn
/// bytes into one unparseable line. The torn bytes are preserved, never
/// truncated — they may be a complete row that merely lost its
/// terminator. An incomplete JSON tail receives an adjacent offset/hash receipt
/// so strict writers can recognize this exact repair after later appends.
///
/// Callers serialize appends per session key (the persist lock), like the
/// supervisor store's append lock; the seal does not defend against
/// unsynchronized cross-process writers to the same file.
///
/// O_APPEND: the sealing write lands at EOF regardless of the read seek.
fn seal_torn_tail(file: &mut std::fs::File, file_len: u64) -> std::io::Result<()> {
    tail::seal(file, file_len)
}

/// FNV-1a 64-bit hash — deterministic across Rust versions (unlike DefaultHasher).
/// Used for session filename suffixes on truncated keys.
fn fnv1a_64(data: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x00000100000001B3;
    let mut hash = FNV_OFFSET;
    for &byte in data {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Encode a string for safe use as a directory/file name component.
/// Alphanumerics, `-`, `_` pass through; everything else is percent-encoded.
pub fn encode_path_component(s: &str) -> String {
    let mut encoded = String::new();
    for byte in s.as_bytes() {
        if byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_' {
            encoded.push(*byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Derive a stable child session key from a parent session key and a child id.
///
/// The child id is percent-encoded so it remains safe for filenames and
/// ledger metadata.
pub fn child_session_key(parent: &SessionKey, child_id: &str) -> SessionKey {
    let child_id = encode_path_component(child_id);
    SessionKey(format!("{}#child-{child_id}", parent.0))
}

fn default_session_schema() -> u32 {
    CURRENT_SESSION_SCHEMA
}

/// Derive a 50-char display title from a user message's text content.
///
/// Trims whitespace, strips JSON content-array wrappers if present, and
/// truncates to 50 Unicode characters at a UTF-8 boundary so the result
/// is safe to persist and round-trip through serde.
/// Unwrap `[{"type":"text","text":"…"}]`-shaped content (many UI clients send
/// this) to its inner text; plain-string content passes through unchanged.
/// Shared by title derivation and the last-prompt preview so neither surfaces
/// raw content-part JSON.
fn content_display_text(content: &str) -> String {
    let plain = content.trim();
    serde_json::from_str::<Vec<serde_json::Value>>(plain)
        .ok()
        .and_then(|parts| {
            parts
                .into_iter()
                .find_map(|p| p.get("text").and_then(|t| t.as_str()).map(String::from))
        })
        .unwrap_or_else(|| plain.to_string())
}

/// UPCR-2026-RF506E103: whether `message` is a workspace peer message recorded
/// in its recipient's history. The row has the `user` role because the model
/// was prompted with it, but another agent wrote it. It is therefore not the
/// person's prompt: it never titles the session, is never the `last_prompt`
/// preview, and never roots a rollback turn.
pub(crate) fn is_peer_message_record(message: &Message) -> bool {
    message.source.as_deref() == Some(octos_core::ui_protocol::WORKSPACE_PEER_MESSAGE_SOURCE)
}

fn derive_title_from_message(content: &str) -> String {
    content_display_text(content)
        .trim()
        .chars()
        .take(50)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Derive `thread_id` for a brand-new write about to be persisted.
///
/// PR F (M8.10 thread-binding chain `#649 → #740`): fail-closed for
/// Assistant/Tool roles. Returns:
/// - `Ok(Some(tid))` — User message: from `client_message_id`, or a
///   freshly-synthesized UUIDv7 if no cmid was supplied.
/// - `Ok(None)` — System message (system rows aren't thread-scoped).
/// - `Err(_)` — Assistant/Tool message arrived unbound. The previous
///   "walk history for the most recent user" derivation was structurally
///   wrong under concurrent web turns: sibling users could rotate the
///   in-memory history between the originating turn's user-write and its
///   assistant-write, picking the WRONG cmid. The fix forces every
///   caller on the new write path to pre-stamp `thread_id`. The metric
///   `octos_session_persist_total{outcome="rejected_unbound_assistant"}`
///   alerts on regressions.
pub(crate) fn derive_thread_id_for_new_write(
    message: &Message,
    _history: &[Message],
) -> Result<Option<String>> {
    use octos_core::MessageRole;

    match message.role {
        MessageRole::System => Ok(None),
        MessageRole::User => Ok(Some(
            message
                .client_message_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::now_v7().to_string()),
        )),
        MessageRole::Assistant | MessageRole::Tool => Err(eyre::eyre!(
            "PR F (M8.10 thread-binding): Assistant/Tool persist on new write \
             path requires caller-supplied `thread_id`. Pre-stamp the \
             originating turn's `thread_id` before calling \
             `add_message_with_seq` — see `persist_assistant_message` in \
             `octos-cli/src/session_actor.rs` for the canonical helper."
        )),
    }
}

/// Synthesize `thread_id` for legacy JSONL records that pre-date the field
/// (M8.10 PR #1). Runs on session load — the synthesized values are
/// in-memory only; nothing is persisted at load time. On the next write,
/// [`derive_thread_id_for_new_write`] produces the same logical structure
/// going forward, so transcripts converge naturally.
///
/// Algorithm walks the messages in JSONL order and threads them via the
/// `client_message_id` hints already stamped by the new write path:
///
/// - `User` with `client_message_id`: starts a new thread keyed by that id.
/// - `User` without `client_message_id`: synthesizes `synth_{seq}` so the
///   message still has a stable group key.
/// - `Assistant` / `Tool`: inherit the current thread (the one the most
///   recent user message rooted, or the previous assistant's thread for a
///   tool result).
/// - `System`: untouched (`None` — system messages aren't thread-scoped).
pub(crate) fn synthesize_thread_ids(messages: &mut [Message]) {
    use octos_core::MessageRole;

    let mut current_thread: Option<String> = None;
    for (seq, message) in messages.iter_mut().enumerate() {
        if message.thread_id.is_some() {
            // Already populated (new write path) — track it as the current
            // thread so subsequent legacy rows that lack the field can
            // inherit cleanly.
            if matches!(message.role, MessageRole::User | MessageRole::Assistant) {
                current_thread.clone_from(&message.thread_id);
            }
            continue;
        }

        match message.role {
            MessageRole::System => {}
            MessageRole::User => {
                let id = message
                    .client_message_id
                    .clone()
                    .unwrap_or_else(|| format!("synth_{seq}"));
                message.thread_id = Some(id.clone());
                current_thread = Some(id);
            }
            MessageRole::Assistant | MessageRole::Tool => {
                if let Some(thread) = current_thread.clone() {
                    message.thread_id = Some(thread);
                } else {
                    // No user message has been seen yet — orphaned assistant
                    // (e.g. system primer transcript). Synthesize a stable id
                    // so the load-time render never trips on a missing key.
                    let id = format!("synth_{seq}");
                    message.thread_id = Some(id.clone());
                    current_thread = Some(id);
                }
            }
        }
    }
}

/// Append-only control records interleaved with `Message` lines in a session
/// JSONL. Discriminated on `kind` so [`assemble_session_messages`] can tell
/// them apart from `Message` rows — a persisted [`Message`] never carries a
/// `kind` field, and an internally-tagged control record has no `role`, so the
/// two decode paths are mutually exclusive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SessionControlRecord {
    /// Conversation-only rewind marker: drop the last `num_turns` user turns
    /// from the transcript accumulated up to this point in the log. Written by
    /// [`SessionManager::rollback_last_n_user_turns`] and replayed on every
    /// load (append-only, never a truncation).
    Rollback { num_turns: u32, at: DateTime<Utc> },
}

/// Serialize a rollback control record to its single-line JSONL form.
fn rollback_marker_line(num_turns: u32) -> Result<String> {
    let record = SessionControlRecord::Rollback {
        num_turns,
        at: Utc::now(),
    };
    Ok(serde_json::to_string(&record)?)
}

/// One ordered item in a session JSONL's post-meta timeline: a persisted
/// [`Message`] or an append-only rollback control marker. Parsing keeps the two
/// interleaved in log order so the marker can be replayed positionally — by log
/// order within a single file ([`fold_session_timeline`]) or by timestamp after
/// a flat + per-user merge (in [`SessionManager::load_from_disk`]).
///
/// `Message` is boxed so the small `Rollback` variant does not inflate every
/// element of a session-length `Vec` (clippy `large_enum_variant`).
#[derive(Clone)]
enum SessionTimelineItem {
    Message(Box<Message>),
    Rollback { num_turns: u32, at: DateTime<Utc> },
}

/// Parse a session JSONL's post-meta lines into an ordered timeline WITHOUT
/// applying any rollback drop.
///
/// Control lines are recognized before the `Message` decode (they carry a
/// `kind` discriminator a `Message` never has) and are NOT parsed as messages.
/// Unparseable lines are skipped, matching the prior
/// `filter_map(|line| serde_json::from_str(line).ok())` behavior. The rollback
/// drop is deferred to [`fold_session_timeline`] so the merge path in
/// [`SessionManager::load_from_disk`] can apply markers against the combined
/// flat + per-user transcript rather than one file in isolation.
fn parse_session_timeline<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<SessionTimelineItem> {
    let mut timeline: Vec<SessionTimelineItem> = Vec::new();
    for line in lines.filter(|line| !line.trim().is_empty()) {
        if let Ok(control) = serde_json::from_str::<SessionControlRecord>(line) {
            match control {
                SessionControlRecord::Rollback { num_turns, at } => {
                    timeline.push(SessionTimelineItem::Rollback { num_turns, at });
                }
            }
            continue;
        }
        if let Ok(message) = serde_json::from_str::<Message>(line) {
            timeline.push(SessionTimelineItem::Message(Box::new(message)));
        }
    }
    timeline
}

/// Fold an ordered timeline into the trimmed `Message` list, replaying each
/// rollback marker at its position.
///
/// A `rollback` record drops the last N user turns accumulated *so far* —
/// applying it positionally (rather than after the whole timeline) is what makes
/// rewind-then-continue survive a reload: turns appended after the marker are
/// kept, turns before it are trimmed. `thread_id`s are synthesized for legacy
/// rows before each drop and once at the end, so a timeline without any control
/// record folds exactly as it did pre-marker (a single synthesize pass over the
/// full transcript).
fn fold_session_timeline(timeline: Vec<SessionTimelineItem>) -> Vec<Message> {
    fold_session_timeline_tracking_spill(timeline).0
}

/// [`fold_session_timeline`] that also reports whether a rollback record asked
/// for more user turns than the timeline held before it. Over a single
/// segment that means the marker reaches into rows that live in an earlier
/// (sealed) segment, so the segment alone cannot say how many rows are
/// visible.
fn fold_session_timeline_tracking_spill(
    timeline: Vec<SessionTimelineItem>,
) -> (Vec<Message>, bool) {
    let mut messages = Vec::new();
    let spilled = replay_session_timeline(&mut messages, timeline);
    synthesize_thread_ids(&mut messages);
    (messages, spilled)
}

fn replay_session_timeline(
    messages: &mut Vec<Message>,
    timeline: impl IntoIterator<Item = SessionTimelineItem>,
) -> bool {
    let mut spilled = false;
    for item in timeline {
        match item {
            SessionTimelineItem::Message(message) => messages.push(*message),
            SessionTimelineItem::Rollback { num_turns, .. } => {
                synthesize_thread_ids(messages);
                let dropped = crate::resume_policy::drop_last_n_user_turns(messages, num_turns);
                spilled |= dropped < num_turns;
            }
        }
    }
    spilled
}

/// Assemble the ordered `Message` list from a session JSONL's post-meta lines,
/// applying any interleaved [`SessionControlRecord`] at its position in the
/// log. Single-file convenience over [`parse_session_timeline`] +
/// [`fold_session_timeline`].
fn assemble_session_messages<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<Message> {
    fold_session_timeline(parse_session_timeline(lines))
}

/// One JSONL segment (the active file or a sealed one), read line by line.
struct SegmentFile {
    meta: SessionMeta,
    timeline: Vec<SessionTimelineItem>,
    bytes: u64,
}

/// Read a segment without slurping it: the meta line, then every row through
/// [`parse_session_timeline`]. Returns `None` for a missing/empty file, an
/// unparsable meta line, or a schema newer than this build understands.
fn read_segment(path: &Path, key: &SessionKey) -> Option<SegmentFile> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).ok()?;
    let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = BufReader::new(file);
    let mut meta_line = String::new();
    if reader.read_line(&mut meta_line).ok()? == 0 {
        return None;
    }
    let meta: SessionMeta = match serde_json::from_str(meta_line.trim_end()) {
        Ok(meta) => meta,
        Err(error) => {
            warn!(key = %key, path = %path.display(), %error, "session meta line unreadable, skipping file");
            return None;
        }
    };
    if meta.schema_version > CURRENT_SESSION_SCHEMA {
        warn!(
            key = %key,
            path = %path.display(),
            file_version = meta.schema_version,
            current_version = CURRENT_SESSION_SCHEMA,
            "session file has newer schema version, skipping"
        );
        return None;
    }
    let timeline = read_timeline_rows(&mut reader, path, key);
    Some(SegmentFile {
        meta,
        timeline,
        bytes,
    })
}

/// Parse every remaining line of `reader` as a session row (message or
/// control record), skipping blank and unparsable lines.
fn read_timeline_rows(
    reader: &mut impl std::io::BufRead,
    path: &Path,
    key: &SessionKey,
) -> Vec<SessionTimelineItem> {
    let mut timeline = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(item) = parse_timeline_row(&line) {
                    timeline.push(item);
                }
            }
            Err(error) => {
                warn!(key = %key, path = %path.display(), %error, "session file read stopped early");
                break;
            }
        }
    }
    timeline
}

fn parse_timeline_row(line: &str) -> Option<SessionTimelineItem> {
    let trimmed = line.trim_end_matches(['\n', '\r']);
    if trimmed.trim().is_empty() {
        return None;
    }
    if let Ok(control) = serde_json::from_str::<SessionControlRecord>(trimmed) {
        let SessionControlRecord::Rollback { num_turns, at } = control;
        return Some(SessionTimelineItem::Rollback { num_turns, at });
    }
    serde_json::from_str::<Message>(trimmed)
        .ok()
        .map(|message| SessionTimelineItem::Message(Box::new(message)))
}

/// The rows of a segment whose meta line cannot be read (torn, corrupted, or
/// missing): the first line is taken as a row if it parses as one, else
/// skipped, and the rest is read as usual. Returns `None` only when the file
/// cannot be opened. Used to keep counting — and showing — history that sits
/// behind one bad line (#2468).
fn read_segment_rows_without_meta(path: &Path, key: &SessionKey) -> Option<SegmentFile> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).ok()?;
    let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = BufReader::new(file);
    let mut first = String::new();
    let mut timeline = Vec::new();
    if reader.read_line(&mut first).ok()? > 0
        && serde_json::from_str::<SessionMeta>(first.trim_end()).is_err()
        && let Some(item) = parse_timeline_row(&first)
    {
        timeline.push(item);
    }
    timeline.extend(read_timeline_rows(&mut reader, path, key));
    Some(SegmentFile {
        meta: SessionMeta::placeholder(key),
        timeline,
        bytes,
    })
}

/// The part of a session's history a load brings into memory.
struct SessionWindow {
    /// Meta of the ACTIVE file (current title/summary/contracts).
    meta: SessionMeta,
    /// Timelines of the loaded segments, oldest first, ending with the active
    /// file — ready for one positional fold.
    timeline: Vec<SessionTimelineItem>,
    /// Visible messages in the sealed segments that were NOT loaded.
    base_seq: usize,
    sealed_segments: u32,
    loaded_sealed: u32,
}

/// Load the active file plus as many sealed segments, newest first, as fit
/// in `budget` bytes. The active file always loads. `u64::MAX` loads all.
///
/// Every segment's meta records `base_seq`, the visible count before it, so
/// the window's `base_seq` is simply that of the oldest segment loaded — no
/// unloaded file is ever opened to find out.
fn load_session_window(active: &Path, key: &SessionKey, budget: u64) -> Option<SessionWindow> {
    let dir = segments_dir(active);
    let active_file = match read_segment(active, key) {
        Some(file) => file,
        None => recover_active_after_seal(active, key, &dir)?,
    };
    // The active meta OWNS the sealed count. A segment file beyond it is
    // residue — a merged segment an interrupted rewrite failed to delete —
    // and must not load, or the rows it holds would appear twice.
    let sealed_total = active_file.meta.sealed_segments;
    let on_disk = sealed_segment_count(&dir);
    if on_disk > sealed_total {
        warn!(
            key = %key,
            owned = sealed_total,
            on_disk,
            "ignoring sealed session segments the active meta does not own"
        );
    }
    let mut spent = active_file.bytes;
    let mut loaded: Vec<SegmentFile> = Vec::new();
    let mut base_seq = active_file.meta.base_seq;
    // Segments read newest-first whose meta line was unreadable: their rows
    // are kept, but they only join the window once an older segment's meta
    // (or index 1, which starts at zero) says how many rows precede them.
    let mut unanchored: Vec<SegmentFile> = Vec::new();
    let mut index = sealed_total;
    while index >= 1 {
        let path = segment_path(&dir, index);
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if spent.saturating_add(size) > budget {
            break;
        }
        match read_segment(&path, key) {
            Some(segment) => {
                spent = spent.saturating_add(size);
                base_seq = segment.meta.base_seq;
                // `loaded` is newest-first: the anchored rows precede their
                // anchor here and follow it once the list is reversed.
                loaded.append(&mut unanchored);
                loaded.push(segment);
            }
            None => {
                let Some(rows) = read_segment_rows_without_meta(&path, key) else {
                    break;
                };
                warn!(
                    key = %key,
                    segment = index,
                    rows = rows.timeline.len(),
                    "sealed session segment has no readable meta line; using its rows"
                );
                spent = spent.saturating_add(size);
                unanchored.push(rows);
                if index == 1 {
                    base_seq = 0;
                    loaded.append(&mut unanchored);
                }
            }
        }
        index -= 1;
    }
    // Rows behind a bad meta line with nothing older to anchor them stay on
    // disk, outside the window.
    drop(unanchored);
    let loaded_sealed = loaded.len() as u32;
    let mut timeline = Vec::new();
    for segment in loaded.into_iter().rev() {
        timeline.extend(segment.timeline);
    }
    timeline.extend(active_file.timeline);
    Some(SessionWindow {
        meta: active_file.meta,
        timeline,
        base_seq,
        sealed_segments: sealed_total,
        loaded_sealed,
    })
}

/// Sealing renames the active file and then starts a fresh one; a crash in
/// between leaves sealed segments with no (or an empty) active file. Rebuild
/// the active file from the sealed segments — the newest readable meta
/// carries the session's identity and the rows say how many are visible
/// before the fresh file — and write it so listings see the session again
/// and the next append continues the seq chain. Only a missing or empty active file is rebuilt:
/// an unreadable one is left for a human, never renamed over.
fn recover_active_after_seal(active: &Path, key: &SessionKey, dir: &Path) -> Option<SegmentFile> {
    use std::io::Write;
    let active_len = std::fs::metadata(active).map(|m| m.len()).ok();
    if active_len.is_some_and(|len| len > 0) {
        return None;
    }
    let sealed = sealed_segment_count(dir);
    if sealed == 0 {
        return None;
    }
    // Identity comes from the newest segment whose meta line reads; the rows
    // of every segment passed on the way (unreadable meta) still count, so a
    // second bad line never restarts the seq chain at zero (#2468). With no
    // readable meta at all the identity is rebuilt from the key alone.
    let mut newest_first: Vec<Vec<SessionTimelineItem>> = Vec::new();
    let mut template: Option<SessionMeta> = None;
    let mut index = sealed;
    while index >= 1 {
        let path = segment_path(dir, index);
        if let Some(segment) = read_segment(&path, key) {
            newest_first.push(segment.timeline);
            template = Some(segment.meta);
            break;
        }
        warn!(
            key = %key,
            segment = index,
            "sealed session segment has no readable meta line; counting its rows for recovery"
        );
        newest_first.push(
            read_segment_rows_without_meta(&path, key)
                .map(|segment| segment.timeline)
                .unwrap_or_default(),
        );
        index -= 1;
    }
    let template = template.unwrap_or_else(|| {
        warn!(key = %key, "no sealed segment has a readable meta line; rebuilding identity from the key");
        SessionMeta::placeholder(key)
    });
    let mut timeline = Vec::new();
    for rows in newest_first.into_iter().rev() {
        timeline.extend(rows);
    }
    let base_seq = template.base_seq + fold_session_timeline(timeline).len();
    let meta = SessionMeta {
        sealed_segments: sealed,
        base_seq,
        updated_at: Utc::now(),
        ..template
    };
    let mut line = serde_json::to_string(&meta).ok()?;
    line.push('\n');
    let tmp_path = rewrite_tmp_path(active);
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp_path, active)?;
        if let Some(parent) = active.parent() {
            fsync_dir(parent);
        }
        Ok(())
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&tmp_path);
        warn!(key = %key, %error, "could not rebuild the session file after an interrupted seal");
        return None;
    }
    warn!(
        key = %key,
        sealed,
        base_seq,
        "rebuilt the session file after an interrupted seal"
    );
    Some(SegmentFile {
        meta,
        timeline: Vec::new(),
        bytes: line.len() as u64,
    })
}

/// Strictly read one segment for sequence assignment. `read_to_string` makes
/// invalid UTF-8 and every I/O failure explicit instead of letting a buffered
/// reader mistake a short read for EOF. JSON rows retain the loader's legacy
/// skip-on-parse-failure behavior; sealed segments also retain the legacy
/// rows-without-meta recovery. Returns whether the meta itself was usable.
fn read_segment_for_seq(
    path: &Path,
    key: &SessionKey,
    allow_missing_meta: bool,
) -> Result<(SegmentFile, bool)> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        eyre::eyre!(
            "committed seq could not read the complete session segment {}: {error}",
            path.display()
        )
    })?;
    let bytes = text.len() as u64;
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    let parsed = serde_json::from_str::<SessionMeta>(first);
    let meta = match parsed {
        Ok(meta) if meta.schema_version <= CURRENT_SESSION_SCHEMA => Some(meta),
        Ok(meta) => {
            if !allow_missing_meta {
                return Err(eyre::eyre!(
                    "committed seq found unsupported session schema {} in {}",
                    meta.schema_version,
                    path.display()
                ));
            }
            None
        }
        Err(error) => {
            if !allow_missing_meta {
                return Err(eyre::eyre!(
                    "committed seq could not parse active session meta {}: {error}",
                    path.display()
                ));
            }
            None
        }
    };
    let meta_valid = meta.is_some();
    let (meta, timeline) = if let Some(meta) = meta {
        (meta, lines.filter_map(parse_timeline_row).collect())
    } else {
        let mut timeline = Vec::new();
        if let Some(item) = parse_timeline_row(first) {
            timeline.push(item);
        }
        timeline.extend(lines.filter_map(parse_timeline_row));
        (SessionMeta::placeholder(key), timeline)
    };
    Ok((
        SegmentFile {
            meta,
            timeline,
            bytes,
        },
        meta_valid,
    ))
}

/// Fold every owned segment for a rollback that reaches behind the active
/// file. This is the strict seq-only counterpart of `load_session_window`;
/// the normal, lenient session loader is unchanged.
fn visible_len_from_all_segments_for_seq(active: &Path, key: &SessionKey) -> Result<usize> {
    let (active_file, _) = read_segment_for_seq(active, key, false)?;
    let sealed_total = active_file.meta.sealed_segments;
    let mut base_seq = active_file.meta.base_seq;
    let mut timeline = Vec::new();
    for index in 1..=sealed_total {
        let path = segment_path(&segments_dir(active), index);
        let (segment, _) = read_segment_for_seq(&path, key, true)?;
        if index == 1 {
            base_seq = segment.meta.base_seq;
        }
        timeline.extend(segment.timeline);
    }
    timeline.extend(active_file.timeline);
    Ok(base_seq + fold_session_timeline(timeline).len())
}

/// Visible messages in the active file plus everything before it — the seq
/// the next row will get. Read from the active file alone, except when a
/// rollback marker in it reaches into sealed rows: only the whole history
/// can say how many of those it removed, so that (rare, and only until the
/// next rewrite) case folds every segment.
fn visible_len_from_active(active: &Path, key: &SessionKey) -> Result<usize> {
    let (segment, _) = read_segment_for_seq(active, key, false)?;
    let base_seq = segment.meta.base_seq;
    let (visible, spilled) = fold_session_timeline_tracking_spill(segment.timeline);
    if spilled && base_seq > 0 {
        return visible_len_from_all_segments_for_seq(active, key);
    }
    Ok(base_seq + visible.len())
}

/// Recover an interrupted seal with the same strict segment reads used for
/// sequence assignment, then rebuild the active meta with the existing atomic
/// write + fsync protocol. No partial segment can silently lower the seq.
fn visible_len_after_interrupted_seal(active: &Path, key: &SessionKey) -> Result<usize> {
    use std::io::Write;

    let dir = segments_dir(active);
    let sealed = sealed_segment_count(&dir);
    if sealed == 0 {
        return Ok(0);
    }
    let mut newest_first = Vec::new();
    let mut template = None;
    let mut index = sealed;
    while index >= 1 {
        let path = segment_path(&dir, index);
        let (segment, meta_valid) = read_segment_for_seq(&path, key, true)?;
        let SegmentFile { meta, timeline, .. } = segment;
        newest_first.push(timeline);
        if meta_valid {
            template = Some(meta);
            break;
        }
        index -= 1;
    }
    let template = template.unwrap_or_else(|| SessionMeta::placeholder(key));
    let mut timeline = Vec::new();
    for rows in newest_first.into_iter().rev() {
        timeline.extend(rows);
    }
    let base_seq = template.base_seq + fold_session_timeline(timeline).len();
    let meta = SessionMeta {
        sealed_segments: sealed,
        base_seq,
        updated_at: Utc::now(),
        ..template
    };
    let mut line = serde_json::to_string(&meta)
        .map_err(|error| eyre::eyre!("committed seq could not encode recovered meta: {error}"))?;
    line.push('\n');
    let tmp_path = rewrite_tmp_path(active);
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp_path, active)?;
        if let Some(parent) = active.parent() {
            fsync_dir(parent);
        }
        Ok(())
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(eyre::eyre!(
            "committed seq could not rebuild active session file {}: {error}",
            active.display()
        ));
    }
    warn!(
        key = %key,
        sealed,
        base_seq,
        "rebuilt the session file after an interrupted seal for committed seq"
    );
    Ok(base_seq)
}

/// Row count for the per-chat listings: rows in the active file (meta line
/// excluded) plus the visible rows recorded for its sealed segments, without
/// folding — the same approximation the old per-file count made, now
/// spanning segments.
fn listing_message_count(active: &Path) -> usize {
    use std::io::{BufRead, BufReader};
    let Ok(file) = std::fs::File::open(active) else {
        return 0;
    };
    let mut reader = BufReader::new(file);
    let mut meta_line = String::new();
    if reader.read_line(&mut meta_line).unwrap_or(0) == 0 {
        return 0;
    }
    let base = serde_json::from_str::<SessionMeta>(meta_line.trim_end())
        .map(|m| m.base_seq)
        .unwrap_or(0);
    let rows = reader
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .count();
    base + rows
}

/// True only for the metadata-only record created by first-open discovery.
/// An empty folded view after rollback is deliberately excluded: its
/// append-only message and control rows must survive the next append.
fn session_file_is_metadata_only(active: &Path, session: &Session) -> bool {
    active.is_file()
        && session.messages.is_empty()
        && read_session_meta(active)
            .is_some_and(|meta| meta.base_seq == 0 && meta.sealed_segments == 0)
        && listing_message_count(active) == 0
}

/// Append one row to the active file, sealing it first when it has reached
/// the segment size. `meta_for(sealed_segments, base_seq)` builds the meta
/// line for a file this call creates. `next_seq` initializes a new session;
/// a rollover derives its base from durable history because callers' mirrors
/// can lag independent writers. The caller holds the per-key persist lock.
///
/// Sealing is a rename of the active file into the segments directory plus a
/// fresh active file whose meta names the new sealed count; that meta line is
/// fsynced so the rename and the count it implies become durable together. A
/// crash between the two leaves sealed segments without an active file, which
/// the loader rebuilds (see [`recover_active_after_seal`]).
fn append_row_rolling(
    active: &Path,
    key: &str,
    next_seq: usize,
    meta_for: impl FnOnce(u32, usize) -> SessionMeta,
    row: &str,
) -> Result<bool> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .create(true)
        .append(true)
        .open(active)?;
    let mut file_len = file.metadata()?.len();
    seal_torn_tail(&mut file, file_len)?;
    file_len = file.metadata()?.len();
    let dir = segments_dir(active);
    let mut rolled = false;
    let mut base_seq = next_seq;
    let mut manual_title = None;
    let mut stored_work_mode = None;
    // A fresh file continues whatever segments already exist (none for a new
    // session). A file that rolls names its successor from its OWN meta: the
    // directory may also hold residue of an interrupted rewrite, which must
    // not shift the chain.
    let mut sealed = sealed_segment_count(&dir);

    if file_len >= session_segment_bytes() {
        let previous_meta = read_session_meta(active);
        manual_title = previous_meta
            .as_ref()
            .filter(|meta| meta.title_manual)
            .map(|meta| meta.title.clone());
        stored_work_mode = previous_meta
            .as_ref()
            .and_then(|meta| meta.work_mode.clone());
        let owned = previous_meta
            .map(|meta| meta.sealed_segments)
            .unwrap_or(sealed);
        let next_index = owned + 1;
        let sealed_path = segment_path(&dir, next_index);
        // A meta line that never names its sealed count cannot prove the
        // file at `next_index` is residue: a build that predates segments
        // rewrites the count away (#2481), so the file in the way is real
        // history and replacing it would destroy it. Refuse the seal and
        // keep the row in the active file. A meta that names its count may
        // still be short of the directory — the residue of an interrupted
        // rewrite, which the replacement below exists for.
        if sealed_path.exists() && !active_meta_records_sealed_segments(active) {
            warn!(
                key,
                segment = next_index,
                "refusing to seal: the active meta does not name its sealed count, so the segment in the way may be real history"
            );
        } else {
            // Count before the rename while the persist lock still excludes
            // other writers. A stale handle must never stamp its own offset
            // over the durable global sequence, including rollback markers.
            base_seq = visible_len_from_active(active, &SessionKey(key.to_owned()))?;
            drop(file);
            std::fs::create_dir_all(&dir)?;
            if sealed_path.exists() {
                warn!(
                    key,
                    segment = next_index,
                    "replacing a sealed session segment the active meta did not own"
                );
                std::fs::remove_file(&sealed_path)?;
            }
            std::fs::rename(active, &sealed_path)?;
            fsync_dir(&dir);
            if let Some(parent) = active.parent() {
                fsync_dir(parent);
            }
            debug!(
                key,
                segment = next_index,
                bytes = file_len,
                "sealed session segment"
            );
            sealed = next_index;
            rolled = true;
            file = std::fs::OpenOptions::new()
                .read(true)
                .create(true)
                .append(true)
                .open(active)?;
            file_len = 0;
        }
    }

    if file_len == 0 {
        let mut meta = meta_for(sealed, base_seq);
        if let Some(title) = manual_title {
            meta.title = title;
            meta.title_manual = true;
        }
        if meta.work_mode.is_none() {
            meta.work_mode = stored_work_mode;
        }
        writeln!(file, "{}", serde_json::to_string(&meta)?)?;
        if rolled {
            file.sync_all()?;
        }
    }
    writeln!(file, "{row}")?;
    Ok(rolled)
}

/// Rewrite the active file from a session's loaded window: meta plus every
/// message in `messages`, atomically (tmp + fsync + rename + dir fsync).
///
/// Sealed segments the window had merged in are removed afterwards — their
/// rows now live in the active file — and segments outside the window are
/// never touched, so a partially loaded session cannot lose history to a
/// rewrite. Returns the sealed count the rewritten file records.
fn rewrite_active_from_window(active: &Path, session: &Session, meta: SessionMeta) -> Result<u32> {
    use std::io::Write;
    // A meta line that does not name its sealed count may be hiding segments
    // the loader ignored (#2481). Stamping this window's count over it would
    // make the unnamed state look trusted, and the next seal would then
    // replace the files the count does not name — real history. Refuse while
    // the unnamed state stands. A session with no segments on disk is just a
    // pre-segments file and rewrites normally.
    if !active_meta_records_sealed_segments(active)
        && sealed_segment_count(&segments_dir(active)) > 0
    {
        warn!(
            key = %session.key,
            "refusing to rewrite: the active meta does not name its sealed count while sealed segments are on disk"
        );
        return Err(eyre::eyre!(
            "session {} has sealed segments its meta line does not name; reconcile the segments directory before rewriting",
            session.key
        ));
    }
    let remaining_sealed = session
        .sealed_segments
        .saturating_sub(session.loaded_sealed);
    let mut meta = SessionMeta {
        sealed_segments: remaining_sealed,
        base_seq: session.base_seq,
        ..meta
    };
    // Title mutations update only disk metadata. An actor may still hold the
    // pre-rename title when it sorts/rewrites its transcript after a turn.
    // The same goes for the work mode, which only the creating open writes.
    if let Some(latest) = read_session_meta(active) {
        if latest.title_manual {
            meta.title = latest.title;
            meta.title_manual = true;
        }
        if meta.work_mode.is_none() {
            meta.work_mode = latest.work_mode;
        }
    }
    let mut content = serde_json::to_string(&meta)?;
    content.push('\n');
    for msg in &session.messages {
        content.push_str(&serde_json::to_string(msg)?);
        content.push('\n');
    }
    let tmp_path = rewrite_tmp_path(active);
    let write_result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp_path, active)?;
        if let Some(dir) = active.parent() {
            fsync_dir(dir);
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return write_result.map(|_| remaining_sealed);
    }
    if session.loaded_sealed > 0 {
        // The rewritten meta already owns only `remaining_sealed` segments,
        // so a segment this loop fails to delete is residue the loader
        // ignores and the next seal replaces — never history read twice.
        let dir = segments_dir(active);
        for index in (remaining_sealed + 1)..=session.sealed_segments {
            let path = segment_path(&dir, index);
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                warn!(
                    key = %session.key,
                    path = %path.display(),
                    %error,
                    "merged session segment left behind after rewrite"
                );
            }
        }
        fsync_dir(&dir);
    }
    Ok(remaining_sealed)
}

/// The meta line of a session file, read without slurping the file.
fn read_session_meta(path: &Path) -> Option<SessionMeta> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).ok()?;
    let mut first = String::new();
    BufReader::new(file).read_line(&mut first).ok()?;
    serde_json::from_str(first.trim_end()).ok()
}

/// Whether a session file's meta line records `sealed_segments` as a usable
/// count. Serde defaults the field, so [`read_session_meta`] cannot tell a
/// genuine zero from a build that predates segments and never wrote the key —
/// only the raw line can (#2481).
fn active_meta_records_sealed_segments(path: &Path) -> bool {
    use std::io::{BufRead, BufReader};
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut first = String::new();
    if BufReader::new(file).read_line(&mut first).unwrap_or(0) == 0 {
        return false;
    }
    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(first.trim_end()).is_ok_and(
        |meta| {
            meta.get("sealed_segments")
                .is_some_and(|count| count.is_u64())
        },
    )
}

/// Delete a session's sealed segments (with the directory) beside `active`.
fn remove_segments(active: &Path) -> Result<()> {
    let dir = segments_dir(active);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).wrap_err_with(|| format!("remove session segments {}", dir.display()))
        }
    }
}

fn record_session_persist(outcome: &'static str) {
    counter!(
        "octos_session_persist_total",
        "outcome" => outcome.to_string()
    )
    .increment(1);
}

fn record_session_rewrite(outcome: &'static str) {
    counter!(
        "octos_session_rewrite_total",
        "outcome" => outcome.to_string()
    )
    .increment(1);
}

fn record_child_session_fork(outcome: &'static str) {
    counter!(
        "octos_child_session_lifecycle_total",
        "kind" => "fork".to_string(),
        "outcome" => outcome.to_string()
    )
    .increment(1);
}

/// Structured terminal outcome for a child session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChildSessionTerminalState {
    Completed,
    RetryableFailure,
    TerminalFailure,
}

/// Whether the child session terminal contract was joined back to a parent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChildSessionJoinState {
    Joined,
    Orphaned,
}

/// Explicit failure policy for terminal child-session outcomes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChildSessionFailureAction {
    Retry,
    Escalate,
}

/// Durable child-session contract persisted alongside the session history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildSessionContract {
    pub task_id: String,
    pub task_label: String,
    pub parent_session_key: String,
    pub child_session_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_state: Option<ChildSessionTerminalState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join_state: Option<ChildSessionJoinState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_action: Option<ChildSessionFailureAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_files: Vec<String>,
}

fn merge_child_contracts(
    flat: Vec<ChildSessionContract>,
    per_user: Vec<ChildSessionContract>,
) -> Vec<ChildSessionContract> {
    let mut merged = flat;
    for contract in per_user {
        if let Some(existing) = merged
            .iter_mut()
            .find(|existing| existing.task_id == contract.task_id)
        {
            Session::merge_child_contract(contract, existing);
        } else {
            merged.push(contract);
        }
    }
    merged
}

/// One inherited attachment reference bound to the session whose chat
/// folder it resolves in (T-0754 r6): a bare relative path is ambiguous
/// across nested forks — two ancestors may contain the same name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InheritedMediaRef {
    pub source_session: String,
    pub path: String,
}

/// Client message ids of the rows a fork copies — the provenance the
/// child's own children bind through (T-0754 r8). Newest 256.
fn inherited_row_ids(copied: &[Message]) -> Vec<String> {
    let mut ids: Vec<String> = copied
        .iter()
        .filter_map(|m| m.client_message_id.clone())
        .collect();
    let overflow = ids.len().saturating_sub(256);
    if overflow > 0 {
        ids.drain(..overflow);
    }
    ids
}

/// Compute a fork child's inherited-media grants (alan0x r8): each copied
/// row's media binds through the row's PROVENANCE — rows the parent itself
/// inherited (recorded client message ids) keep the parent's grant source
/// for that path; every other row's media binds to the parent. A path whose
/// occurrences disagree is genuinely ambiguous and loses the grant entirely
/// (403 fail-closed, never a substitution). Bounded to the newest 256.
fn inherited_media_grants(
    parent_key: &SessionKey,
    parent_grants: &[InheritedMediaRef],
    parent_inherited_ids: &std::collections::HashSet<&str>,
    copied: &[Message],
) -> Vec<InheritedMediaRef> {
    // BH3GEI r9: only a recorded id proves a row was inherited; an id the
    // list does not know proves authorship ONLY when the list is complete
    // (legacy metas have no list; the 256 cap evicts old ids). Everything
    // else is unknown provenance: a grant-covered path loses the grant
    // rather than risk binding the parent's same-named file.
    let legacy_meta = !parent_grants.is_empty() && parent_inherited_ids.is_empty();
    let ids_capped = parent_inherited_ids.len() >= 256;
    let mut grants: Vec<InheritedMediaRef> = Vec::new();
    let mut ambiguous: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for message in copied {
        for media in &message.media {
            let source = match message.client_message_id.as_deref() {
                Some(id) if parent_inherited_ids.contains(id) => parent_grants
                    .iter()
                    .find(|g| g.path == *media)
                    .map(|g| g.source_session.as_str()),
                Some(_) if !legacy_meta && !ids_capped => Some(parent_key.0.as_str()),
                _ if parent_grants.iter().any(|g| g.path == *media) => None,
                _ => Some(parent_key.0.as_str()),
            };
            let Some(source) = source else {
                ambiguous.insert(media.as_str());
                continue;
            };
            match grants.iter().find(|g| g.path == *media) {
                Some(existing) if existing.source_session == source => {}
                Some(_) => {
                    ambiguous.insert(media.as_str());
                }
                None => grants.push(InheritedMediaRef {
                    source_session: source.to_owned(),
                    path: media.clone(),
                }),
            }
        }
    }
    grants.retain(|g| !ambiguous.contains(g.path.as_str()));
    let overflow = grants.len().saturating_sub(256);
    if overflow > 0 {
        grants.drain(..overflow);
    }
    grants
}

/// Metadata stored as the first line of each JSONL session file.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionMeta {
    /// Schema version for forward-compatible deserialization.
    #[serde(default = "default_session_schema")]
    schema_version: u32,
    session_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_key: Option<String>,
    /// Topic name for multi-session support (e.g. "research", "code").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topic: Option<String>,
    /// Short summary of the session (first user message, truncated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    /// Display title for sidebar/listings. Auto-derived from first user
    /// message; preserved if set manually via [`SessionManager::update_title`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    /// Whether `title` was set manually (preserved across auto-derivation).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    title_manual: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    child_contracts: Vec<ChildSessionContract>,
    /// See [`Session::work_mode`]. Raw, so a value this build does not know
    /// survives its rewrites.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_mode: Option<String>,
    /// The exact attachment references the child inherited at fork time
    /// (T-0754 r5): server-owned and immutable — the download grant reads
    /// ONLY this list, so later rows, rollbacks and truncation cannot move
    /// the boundary. Empty for never-forked sessions and legacy files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fork_inherited_media: Vec<InheritedMediaRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fork_inherited_row_ids: Vec<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    /// How many sealed segments precede this file (see [`segments_dir`]).
    /// Zero for a session that never rolled — and for every file written
    /// before segments existed, which is why the field defaults. Always
    /// serialized: the seal and the rewrite both refuse to act on a meta
    /// line that does not name its count, so a genuine zero must still be
    /// on record (#2481).
    #[serde(default)]
    sealed_segments: u32,
    /// Visible (rollback-folded) messages held by the segments before this
    /// file: the seq of this file's first row. Zero when nothing precedes it.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    base_seq: usize,
}

impl SessionMeta {
    /// A meta with nothing but the key: what a session file is rebuilt from
    /// when no line on disk still says who it belonged to.
    fn placeholder(key: &SessionKey) -> Self {
        let now = Utc::now();
        Self {
            schema_version: CURRENT_SESSION_SCHEMA,
            session_key: key.0.clone(),
            parent_key: None,
            topic: key.topic().map(str::to_owned),
            summary: None,
            title: None,
            title_manual: false,
            child_contracts: Vec::new(),
            work_mode: None,
            fork_inherited_media: Vec::new(),
            fork_inherited_row_ids: Vec::new(),
            created_at: now,
            updated_at: now,
            sealed_segments: 0,
            base_seq: 0,
        }
    }
}

/// A conversation session with message history.
#[derive(Debug, Clone)]
pub struct Session {
    pub key: SessionKey,
    /// Parent session key if this session was forked.
    pub parent_key: Option<SessionKey>,
    /// Topic name for multi-session support.
    pub topic: Option<String>,
    /// Short summary of the session content.
    pub summary: Option<String>,
    /// Display title (auto-derived from first user message; manual rename via
    /// [`SessionManager::update_title`] preserves across new messages).
    pub title: Option<String>,
    /// True if title was set manually and should not be overwritten by
    /// auto-derivation.
    pub title_manual: bool,
    /// Durable child-session contracts associated with this session.
    pub child_contracts: Vec<ChildSessionContract>,
    /// Chat / Code mode the session was created in (UPCR-2026-R6982BEFC), as
    /// stored. Set once, on the record's first write; `None` reads as Code.
    pub work_mode: Option<String>,
    /// Attachment references inherited at fork time (T-0754 r5) — the
    /// server-owned download-grant boundary. Empty for never-forked sessions.
    pub fork_inherited_media: Vec<InheritedMediaRef>,
    /// Client message ids of the rows this session inherited at fork time
    /// (T-0754 r8): the per-occurrence provenance the next fork binds media
    /// grants through. Capped to the newest 256 alongside the grants.
    pub fork_inherited_row_ids: Vec<String>,
    /// The loaded window of the transcript: every visible message from seq
    /// `base_seq` onward. Equal to the whole history unless the session is
    /// larger than the load budget (see [`session_load_budget_bytes`]).
    pub messages: Vec<Message>,
    /// Visible messages that precede `messages[0]` — they live in sealed
    /// segments that were not loaded. `base_seq + i` is the committed seq of
    /// `messages[i]`. Zero for a fully loaded session.
    pub base_seq: usize,
    /// Sealed segments on disk when this session was loaded, and how many of
    /// the newest ones are merged into `messages`. A rewrite folds the merged
    /// ones back into the active file and leaves the rest untouched.
    pub(crate) sealed_segments: u32,
    pub(crate) loaded_sealed: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Session {
    /// Whether older history exists on disk that is not in `messages`.
    pub fn is_partial(&self) -> bool {
        self.base_seq > 0
    }

    /// Seq the NEXT appended message will receive.
    pub fn next_seq(&self) -> usize {
        self.base_seq + self.messages.len()
    }

    fn new(key: SessionKey) -> Self {
        let now = Utc::now();
        let topic = key.topic().map(|t| t.to_string());
        Self {
            key,
            parent_key: None,
            topic,
            summary: None,
            title: None,
            title_manual: false,
            child_contracts: vec![],
            work_mode: None,
            messages: vec![],
            base_seq: 0,
            sealed_segments: 0,
            fork_inherited_media: Vec::new(),
            fork_inherited_row_ids: Vec::new(),
            loaded_sealed: 0,
            created_at: now,
            updated_at: now,
        }
    }

    /// Get the most recent N messages from history.
    pub fn get_history(&self, max: usize) -> &[Message] {
        let len = self.messages.len();
        if len <= max {
            &self.messages
        } else {
            &self.messages[len - max..]
        }
    }

    /// Sort messages by timestamp. Used after concurrent writes (speculative
    /// overflow) to restore chronological order. Stable sort preserves
    /// insertion order for messages with identical timestamps.
    pub fn sort_by_timestamp(&mut self) {
        self.messages.sort_by_key(|m| m.timestamp);
    }

    fn merge_child_contract(update: ChildSessionContract, existing: &mut ChildSessionContract) {
        existing.task_label = update.task_label;
        existing.parent_session_key = update.parent_session_key;
        existing.child_session_key = update.child_session_key;
        if update.workflow_kind.is_some() {
            existing.workflow_kind = update.workflow_kind;
        }
        if update.current_phase.is_some() {
            existing.current_phase = update.current_phase;
        }
        if update.terminal_state.is_some() {
            existing.terminal_state = update.terminal_state;
        }
        if update.join_state.is_some() {
            existing.join_state = update.join_state;
        }
        if update.joined_at.is_some() {
            existing.joined_at = update.joined_at;
        }
        if update.failure_action.is_some() {
            existing.failure_action = update.failure_action;
        }
        if update.error.is_some() {
            existing.error = update.error;
        }
        if !update.output_files.is_empty() {
            existing.output_files = update.output_files;
        }
    }

    /// Insert or update a durable child-session contract.
    pub fn upsert_child_contract(&mut self, contract: ChildSessionContract) -> bool {
        if let Some(existing) = self
            .child_contracts
            .iter_mut()
            .find(|existing| existing.task_id == contract.task_id)
        {
            Self::merge_child_contract(contract, existing);
            true
        } else {
            self.child_contracts.push(contract);
            false
        }
    }

    /// Group session messages into [`Thread`] units keyed by `thread_id`
    /// (M8.10 PR #1). Each thread is rooted on its `User` message; the
    /// matching assistant + tool replies follow in `responses`. Threads are
    /// returned in `user_msg.timestamp` order so callers can render the
    /// chat as a list of threads without an extra sort.
    ///
    /// Messages whose `thread_id` is `None` (system messages, or the rare
    /// case where neither the new write path nor [`synthesize_thread_ids`]
    /// produced an id — e.g. a partially loaded session) are skipped here:
    /// they don't belong to any user-rooted thread by definition.
    ///
    /// Multiple user messages sharing a thread_id (shouldn't happen under
    /// the new write path but is theoretically possible across legacy
    /// transcripts) collapse to the first one; the rest become responses.
    pub fn threads(&self) -> Vec<Thread> {
        use std::collections::BTreeMap;

        // Group messages by thread_id, preserving insertion order so we
        // pick the first User message as the root.
        let mut groups: BTreeMap<String, Vec<&Message>> = BTreeMap::new();
        let mut order: Vec<String> = Vec::new();
        for msg in &self.messages {
            let Some(thread_id) = msg.thread_id.as_ref() else {
                continue;
            };
            if !groups.contains_key(thread_id) {
                order.push(thread_id.clone());
            }
            groups.entry(thread_id.clone()).or_default().push(msg);
        }

        let mut threads: Vec<Thread> = Vec::with_capacity(order.len());
        for (intra_thread_seq, thread_id) in order.into_iter().enumerate() {
            let messages = groups.remove(&thread_id).unwrap_or_default();
            // First User message roots the thread; everything else lands in
            // responses (preserves order of appearance).
            let mut user_msg: Option<Message> = None;
            let mut responses: Vec<Message> = Vec::with_capacity(messages.len());
            for msg in messages {
                if user_msg.is_none() && matches!(msg.role, octos_core::MessageRole::User) {
                    user_msg = Some(msg.clone());
                } else {
                    responses.push(msg.clone());
                }
            }
            // If no User message was found (e.g. orphan thread on legacy
            // assistant-primer transcripts), promote the first message of
            // any role so the thread still has an anchor.
            let user_msg = match user_msg {
                Some(m) => m,
                None => {
                    if responses.is_empty() {
                        continue;
                    }
                    responses.remove(0)
                }
            };
            threads.push(Thread {
                id: thread_id,
                user_msg,
                responses,
                intra_thread_seq: intra_thread_seq as u32,
            });
        }

        // Order by user_msg.timestamp so threads render chronologically.
        threads.sort_by_key(|t| t.user_msg.timestamp);
        for (i, t) in threads.iter_mut().enumerate() {
            t.intra_thread_seq = i as u32;
        }
        threads
    }
}

/// A thread of messages rooted on a single user turn (M8.10 PR #1).
///
/// Threads group `Message`s by their `thread_id`: the `User` message that
/// rooted the turn lives in `user_msg`, and every `Assistant`/`Tool` reply
/// inheriting the same `thread_id` lands in `responses`. The web client
/// renders chat history as `Vec<Thread>` so users can collapse/expand each
/// turn without extra round-trips.
#[derive(Debug, Clone)]
pub struct Thread {
    /// Stable thread key (the rooting user message's `client_message_id`
    /// going forward, or a `synth_{seq}` value synthesized at load time
    /// for legacy records that pre-date the field).
    pub id: String,
    /// The user message that rooted this thread.
    pub user_msg: Message,
    /// Assistant + tool messages inheriting this thread's id, in
    /// chronological order of appearance in the JSONL.
    pub responses: Vec<Message>,
    /// 0-based index of the thread within the session, ordered by
    /// `user_msg.timestamp`.
    pub intra_thread_seq: u32,
}

/// Default maximum number of sessions kept in memory.
const DEFAULT_MAX_SESSIONS: usize = 1000;

/// Size at which the ACTIVE session file is sealed and a fresh one started
/// (see [`segments_dir`]). Overridable with `OCTOS_SESSION_SEGMENT_BYTES`
/// (minimum 64 KiB, so tests can roll on tiny files).
///
/// This replaces the old 10 MB `MAX_SESSION_FILE_SIZE` cliff, at which a
/// session simultaneously refused every append, loaded as empty and vanished
/// from listings. A session now grows without bound on disk; what is bounded
/// is how much of it one file holds and how much a plain load pulls into
/// memory ([`session_load_budget_bytes`]).
const SESSION_SEGMENT_BYTES_DEFAULT: u64 = 8 * 1024 * 1024;

/// How many bytes of history a plain load reads into memory: the active file
/// plus as many sealed segments, newest first, as fit. Sealed segments beyond
/// the budget stay on disk; `Session::base_seq` says how many visible messages
/// they hold, so committed seqs stay global. `OCTOS_SESSION_LOAD_BUDGET_BYTES`
/// overrides it; `0` means unlimited. Full-history callers use
/// [`SessionManager::load_full`] / [`SessionHandle::open_full`].
///
/// Capacity planning: this bounds the file bytes one resident session can
/// hold, and parsed rows take roughly 1.5–3× their file size, so a process
/// caching N long sessions needs up to `N × budget × 3` for them. The old
/// cap put that ceiling at 10 MiB × N; the default keeps it within ~3× of
/// that while letting a session load whole up to four segments deep.
const SESSION_LOAD_BUDGET_DEFAULT: u64 = 32 * 1024 * 1024;

fn env_bytes(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

fn session_segment_bytes() -> u64 {
    env_bytes("OCTOS_SESSION_SEGMENT_BYTES")
        .map(|v| v.max(64 * 1024))
        .unwrap_or(SESSION_SEGMENT_BYTES_DEFAULT)
}

/// `u64::MAX` when unlimited.
fn session_load_budget_bytes() -> u64 {
    match env_bytes("OCTOS_SESSION_LOAD_BUDGET_BYTES") {
        Some(0) => u64::MAX,
        Some(v) => v,
        None => SESSION_LOAD_BUDGET_DEFAULT,
    }
}

/// Directory holding a session's SEALED segments, beside its active file:
/// `<name>.jsonl` -> `<name>.segments/000001.jsonl`, `000002.jsonl`, …
/// Each sealed segment is a complete JSONL file (meta line + rows) that any
/// reader of the old single-file format can open on its own. A directory is
/// invisible to every listing that walks `*.jsonl` files, which is what keeps
/// segments from showing up as sessions of their own.
fn segments_dir(active: &Path) -> PathBuf {
    active.with_extension("segments")
}

/// Durable routing marker for records created by session/open discovery.
/// Unmarked per-user records keep the Manager's historical flat-write behavior.
fn first_open_marker_path(active: &Path) -> PathBuf {
    active.with_extension("first-open")
}

async fn remove_first_open_marker(active: &Path) -> Result<()> {
    match tokio::fs::remove_file(first_open_marker_path(active)).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn segment_path(dir: &Path, index: u32) -> PathBuf {
    dir.join(format!("{index:06}.jsonl"))
}

/// Whether a session exists on disk at `active`: the file itself, or sealed
/// segments beside it (an interrupted seal can leave only the latter; see
/// [`recover_active_after_seal`]).
fn session_file_present(active: &Path) -> bool {
    active.exists() || segments_dir(active).is_dir()
}

/// Number of contiguous sealed segments `000001..` present in `dir`.
fn sealed_segment_count(dir: &Path) -> u32 {
    let mut n = 0u32;
    while segment_path(dir, n + 1).is_file() {
        n += 1;
    }
    n
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

/// One row of the title/recency session listing:
/// `(session_key, message_count, title, updated_at, last_prompt, work_mode)`.
/// `title` and `updated_at` are `None` for legacy files that pre-date those meta
/// fields (with `updated_at` falling back to the JSONL mtime when available);
/// `work_mode` is the raw stored [`Session::work_mode`].
pub type SessionTitleMetaRow = (
    String,
    usize,
    Option<String>,
    Option<DateTime<Utc>>,
    Option<String>,
    Option<String>,
);

/// Byte budget for the `last_prompt` preview surfaced on `session/list`.
/// UTF-8 safe truncation (see [`last_user_prompt_from_jsonl`]) keeps this a
/// soft ~100-character cap; multibyte scripts yield fewer characters.
const LAST_PROMPT_PREVIEW_BYTES: usize = 100;

/// A cached listing row for one session file, validated by the file's
/// `(len, modified)` pair. Every in-process mutation — message append, seal
/// roll, meta rewrite, delete — changes at least one of the two, so an entry
/// matching both is the same content and the walk skips its reads. An
/// EXTERNAL writer that restores files while preserving mtimes (`rsync -a`,
/// `cp -p`) can keep a restored file matching a stale entry until its next
/// real write — accepted, since no in-process signal exists for that case
/// and the write heals it (#2392: a listing runs under the manager lock, so
/// repeating a full meta + tail + row-count read of every active file on
/// each poll held that lock for the whole scan).
#[derive(Clone)]
struct CachedListingRow {
    len: u64,
    modified: std::time::SystemTime,
    row: SessionTitleMetaRow,
}

/// Process-wide listing row cache, keyed by file path. Held off the manager
/// so the per-request managers of the profile-scoped listing paths share one
/// warm map with the process-wide store. Each walk merges its rows under the
/// walk's own root and drops the entries it no longer saw, so rows for
/// deleted files disappear without a separate eviction policy while other
/// roots' warm rows survive the walk.
fn listing_row_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, CachedListingRow>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, CachedListingRow>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Extract the text of the MOST RECENT user message from an already-loaded
/// session JSONL transcript, truncated to [`LAST_PROMPT_PREVIEW_BYTES`].
///
/// Cheap by construction: the listing walk already loads the whole file into
/// memory to parse the first (`SessionMeta`) line, so this reuses that same
/// `content` string and adds no extra I/O. It scans lines from the tail and
/// returns the first that decodes as a [`Message`] with `role == User`, so a
/// typical transcript only decodes the trailing assistant/tool reply plus the
/// last user line before short-circuiting. Control records (rollback markers)
/// and the leading meta line never decode as a user `Message`, so they are
/// skipped implicitly. Returns `None` when the session has no user message.
///
/// Honors `/rewind`: a rolled-back session keeps its dropped rows on disk
/// (removed only by [`fold_session_timeline`] at load), so previewing the raw
/// last line could show a prompt hydrate no longer shows (codex P2). When a
/// rollback marker is present the timeline is folded first; the common
/// (unrewound) case stays a cheap O(tail) reverse scan.
/// [`last_user_prompt_from_jsonl`] over a file, reading its last 256 KiB
/// first. The whole file is read only when that tail yields nothing — no user
/// row in it, or a rollback marker there that dropped every user row the tail
/// held (a marker only ever trims rows BEFORE it, so a user row found after
/// one is final).
fn last_user_prompt_from_file(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL_BYTES: u64 = 256 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > TAIL_BYTES {
        file.seek(SeekFrom::Start(len - TAIL_BYTES)).ok()?;
        let mut tail = Vec::with_capacity(TAIL_BYTES as usize);
        file.read_to_end(&mut tail).ok()?;
        // Skip the line the seek landed inside; this also lands on a UTF-8
        // boundary, since '\n' never occurs inside a multi-byte sequence.
        let start = tail
            .iter()
            .position(|b| *b == b'\n')
            .map_or(tail.len(), |i| i + 1);
        if let Ok(tail) = std::str::from_utf8(&tail[start..])
            && let Some(prompt) = last_user_prompt_from_jsonl(tail)
        {
            return Some(prompt);
        }
        file.seek(SeekFrom::Start(0)).ok()?;
    }
    let mut content = String::new();
    file.read_to_string(&mut content).ok()?;
    last_user_prompt_from_jsonl(&content)
}

fn last_user_prompt_from_jsonl(content: &str) -> Option<String> {
    // The rollback control record serializes as `{"kind":"rollback",…}`.
    if content.contains("\"rollback\"") {
        return assemble_session_messages(content.lines())
            .iter()
            .rev()
            .find(|message| {
                matches!(message.role, MessageRole::User) && !is_peer_message_record(message)
            })
            .and_then(|message| last_prompt_preview(&message.content));
    }
    for line in content.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Cheap pre-filter: a serialized user `Message` always contains the
        // `"role":"user"` token (role is the first field, lowercase-renamed).
        // This lets us skip full JSON decode of large assistant/tool blobs.
        if !line.contains("\"role\":\"user\"") {
            continue;
        }
        if let Ok(message) = serde_json::from_str::<Message>(line) {
            if matches!(message.role, MessageRole::User) && !is_peer_message_record(&message) {
                if let Some(preview) = last_prompt_preview(&message.content) {
                    return Some(preview);
                }
            }
        }
    }
    None
}

/// Content-part-unwrapped, trimmed, byte-truncated preview of a user message's
/// content, or `None` when it is empty. `[{"type":"text","text":"…"}]` content
/// parts (codex P2) surface their inner text, never the raw JSON wrapper.
fn last_prompt_preview(content: &str) -> Option<String> {
    let text = content_display_text(content);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(octos_core::truncated_utf8(
        text,
        LAST_PROMPT_PREVIEW_BYTES,
        "…",
    ))
}

/// Manages sessions with in-memory LRU cache and JSONL disk persistence.
///
/// Uses `lru::LruCache` for O(1) get/put with automatic eviction of the
/// least-recently-used session when capacity is exceeded. Evicted sessions
/// remain on disk and are lazy-loaded on next access.
/// One physical session file discovered by [`SessionManager::list_for_analysis`].
#[derive(Debug, Clone)]
pub struct AnalysisFile {
    pub path: PathBuf,
    pub modified: std::time::SystemTime,
    pub len: u64,
}

/// One session (canonical key) as seen by a background analysis sweep,
/// with every physical layout copy and lineage hints.
#[derive(Debug, Clone)]
pub struct AnalysisSession {
    pub key: SessionKey,
    /// Every JSONL copy (legacy flat and/or canonical per-user), sorted by
    /// path for stable watermarking.
    pub files: Vec<AnalysisFile>,
    /// Lineage from the freshest meta line, when present.
    pub parent_key: Option<String>,
    /// True for spawned/child/task-ledger sessions a memory sweep must
    /// skip (also true whenever `parent_key` is set).
    pub internal: bool,
}

pub struct SessionManager {
    sessions_dir: PathBuf,
    cache: LruCache<String, Session>,
    epochs: std::collections::HashMap<String, lifecycle::Epoch>,
}

impl SessionManager {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let sessions_dir = data_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir)?;
        Ok(Self {
            sessions_dir,
            cache: LruCache::new(NonZeroUsize::new(DEFAULT_MAX_SESSIONS).expect("default > 0")),
            epochs: std::collections::HashMap::new(),
        })
    }

    /// Set the maximum number of sessions to keep in memory (minimum 1).
    /// Sessions evicted from memory are NOT deleted from disk.
    pub fn with_max_sessions(mut self, max: usize) -> Self {
        let cap = NonZeroUsize::new(max.max(1)).expect("clamped to >= 1");
        self.cache.resize(cap);
        self
    }

    /// List all sessions (ID + message count) from disk, including internal
    /// runtime topics (`child-*`, `*.tasks`).
    ///
    /// Scans both the legacy flat layout (`sessions/*.jsonl`) and the per-user
    /// layout (`users/{base_key}/sessions/{topic}.jsonl`).
    /// Counts lines efficiently using `BufRead` to avoid loading entire files.
    ///
    /// Use [`Self::list_top_level_sessions`] for the user-facing listing path:
    /// the all-inclusive walk is O(N) over every JSONL on disk and becomes a
    /// hard bottleneck once spawn-fanout sessions accumulate (one user dir
    /// observed in the wild had 65k+ `child-*.jsonl` siblings, each
    /// line-counted by [`Self::count_lines`], hanging `/api/sessions` for
    /// 30 s+).
    pub fn list_sessions(&self) -> Vec<(String, usize)> {
        self.list_sessions_inner(false)
    }

    /// Like [`Self::list_sessions`] but also returns persisted title.
    ///
    /// None for sessions persisted before #617. Used by the gateway's
    /// `GET /sessions` endpoint to surface server-authoritative titles.
    pub fn list_sessions_with_title(&self) -> Vec<(String, usize, Option<String>)> {
        self.list_sessions_inner_with_title(false)
            .into_iter()
            .map(|(id, count, title, ..)| (id, count, title))
            .collect()
    }

    /// List only top-level sessions — those whose topic is empty (the
    /// canonical `default.jsonl` per user dir) or a user-facing topic such
    /// as `research`. Internal runtime topics (`child-*` spawn fanouts and
    /// `*.tasks` background-task ledgers) are skipped at the directory walk,
    /// before any line counting, so the cost stays O(top-level sessions)
    /// regardless of how many child sessions a parent has accumulated.
    ///
    /// This is the helper that should back the user-facing
    /// `GET /api/sessions` path. Child sessions are surfaced only when an
    /// individual session's history is explicitly opened via
    /// `/api/sessions/{id}/messages`.
    pub fn list_top_level_sessions(&self) -> Vec<(String, usize)> {
        self.list_sessions_inner(true)
    }

    /// Like [`Self::list_top_level_sessions`] but also returns the persisted
    /// title for each session (None when the file has no `title` field, e.g.
    /// pre-#617 sessions).
    pub fn list_top_level_sessions_with_title(&self) -> Vec<(String, usize, Option<String>)> {
        self.list_sessions_inner_with_title(true)
            .into_iter()
            .map(|(id, count, title, ..)| (id, count, title))
            .collect()
    }

    /// Like [`Self::list_top_level_sessions_with_title`] but also returns each
    /// session's recency timestamp and a preview of its most recent user
    /// prompt:
    /// - `updated_at`: `SessionMeta.updated_at`, or the JSONL file's mtime when
    ///   the meta line is missing/unparseable (the LATER of the two when both
    ///   exist), or `None` when neither is available. Backs the `updated_at`
    ///   field on the WS `session/list` RPC so clients can sort by recency.
    /// - `last_prompt`: the truncated text of the session's most recent
    ///   user-role message (see [`last_user_prompt_from_jsonl`]), or `None`
    ///   when the session has no user message. Backs the `last_prompt` field on
    ///   `session/list` so the `/resume` picker can preview each session.
    pub fn list_top_level_sessions_with_meta(&self) -> Vec<SessionTitleMetaRow> {
        self.list_sessions_inner_with_title(true)
    }

    /// Enumerate top-level history without opening a writer or creating a store.
    /// Reads both `sessions/` and `users/*/sessions/`, including stores where
    /// only the per-user layout exists. A missing store yields an empty list.
    pub fn list_top_level_sessions_with_meta_at(data_dir: &Path) -> Vec<SessionTitleMetaRow> {
        Self::list_sessions_inner_with_title_at(&data_dir.join("sessions"), true)
    }

    fn list_sessions_inner_with_title(
        &self,
        skip_internal_topics: bool,
    ) -> Vec<SessionTitleMetaRow> {
        Self::list_sessions_inner_with_title_at(&self.sessions_dir, skip_internal_topics)
    }

    fn list_sessions_inner_with_title_at(
        sessions_dir: &Path,
        skip_internal_topics: bool,
    ) -> Vec<SessionTitleMetaRow> {
        // Reuse the path discovery from list_sessions_inner, but read each
        // file's first line to extract the title alongside the line count.
        // The walk runs through the canonical sessions dir so cache keys are
        // immune to how the data dir was spelled when the manager was opened
        // (same device as `set_scoped_message_commit_observer`).
        // Only a real sessions DIRECTORY is canonicalized for the walk.
        // A plain-file / dangling / loop `sessions` branch must not be
        // canonicalized into a redirect: `root.parent()` below derives the
        // users branch, and following a file link would discover users from
        // the link TARGET's parent instead of this store (T-0216). For a
        // non-directory branch the flat read simply fails and users stay at
        // the store itself.
        let root = if sessions_dir.is_dir() {
            std::fs::canonicalize(sessions_dir).unwrap_or_else(|_| sessions_dir.to_path_buf())
        } else {
            sessions_dir.to_path_buf()
        };
        let mut seen = std::collections::HashSet::new();
        let mut result = Vec::new();
        // Rows land in a fresh map that merges into the shared cache when
        // the walk ends (scoped to this walk's dirs), so a concurrent
        // listing never waits on this one's cold scans.
        let mut fresh: std::collections::HashMap<PathBuf, CachedListingRow> =
            std::collections::HashMap::new();

        let push_with_title = |path: &Path,
                               session_key: String,
                               seen: &mut std::collections::HashSet<String>,
                               fresh: &mut std::collections::HashMap<PathBuf, CachedListingRow>,
                               out: &mut Vec<SessionTitleMetaRow>| {
            if seen.contains(&session_key) {
                return;
            }
            // A (len, modified) stat is the whole cost of a warm poll. Every
            // in-process mutation — append, seal roll, meta rewrite, delete —
            // changes at least one of the two, so an entry matching both is
            // the same content; anything else falls through to the reads
            // below (#2392: the stat replaced a per-poll rescan of every
            // active file, up to the 8 MiB segment size each). The one blind
            // spot is an external writer that preserves mtimes, noted on
            // [`CachedListingRow`].
            let file_meta = std::fs::metadata(path).ok();
            let stat = file_meta
                .as_ref()
                .and_then(|meta| meta.modified().ok().map(|modified| (meta.len(), modified)));
            if let Some((len, modified)) = stat
                && let Some(cached) = listing_row_cache()
                    .lock()
                    .unwrap()
                    .get(path)
                    .filter(|cached| cached.len == len && cached.modified == modified)
                    .cloned()
            {
                seen.insert(session_key);
                seen.insert(cached.row.0.clone());
                fresh.insert(path.to_owned(), cached.clone());
                out.push(cached.row);
                return;
            }
            // Read the meta line and the tail of the file, never the whole
            // file: a listing runs under the manager lock and a session file
            // is now allowed to be large (#2392). The persisted key is
            // authoritative when a bounded flat filename cannot be decoded
            // back to the original (truncated + hash-suffixed) wire id.
            let stored_meta = read_session_meta(path);
            let session_key = stored_meta
                .as_ref()
                .map(|meta| meta.session_key.clone())
                .unwrap_or(session_key);
            if seen.contains(&session_key) {
                return;
            }
            let (title, meta_updated_at, work_mode) = stored_meta
                .map(|meta| (meta.title, Some(meta.updated_at), meta.work_mode))
                .unwrap_or((None, None, None));
            // Recency for the `session/list` sort. `SessionMeta.updated_at` is
            // only rewritten on create / rename / summary rewrite — NOT on an
            // ordinary message append — so an active chat's meta timestamp goes
            // stale while its JSONL file mtime keeps advancing. Take the LATER
            // of the two (codex P2) so recency tracks real writes; the file
            // mtime alone also covers the missing / unparseable-meta case.
            let file_mtime = file_meta
                .as_ref()
                .and_then(|meta| meta.modified().ok())
                .map(DateTime::<Utc>::from);
            let updated_at = match (meta_updated_at, file_mtime) {
                (Some(meta_at), Some(mtime)) => Some(meta_at.max(mtime)),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            };
            // Preview the session's most recent user prompt for the `/resume`
            // picker from the file's tail.
            let last_prompt = last_user_prompt_from_file(path);
            let count = Self::count_lines(path);
            seen.insert(session_key.clone());
            let row = (
                session_key,
                count,
                title,
                updated_at,
                last_prompt,
                work_mode,
            );
            if let Some((len, modified)) = stat {
                fresh.insert(
                    path.to_owned(),
                    CachedListingRow {
                        len,
                        modified,
                        row: row.clone(),
                    },
                );
            }
            out.push(row);
        };

        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let Some(name) = path.file_stem().and_then(|n| n.to_str()) else {
                    continue;
                };
                let decoded = Self::decode_filename(name);
                if skip_internal_topics && Self::is_internal_session_key(&decoded) {
                    continue;
                }
                push_with_title(&path, decoded, &mut seen, &mut fresh, &mut result);
            }
        }

        let users_dir = root.parent().unwrap_or(&root).join("users");
        if let Ok(user_entries) = std::fs::read_dir(&users_dir) {
            for user_entry in user_entries.flatten() {
                let user_path = user_entry.path();
                if !user_path.is_dir() {
                    continue;
                }
                let base_key_encoded = match user_path.file_name().and_then(|n| n.to_str()) {
                    Some(n) => n,
                    None => continue,
                };
                let base_key = Self::decode_filename(base_key_encoded);
                let sessions_subdir = user_path.join("sessions");
                if let Ok(session_files) = std::fs::read_dir(&sessions_subdir) {
                    for file_entry in session_files.flatten() {
                        let file_path = file_entry.path();
                        if file_path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                            continue;
                        }
                        let topic_encoded = match file_path.file_stem().and_then(|n| n.to_str()) {
                            Some(n) => n,
                            None => continue,
                        };
                        let topic = Self::decode_filename(topic_encoded);
                        if skip_internal_topics && Self::is_internal_session_topic(&topic) {
                            continue;
                        }
                        let session_key = if topic == "default" {
                            base_key.clone()
                        } else {
                            format!("{base_key}#{topic}")
                        };
                        push_with_title(
                            &file_path,
                            session_key,
                            &mut seen,
                            &mut fresh,
                            &mut result,
                        );
                    }
                }
            }
        }

        // Merge this walk's rows into the shared cache, dropping only the
        // entries under the dirs THIS walk covers: another listing's root
        // (the per-profile dirs, other data dirs) must keep its warm rows —
        // a wholesale replace would thrash the cache on every /sessions
        // request, which walks two different roots back to back.
        {
            let mut cache = listing_row_cache().lock().unwrap();
            cache.retain(|path, _| !(path.starts_with(&root) || path.starts_with(&users_dir)));
            cache.extend(fresh);
        }
        result
    }

    fn list_sessions_inner(&self, skip_internal_topics: bool) -> Vec<(String, usize)> {
        let mut seen = std::collections::HashSet::new();
        let mut result = Vec::new();

        // 1. Legacy flat layout: data/sessions/*.jsonl
        if let Ok(entries) = std::fs::read_dir(&self.sessions_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    if let Some(name) = path.file_stem().and_then(|n| n.to_str()) {
                        let decoded = Self::decode_filename(name);
                        if skip_internal_topics && Self::is_internal_session_key(&decoded) {
                            continue;
                        }
                        let count = Self::count_lines(&path);
                        if seen.insert(decoded.clone()) {
                            result.push((decoded, count));
                        }
                    }
                }
            }
        }

        // 2. Per-user layout: data/users/{base_key}/sessions/{topic}.jsonl
        let users_dir = self
            .sessions_dir
            .parent()
            .unwrap_or(&self.sessions_dir)
            .join("users");
        if let Ok(user_entries) = std::fs::read_dir(&users_dir) {
            for user_entry in user_entries.flatten() {
                let user_path = user_entry.path();
                if !user_path.is_dir() {
                    continue;
                }
                let base_key_encoded = match user_path.file_name().and_then(|n| n.to_str()) {
                    Some(n) => n,
                    None => continue,
                };
                let base_key = Self::decode_filename(base_key_encoded);
                let sessions_subdir = user_path.join("sessions");
                if let Ok(session_files) = std::fs::read_dir(&sessions_subdir) {
                    for file_entry in session_files.flatten() {
                        let file_path = file_entry.path();
                        if file_path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                            continue;
                        }
                        let topic_encoded = match file_path.file_stem().and_then(|n| n.to_str()) {
                            Some(n) => n,
                            None => continue,
                        };
                        let topic = Self::decode_filename(topic_encoded);
                        if skip_internal_topics && Self::is_internal_session_topic(&topic) {
                            // Skip child-* and *.tasks files BEFORE counting
                            // lines: line counting opens every file, and on
                            // user dirs with tens of thousands of spawn
                            // children the cumulative I/O blocks the
                            // /api/sessions handler for tens of seconds.
                            continue;
                        }
                        // Reconstruct the full session key
                        let session_key = if topic == "default" {
                            base_key.clone()
                        } else {
                            format!("{base_key}#{topic}")
                        };
                        let count = Self::count_lines(&file_path);
                        if seen.insert(session_key.clone()) {
                            result.push((session_key, count));
                        }
                    }
                }
            }
        }

        result
    }

    /// True for runtime-internal topics that should never appear in the
    /// user-facing session listing (`child-*` spawn fanouts and `*.tasks`
    /// background-task ledger sidecars).
    fn is_internal_session_topic(topic: &str) -> bool {
        topic.starts_with("child-") || topic == "default.tasks" || topic.ends_with(".tasks")
    }

    /// True for full session keys (legacy flat layout, encoded as
    /// `{base}#{topic}` after decoding) whose topic is internal.
    fn is_internal_session_key(decoded_key: &str) -> bool {
        decoded_key
            .split_once('#')
            .is_some_and(|(_, topic)| Self::is_internal_session_topic(topic))
    }

    /// Line count for the process-wide listings: meta line + rows in the
    /// active file, plus the visible rows recorded for its sealed segments.
    /// (The session-list API documents `message_count` as "1 meta line + N
    /// rows", so the meta line stays counted.)
    fn count_lines(path: &Path) -> usize {
        if !path.is_file() {
            return 0;
        }
        1 + listing_message_count(path)
    }

    /// Load a session from disk (read-only). Returns None if not found.
    pub async fn load(&self, key: &SessionKey) -> Option<Session> {
        self.load_from_disk(key).await
    }

    /// Read the cross-process deletion tombstone without creating a session,
    /// lifecycle directory, lock, or discovery record. Storage/read failures
    /// remain errors rather than being mistaken for a live or absent session.
    pub async fn session_was_deleted(&self, key: &SessionKey) -> Result<bool> {
        let root = self.data_dir();
        let key = key.clone();
        tokio::task::spawn_blocking(move || lifecycle::is_deleted(&root, &key))
            .await
            .map_err(|error| eyre::eyre!("session lifecycle read task failed: {error}"))?
    }

    /// Get or create a session. Loads from disk on first access.
    pub async fn get_or_create(&mut self, key: &SessionKey) -> &mut Session {
        let key_str = key.0.clone();
        let disk_session = if self.cache.contains(&key_str) {
            None
        } else {
            self.epochs
                .insert(key.0.clone(), lifecycle::capture(&self.data_dir(), key));
            Some(
                self.load_from_disk(key)
                    .await
                    .unwrap_or_else(|| Session::new(key.clone())),
            )
        };
        self.cache.get_or_insert_mut(key_str, || {
            disk_session.unwrap_or_else(|| Session::new(key.clone()))
        })
    }

    /// Ensure this session has a durable record in the manager's owning store.
    /// A first open creates a metadata-only canonical per-user JSONL (or uses
    /// the bounded legacy flat name when an unbounded per-user component would
    /// not fit); existing flat or per-user records are left byte-for-byte
    /// untouched. Later prompt/final writes reuse the same record instead of
    /// creating a second layout. The process-local persist lock covers recovery,
    /// both-layout detection, and creation so a canonical writer cannot race us into a
    /// split layout.
    pub async fn ensure_session_record(&mut self, key: &SessionKey) -> Result<()> {
        self.ensure_session_record_in_mode(key, None)
            .await
            .map(|_| ())
    }

    /// [`Self::ensure_session_record`] for an open that names a work mode
    /// (UPCR-2026-R6982BEFC): a record this call creates stores `work_mode`,
    /// an existing one keeps the mode it was created with. Returns the mode
    /// the record stores.
    pub async fn ensure_session_record_in_mode(
        &mut self,
        key: &SessionKey,
        work_mode: Option<&str>,
    ) -> Result<Option<String>> {
        let lock = persist_lock_for(key);
        let _guard = lock.lock().await;
        if self.session_was_deleted(key).await? {
            // Fail before replacing the cached history or creating a
            // first-open marker. The final rewrite still checks the lifecycle
            // under its own lock to close a concurrent-delete race.
            return Err(eyre::eyre!("session was deleted"));
        }
        let data_dir = self.data_dir().to_path_buf();
        let flat_path = self.session_path(key);
        let per_user_path = self.per_user_session_path(key);
        for active in [flat_path.clone(), per_user_path.clone()] {
            let dir = segments_dir(&active);
            let active_len = std::fs::metadata(&active)
                .map(|meta| meta.len())
                .unwrap_or(0);
            if active_len == 0 && sealed_segment_count(&dir) > 0 {
                let recovered = tokio::task::spawn_blocking({
                    let active = active.clone();
                    let key = key.clone();
                    move || recover_active_after_seal(&active, &key, &dir)
                })
                .await
                .map_err(|error| eyre::eyre!("session seal recovery task failed: {error}"))?;
                if recovered.is_none() {
                    return Err(eyre::eyre!(
                        "cannot recover sealed session history for {key}"
                    ));
                }
            }
        }
        if SessionHandle::session_exists(&data_dir, key) {
            // The record is authoritative: a mirror cached before another
            // manager created it would not know the mode.
            let stored = self.stored_work_mode(key);
            let session = self.get_or_create(key).await;
            if session.work_mode.is_none() {
                session.work_mode = stored.clone();
            }
            return Ok(stored);
        }
        // An alternate SessionHandle may have deleted the record while this
        // Manager still holds the old mirror. First-open discovery must never
        // rewrite that deleted history back to disk.
        let mut session = Session::new(key.clone());
        session.work_mode = work_mode.map(str::to_owned);
        self.cache.put(key.0.clone(), session);
        // SessionHandle's legacy per-user layout does not hash/truncate its
        // components. Preserve the old Manager flat-path support for oversized
        // wire ids instead of making their first session/open fail with
        // ENAMETOOLONG (200 encoded bytes + .jsonl stays below 255).
        let per_user_path_supported = [key.base_key(), key.topic().unwrap_or("default")]
            .into_iter()
            .all(|component| encode_path_component(component).len() <= 200);
        let record_path = if per_user_path_supported {
            per_user_path
        } else {
            flat_path
        };
        if let Some(parent) = record_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if per_user_path_supported {
            // Persist the routing decision with the record so a restart does
            // not send its Manager writes back into a second flat layout.
            tokio::fs::write(first_open_marker_path(&record_path), b"session/open\n").await?;
        }
        self.rewrite_unlocked_at(key, record_path).await?;
        Ok(work_mode.map(str::to_owned))
    }

    /// The work mode the session's record stores, read from its meta line.
    fn stored_work_mode(&self, key: &SessionKey) -> Option<String> {
        [self.per_user_session_path(key), self.session_path(key)]
            .iter()
            .filter_map(|path| read_session_meta(path))
            .find_map(|meta| meta.work_mode)
    }

    /// Record the admitted prompt's display metadata without appending the
    /// transcript row early. The ordinary commit path still owns that row;
    /// this only makes a first turn's title and activity visible to session/list
    /// while the turn is running or waiting for approval.
    pub async fn note_session_prompt(&mut self, key: &SessionKey, prompt: &str) -> Result<()> {
        self.ensure_session_record(key).await?;
        let lock = persist_lock_for(key);
        let _guard = lock.lock().await;
        let write_path = self.session_write_path(key);
        if write_path == self.per_user_session_path(key)
            && self.cache.contains(&key.0)
            && let Some(latest) = self.load_from_disk(key).await
        {
            self.cache.put(key.0.clone(), latest);
        }
        let should_rewrite = {
            let session = self.get_or_create(key).await;
            if !session_file_is_metadata_only(&write_path, session) {
                false
            } else {
                if !session.title_manual && session.title.is_none() {
                    let title = derive_title_from_message(prompt);
                    if !title.is_empty() {
                        session.title = Some(title);
                    }
                }
                session.updated_at = Utc::now();
                true
            }
        };
        if should_rewrite {
            self.rewrite_unlocked_at(key, write_path).await?;
        }
        Ok(())
    }

    /// Read-only existence preflight for follow-up authorization. Unlike
    /// `SessionManager::open` and runtime bootstrap, this creates no directory,
    /// workspace, discovery record, or session. It mirrors `session_known`'s
    /// legacy-flat and canonical per-user path rules, including long-key names.
    pub fn session_known_in_data_dir(data_dir: &Path, key: &SessionKey) -> bool {
        let sessions_dir = data_dir.join("sessions");
        if session_file_present(&Self::session_path_static(&sessions_dir, key)) {
            return true;
        }
        session_file_present(
            &data_dir
                .join("users")
                .join(encode_path_component(key.base_key()))
                .join("sessions")
                .join(format!(
                    "{}.jsonl",
                    encode_path_component(key.topic().unwrap_or("default"))
                )),
        )
    }

    /// Read-only tombstone preflight for the same authorization path.
    pub fn session_was_deleted_in_data_dir(data_dir: &Path, key: &SessionKey) -> Result<bool> {
        lifecycle::is_deleted(data_dir, key)
    }

    /// Check whether a session is known to this manager. Returns `true`
    /// when the session is either resident in the LRU cache or has a
    /// JSONL file on disk under the configured `sessions_dir`. Does NOT
    /// create the session if missing — used by handlers that need to
    /// reject `unknown_session` requests per UPCR-2026-009 / -010 / -011.
    ///
    /// Checks BOTH the legacy flat layout (`<sessions_dir>/<key>.jsonl`)
    /// AND the canonical per-user layout (`<data_dir>/users/<base>/sessions/<topic>.jsonl`)
    /// to mirror `load_from_disk`'s discovery rules. Without this dual check,
    /// after LRU eviction or daemon restart, sessions persisted via
    /// `ApiChannel::persist_to_session` (which uses the canonical per-user
    /// path) would be reported as unknown — causing UPCR-2026-009 / -010 /
    /// -011 handlers to reject valid sessions.
    pub fn session_known(&mut self, key: &SessionKey) -> bool {
        let key_str = key.0.clone();
        if self.cache.contains(&key_str) {
            return true;
        }
        Self::session_known_in_data_dir(&self.data_dir(), key)
    }

    /// Add a message to a session and persist it.
    pub async fn add_message(&mut self, key: &SessionKey, message: Message) -> Result<()> {
        self.add_message_with_seq(key, message).await.map(|_| ())
    }

    /// Add a message to a session, persist it, and return its committed sequence.
    ///
    /// Serialises on the per-key persist lock (see [`persist_lock_for`]) so a
    /// concurrent writer on the same key cannot interleave between the disk
    /// append and the seq derivation. The lock is NOT reentrant: a caller
    /// that already holds it must use
    /// [`Self::add_message_with_seq_unlocked`] instead.
    pub async fn add_message_with_seq(
        &mut self,
        key: &SessionKey,
        message: Message,
    ) -> Result<usize> {
        let lock = persist_lock_for(key);
        let _guard = lock.lock().await;
        self.add_message_with_seq_unlocked(key, message, None).await
    }

    /// Commit a delivery and remember which workspace owned its original.
    #[cfg(unix)]
    pub async fn add_workspace_delivery(
        &mut self,
        key: &SessionKey,
        message: Message,
        workspace: PathBuf,
        stamp: octos_core::gateway::DeliveryFileStamp,
    ) -> Result<usize> {
        let lock = persist_lock_for(key);
        let _guard = lock.lock().await;
        self.add_message_with_seq_unlocked(key, message, Some((workspace, stamp)))
            .await
    }

    /// Append a message once and return its original sequence on a retry.
    /// See [`Self::add_message_once_with_receipt`] for visibility and cost.
    pub async fn add_message_once_with_seq(
        &mut self,
        key: &SessionKey,
        message: Message,
    ) -> Result<(usize, bool)> {
        let (seq, appended, _) = self.add_message_once_with_receipt(key, message).await?;
        Ok((seq, appended))
    }

    /// Record-only append, serialized with canonical writes on this key.
    /// Returns `(seq, appended, thread_id)` from the durable row, including
    /// its original binding when a retry supplies different content or role.
    /// `client_message_id` is session-scoped and shared with turn writers;
    /// first live row wins. Missing/empty IDs never deduplicate.
    ///
    /// Refresh the bounded view to include writes by other canonical producers.
    /// A partial window is not sufficient evidence that an ID is absent; for
    /// that case only, read the existing full, merged transcript
    /// under the same persist lock, including rollback controls. This incurs
    /// a full-history read and transient allocation for long sessions, but
    /// does not replace the bounded resident cache or introduce another store.
    pub async fn add_message_once_with_receipt(
        &mut self,
        key: &SessionKey,
        message: Message,
    ) -> Result<(usize, bool, Option<String>)> {
        let cmid = message
            .client_message_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let lock = persist_lock_for(key);
        let _guard = lock.lock().await;
        if let Some(cmid) = cmid {
            // Other canonical producers use independent SessionHandles. The
            // persist lock serializes them, but does not refresh this mirror.
            // Read the latest bounded view before treating a cache miss/hit
            // as proof about the current live transcript.
            if let Some(latest) = self.load_from_disk(key).await {
                self.cache.put(key.0.clone(), latest);
            } else if self
                .cache
                .peek(&key.0)
                .is_some_and(|session| session.next_seq() > 0)
            {
                return Err(eyre::eyre!(
                    "session history disappeared before append retry verification"
                ));
            }
            let partial = self.get_or_create(key).await.is_partial();
            if partial {
                let full = self.load_full(key).await.ok_or_else(|| {
                    eyre::eyre!("cannot verify append retry against full history")
                })?;
                if let Some(index) = full
                    .messages
                    .iter()
                    .position(|row| row.client_message_id.as_deref() == Some(cmid.as_str()))
                {
                    return Ok((
                        full.base_seq + index,
                        false,
                        full.messages[index].thread_id.clone(),
                    ));
                }
            } else {
                let session = self.get_or_create(key).await;
                if let Some(index) = session
                    .messages
                    .iter()
                    .position(|row| row.client_message_id.as_deref() == Some(cmid.as_str()))
                {
                    return Ok((
                        session.base_seq + index,
                        false,
                        session.messages[index].thread_id.clone(),
                    ));
                }
            }
        }
        let seq = self
            .add_message_with_seq_unlocked(key, message, None)
            .await?;
        let session = self.get_or_create(key).await;
        let thread_id = seq
            .checked_sub(session.base_seq)
            .and_then(|index| session.messages.get(index))
            .and_then(|row| row.thread_id.clone());
        Ok((seq, true, thread_id))
    }

    /// Append + seq derivation without taking the persist lock — the caller
    /// must already hold it (see [`persist_lock_for`]).
    ///
    /// The committed seq is derived from this manager's in-memory mirror:
    /// the manager's transcript is the MERGED flat + per-user view assembled
    /// at load time (see [`Self::load_from_disk`]), so the merged mirror —
    /// not a single file's row count — is the closest authority the manager
    /// has. The lock still guarantees the append and the len-read are atomic
    /// against every other locked writer (canonical appends, rewrites,
    /// rollback markers) on the same key.
    async fn add_message_with_seq_unlocked(
        &mut self,
        key: &SessionKey,
        mut message: Message,
        delivery_workspace: Option<DeliveryWorkspaceHandle>,
    ) -> Result<usize> {
        // Canonical per-user records also accept independent SessionHandle
        // writers. Refresh a resident mirror under the SAME per-key lock
        // before deriving metadata or seq so alternating writers cannot erase
        // rows or issue duplicate sequence numbers. An absent cache entry is
        // loaded by get_or_create below and needs no second read.
        let write_path = self.session_write_path(key);
        if write_path == self.per_user_session_path(key)
            && self.cache.contains(&key.0)
            && let Some(latest) = self.load_from_disk(key).await
        {
            self.cache.put(key.0.clone(), latest);
        }

        // Auto-derive title from first user message before persistence so the
        // first append_to_disk includes the title in the JSONL meta line.
        // Manual titles (set via update_title) are preserved.
        if matches!(message.role, MessageRole::User) && !is_peer_message_record(&message) {
            let session = self.get_or_create(key).await;
            if !session.title_manual && session.title.is_none() {
                let derived = derive_title_from_message(&message.content);
                if !derived.is_empty() {
                    session.title = Some(derived);
                }
            }
        }

        // A metadata-only first-open record must learn the first prompt's
        // derived title and activity time before the row is appended. Check
        // the actual file as well as the folded mirror: an empty view produced
        // by rollback controls or sealed history is NOT a metadata-only file.
        let metadata_only = {
            let session = self.get_or_create(key).await;
            session_file_is_metadata_only(&write_path, session)
        };
        if metadata_only {
            let session = self.get_or_create(key).await;
            session.updated_at = Utc::now();
            self.rewrite_unlocked_at(key, write_path.clone()).await?;
        }

        // Stamp `thread_id` on the inbound message before the disk write so
        // the persisted JSONL line and the in-memory mirror agree (M8.10
        // PR #1). Caller-supplied `thread_id` wins — covers replay paths
        // and tests that pre-fill the field deliberately.
        //
        // PR F (M8.10): the new-write derivation is fail-closed for
        // Assistant/Tool roles. Callers MUST pre-stamp before calling this;
        // the previous "derive from history" fallback picked the wrong
        // sibling user under concurrent rapid-fire turns. Failure here
        // surfaces a structural caller bug rather than silently shipping
        // a mis-routed thread.
        if message.thread_id.is_none() {
            let session = self.get_or_create(key).await;
            match derive_thread_id_for_new_write(&message, &session.messages) {
                Ok(tid) => message.thread_id = tid,
                Err(error) => {
                    record_session_persist("rejected_unbound_assistant");
                    return Err(error);
                }
            }
        }

        let next_seq = self.get_or_create(key).await.next_seq();
        let rolled = match self
            .append_to_disk(key, &message, next_seq, delivery_workspace)
            .await
        {
            Ok(rolled) => rolled,
            Err(error) => {
                record_session_persist("failed");
                return Err(error);
            }
        };
        let observer_root = self.data_dir();
        let session = self.get_or_create(key).await;
        if rolled {
            // The rows that were just sealed are all in memory, so the new
            // segment counts as loaded: a later rewrite folds it back.
            session.sealed_segments += 1;
            session.loaded_sealed += 1;
        }
        session.messages.push(message);
        session.updated_at = Utc::now();
        record_session_persist("committed");
        // Global: rows in sealed segments that are not loaded still count.
        let committed_seq = session.next_seq().saturating_sub(1);
        // UPCR-2026-012: post-commit observer fan-out. Fires AFTER the
        // append_to_disk above succeeded and the in-memory mirror is
        // updated, so a `message/persisted` notification reflects a row
        // the OS has accepted (the append write returned; per-append
        // fsync is deliberately not done). A failed disk write returns
        // above before this point, so the observer never sees a row
        // that did not commit.
        if let Some(committed) = session.messages.last() {
            notify_message_commit(&observer_root, key, committed, committed_seq);
        }
        Ok(committed_seq)
    }

    /// Get the JSONL file path for a session key.
    ///
    /// Uses byte-level percent-encoding for non-safe characters to ensure
    /// different keys always produce different filenames. Operating on raw
    /// UTF-8 bytes (not Unicode codepoints) makes this immune to normalization
    /// collisions on filesystems like APFS/HFS+.
    ///
    /// Truncates encoded name to 200 chars to stay within the 255-byte
    /// filesystem filename limit (reserving space for ".jsonl" suffix).
    pub fn session_path(&self, key: &SessionKey) -> PathBuf {
        Self::session_path_static(&self.sessions_dir, key)
    }

    fn per_user_session_path(&self, key: &SessionKey) -> PathBuf {
        self.data_dir()
            .join("users")
            .join(encode_path_component(key.base_key()))
            .join("sessions")
            .join(format!(
                "{}.jsonl",
                encode_path_component(key.topic().unwrap_or("default"))
            ))
    }

    /// Keep a first-open canonical per-user record canonical when the Manager
    /// and SessionHandle writers alternate. Unmarked records retain the
    /// historical Manager flat-write behavior, including mixed-store replay.
    fn session_write_path(&self, key: &SessionKey) -> PathBuf {
        let flat = self.session_path(key);
        let per_user = self.per_user_session_path(key);
        if session_file_present(&per_user) && first_open_marker_path(&per_user).is_file() {
            per_user
        } else {
            flat
        }
    }

    /// Return the data directory (parent of sessions_dir).
    pub fn data_dir(&self) -> PathBuf {
        self.sessions_dir
            .parent()
            .unwrap_or(&self.sessions_dir)
            .to_path_buf()
    }

    /// Enumerate sessions for a background analysis sweep (memory refresh).
    ///
    /// Unlike the `list_*` family, this returns EVERY physical JSONL copy
    /// of a session — legacy flat AND canonical per-user — per canonical
    /// key, with each file's `(modified, len)` snapshot, so a sweep can
    /// watermark on the exact bytes it read and notice a stale legacy copy.
    /// Read-only: no cache insertion, no migration, no directory creation.
    ///
    /// Limitation: legacy flat filenames that were truncated + FNV-suffixed
    /// (keys over ~183 encoded chars) can't be decoded back to their true
    /// key and are skipped (warn-logged).
    pub fn list_for_analysis(&self) -> Vec<AnalysisSession> {
        let mut by_key: std::collections::BTreeMap<String, AnalysisSession> =
            std::collections::BTreeMap::new();

        let mut record = |key_str: String, path: PathBuf| {
            let Ok(meta) = std::fs::metadata(&path) else {
                return;
            };
            let Ok(modified) = meta.modified() else {
                return;
            };
            // Cheap meta-line read for lineage: buffered, bounded to the
            // first 64KB — a sweep over many/large session files must not
            // slurp whole transcripts just to peek at line one.
            let parent_key = std::fs::File::open(&path)
                .ok()
                .and_then(|file| {
                    use std::io::{BufRead, BufReader, Read};
                    let mut first = String::new();
                    BufReader::new(file.take(64 * 1024))
                        .read_line(&mut first)
                        .ok()?;
                    serde_json::from_str::<SessionMeta>(first.trim_end()).ok()
                })
                .and_then(|m| m.parent_key);

            let entry = by_key
                .entry(key_str.clone())
                .or_insert_with(|| AnalysisSession {
                    key: SessionKey(key_str),
                    files: Vec::new(),
                    parent_key: None,
                    internal: false,
                });
            entry.files.push(AnalysisFile {
                path,
                modified,
                len: meta.len(),
            });
            if entry.parent_key.is_none() {
                entry.parent_key = parent_key;
            }
        };

        // Legacy flat layout: sessions/{encoded_full_key}.jsonl
        if let Ok(entries) = std::fs::read_dir(&self.sessions_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|e| e != "jsonl") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let decoded = Self::decode_filename(stem);
                // Truncated names carry a `_{16 hex}` suffix and cannot be
                // decoded back to the real key.
                if Self::flat_stem_is_truncated(stem) {
                    tracing::warn!(
                        file = %path.display(),
                        "skipping truncated legacy session filename in analysis sweep"
                    );
                    continue;
                }
                record(decoded, path);
            }
        }

        // Canonical per-user layout: users/{base}/sessions/{topic}.jsonl
        let users_root = self
            .sessions_dir
            .parent()
            .unwrap_or(&self.sessions_dir)
            .join("users");
        if let Ok(users) = std::fs::read_dir(&users_root) {
            for user in users.flatten() {
                let Some(encoded_base) = user.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let base = Self::decode_filename(&encoded_base);
                let sessions = user.path().join("sessions");
                let Ok(files) = std::fs::read_dir(&sessions) else {
                    continue;
                };
                for file in files.flatten() {
                    let path = file.path();
                    if path.extension().is_none_or(|e| e != "jsonl") {
                        continue;
                    }
                    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let topic = Self::decode_filename(stem);
                    let key_str = if topic == "default" {
                        base.clone()
                    } else {
                        format!("{base}#{topic}")
                    };
                    record(key_str, path);
                }
            }
        }

        let mut out: Vec<AnalysisSession> = by_key.into_values().collect();
        for session in &mut out {
            session.internal =
                session.parent_key.is_some() || Self::analysis_key_is_internal(&session.key.0);
            // Deterministic file order (path) for stable watermarks.
            session.files.sort_by(|a, b| a.path.cmp(&b.path));
        }
        out
    }

    /// True when a flat filename stem carries the truncation hash suffix
    /// (`…_{16 uppercase hex}`) appended by `session_path_static`.
    fn flat_stem_is_truncated(stem: &str) -> bool {
        stem.len() > 17
            && stem.as_bytes()[stem.len() - 17] == b'_'
            && stem[stem.len() - 16..]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
    }

    /// Internal-session classifier for the analysis sweep: the standard
    /// internal topics PLUS `spawn-*` worker sessions (which the legacy
    /// filter does not cover) — background lineage a memory sweep must not
    /// mine as user-facing conversation.
    fn analysis_key_is_internal(decoded_key: &str) -> bool {
        decoded_key.split_once('#').is_some_and(|(_, topic)| {
            Self::is_internal_session_topic(topic) || topic.starts_with("spawn-")
        })
    }

    /// Load a session's messages READ-ONLY for analysis, with stable
    /// indices into the folded transcript.
    ///
    /// Same semantics as [`Self::load`] (both layouts merged, rollback
    /// control records folded — rolled-back turns are absent — schema
    /// handling, budgeted window) and none of `SessionHandle::open`'s migration
    /// side effects (no legacy deletion, no marker writes, no dir
    /// creation).
    pub async fn export_transcript(&self, key: &SessionKey) -> Option<Vec<(usize, Message)>> {
        let session = self.load(key).await?;
        Some(session.messages.into_iter().enumerate().collect())
    }

    /// The session's recorded fork parent, from the meta line only (no
    /// transcript load). T-0754: file downloads resolve a fork child's
    /// ancestor chat folders through this chain. Bounded read (first 64 KiB),
    /// fail-closed `None` on any miss.
    pub fn session_parent_key(data_dir: &Path, key: &SessionKey) -> Option<SessionKey> {
        let base_key = key.base_key();
        let encoded_base = SessionHandle::encode_path_component(base_key);
        let topic = key.topic().unwrap_or("default");
        let encoded_topic = SessionHandle::encode_path_component(topic);
        let name = format!("{encoded_topic}.jsonl");
        let per_user = data_dir
            .join("users")
            .join(&encoded_base)
            .join("sessions")
            .join(&name);
        // Legacy flat files encode the WHOLE key, not the topic stem.
        let legacy = Self::session_path_static(&data_dir.join("sessions"), key);
        let read_meta = |path: &Path| -> Option<SessionMeta> {
            let file = std::fs::File::open(path).ok()?;
            use std::io::{BufRead, BufReader, Read};
            let mut first = String::new();
            BufReader::new(file.take(64 * 1024))
                .read_line(&mut first)
                .ok()?;
            serde_json::from_str::<SessionMeta>(first.trim_end()).ok()
        };
        // alan0x r2: merge like the canonical loader — a valid fork may
        // carry lineage only in the flat copy (or vice versa).
        read_meta(&per_user)
            .and_then(|m| m.parent_key)
            .or_else(|| read_meta(&legacy).and_then(|m| m.parent_key))
            .map(SessionKey)
    }

    /// The attachment paths the session's (rollback-folded) history
    /// references — the media entries of its durable rows. T-0754 r2: the
    /// fork child's download grant is limited to references it actually
    /// inherited. Bounded read, fail-closed empty on any miss.
    pub fn session_media_references(data_dir: &Path, key: &SessionKey) -> Vec<InheritedMediaRef> {
        let base_key = key.base_key();
        let encoded_base = SessionHandle::encode_path_component(base_key);
        let topic = key.topic().unwrap_or("default");
        let encoded_topic = SessionHandle::encode_path_component(topic);
        let name = format!("{encoded_topic}.jsonl");
        let mut references = Vec::new();
        for path in [
            data_dir
                .join("users")
                .join(&encoded_base)
                .join("sessions")
                .join(&name),
            Self::session_path_static(&data_dir.join("sessions"), key),
        ] {
            // T-0754 r5 (alan0x P1/P2): the grant comes from the server-owned
            // `fork_inherited_media` meta list — written once at fork time —
            // never from the child's mutable transcript. No scan, no 8 MiB
            // question, no positional fill: later rows, rollbacks and
            // truncation cannot move the boundary, and a legacy fork record
            // without the field gets NO inherited grant.
            let Some(refs) = std::fs::File::open(&path)
                .ok()
                .and_then(|file| {
                    use std::io::{BufRead, BufReader};
                    BufReader::new(file).lines().next()?.ok()
                })
                .and_then(|line| serde_json::from_str::<SessionMeta>(&line).ok())
                .map(|meta| meta.fork_inherited_media)
            else {
                continue;
            };
            references.extend(refs);
        }
        references
    }

    /// Static version of `session_path` — used by `SessionHandle` too.
    pub(crate) fn session_path_static(sessions_dir: &Path, key: &SessionKey) -> PathBuf {
        // Max encoded name length: 200 chars + ".jsonl" (6) = 206, well within 255.
        // When truncation occurs, append a hash suffix to avoid collisions between
        // keys that differ only past the truncation point.
        const HASH_SUFFIX_LEN: usize = 17; // "_{hash:016X}"
        const MAX_NAME_LEN: usize = 200 - HASH_SUFFIX_LEN;
        let mut safe_name = String::new();
        let mut truncated = false;
        for byte in key.0.as_bytes() {
            if safe_name.len() >= MAX_NAME_LEN {
                truncated = true;
                break;
            }
            if byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_' {
                safe_name.push(*byte as char);
            } else {
                // Percent-encode each byte: ':' -> '%3A', non-ASCII -> '%XX' per byte
                safe_name.push_str(&format!("%{byte:02X}"));
            }
        }
        if truncated {
            // Append 16-char hex hash of full key to prevent collisions.
            // Uses FNV-1a (stable across Rust versions) instead of DefaultHasher
            // (which wraps SipHash and is NOT guaranteed stable across toolchain upgrades).
            let hash = fnv1a_64(key.0.as_bytes());
            safe_name.push_str(&format!("_{hash:016X}"));
        }
        sessions_dir.join(format!("{safe_name}.jsonl"))
    }

    /// Bounded, collision-resistant transcript filename for sidecars that must
    /// share the exact flat-session storage identity, including long raw keys.
    pub fn bounded_session_file_name(key: &SessionKey) -> String {
        Self::session_path_static(Path::new(""), key)
            .file_name()
            .expect("session path always has a filename")
            .to_string_lossy()
            .into_owned()
    }

    /// Decode a percent-encoded session filename back to the original session key.
    pub fn decode_filename(encoded: &str) -> String {
        let mut bytes = Vec::new();
        let mut chars = encoded.chars();
        while let Some(c) = chars.next() {
            if c == '%' {
                let hi = chars.next().unwrap_or('0');
                let lo = chars.next().unwrap_or('0');
                if let Ok(byte) = u8::from_str_radix(&format!("{hi}{lo}"), 16) {
                    bytes.push(byte);
                } else {
                    bytes.push(b'%');
                    bytes.extend_from_slice(hi.encode_utf8(&mut [0; 4]).as_bytes());
                    bytes.extend_from_slice(lo.encode_utf8(&mut [0; 4]).as_bytes());
                }
            } else {
                bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            }
        }
        String::from_utf8(bytes).unwrap_or_else(|_| encoded.to_string())
    }

    /// Load a session from its JSONL file.
    ///
    /// Checks the legacy flat layout first, then the per-user directory layout.
    /// Uses spawn_blocking to avoid blocking the async runtime.
    async fn load_from_disk(&self, key: &SessionKey) -> Option<Session> {
        self.load_from_disk_with_budget(key, session_load_budget_bytes())
            .await
    }

    /// Load the WHOLE history, ignoring the load budget. For callers that
    /// must see every message (rollback across segments, transcript export).
    pub async fn load_full(&self, key: &SessionKey) -> Option<Session> {
        self.load_from_disk_with_budget(key, u64::MAX).await
    }

    /// Replace the cached copy of `key` with a full-history load when the
    /// resident one is a partial window. No-op when it is already complete.
    pub async fn ensure_full_history(&mut self, key: &SessionKey) {
        let partial = self.cache.peek(&key.0).is_some_and(Session::is_partial);
        if !partial {
            return;
        }
        if let Some(full) = self.load_full(key).await {
            self.cache.put(key.0.clone(), full);
        }
    }

    async fn load_from_disk_with_budget(&self, key: &SessionKey, budget: u64) -> Option<Session> {
        let flat_path = self.session_path(key);
        let base_key = key.base_key();
        let encoded_base = encode_path_component(base_key);
        let topic = key.topic().unwrap_or("default");
        let encoded_topic = encode_path_component(topic);
        let users_dir = self
            .sessions_dir
            .parent()
            .unwrap_or(&self.sessions_dir)
            .join("users");
        let per_user_path = users_dir
            .join(&encoded_base)
            .join("sessions")
            .join(format!("{encoded_topic}.jsonl"));

        if !session_file_present(&flat_path) && !session_file_present(&per_user_path) {
            return None;
        }

        let key_clone = key.clone();
        tokio::task::spawn_blocking(move || {
            let flat = session_file_present(&flat_path)
                .then(|| load_session_window(&flat_path, &key_clone, budget))
                .flatten();
            let per_user = session_file_present(&per_user_path)
                .then(|| load_session_window(&per_user_path, &key_clone, budget))
                .flatten();

            let merged = Self::merge_session_windows(&key_clone, flat, per_user)?;
            debug!(
                key = %key_clone,
                messages = merged.messages.len(),
                flat_exists = flat_path.exists(),
                per_user_exists = per_user_path.exists(),
                "Loaded session from disk"
            );

            Some(merged)
        })
        .await
        .ok()
        .flatten()
    }

    // Reopen and read-only search fold the same cross-layout rollback timeline.
    fn merge_session_windows(
        key: &SessionKey,
        flat: Option<SessionWindow>,
        per_user: Option<SessionWindow>,
    ) -> Option<Session> {
        // Fold a single file's timeline into a `Session` (per-user only or
        // legacy flat only — the marker application is unambiguous).
        fn session_from(window: SessionWindow, key: &SessionKey) -> Session {
            let SessionWindow {
                meta,
                timeline,
                base_seq,
                sealed_segments,
                loaded_sealed,
            } = window;
            Session {
                key: key.clone(),
                parent_key: meta.parent_key.map(SessionKey),
                topic: meta.topic,
                summary: meta.summary,
                title: meta.title,
                title_manual: meta.title_manual,
                child_contracts: meta.child_contracts,
                work_mode: meta.work_mode,
                fork_inherited_media: meta.fork_inherited_media,
                fork_inherited_row_ids: meta.fork_inherited_row_ids,
                messages: fold_session_timeline(timeline),
                base_seq,
                sealed_segments,
                loaded_sealed,
                created_at: meta.created_at,
                updated_at: meta.updated_at,
            }
        }

        Some(match (flat, per_user) {
            (Some(flat), Some(per_user)) => {
                // Segments only ever accrue on the layout being written
                // to, so the window bookkeeping comes from whichever side
                // has them (the canonical per-user file wins a tie).
                let (base_seq, sealed_segments, loaded_sealed) =
                    if per_user.sealed_segments > 0 || flat.sealed_segments == 0 {
                        (
                            per_user.base_seq,
                            per_user.sealed_segments,
                            per_user.loaded_sealed,
                        )
                    } else {
                        (flat.base_seq, flat.sealed_segments, flat.loaded_sealed)
                    };
                let (flat_meta, flat_timeline) = (flat.meta, flat.timeline);
                let (per_user_meta, per_user_timeline) = (per_user.meta, per_user.timeline);
                // Merge the two timelines: dedup messages by fingerprint (a
                // message migrated into both layouts appears once), keep
                // EVERY rollback marker, then order by timestamp so each
                // marker lands after the messages it should trim
                // (message-before-marker on an exact tie). Folding the
                // combined, ordered timeline applies the drop across BOTH
                // files — the fix for the mixed-layout resurrection.
                let mut items: Vec<SessionTimelineItem> =
                    Vec::with_capacity(flat_timeline.len().saturating_add(per_user_timeline.len()));
                let mut seen: std::collections::HashMap<String, usize> =
                    std::collections::HashMap::new();

                for item in flat_timeline.into_iter().chain(per_user_timeline) {
                    match item {
                        SessionTimelineItem::Rollback { .. } => items.push(item),
                        SessionTimelineItem::Message(message) => {
                            // The dedup fingerprint must be synthesis-INDEPENDENT: a
                            // legacy flat row (no persisted `thread_id`) and its
                            // migrated per-user copy (a `thread_id` synthesized +
                            // persisted by an earlier migration, possibly a
                            // migration-added `client_message_id`) are the SAME
                            // logical message. `thread_id` is only synthesized later
                            // in `fold_session_timeline`, and neither field is content
                            // identity, so normalize both to `None` before
                            // fingerprinting — else the two copies fingerprint
                            // differently, both survive, and a partial-migration
                            // (stale flat + per-user) session doubles on reload.
                            let mut ident = (*message).clone();
                            ident.thread_id = None;
                            ident.client_message_id = None;
                            let Ok(fingerprint) = serde_json::to_string(&ident) else {
                                continue;
                            };
                            // On a cross-layout dup, keep the RICHER copy: the
                            // migrated per-user row carries the canonical
                            // thread_id/client_message_id the legacy flat row lacks,
                            // so hydrate/thread projections resolve the real IDs on
                            // reload rather than the flat row's missing/synthesized
                            // ones (flat is processed first, so without this the
                            // stale row would win).
                            let richness = message.thread_id.is_some() as u8
                                + message.client_message_id.is_some() as u8;
                            match seen.get(&fingerprint).copied() {
                                None => {
                                    seen.insert(fingerprint, items.len());
                                    items.push(SessionTimelineItem::Message(message));
                                }
                                Some(idx) => {
                                    let kept = match &items[idx] {
                                        SessionTimelineItem::Message(existing) => {
                                            existing.thread_id.is_some() as u8
                                                + existing.client_message_id.is_some() as u8
                                        }
                                        SessionTimelineItem::Rollback { .. } => u8::MAX,
                                    };
                                    if richness > kept {
                                        items[idx] = SessionTimelineItem::Message(message);
                                    }
                                }
                            }
                        }
                    }
                }
                // Stable sort: preserves flat-before-per-user order for
                // messages sharing a timestamp (matches the prior merge's
                // `sort_by_key(|m| m.timestamp)` stability).
                items.sort_by_key(|item| match item {
                    SessionTimelineItem::Message(message) => (message.timestamp, 0u8),
                    SessionTimelineItem::Rollback { at, .. } => (*at, 1u8),
                });
                let messages = fold_session_timeline(items);

                Session {
                    key: key.clone(),
                    parent_key: per_user_meta
                        .parent_key
                        .or(flat_meta.parent_key)
                        .map(SessionKey),
                    topic: per_user_meta.topic.or(flat_meta.topic),
                    summary: per_user_meta.summary.or(flat_meta.summary),
                    title: per_user_meta.title.or(flat_meta.title),
                    title_manual: per_user_meta.title_manual || flat_meta.title_manual,
                    child_contracts: merge_child_contracts(
                        flat_meta.child_contracts,
                        per_user_meta.child_contracts,
                    ),
                    work_mode: per_user_meta.work_mode.or(flat_meta.work_mode),
                    fork_inherited_media: if per_user_meta.fork_inherited_media.is_empty() {
                        flat_meta.fork_inherited_media
                    } else {
                        per_user_meta.fork_inherited_media
                    },
                    fork_inherited_row_ids: if per_user_meta.fork_inherited_row_ids.is_empty() {
                        flat_meta.fork_inherited_row_ids
                    } else {
                        per_user_meta.fork_inherited_row_ids
                    },
                    messages,
                    base_seq,
                    sealed_segments,
                    loaded_sealed,
                    created_at: flat_meta.created_at.min(per_user_meta.created_at),
                    updated_at: flat_meta.updated_at.max(per_user_meta.updated_at),
                }
            }
            (Some(window), None) | (None, Some(window)) => session_from(window, key),
            (None, None) => return None,
        })
    }

    /// Append a message to the active JSONL file, sealing it into a segment
    /// first when it has reached the segment size (see [`append_row_rolling`]).
    /// Creates the file with a meta line if new. `next_seq` is the seq the row
    /// receives. Uses spawn_blocking to avoid blocking the async runtime.
    async fn append_to_disk(
        &self,
        key: &SessionKey,
        message: &Message,
        next_seq: usize,
        _delivery_workspace: Option<DeliveryWorkspaceHandle>,
    ) -> Result<bool> {
        let path = self.session_write_path(key);

        // Prepare metadata outside spawn_blocking (needs cache access)
        let session_peek = self.cache.peek(&key.0);
        let parent_key = session_peek.and_then(|s| s.parent_key.as_ref().map(|k| k.0.clone()));
        let topic = session_peek.and_then(|s| s.topic.clone());
        let summary = session_peek.and_then(|s| s.summary.clone());
        let title = session_peek.and_then(|s| s.title.clone());
        let title_manual = session_peek.map(|s| s.title_manual).unwrap_or(false);
        let child_contracts = session_peek
            .map(|session| session.child_contracts.clone())
            .unwrap_or_default();
        let work_mode = session_peek.and_then(|s| s.work_mode.clone());
        let fork_inherited_row_ids = session_peek
            .map(|s| s.fork_inherited_row_ids.clone())
            .unwrap_or_default();
        let fork_inherited_media = session_peek
            .map(|s| s.fork_inherited_media.clone())
            .unwrap_or_default();
        let key_str = key.0.clone();
        let msg_json = serde_json::to_string(message)?;

        let root = self.data_dir();
        let epoch = self
            .epochs
            .get(&key.0)
            .cloned()
            .unwrap_or_else(|| lifecycle::capture(&root, key));
        let message = message.clone();
        tokio::task::spawn_blocking(move || {
            let mut lifecycle = lifecycle::Guard::acquire(&root, &SessionKey(key_str.clone()))?;
            lifecycle.check_message(&epoch, &message, true, false)?;
            let meta_for = |sealed_segments: u32, base_seq: usize| SessionMeta {
                schema_version: CURRENT_SESSION_SCHEMA,
                session_key: key_str.clone(),
                parent_key,
                topic,
                summary,
                title,
                title_manual,
                child_contracts,
                work_mode,
                fork_inherited_media,
                fork_inherited_row_ids,
                created_at: Utc::now(),
                updated_at: Utc::now(),
                sealed_segments,
                base_seq,
            };
            let rolled = append_row_rolling(&path, &key_str, next_seq, meta_for, &msg_json)?;
            lifecycle.committed(&message)?;
            #[cfg(unix)]
            if let Some(workspace) = _delivery_workspace
                && let Err(error) = delivery::record(
                    &lifecycle,
                    &SessionKey(key_str),
                    &root,
                    workspace,
                    &message,
                    next_seq,
                )
            {
                warn!(%error, "file delivery committed without an editable source receipt");
            }
            Ok(rolled)
        })
        .await
        .map_err(|e| eyre::eyre!("spawn_blocking join error: {e}"))?
    }

    /// Rewrite a session's JSONL file from the in-memory state.
    /// Uses atomic write-then-rename to avoid corruption on crash; the
    /// temp file is fsynced before the rename and the parent directory
    /// after it, so the rewrite is durable, not just atomic.
    /// Uses spawn_blocking to avoid blocking the async runtime.
    ///
    /// Serialises on the per-key persist lock so the whole-file rewrite
    /// cannot interleave with (and erase) a canonical locked append or a
    /// concurrent `SessionHandle` rewrite of the same key.
    /// The directory session files persist under — the on-disk
    /// collision domain for fork child keys (serve scopes its fork
    /// reservations by it; two managers over the same dir CAN collide,
    /// two different profiles' dirs cannot).
    pub fn sessions_dir(&self) -> &std::path::Path {
        &self.sessions_dir
    }

    pub async fn rewrite(&self, key: &SessionKey) -> Result<()> {
        let lock = persist_lock_for(key);
        let _guard = lock.lock().await;
        self.rewrite_unlocked(key).await
    }

    async fn rewrite_unlocked(&self, key: &SessionKey) -> Result<()> {
        self.rewrite_unlocked_at(key, self.session_write_path(key))
            .await
    }

    async fn rewrite_unlocked_at(&self, key: &SessionKey, path: PathBuf) -> Result<()> {
        let session = self
            .cache
            .peek(&key.0)
            .ok_or_else(|| eyre::eyre!("session not in cache: {}", key))?;

        // Build the full content string synchronously (no I/O)
        let meta = SessionMeta {
            schema_version: CURRENT_SESSION_SCHEMA,
            session_key: key.0.clone(),
            parent_key: session.parent_key.as_ref().map(|k| k.0.clone()),
            topic: session.topic.clone(),
            summary: session.summary.clone(),
            title: session.title.clone(),
            title_manual: session.title_manual,
            child_contracts: session.child_contracts.clone(),
            work_mode: session.work_mode.clone(),
            fork_inherited_media: session.fork_inherited_media.clone(),
            fork_inherited_row_ids: session.fork_inherited_row_ids.clone(),
            created_at: session.created_at,
            updated_at: session.updated_at,
            // Set by `rewrite_active_from_window` from the session's window.
            sealed_segments: 0,
            base_seq: 0,
        };
        let msg_count = session.messages.len();
        let key_display = key.to_string();
        // The window rewrite needs the session across the blocking boundary.
        let snapshot = session.clone();

        let root = self.data_dir();
        let epoch = self
            .epochs
            .get(&key.0)
            .cloned()
            .unwrap_or_else(|| lifecycle::capture(&root, key));
        let rewrite_result = tokio::task::spawn_blocking(move || {
            let lifecycle = lifecycle::Guard::acquire(&root, &snapshot.key)?;
            lifecycle.check_live(&epoch)?;
            rewrite_active_from_window(&path, &snapshot, meta).map(|_| ())
        })
        .await
        .map_err(|e| eyre::eyre!("spawn_blocking join error: {e}"))?;
        if let Err(error) = rewrite_result {
            record_session_rewrite("failed");
            return Err(error);
        }

        debug!(key = %key_display, messages = msg_count, "Rewrote session to disk");
        record_session_rewrite("committed");
        Ok(())
    }

    /// Fork a session: create a new session that copies the last N messages from the parent.
    ///
    /// The new session's channel is taken from the parent key; `new_chat_id` becomes the chat ID.
    /// Returns the new session's key.
    pub async fn fork(
        &mut self,
        parent_key: &SessionKey,
        new_chat_id: &str,
        copy_messages: usize,
    ) -> Result<SessionKey> {
        let parent = self.get_or_create(parent_key).await;
        let messages: Vec<Message> = parent.get_history(copy_messages).to_vec();
        // A fork of a chat is a chat.
        let work_mode = parent.work_mode.clone();
        // Shared derivation rule (SessionKey::fork_child): profile +
        // channel preserved, raw SPA parents yield raw children.
        let new_key = parent_key.fork_child(new_chat_id);

        let now = Utc::now();
        let session = Session {
            key: new_key.clone(),
            parent_key: Some(parent_key.clone()),
            topic: None,
            summary: None,
            title: None,
            title_manual: false,
            child_contracts: vec![],
            work_mode,
            // T-0754 r5: the grant is the references of the COPIED rows,
            // snapshotted server-side at fork time — positional counting
            // cannot be confused by a later rollback that drops inherited
            // rows. Bounded: an over-cap history narrows to the newest refs.
            fork_inherited_row_ids: inherited_row_ids(&messages),
            fork_inherited_media: inherited_media_grants(
                parent_key,
                &parent.fork_inherited_media,
                &parent
                    .fork_inherited_row_ids
                    .iter()
                    .map(String::as_str)
                    .collect(),
                &messages,
            ),
            messages,
            base_seq: 0,
            sealed_segments: 0,
            loaded_sealed: 0,
            created_at: now,
            updated_at: now,
        };
        self.cache.put(new_key.0.clone(), session);
        if let Err(error) = self.rewrite(&new_key).await {
            // A failed write must not leave a cache-resident ghost:
            // `session_known` would keep answering true for a child
            // that was never durably created, wedging retries on
            // `child_exists` (codex #1613 P2).
            self.cache.pop(&new_key.0);
            return Err(error);
        }

        debug!(
            parent = %parent_key,
            child = %new_key,
            copied = copy_messages,
            "Forked session"
        );
        Ok(new_key)
    }

    /// Reset a session's chat history (`/clear`, `/reset`): the history goes,
    /// the session stays. A session created in a work mode is left as an
    /// empty record in that mode, so a chat stays a chat across a restart.
    pub async fn clear(&mut self, key: &SessionKey) -> Result<()> {
        let work_mode = self
            .stored_work_mode(key)
            .or_else(|| self.cache.peek(&key.0)?.work_mode.clone());
        self.remove_transcript(key).await?;
        if let Some(work_mode) = work_mode {
            self.ensure_session_record_in_mode(key, Some(&work_mode))
                .await?;
        }
        Ok(())
    }

    /// Delete a session's chat history and its record (`/delete`, purge):
    /// unlike [`Self::clear`], nothing is left behind to list or reopen.
    pub async fn delete(&mut self, key: &SessionKey) -> Result<()> {
        let _construction = crate::construction_fence::begin_session_deletion(key).await;
        self.remove_transcript(key).await
    }

    /// Removes session data from:
    /// 1. In-memory LRU cache
    /// 2. Flat layout JSONL (`sessions/{encoded_key}.jsonl`)
    /// 3. Per-user layout JSONL (`users/{encoded_base}/sessions/{topic}.jsonl`)
    ///
    /// Does NOT remove the user workspace directory — workspace data (slides,
    /// git repos, artifacts) has a separate lifecycle from chat history.
    async fn remove_transcript(&mut self, key: &SessionKey) -> Result<()> {
        // 1. Flat layout JSONL
        let flat_path = self.session_path(key);
        // Keep the active transcript and cache available for retry if segment
        // deletion fails. A missing segment directory alone is idempotent.
        remove_segments(&flat_path)?;
        if flat_path.try_exists()? {
            tokio::fs::remove_file(&flat_path).await?;
        }

        // 2. Per-user layout JSONL
        let base_key = key.base_key();
        let encoded_base = encode_path_component(base_key);
        let users_dir = self
            .sessions_dir
            .parent()
            .unwrap_or(&self.sessions_dir)
            .join("users");
        let user_dir = users_dir.join(&encoded_base);

        if user_dir.try_exists()? {
            let topic = key.topic().unwrap_or("default");
            let encoded_topic = encode_path_component(topic);
            let per_user_path = user_dir
                .join("sessions")
                .join(format!("{encoded_topic}.jsonl"));
            remove_segments(&per_user_path)?;
            if per_user_path.try_exists()? {
                if let Err(e) = tokio::fs::remove_file(&per_user_path).await {
                    warn!(
                        key = %key,
                        path = %per_user_path.display(),
                        error = %e,
                        "failed to delete per-user session file"
                    );
                    return Err(e.into());
                }
            }
            remove_first_open_marker(&per_user_path).await?;
        }
        self.cache.pop(&key.0);
        Ok(())
    }

    /// Heuristic heap weight of the CURRENTLY CACHED transcript for `key`.
    ///
    /// Counts loaded message/metadata structures and their dynamic payloads;
    /// unloaded disk history is intentionally excluded. This is a cheap cache
    /// admission estimate, not an allocator-accurate heap or process RSS value.
    pub fn estimated_cached_transcript_bytes(&self, key: &SessionKey) -> u64 {
        fn json_payload_bytes(value: &serde_json::Value) -> u64 {
            match value {
                serde_json::Value::Null
                | serde_json::Value::Bool(_)
                | serde_json::Value::Number(_) => 0,
                serde_json::Value::String(value) => value.capacity() as u64,
                serde_json::Value::Array(values) => values.iter().fold(
                    (values.capacity() * std::mem::size_of::<serde_json::Value>()) as u64,
                    |total, value| total.saturating_add(json_payload_bytes(value)),
                ),
                serde_json::Value::Object(values) => values.iter().fold(
                    (values.len()
                        * (std::mem::size_of::<String>()
                            + std::mem::size_of::<serde_json::Value>())) as u64,
                    |total, (key, value)| {
                        total
                            .saturating_add(key.capacity() as u64)
                            .saturating_add(json_payload_bytes(value))
                    },
                ),
            }
        }

        fn message_bytes(message: &Message) -> u64 {
            // The Vec<Message> buffer already accounts for each inline Message;
            // this helper adds only its dynamic payload.
            let mut bytes = message.content.capacity() as u64;
            bytes = bytes
                .saturating_add((message.media.capacity() * std::mem::size_of::<String>()) as u64);
            for media in &message.media {
                bytes = bytes.saturating_add(media.capacity() as u64);
            }
            for value in [
                &message.tool_call_id,
                &message.reasoning_content,
                &message.client_message_id,
                &message.thread_id,
                &message.source,
                &message.participant,
            ]
            .into_iter()
            .flatten()
            {
                bytes = bytes.saturating_add(value.capacity() as u64);
            }
            if let Some(calls) = &message.tool_calls {
                bytes = bytes.saturating_add(
                    (calls.capacity() * std::mem::size_of::<octos_core::ToolCall>()) as u64,
                );
                for call in calls {
                    bytes = bytes
                        .saturating_add(call.id.capacity() as u64)
                        .saturating_add(call.name.capacity() as u64)
                        .saturating_add(json_payload_bytes(&call.arguments));
                    if let Some(metadata) = &call.metadata {
                        bytes = bytes.saturating_add(json_payload_bytes(metadata));
                    }
                }
            }
            bytes
        }

        let Some(session) = self.cache.peek(&key.0) else {
            return 0;
        };
        let mut bytes = (std::mem::size_of::<Session>() + session.key.0.capacity()) as u64;
        for value in [
            session.parent_key.as_ref().map(|key| &key.0),
            session.topic.as_ref(),
            session.summary.as_ref(),
            session.title.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            bytes = bytes.saturating_add(value.capacity() as u64);
        }
        bytes = bytes
            .saturating_add((session.messages.capacity() * std::mem::size_of::<Message>()) as u64);
        session.messages.iter().fold(bytes, |total, message| {
            total.saturating_add(message_bytes(message))
        })
    }

    /// Number of sessions currently in memory.
    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    /// Number of sessions the LRU cache can hold.
    pub fn capacity(&self) -> usize {
        self.cache.cap().get()
    }

    /// Delete session files that haven't been updated in `max_age` days.
    ///
    /// Returns the number of files removed. Only touches disk files;
    /// stale entries still in the LRU cache are also evicted.
    pub fn purge_stale(&mut self, max_age_days: u64) -> usize {
        let cutoff = Utc::now() - chrono::Duration::days(max_age_days as i64);
        let mut removed = 0;

        let Ok(dir) = std::fs::read_dir(&self.sessions_dir) else {
            return 0;
        };

        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }

            // Read only the first line (metadata) to check updated_at
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some(meta_line) = content.lines().next() else {
                continue;
            };
            let Ok(meta) = serde_json::from_str::<SessionMeta>(meta_line) else {
                continue;
            };

            if meta.updated_at < cutoff {
                // Evict from LRU cache if present
                self.cache.pop(&meta.session_key);
                if std::fs::remove_file(&path).is_ok() {
                    // Purge is best-effort; the stale active file is already gone.
                    if let Err(error) = remove_segments(&path) {
                        warn!(key = meta.session_key, %error, "failed to purge stale session segments");
                    }
                    debug!(key = meta.session_key, "purged stale session");
                    removed += 1;
                }
            }
        }

        removed
    }

    /// Drop the cached in-memory copy of a session so the next read consults
    /// disk. Required by callers that write through alternate channels (e.g.
    /// `SessionHandle`) and must keep the manager's LRU cache from serving
    /// stale post-write reads.
    pub fn invalidate_cache(&mut self, key: &SessionKey) {
        self.cache.pop(&key.0);
    }

    /// Roll back the last `num_turns` user turns for `key` (conversation-only
    /// rewind): append an idempotent rollback marker to the session JSONL and
    /// trim the in-memory transcript to match. Returns the number of user turns
    /// actually dropped, clamped to the session's turn count.
    ///
    /// The marker is appended to the same on-disk file that holds the session's
    /// messages (per-user layout preferred, legacy flat as fallback), so both
    /// [`Self::load_from_disk`] and the per-user `SessionHandle` load path
    /// replay the drop at the marker's log position on the next load. This is
    /// what keeps the trim durable without truncating history. `num_turns == 0`
    /// is a defensive no-op (the handler rejects it as `invalid_params`).
    ///
    /// Conversation-only: no git, worktree, or workspace file state is touched.
    pub async fn rollback_last_n_user_turns(
        &mut self,
        key: &SessionKey,
        num_turns: u32,
    ) -> Result<u32> {
        // Ensure the session is resident so the trim reflects the full
        // (merged) on-disk transcript — the WHOLE history, not the budgeted
        // window, or a rollback reaching past the window would under-trim.
        let _ = self.get_or_create(key).await;
        self.ensure_full_history(key).await;
        // Serialise the count-read + marker-append + trim under the per-key
        // persist lock — the SAME lock the rewrite / canonical-append paths
        // hold (#1528). Without it this read-then-append raced a concurrent
        // `rewrite`, which snapshots the pre-marker message vec and renames
        // over the file, silently ERASING the appended rollback marker; and a
        // concurrent append could land between the turn-count read and the
        // marker write, computing the marker's `num_turns` against a stale
        // transcript. `append_rollback_marker` takes no lock itself, so
        // holding it here does not re-enter.
        let lock = persist_lock_for(key);
        let _guard = lock.lock().await;
        let dropped = {
            let session = self
                .cache
                .peek(&key.0)
                .ok_or_else(|| eyre::eyre!("session not in cache after get_or_create: {key}"))?;
            num_turns.min(crate::resume_policy::count_user_turns(&session.messages))
        };
        if dropped == 0 {
            return Ok(0);
        }
        // Durable first: append the append-only marker to disk so a crash
        // between here and the in-memory trim still replays identically on the
        // next load.
        self.append_rollback_marker(key, num_turns).await?;
        // Trim the in-memory mirror to match the persisted state so the next
        // turn continues from the trimmed transcript.
        if let Some(session) = self.cache.get_mut(&key.0) {
            crate::resume_policy::drop_last_n_user_turns(&mut session.messages, num_turns);
            session.updated_at = Utc::now();
        }
        Ok(dropped)
    }

    /// Append a rollback control line to the on-disk JSONL for `key`. Chooses
    /// the per-user layout file when present, else the legacy flat file; when
    /// neither exists there is nothing on disk to trim on reload, so the append
    /// is skipped (the in-memory trim is authoritative for a cache-only
    /// session).
    async fn append_rollback_marker(&self, key: &SessionKey, num_turns: u32) -> Result<()> {
        let flat_path = self.session_path(key);
        let base_key = key.base_key();
        let encoded_base = encode_path_component(base_key);
        let topic = key.topic().unwrap_or("default");
        let encoded_topic = encode_path_component(topic);
        let per_user_path = self
            .sessions_dir
            .parent()
            .unwrap_or(&self.sessions_dir)
            .join("users")
            .join(&encoded_base)
            .join("sessions")
            .join(format!("{encoded_topic}.jsonl"));

        // Write the marker to the canonical layout (per-user preferred, legacy
        // flat as fallback). `load_from_disk` folds markers AFTER merging both
        // layouts (by timestamp), so the drop trims the combined transcript
        // even when the rolled-back turns live in the OTHER file — a
        // single-file `SessionHandle::open` still applies it in log order.
        let target = if per_user_path.exists() {
            per_user_path
        } else if flat_path.exists() {
            flat_path
        } else {
            return Ok(());
        };

        let line = rollback_marker_line(num_turns)?;
        let root = self.data_dir();
        let epoch = self
            .epochs
            .get(&key.0)
            .cloned()
            .unwrap_or_else(|| lifecycle::capture(&root, key));
        let key = key.clone();
        tokio::task::spawn_blocking(move || {
            let lifecycle = lifecycle::Guard::acquire(&root, &key)?;
            lifecycle.check_live(&epoch)?;
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .append(true)
                .open(&target)?;
            let file_len = file.metadata()?.len();
            // The marker is what makes `/undo` survive a reload — if it
            // fused with a torn tail the rollback would silently revert
            // on the next load.
            seal_torn_tail(&mut file, file_len)?;
            writeln!(file, "{line}")?;
            Ok::<_, eyre::Report>(())
        })
        .await
        .map_err(|e| eyre::eyre!("spawn_blocking join error: {e}"))??;
        Ok(())
    }

    /// Scan the per-user layout for every JSONL belonging to `base_key` and
    /// return their reconstructed `SessionKey`s. The default file maps back to
    /// the base key (no topic suffix); other files map to `{base_key}#{topic}`.
    ///
    /// Used by topic-less watcher reconnects so the replay path can union
    /// every topic-specific JSONL the actor has written under this user even
    /// when the URL didn't carry an explicit `?topic=...` parameter.
    pub fn list_user_session_keys(&self, base_key: &str) -> Vec<SessionKey> {
        let encoded_base = encode_path_component(base_key);
        let user_sessions_dir = self
            .sessions_dir
            .parent()
            .unwrap_or(&self.sessions_dir)
            .join("users")
            .join(&encoded_base)
            .join("sessions");
        let mut keys = Vec::new();
        let Ok(read_dir) = std::fs::read_dir(&user_sessions_dir) else {
            return keys;
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|n| n.to_str()) else {
                continue;
            };
            let topic = Self::decode_filename(stem);
            let session_key = if topic == "default" {
                SessionKey(base_key.to_string())
            } else {
                SessionKey(format!("{base_key}#{topic}"))
            };
            keys.push(session_key);
        }
        keys
    }

    /// Ensure a session file exists in the per-user layout so that
    /// `list_user_sessions` can discover it.  Creates an empty JSONL
    /// (metadata-only) if the file does not already exist.
    ///
    /// When the active file is missing but sealed segments sit beside it —
    /// the interrupted-seal crash state — the touch recovers the active file
    /// the same way a load does, so `/new <topic>` on a recoverable topic
    /// resumes its history rather than starting empty. That matches `/new`
    /// on an intact topic, which never erases either; erasing is `/clear`.
    ///
    /// `base_key` must match the value passed to `list_user_sessions`
    /// (e.g. `"_main:telegram:8516089817"` or `"telegram:8516089817"`).
    pub fn touch_user_session(&self, base_key: &str, topic: &str) {
        let encoded_base = encode_path_component(base_key);
        let user_sessions_dir = self
            .sessions_dir
            .parent()
            .unwrap_or(&self.sessions_dir)
            .join("users")
            .join(&encoded_base)
            .join("sessions");
        let _ = std::fs::create_dir_all(&user_sessions_dir);

        let effective_topic = if topic.is_empty() { "default" } else { topic };
        let encoded_topic = encode_path_component(effective_topic);
        let path = user_sessions_dir.join(format!("{encoded_topic}.jsonl"));

        if !path.exists() {
            let session_key_str = if topic.is_empty() {
                base_key.to_string()
            } else {
                format!("{base_key}#{topic}")
            };
            // An interrupted seal leaves the real history in the segments
            // directory with no active file. A fresh meta here would name
            // `sealed_segments: 0` over it — a count the seal and rewrite
            // guards trust (#2481) — so the next seal would replace segments
            // that count does not name. Recover the active file exactly as
            // the loader would (#2597); if that recovery fails to write,
            // leave the state for the loader instead of falling back to the
            // zeroed meta. Like the loader's recovery, this write is not
            // serialized against an in-flight seal by the persist lock —
            // the same unsynchronized window the load path has always had.
            let dir = segments_dir(&path);
            if sealed_segment_count(&dir) > 0 {
                let _ = recover_active_after_seal(&path, &SessionKey(session_key_str), &dir);
                return;
            }
            let meta = SessionMeta {
                schema_version: CURRENT_SESSION_SCHEMA,
                session_key: session_key_str,
                parent_key: None,
                fork_inherited_media: Vec::new(),
                fork_inherited_row_ids: Vec::new(),
                topic: if topic.is_empty() {
                    None
                } else {
                    Some(topic.to_string())
                },
                summary: None,
                title: None,
                title_manual: false,
                child_contracts: vec![],
                work_mode: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                sealed_segments: 0,
                base_seq: 0,
            };
            if let Ok(json) = serde_json::to_string(&meta) {
                if let Err(e) = std::fs::write(&path, format!("{json}\n")) {
                    warn!(path = %path.display(), error = %e, "failed to write session metadata");
                }
            }
        }
    }
}

// ── SessionHandle ──────────────────────────────────────────────────────────

/// Per-session file handle — owns one session's in-memory state and I/O.
///
/// Used by `SessionActor` to eliminate the shared `SessionManager` mutex.
/// Each actor gets its own `SessionHandle`, so there is zero cross-session
/// lock contention.
///
/// File layout (per-user directory structure):
/// ```text
/// {data_dir}/users/{encoded_base_key}/sessions/{topic_or_default}.jsonl
/// ```
/// This enables future filesystem-level isolation (quotas, chroot, sandboxing).
pub struct SessionHandle {
    sessions_dir: PathBuf,
    session: Session,
    observer_root: PathBuf,
    epoch: lifecycle::Epoch,
    delivery_only: bool,
}

/// Per-key persist lock map.
///
/// Two writers (e.g. `SessionActor` and `ApiChannel::persist_to_session`) can
/// each open a fresh `SessionHandle` for the same session_key concurrently.
/// Each handle loads disk into its OWN per-instance `messages: Vec<_>`.
/// Without serialisation, both observe `len = N`, both append, both return
/// `seq = N` — duplicate seqs that break watcher correlation.
///
/// This map gives `persist_message_through_canonical_path` — and every other
/// session write path: `SessionManager::add_message_with_seq`,
/// `SessionHandle::add_message_with_seq`, the `rewrite`s,
/// `rollback_last_n_user_turns`, and the child-contract upserts — a per-key
/// Tokio mutex so all writes for the same `SessionKey.0` serialise. The mutex
/// is scoped to the session_key string (NOT the file path) so callers reaching
/// the canonical per-user JSONL via different code paths still contend on
/// the same lock.
///
/// The mutex is NOT reentrant. Methods that need to run inside an
/// already-held lock use the `_unlocked` variants
/// (`add_message_with_seq_unlocked`, `rewrite_unlocked`,
/// `upsert_child_contract_unlocked`).
///
/// Memory note: the map holds Weak references. Every lookup first reclaims
/// entries with no live lock owner, while the map mutex makes check/upgrade/
/// insert atomic so two writers can never receive different locks for one key.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveFileFingerprint {
    path: PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(windows)]
    creation_time: u64,
    #[cfg(windows)]
    last_write_time: u64,
}

impl ActiveFileFingerprint {
    fn capture(path: &Path) -> std::io::Result<Self> {
        let metadata = std::fs::metadata(path)?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt as _;
        Ok(Self {
            path: path.to_path_buf(),
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            ctime: metadata.ctime(),
            #[cfg(unix)]
            ctime_nsec: metadata.ctime_nsec(),
            #[cfg(windows)]
            creation_time: metadata.creation_time(),
            #[cfg(windows)]
            last_write_time: metadata.last_write_time(),
        })
    }
}

#[derive(Clone, Debug)]
struct CommittedWatermark {
    /// The next visible sequence, not merely the last physical row index.
    next_seq: usize,
    fingerprint: ActiveFileFingerprint,
}

#[derive(Default)]
struct PersistState {
    /// Shared by every handle using this key's existing lock entry. This adds
    /// only one small value to that entry, not another per-session map.
    /// Sequential external edits are detected by the fingerprint; concurrent
    /// cross-process writers remain outside this lock's storage contract.
    watermark: Option<CommittedWatermark>,
}

struct PersistLockEntry {
    lock: std::sync::Weak<tokio::sync::Mutex<PersistState>>,
    /// Keep only the small committed watermark when no writer owns the lock.
    /// Dropping it would force the next handle to reparse the active JSONL and
    /// regress the shared-watermark fast path; entries without either a live
    /// lock or a watermark are reclaimed on every lookup.
    watermark: Option<CommittedWatermark>,
}

type PersistLock = std::sync::Arc<tokio::sync::Mutex<PersistState>>;
type PersistLockMap = std::sync::Mutex<std::collections::HashMap<String, PersistLockEntry>>;

static PERSIST_LOCK_MAP: std::sync::OnceLock<PersistLockMap> = std::sync::OnceLock::new();

fn persist_lock_for(key: &SessionKey) -> PersistLock {
    let map =
        PERSIST_LOCK_MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|_, entry| entry.lock.strong_count() > 0 || entry.watermark.is_some());
    let entry = guard
        .entry(key.0.clone())
        .or_insert_with(|| PersistLockEntry {
            lock: std::sync::Weak::new(),
            watermark: None,
        });
    if let Some(lock) = entry.lock.upgrade() {
        return lock;
    }
    let lock = std::sync::Arc::new(tokio::sync::Mutex::new(PersistState {
        watermark: entry.watermark.clone(),
    }));
    entry.lock = std::sync::Arc::downgrade(&lock);
    lock
}

/// Mirror the latest watermark into the Weak lock index while the caller
/// still owns the strong lock. A later handle can rebuild the mutex with this
/// state instead of losing the fast path whenever the previous writer exits.
fn persist_watermark_checkpoint(key: &SessionKey, watermark: Option<CommittedWatermark>) {
    let Some(map) = PERSIST_LOCK_MAP.get() else {
        return;
    };
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = guard.get_mut(&key.0) {
        entry.watermark = watermark;
    }
}

/// Hold this process's canonical writer lock while another process mutates a
/// shared transcript. Acquire after the SessionManager lock, and retain until
/// the delegated operation settles. Do not call a local locking write while
/// holding this guard; the mutex is not reentrant or a cross-process file lock.
pub async fn lock_session_persistence(key: &SessionKey) -> impl Send + use<> {
    persist_lock_for(key).lock_owned().await
}

/// Read `key`'s persisted messages READ-ONLY, under its per-key persist lock
/// (see [`persist_lock_for`]), so a concurrent writer of that session is never
/// observed half-way through an append or a rewrite. Same folding as
/// [`SessionManager::load`] (both layouts merged, rolled-back turns absent,
/// budgeted window) and no side effects: no directory is created, nothing is
/// migrated, and no cache is populated. `None` when the session has no file.
///
/// For a reader that shows another session's recent turns to a model
/// without adopting them into its own transcript (UPCR-2026-034, the
/// parallel person context with shared history).
pub async fn load_session_messages_locked(
    data_dir: &Path,
    key: &SessionKey,
) -> Option<Vec<Message>> {
    let lock = persist_lock_for(key);
    let _guard = lock.lock().await;
    let reader = SessionManager {
        sessions_dir: data_dir.join("sessions"),
        cache: LruCache::new(NonZeroUsize::new(1).expect("1 > 0")),
        epochs: std::collections::HashMap::new(),
    };
    reader.load(key).await.map(|session| session.messages)
}

/// Persist a single message to the canonical per-user `<topic>.jsonl` file
/// the `SessionActor` and `ApiChannel` both target. Returns the committed
/// per-session sequence number.
///
/// Writes for the same `key` serialise via a per-key Tokio mutex (see
/// [`persist_lock_for`]). This is the contract that closed the concurrent-
/// persist seq race: `ApiChannel::persist_to_session` and standalone serve
/// delivery handlers use this helper; owned SessionHandle writers use the
/// same persistence mutex and filesystem barrier. Callers that also keep an in-memory `SessionHandle` mirror
/// the message via [`SessionHandle::push_message_in_memory`] AFTER the disk
/// write commits, so their local Vec stays consistent without double-writing.
///
/// Preserves the canonical migration path (legacy flat → per-user) inside
/// `SessionHandle::open`.
pub async fn persist_message_through_canonical_path(
    data_dir: &Path,
    key: &SessionKey,
    message: Message,
) -> Result<usize> {
    let lock = persist_lock_for(key);
    let mut guard = lock.lock().await;
    let mut handle = SessionHandle::open(data_dir, key);
    handle.delivery_only = true;
    // `_unlocked`: this function already holds the per-key persist lock and
    // the tokio mutex is not reentrant — calling the locking
    // `add_message_with_seq` here would deadlock.
    handle
        .add_message_with_seq_unlocked(message, &mut guard)
        .await
}

/// Idempotently persist ONE system note to a session through the canonical
/// per-key persist path, returning the durable message.
///
/// Semantics (PR #2283 follow-up): the existence check and the append run
/// inside the SAME `persist_lock_for` critical section as every other
/// canonical write, so two concurrent callers for the same `note_id` commit
/// exactly one row and both receive that row.
///
/// STRICT canonical read (this helper does NOT relax the legacy loader):
/// - the active file is read strictly (no size cap; segments are consulted
///   only for the idempotency scan);
/// - the first line must be a valid `SessionMeta` with a supported schema;
/// - every non-empty subsequent line must parse as a `Message` OR a
///   `SessionControlRecord` — an unparsable line, a missing trailing
///   newline on a non-empty final line, or an unreadable-but-existing file
///   are `Err` (fail-closed: never treated as "absent", never appended past
///   a corrupt tail);
/// - visibility follows rollback semantics: the note is "present" only if
///   `assemble_session_messages` (the same fold every reload uses) still
///   shows it — a rolled-back note is legitimately absent and is re-added.
///
/// On success returns the durable `Message` — the row this call appended,
/// or the pre-existing row with its ORIGINAL timestamp and content (the
/// note is never re-stamped with a fresh timestamp).
///
/// The id rides `client_message_id`; `role` is forced to `System` and
/// `thread_id` to `None` (no thread semantics implied).
pub async fn persist_system_note_once_through_canonical_path(
    data_dir: &Path,
    key: &SessionKey,
    note: Message,
    note_id: &str,
) -> Result<Message> {
    persist_system_note_with_epoch(data_dir, key, note, note_id, None).await
}

async fn persist_system_note_with_epoch(
    data_dir: &Path,
    key: &SessionKey,
    note: Message,
    note_id: &str,
    epoch: Option<lifecycle::Epoch>,
) -> Result<Message> {
    let lock = persist_lock_for(key);
    let mut guard = lock.lock().await;
    let mut handle = SessionHandle::open(data_dir, key);
    if let Some(epoch) = epoch {
        handle.epoch = epoch;
    } else {
        handle.delivery_only = true;
    }

    let canonical = handle.session_path();
    let file_meta = match std::fs::metadata(&canonical) {
        // Genuinely absent: a new session — the append below writes the
        // meta line itself. Only NotFound counts as absent; permission or
        // any other stat error is fail-closed (never "treated as absent").
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(eyre::eyre!(
                "session transcript stat failed ({}): {error}",
                canonical.display()
            ));
        }
        Ok(meta) => Some(meta),
    };
    // A zero-byte regular file can remain after creation but before the
    // metadata write; the canonical append initializes it on retry.
    if let Some(_meta) = file_meta.filter(|meta| !meta.is_file() || meta.len() != 0) {
        let bytes = std::fs::read(&canonical).map_err(|error| {
            eyre::eyre!(
                "session transcript exists but cannot be read ({}): {error}",
                canonical.display()
            )
        })?;
        let text = String::from_utf8(bytes.clone()).map_err(|error| {
            eyre::eyre!(
                "session transcript is not valid UTF-8 ({}): {error}",
                canonical.display()
            )
        })?;
        let mut lines = text.lines();
        let header = lines.next().ok_or_else(|| {
            eyre::eyre!(
                "session transcript is empty (no meta line): {}",
                canonical.display()
            )
        })?;
        let session_meta: SessionMeta = serde_json::from_str(header).map_err(|error| {
            eyre::eyre!(
                "session transcript meta line is invalid ({}): {error}",
                canonical.display()
            )
        })?;
        if session_meta.schema_version > CURRENT_SESSION_SCHEMA {
            return Err(eyre::eyre!(
                "session transcript schema {} is newer than supported {} ({}): refusing",
                session_meta.schema_version,
                CURRENT_SESSION_SCHEMA,
                canonical.display()
            ));
        }
        let body = lines.collect::<Vec<_>>();
        // Trailing newline: ANY non-empty file must end with one — a bare
        // meta line (or any final line) without it would make the append
        // concatenate the note JSON onto the last row. Only a genuinely
        // EMPTY (0-byte) file counts as new and is safe to append into.
        if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
            return Err(eyre::eyre!(
                "session transcript does not end with a newline ({}): refusing to append",
                canonical.display()
            ));
        }
        // Every non-empty post-meta line must parse as Message or control
        // record (strict — no skip-past-corruption). Errors carry the LINE
        // NUMBER, never the line content.
        let mut line_no = 1usize; // meta line is line 1
        for line in body.iter().filter(|l| !l.trim().is_empty()) {
            let parses = serde_json::from_str::<SessionControlRecord>(line).is_ok()
                || serde_json::from_str::<Message>(line).is_ok();
            if !parses {
                line_no += 1;
                return Err(eyre::eyre!(
                    "session transcript line {} is neither a Message nor a control record ({}): refusing",
                    line_no,
                    canonical.display()
                ));
            }
            line_no += 1;
        }
        // Visibility follows the same rollback-aware fold as every reload.
        for message in assemble_session_messages(body.iter().copied()) {
            if message.role == MessageRole::System
                && message.client_message_id.as_deref() == Some(note_id)
            {
                return Ok(message);
            }
        }
        // A note written before the file last rolled lives in a sealed
        // segment: check the whole history before appending a duplicate.
        if sealed_segment_count(&segments_dir(&canonical)) > 0
            && let Some(window) = load_session_window(&canonical, key, u64::MAX)
        {
            for message in fold_session_timeline(window.timeline) {
                if message.role == MessageRole::System
                    && message.client_message_id.as_deref() == Some(note_id)
                {
                    return Ok(message);
                }
            }
        }
    }

    // Absent (or no file yet): append through the same locked canonical
    // path, then return the durable row.
    let mut message = note;
    message.role = MessageRole::System;
    message.client_message_id = Some(note_id.to_owned());
    message.thread_id = None;
    handle
        .add_message_with_seq_unlocked(message.clone(), &mut guard)
        .await
        .map(|_| message)
}

/// Upsert a durable child-session contract through the canonical locked
/// path: per-key persist lock → FRESH open (latest disk state) → mutate →
/// rewrite, all inside one critical section.
///
/// Contract writes are whole-file read-modify-write cycles (`rewrite`
/// snapshots the in-memory session and renames over the file), so two
/// concurrent writers that each open their own handle both read the same
/// pre-state and the second rename silently erases the first's update.
/// This is the production-documented fanout race: two children terminating
/// together each stamp their terminal contract into the SHARED PARENT
/// session; the loser's contract reverts to pre-terminal and the task is
/// stuck un-Joined forever. Holding the per-key lock across open→rewrite
/// makes the cycle atomic per session key.
pub async fn upsert_child_contract_through_canonical_path(
    data_dir: &Path,
    key: &SessionKey,
    contract: ChildSessionContract,
) -> Result<bool> {
    let lock = persist_lock_for(key);
    let _guard = lock.lock().await;
    let mut handle = SessionHandle::try_open(data_dir, key)?;
    handle.upsert_child_contract_unlocked(contract).await
}

impl SessionHandle {
    /// Open or create a session handle for the given key.
    ///
    /// Uses per-user directory layout: `{data_dir}/users/{base_key}/sessions/{topic}.jsonl`.
    /// Falls back to the legacy flat layout for migration.
    pub fn open(data_dir: &Path, key: &SessionKey) -> Self {
        Self::open_with_budget(data_dir, key, session_load_budget_bytes())
    }

    /// Like [`Self::open`], but loads the WHOLE history regardless of the
    /// load budget. For callers that must see every message.
    pub fn open_full(data_dir: &Path, key: &SessionKey) -> Self {
        Self::open_with_budget(data_dir, key, u64::MAX)
    }

    fn open_with_budget(data_dir: &Path, key: &SessionKey, budget: u64) -> Self {
        let lifecycle = lifecycle::Guard::acquire(data_dir, key);
        let epoch = match &lifecycle {
            Ok(guard) => guard.epoch(),
            Err(error) => lifecycle::Epoch::failed(error),
        };
        let base_key = key.base_key();
        let encoded_base = Self::encode_path_component(base_key);
        let user_sessions_dir = data_dir.join("users").join(&encoded_base).join("sessions");
        let _ = std::fs::create_dir_all(&user_sessions_dir);

        let topic_filename = Self::topic_filename(key);
        let new_path = user_sessions_dir.join(&topic_filename);
        let marker_path = Self::migration_marker_path(&user_sessions_dir, key);
        let legacy_dir = data_dir.join("sessions");
        let legacy_path = SessionManager::session_path_static(&legacy_dir, key);

        // Migration state machine — three real cases:
        //   (A) marker present              -> migration is done; per-user is
        //                                      authoritative. Skip legacy load
        //                                      AND skip legacy delete (a stale
        //                                      legacy file is left in place so
        //                                      operator-level cleanup can find
        //                                      it; the per-user merge in
        //                                      `list_user_sessions` would still
        //                                      dedup if it surfaces).
        //   (B) per-user + legacy + no marker
        //                                   -> either an interrupted migration
        //                                      OR independent serve/child writes.
        //                                      Preserve both; shape is not proof
        //                                      that the flat rows were copied.
        //   (C) per-user only               -> normal read.
        //   (D) legacy only                 -> first-time migration: load,
        //                                      rewrite into per-user, remove
        //                                      legacy, write marker.
        //   (else)                          -> empty session.
        let session = if marker_path.exists() {
            // Case (A): marker says migration is done. The per-user file is
            // authoritative even if a stale legacy file co-exists.
            Self::load_from_file_with_budget(&new_path, key, budget)
        } else if session_file_present(&new_path) {
            // Both layouts may hold distinct committed rows. Only the
            // first-time migration below owns a copy it can remove under the
            // filesystem lock. Readers merge/deduplicate retained flat rows.
            Self::load_from_file_with_budget(&new_path, key, budget)
        } else if session_file_present(&legacy_path) {
            // Case (D): first-time migration. Persist into the per-user JSONL
            // BEFORE removing the legacy file so a subsequent incremental
            // `add_message_with_seq` (which only appends a single line) does
            // not silently drop the pre-migration messages.
            debug!(key = %key, "migrating session from legacy flat layout");
            // The migration rewrites the whole transcript into the per-user
            // file, so it must hold all of it.
            let session = Self::load_from_file_with_budget(&legacy_path, key, u64::MAX);
            if let Some(loaded) = session.as_ref() {
                let migration = (|| -> Result<()> {
                    let lifecycle = lifecycle
                        .as_ref()
                        .map_err(|error| eyre::eyre!("lock session migration: {error:#}"))?;
                    lifecycle.check_live(&epoch)?;
                    Self::rewrite_blocking(&new_path, loaded)
                })();
                if let Err(error) = migration {
                    warn!(
                        key = %key,
                        path = %new_path.display(),
                        error = %error,
                        "failed to materialize legacy session into per-user layout; \
                         leaving legacy file in place"
                    );
                    return Self {
                        sessions_dir: user_sessions_dir,
                        session: loaded.clone(),
                        observer_root: data_dir.to_owned(),
                        epoch,
                        delivery_only: false,
                    };
                }
                // The whole legacy history now lives in the per-user file,
                // sealed legacy segments included: remove them with it, or a
                // merge across both layouts would read those rows twice.
                if std::fs::remove_file(&legacy_path).is_ok() {
                    // Migration has committed; cleanup failure cannot undo it.
                    if let Err(error) = remove_segments(&legacy_path) {
                        warn!(%key, %error, "failed to clean up migrated session segments");
                    }
                    let _ = std::fs::write(&marker_path, b"migrated-from-flat\n");
                }
            }
            session
        } else {
            None
        }
        .unwrap_or_else(|| Session::new(key.clone()));

        Self {
            sessions_dir: user_sessions_dir,
            session,
            observer_root: data_dir.to_owned(),
            epoch,
            delivery_only: false,
        }
    }

    /// Path of the per-key migration marker written after a successful
    /// rewrite + legacy-remove pair. Used by [`Self::open`] to detect a
    /// completed migration on subsequent opens (so a stale legacy file —
    /// e.g. from a remove_file failure on a prior boot — does not cause
    /// double-history reads).
    fn migration_marker_path(user_sessions_dir: &Path, key: &SessionKey) -> PathBuf {
        let topic = key.topic().unwrap_or("default");
        let encoded = encode_path_component(topic);
        user_sessions_dir.join(format!(".migrated.{encoded}"))
    }

    /// Check whether a session file exists in either the per-user or legacy layout.
    pub fn session_exists(data_dir: &Path, key: &SessionKey) -> bool {
        let base_key = key.base_key();
        let encoded_base = Self::encode_path_component(base_key);
        let topic = key.topic().unwrap_or("default");
        let encoded_topic = Self::encode_path_component(topic);

        let per_user_path = data_dir
            .join("users")
            .join(&encoded_base)
            .join("sessions")
            .join(format!("{encoded_topic}.jsonl"));
        if per_user_path.exists() {
            return true;
        }

        let legacy_path = SessionManager::session_path_static(&data_dir.join("sessions"), key);
        legacy_path.exists()
    }

    /// Seed a child session from a parent session if the child does not already exist.
    ///
    /// Copies the parent's most recent `copy_messages` messages into the child
    /// when the child is empty, repairs a missing parent linkage on existing
    /// child sessions, and persists the result. Existing child history is never
    /// overwritten.
    pub async fn fork_from_parent_if_missing(
        data_dir: &Path,
        parent_key: &SessionKey,
        child_key: &SessionKey,
        copy_messages: usize,
    ) -> Result<()> {
        let (parent_history, parent_grants, parent_inherited_ids) = {
            let parent_lock = persist_lock_for(parent_key);
            let _parent_guard = parent_lock.lock().await;
            let parent = Self::try_open(data_dir, parent_key)?;
            (
                parent.get_history(copy_messages).to_vec(),
                parent.session.fork_inherited_media.clone(),
                parent.session.fork_inherited_row_ids.clone(),
            )
        };

        let child_lock = persist_lock_for(child_key);
        let _child_guard = child_lock.lock().await;
        let mut child = Self::try_open(data_dir, child_key)?;
        if child
            .session
            .parent_key
            .as_ref()
            .is_some_and(|existing| existing != parent_key)
        {
            record_child_session_fork("skipped_existing");
            return Ok(());
        }

        let mut changed = false;
        let mut seeded_history = false;

        if child.session.parent_key.is_none() {
            child.session.parent_key = Some(parent_key.clone());
            changed = true;
        }
        if child.session.messages.is_empty() {
            child.session.fork_inherited_row_ids = inherited_row_ids(&parent_history);
            child.session.fork_inherited_media = inherited_media_grants(
                parent_key,
                &parent_grants,
                &parent_inherited_ids.iter().map(String::as_str).collect(),
                &parent_history,
            );
            child.session.messages = parent_history;
            changed = true;
            seeded_history = true;
        }
        if !changed {
            record_child_session_fork("skipped_existing");
            return Ok(());
        }

        child.session.updated_at = Utc::now();
        child.rewrite_unlocked().await?;
        record_child_session_fork(if seeded_history {
            "seeded"
        } else {
            "linked_existing"
        });
        Ok(())
    }

    /// Encode a path component (base key) for safe directory names.
    fn encode_path_component(s: &str) -> String {
        encode_path_component(s)
    }

    /// Get the JSONL filename for a session key's topic.
    /// Default session → `default.jsonl`, topic → `{topic}.jsonl`.
    fn topic_filename(key: &SessionKey) -> String {
        let topic = key.topic().unwrap_or("default");
        let encoded = Self::encode_path_component(topic);
        format!("{encoded}.jsonl")
    }

    /// Reject work queued on a handle from before a successful deletion.
    /// A freshly opened handle may admit a new user turn on the new generation.
    pub async fn check_incarnation(&self) -> Result<()> {
        let root = self.observer_root.clone();
        let key = self.session.key.clone();
        let epoch = self.epoch.clone();
        tokio::task::spawn_blocking(move || {
            lifecycle::Guard::acquire(&root, &key)?.check_epoch(&epoch)
        })
        .await
        .wrap_err("join session incarnation check")?
    }

    /// The session key.
    pub fn key(&self) -> &SessionKey {
        &self.session.key
    }

    /// Immutable access to the session.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Mutable access to the session.
    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    /// Returns `true` when this session has a recorded parent (i.e. a
    /// background/child session forked from a top-level chat). Used by the
    /// session actor (M8.6 fix-first item 3) to distinguish top-level
    /// resume refusals (start fresh) from child resume refusals (mark task
    /// failed).
    pub fn is_child_session(&self) -> bool {
        self.session.parent_key.is_some()
    }

    /// Drop all in-memory messages without persisting. Used by the session
    /// actor (M8.6 fix-first item 3) on a top-level worktree-missing
    /// refusal: the unsafe transcript must not flow into the first LLM
    /// call. Caller is expected to follow up with a fresh
    /// [`Self::rewrite`] if it wants the empty state to survive on disk.
    pub fn clear_messages_for_unsafe_resume(&mut self) {
        self.session.messages.clear();
    }

    /// Get the most recent N messages from history.
    pub fn get_history(&self, max: usize) -> &[Message] {
        self.session.get_history(max)
    }

    /// Get or initialize the session (always returns a reference).
    pub fn get_or_create(&mut self) -> &mut Session {
        &mut self.session
    }

    /// Sanitize the loaded transcript via [`crate::ResumePolicy`] (M8.6).
    ///
    /// Runs the four filter passes described in `resume_policy`, replaces
    /// `self.session.messages` with the sanitized list, and returns the
    /// typed report so callers can log it or forward it to a harness event
    /// sink. A missing worktree is reported via
    /// [`crate::SanitizeError::WorktreeMissing`] — the session's in-memory
    /// messages are NOT mutated in that case so callers retain the
    /// original transcript for operator inspection.
    ///
    /// NOTE: this does not persist the sanitized transcript to disk. Call
    /// [`Self::rewrite`] afterward if the caller wants the sanitized
    /// version to survive a subsequent reload.
    pub fn sanitize_loaded_messages(
        &mut self,
        retry_state: Option<&dyn crate::RetryStateView>,
        workspace_root: Option<&Path>,
    ) -> Result<
        (
            crate::SessionSanitizeReport,
            Vec<crate::ReplacementStateRef>,
        ),
        crate::SanitizeError,
    > {
        // Clone so we can restore the original on the worktree-missing
        // path without a partial-move hazard.
        let messages = self.session.messages.clone();
        match crate::ResumePolicy::sanitize(messages, retry_state, workspace_root) {
            Ok(outcome) => {
                self.session.messages = outcome.messages;
                Ok((outcome.report, outcome.content_replacements))
            }
            Err(error) => {
                let crate::SanitizeError::WorktreeMissing { report, .. } = &error;
                warn!(
                    key = %self.session.key,
                    report = %report,
                    "resume sanitize refused: worktree missing"
                );
                Err(error)
            }
        }
    }

    /// Add a message to the session and persist it.
    pub async fn add_message(&mut self, message: Message) -> Result<()> {
        // Since #2987 the canonical writer resolves the seq pre-append and
        // fails closed, so an Err here always means NOT committed — forward
        // it verbatim instead of guessing.
        self.add_message_with_seq(message).await.map(|_| ())
    }

    /// Add a message to the session, persist it, and return its committed sequence.
    ///
    /// Serialises on the per-key persist lock (see [`persist_lock_for`]) so a
    /// concurrent writer on the same key — another `SessionHandle`, the
    /// canonical [`persist_message_through_canonical_path`] helper, or a
    /// rewrite — cannot interleave between the disk append and the seq
    /// derivation. The lock is NOT reentrant: a caller that already holds it
    /// (the canonical helper) must use
    /// [`Self::add_message_with_seq_unlocked`] instead.
    pub async fn add_message_with_seq(&mut self, message: Message) -> Result<usize> {
        let lock = persist_lock_for(&self.session.key);
        let mut guard = lock.lock().await;
        self.add_message_with_seq_unlocked(message, &mut guard)
            .await
    }

    /// Resolve the next visible sequence while the caller holds the per-key
    /// lock. A matching shared watermark is authoritative; any detected file
    /// change falls back to the same rollback-aware disk read as before.
    async fn next_committed_seq(&self, persist_state: &PersistState) -> Result<usize> {
        let path = self.session_path();
        let key = self.session.key.clone();
        let cached = persist_state.watermark.clone();
        tokio::task::spawn_blocking(move || {
            let recover = || {
                if sealed_segment_count(&segments_dir(&path)) == 0 {
                    return Ok(0);
                }
                visible_len_after_interrupted_seal(&path, &key)
            };
            match ActiveFileFingerprint::capture(&path) {
                Ok(current) => {
                    if current.len == 0 {
                        return recover();
                    }
                    if let Some(cached) = cached
                        && cached.fingerprint == current
                    {
                        return Ok(cached.next_seq);
                    }
                    visible_len_from_active(&path, &key)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => recover(),
                Err(error) => Err(eyre::eyre!(
                    "could not stat active session file {} before committed seq assignment: {error}",
                    path.display()
                )),
            }
        })
        .await
        .map_err(|error| eyre::eyre!("spawn_blocking join error: {error}"))?
    }

    /// Append + seq derivation without taking the persist lock — the caller
    /// must already hold it (see [`persist_message_through_canonical_path`]).
    async fn add_message_with_seq_unlocked(
        &mut self,
        mut message: Message,
        persist_state: &mut PersistState,
    ) -> Result<usize> {
        // Auto-derive title from first user message before persistence so the
        // first append_to_disk includes the title in the JSONL meta line.
        // Manual titles set via update_title elsewhere are preserved.
        if matches!(message.role, MessageRole::User)
            && !is_peer_message_record(&message)
            && !self.session.title_manual
            && self.session.title.is_none()
        {
            let derived = derive_title_from_message(&message.content);
            if !derived.is_empty() {
                self.session.title = Some(derived);
            }
        }

        // The canonical writer must refresh a first-open metadata record too;
        // append_row_rolling quite correctly leaves an existing meta line
        // untouched on ordinary appends.
        if session_file_is_metadata_only(&self.session_path(), &self.session) {
            self.session.updated_at = Utc::now();
            self.rewrite_unlocked().await?;
        }

        // Stamp `thread_id` for the new path (M8.10 PR #1). Caller-supplied
        // values are preserved; `None` triggers derivation against the
        // current in-memory log so the persisted line carries the field
        // and the in-memory copy matches without a reload.
        //
        // PR F (M8.10): fail-closed for Assistant/Tool. See the matching
        // comment in [`SessionManager::add_message_with_seq`].
        if message.thread_id.is_none() {
            match derive_thread_id_for_new_write(&message, &self.session.messages) {
                Ok(tid) => message.thread_id = tid,
                Err(error) => {
                    record_session_persist("rejected_unbound_assistant");
                    return Err(error);
                }
            }
        }

        // UPCR-2026-012: write to disk BEFORE the in-memory push so any
        // append failure leaves disk and RAM in lockstep. Previously the
        // push happened first, which
        // would leave a row in `Session::messages` that never reached
        // disk on failure — and the observer would have fired for it.
        let next_seq = match self.next_committed_seq(persist_state).await {
            Ok(next_seq) => next_seq,
            Err(error) => {
                record_session_persist("failed");
                return Err(error);
            }
        };
        let (rolled, fingerprint) = match self.append_to_disk(&message, next_seq).await {
            Ok(outcome) => outcome,
            Err(error) => {
                record_session_persist("failed");
                return Err(error);
            }
        };
        if rolled {
            self.session.sealed_segments += 1;
            self.session.loaded_sealed += 1;
        }
        self.session.messages.push(message.clone());
        self.session.updated_at = Utc::now();
        record_session_persist("committed");
        // The caller holds the per-key persist lock, so the seq resolved
        // before append is exactly this row's committed seq. Record the new
        // shared high-watermark with the post-append file identity; the next
        // handle can then advance it without reparsing the active JSONL.
        // If post-commit metadata cannot be read, leave no watermark: this
        // call still returns the already-committed seq, and the next append
        // must establish a fresh one from disk before writing.
        persist_state.watermark = fingerprint.map(|fingerprint| CommittedWatermark {
            next_seq: next_seq.saturating_add(1),
            fingerprint,
        });
        persist_watermark_checkpoint(&self.session.key, persist_state.watermark.clone());
        let committed_seq = next_seq;
        // Post-commit observer fan-out: fires AFTER the disk write
        // returned Ok AND after the in-memory mirror was updated. A
        // commit failure (`append_to_disk` Err) returns above without
        // firing, satisfying the "MUST NOT emit on commit failure"
        // invariant.
        notify_message_commit(
            &self.observer_root,
            &self.session.key,
            &message,
            committed_seq,
        );
        Ok(committed_seq)
    }

    /// Append a message to the in-memory transcript only — no disk I/O.
    ///
    /// Used by callers that funneled the persist through
    /// [`persist_message_through_canonical_path`] and now need to keep the
    /// per-actor handle's in-memory `messages` consistent with disk WITHOUT
    /// double-writing (the canonical helper already wrote the JSONL line).
    pub fn push_message_in_memory(&mut self, message: Message) {
        self.session.messages.push(message);
        self.session.updated_at = Utc::now();
    }

    /// Insert or update a durable child-session contract and persist it.
    ///
    /// Serialises on the per-key persist lock (see [`persist_lock_for`]).
    /// NOTE: the lock covers mutate→rewrite only; this handle's in-memory
    /// state was snapshotted at open time, so a handle opened BEFORE a
    /// concurrent writer committed will still rewrite from that stale
    /// snapshot. Callers racing other writers must use
    /// [`upsert_child_contract_through_canonical_path`], which holds the
    /// lock across the fresh open as well.
    pub async fn upsert_child_contract(&mut self, contract: ChildSessionContract) -> Result<bool> {
        let lock = persist_lock_for(&self.session.key);
        let _guard = lock.lock().await;
        self.upsert_child_contract_unlocked(contract).await
    }

    /// Mutate + rewrite without taking the persist lock — the caller must
    /// already hold it (see [`upsert_child_contract_through_canonical_path`]).
    async fn upsert_child_contract_unlocked(
        &mut self,
        contract: ChildSessionContract,
    ) -> Result<bool> {
        let existed = self.session.upsert_child_contract(contract);
        self.session.updated_at = Utc::now();
        self.rewrite_unlocked().await?;
        Ok(existed)
    }

    /// Persist an idempotent unthreaded note on this handle's incarnation.
    pub async fn persist_system_note_once(&self, note: Message, note_id: &str) -> Result<Message> {
        persist_system_note_with_epoch(
            &self.observer_root,
            &self.session.key,
            note,
            note_id,
            Some(self.epoch.clone()),
        )
        .await
    }

    /// Sort messages by timestamp (for speculative overflow ordering).
    pub fn sort_by_timestamp(&mut self) {
        self.session.sort_by_timestamp();
    }

    /// Rewrite the session to disk (atomic write-then-rename).
    ///
    /// Serialises on the per-key persist lock so a whole-file rewrite cannot
    /// interleave with the canonical locked append path
    /// ([`persist_message_through_canonical_path`]) — an append committed
    /// between an unlocked rewrite's snapshot and its rename was silently
    /// erased by the rename.
    pub async fn rewrite(&self) -> Result<()> {
        let lock = persist_lock_for(&self.session.key);
        let _guard = lock.lock().await;
        self.rewrite_unlocked().await
    }

    /// Snapshot-and-rename without taking the persist lock — the caller
    /// must already hold it.
    async fn rewrite_unlocked(&self) -> Result<()> {
        let meta = SessionMeta {
            schema_version: CURRENT_SESSION_SCHEMA,
            session_key: self.session.key.0.clone(),
            parent_key: self.session.parent_key.as_ref().map(|k| k.0.clone()),
            topic: self.session.topic.clone(),
            summary: self.session.summary.clone(),
            title: self.session.title.clone(),
            title_manual: self.session.title_manual,
            child_contracts: self.session.child_contracts.clone(),
            work_mode: self.session.work_mode.clone(),
            fork_inherited_media: self.session.fork_inherited_media.clone(),
            fork_inherited_row_ids: self.session.fork_inherited_row_ids.clone(),
            created_at: self.session.created_at,
            updated_at: self.session.updated_at,
            // Set by `rewrite_active_from_window` from the session's window.
            sealed_segments: 0,
            base_seq: 0,
        };
        let msg_count = self.session.messages.len();
        let path = self.session_path();
        let key_display = self.session.key.to_string();
        let snapshot = self.session.clone();

        let root = self.observer_root.clone();
        let epoch = self.epoch.clone();
        let rewrite_result = tokio::task::spawn_blocking(move || {
            let lifecycle = lifecycle::Guard::acquire(&root, &snapshot.key)?;
            lifecycle.check_live(&epoch)?;
            rewrite_active_from_window(&path, &snapshot, meta).map(|_| ())
        })
        .await
        .map_err(|e| eyre::eyre!("spawn_blocking join error: {e}"))?;
        if let Err(error) = rewrite_result {
            record_session_rewrite("failed");
            return Err(error);
        }

        debug!(key = %key_display, messages = msg_count, "Rewrote session to disk");
        record_session_rewrite("committed");
        Ok(())
    }

    /// Path for the append-only background task ledger sidecar.
    pub fn task_state_path(&self) -> PathBuf {
        self.session_path().with_extension("tasks.jsonl")
    }

    /// Clear the session (in-memory and on disk). A session created in a
    /// work mode is rewritten as an empty record in that mode before this
    /// returns, so a restart still finds a chat.
    pub async fn clear(&mut self) -> Result<()> {
        let path = self.session_path();
        let key = self.session.key.clone();
        let root = self.observer_root.clone();
        let epoch = self.epoch.clone();
        let mut cleared = Session::new(key.clone());
        cleared.work_mode = self.session.work_mode.clone();
        let record = cleared.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let lifecycle = lifecycle::Guard::acquire(&root, &key)?;
            lifecycle.check_live(&epoch)?;
            remove_segments(&path)?;
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            match std::fs::remove_file(first_open_marker_path(&path)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            if record.work_mode.is_some() {
                std::fs::write(first_open_marker_path(&path), b"session/open\n")?;
                Self::rewrite_blocking(&path, &record)?;
            }
            Ok(())
        })
        .await
        .wrap_err("join session reset")??;
        self.session = cleared;
        Ok(())
    }

    fn session_path(&self) -> PathBuf {
        self.sessions_dir
            .join(Self::topic_filename(&self.session.key))
    }

    /// Synchronously rewrite a session JSONL at `path` from an in-memory
    /// `Session`. Used by the migration path in [`Self::open`] where the
    /// caller is not yet inside an async context. Atomic write-then-rename.
    ///
    /// Cleans up the tmp file if the write or rename fails so a partial
    /// migration does not leak `<path>.<pid>-<seq>.tmp` files on disk.
    /// Records the same `octos_session_rewrite_total` metric as the async
    /// `rewrite()` so operators see a unified rewrite count regardless of
    /// the originating call path.
    fn rewrite_blocking(path: &Path, session: &Session) -> Result<()> {
        let result = Self::rewrite_blocking_inner(path, session);
        match &result {
            Ok(()) => record_session_rewrite("committed"),
            Err(_) => record_session_rewrite("failed"),
        }
        result
    }

    fn rewrite_blocking_inner(path: &Path, session: &Session) -> Result<()> {
        let meta = SessionMeta {
            schema_version: CURRENT_SESSION_SCHEMA,
            session_key: session.key.0.clone(),
            parent_key: session.parent_key.as_ref().map(|k| k.0.clone()),
            topic: session.topic.clone(),
            summary: session.summary.clone(),
            title: session.title.clone(),
            title_manual: session.title_manual,
            child_contracts: session.child_contracts.clone(),
            work_mode: session.work_mode.clone(),
            fork_inherited_media: session.fork_inherited_media.clone(),
            fork_inherited_row_ids: session.fork_inherited_row_ids.clone(),
            created_at: session.created_at,
            updated_at: session.updated_at,
            sealed_segments: 0,
            base_seq: 0,
        };
        rewrite_active_from_window(path, session, meta).map(|_| ())
    }

    /// Append a single message to the active JSONL file, sealing it into a
    /// segment first when it has reached the segment size. `next_seq` is the
    /// seq the row receives (see [`append_row_rolling`]).
    async fn append_to_disk(
        &self,
        message: &Message,
        next_seq: usize,
    ) -> Result<(bool, Option<ActiveFileFingerprint>)> {
        let path = self.session_path();
        let parent_key = self.session.parent_key.as_ref().map(|k| k.0.clone());
        let topic = self.session.topic.clone();
        let summary = self.session.summary.clone();
        let title = self.session.title.clone();
        let title_manual = self.session.title_manual;
        let child_contracts = self.session.child_contracts.clone();
        let fork_inherited_media = self.session.fork_inherited_media.clone();
        let fork_inherited_row_ids = self.session.fork_inherited_row_ids.clone();
        let work_mode = self.session.work_mode.clone();
        let key_str = self.session.key.0.clone();
        let msg_json = serde_json::to_string(message)?;

        let root = self.observer_root.clone();
        let epoch = self.epoch.clone();
        let admit_user = !self.delivery_only;
        let message = message.clone();
        tokio::task::spawn_blocking(move || {
            let mut lifecycle = lifecycle::Guard::acquire(&root, &SessionKey(key_str.clone()))?;
            lifecycle.check_message(&epoch, &message, admit_user, admit_user)?;
            let meta_for = |sealed_segments: u32, base_seq: usize| SessionMeta {
                schema_version: CURRENT_SESSION_SCHEMA,
                session_key: key_str.clone(),
                parent_key,
                topic,
                summary,
                title,
                title_manual,
                child_contracts,
                work_mode,
                fork_inherited_media,
                fork_inherited_row_ids,
                created_at: Utc::now(),
                updated_at: Utc::now(),
                sealed_segments,
                base_seq,
            };
            let rolled = append_row_rolling(&path, &key_str, next_seq, meta_for, &msg_json)?;
            lifecycle.committed(&message)?;
            let fingerprint = match ActiveFileFingerprint::capture(&path) {
                Ok(fingerprint) => Some(fingerprint),
                Err(error) => {
                    warn!(path = %path.display(), %error, "committed session watermark unavailable; the next append will reread");
                    None
                }
            };
            Ok((rolled, fingerprint))
        })
        .await
        .map_err(|e| eyre::eyre!("spawn_blocking join error: {e}"))?
    }

    /// Load the active file at `path` plus as many of its sealed segments as
    /// fit in `budget` (see [`load_session_window`]), replaying rollback
    /// markers at their log position so a rewind survives a reload.
    fn load_from_file_with_budget(path: &Path, key: &SessionKey, budget: u64) -> Option<Session> {
        let SessionWindow {
            meta,
            timeline,
            base_seq,
            sealed_segments,
            loaded_sealed,
        } = load_session_window(path, key, budget)?;
        let messages = fold_session_timeline(timeline);
        debug!(key = %key, messages = messages.len(), base_seq, "Loaded session from disk");
        Some(Session {
            key: key.clone(),
            parent_key: meta.parent_key.map(SessionKey),
            topic: meta.topic,
            summary: meta.summary,
            title: meta.title,
            title_manual: meta.title_manual,
            child_contracts: meta.child_contracts,
            work_mode: meta.work_mode,
            fork_inherited_media: meta.fork_inherited_media.clone(),
            fork_inherited_row_ids: meta.fork_inherited_row_ids.clone(),
            messages,
            base_seq,
            sealed_segments,
            loaded_sealed,
            created_at: meta.created_at,
            updated_at: meta.updated_at,
        })
    }
}

/// Entry describing a session for listing purposes.
#[derive(Debug, Clone)]
pub struct SessionListEntry {
    /// Topic name (None = default session).
    pub topic: Option<String>,
    /// Number of messages in the session.
    pub message_count: usize,
    /// Last updated timestamp.
    pub updated_at: DateTime<Utc>,
    /// Short summary of the session.
    pub summary: Option<String>,
    /// Display title (derived from first user message or set manually).
    pub title: Option<String>,
}

impl SessionManager {
    /// List all sessions belonging to a specific chat (base key without topic).
    ///
    /// Scans the sessions directory for files matching the base key or base key + topic suffix.
    /// Returns entries sorted by updated_at descending (most recent first).
    pub fn list_sessions_for_chat(&self, base_key: &str) -> Vec<SessionListEntry> {
        let mut entries = Vec::new();
        let Ok(dir) = std::fs::read_dir(&self.sessions_dir) else {
            return entries;
        };

        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|n| n.to_str()) else {
                continue;
            };

            let decoded = Self::decode_filename(name);

            // Check if this session belongs to the given base key
            let session_base = decoded.split('#').next().unwrap_or(&decoded);
            if session_base != base_key {
                continue;
            }

            let Some(meta) = read_session_meta(&path) else {
                continue;
            };
            let message_count = listing_message_count(&path);
            let topic = decoded.split_once('#').map(|(_, t)| t.to_string());

            entries.push(SessionListEntry {
                topic,
                message_count,
                updated_at: meta.updated_at,
                summary: meta.summary,
                title: meta.title,
            });
        }

        entries.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));
        entries
    }

    /// Update the summary field for a session (rewrites metadata line).
    pub async fn update_summary(&mut self, key: &SessionKey, summary: String) -> Result<()> {
        let session = self.get_or_create(key).await;
        session.summary = Some(summary);
        self.rewrite(key).await
    }

    /// List sessions for a chat, merging per-user and legacy flat layouts.
    ///
    /// Scans `{data_dir}/users/{base_key}/sessions/` for JSONL files and
    /// also includes any sessions from the legacy flat `{data_dir}/sessions/`
    /// directory that aren't already present in the per-user layout.
    pub fn list_user_sessions(&self, base_key: &str) -> Vec<SessionListEntry> {
        let encoded_base = SessionHandle::encode_path_component(base_key);
        let user_sessions_dir = self
            .sessions_dir
            .parent()
            .unwrap_or(&self.sessions_dir)
            .join("users")
            .join(&encoded_base)
            .join("sessions");

        let mut entries = if user_sessions_dir.is_dir() {
            Self::scan_sessions_dir(&user_sessions_dir)
        } else {
            Vec::new()
        };

        // Merge legacy flat layout sessions that don't exist in per-user dir
        let legacy = self.list_sessions_for_chat(base_key);
        let existing_topics: std::collections::HashSet<Option<String>> =
            entries.iter().map(|e| e.topic.clone()).collect();
        for entry in legacy {
            if !existing_topics.contains(&entry.topic) {
                entries.push(entry);
            }
        }

        entries.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));
        entries
    }

    /// Scan a sessions directory and return entries sorted by updated_at descending.
    fn scan_sessions_dir(dir: &Path) -> Vec<SessionListEntry> {
        let mut entries = Vec::new();
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return entries;
        };

        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|n| n.to_str()) else {
                continue;
            };

            let Some(meta) = read_session_meta(&path) else {
                continue;
            };
            let message_count = listing_message_count(&path);
            let topic = if name == "default" {
                None
            } else {
                Some(Self::decode_filename(name))
            };

            entries.push(SessionListEntry {
                topic,
                message_count,
                updated_at: meta.updated_at,
                summary: meta.summary,
                title: meta.title,
            });
        }

        entries.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));
        entries
    }
}

/// Tracks which topic is active per chat, enabling multi-session switching.
///
/// Persisted as JSON in `data_dir/active_sessions.json`.
pub struct ActiveSessionStore {
    path: PathBuf,
    /// base_key → active topic (empty string = default session)
    active: std::collections::HashMap<String, String>,
    /// base_key → previous topic (for /back command)
    previous: std::collections::HashMap<String, String>,
}

impl ActiveSessionStore {
    /// Open or create the active session store.
    pub fn open(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("active_sessions.json");
        let (active, previous) = if path.exists() {
            let data = std::fs::read_to_string(&path)?;
            // #2013: a corrupt store must never silently become an empty one
            // — the store is not read-only, so the next `save` would persist
            // the empty-plus-one store OVER the file and destroy every chat's
            // active topic and `/back` target permanently. Quarantine the
            // bytes aside (loudly) and start empty instead; the operator can
            // recover the mappings from the preserved file. Twin of #2005
            // (cron store).
            let stored: StoredActiveSessions = match serde_json::from_str(&data) {
                Ok(stored) => stored,
                Err(error) => {
                    tracing::error!(
                        path = %path.display(),
                        %error,
                        bytes = data.len(),
                        "active session store is corrupt; quarantining it and starting \
                         with no active topics. Existing topic mappings will not apply \
                         until this is resolved.",
                    );
                    quarantine_active_session_store(&path);
                    StoredActiveSessions::default()
                }
            };
            (stored.active, stored.previous)
        } else {
            (Default::default(), Default::default())
        };
        Ok(Self {
            path,
            active,
            previous,
        })
    }

    /// Resolve the full SessionKey for a base key, applying the active topic.
    pub fn resolve_session_key(&self, base_key: &str) -> SessionKey {
        let topic = self.active.get(base_key).map(|s| s.as_str()).unwrap_or("");
        if topic.is_empty() {
            SessionKey(base_key.to_string())
        } else {
            SessionKey(format!("{base_key}#{topic}"))
        }
    }

    /// Get the active topic for a base key (empty string = default).
    pub fn get_active_topic(&self, base_key: &str) -> &str {
        self.active.get(base_key).map(|s| s.as_str()).unwrap_or("")
    }

    /// Switch to a new topic. Records the previous topic for /back.
    pub fn switch_to(&mut self, base_key: &str, topic: &str) -> Result<()> {
        let prev = self.active.get(base_key).cloned().unwrap_or_default();
        self.previous.insert(base_key.to_string(), prev);
        self.active.insert(base_key.to_string(), topic.to_string());
        self.save()
    }

    /// Switch back to the previous topic. Returns the topic switched to.
    pub fn go_back(&mut self, base_key: &str) -> Result<Option<String>> {
        let prev = self.previous.remove(base_key);
        if let Some(ref topic) = prev {
            let current = self.active.get(base_key).cloned().unwrap_or_default();
            self.previous.insert(base_key.to_string(), current);
            self.active.insert(base_key.to_string(), topic.clone());
            self.save()?;
        }
        Ok(prev)
    }

    /// Remove tracking for a topic (e.g. when deleted).
    /// If the deleted topic was active, switches to default.
    pub fn remove_topic(&mut self, base_key: &str, topic: &str) -> Result<()> {
        if self.get_active_topic(base_key) == topic {
            self.active.insert(base_key.to_string(), String::new());
        }
        if self.previous.get(base_key).map(|s| s.as_str()) == Some(topic) {
            self.previous.remove(base_key);
        }
        self.save()
    }

    fn save(&self) -> Result<()> {
        let stored = StoredActiveSessions {
            active: self.active.clone(),
            previous: self.previous.clone(),
        };
        let json = serde_json::to_string_pretty(&stored)?;

        // Atomic write-then-rename. #2013: the temp name must be UNIQUE —
        // two processes sharing a data dir racing one fixed `.tmp` path would
        // both write it and race the rename, one clobbering the other's
        // store (the same hazard `rewrite_tmp_path` documents for session
        // JSONL). fsync the temp file BEFORE the rename and the directory
        // AFTER: the rename was already atomic, but not DURABLE — a hard
        // power loss could leave a zero-length/truncated
        // `active_sessions.json`, exactly the input the corrupt-store branch
        // in `open` then has to quarantine. Mirrors `write_cron_json_atomic`
        // (#2005).
        let tmp = self.path.with_extension(format!(
            "json.{}-{}.tmp",
            std::process::id(),
            ACTIVE_SESSIONS_TMP_SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        if let Err(error) = write_and_sync(&tmp, &json) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error.wrap_err("failed to write active session store temp"));
        }
        if let Err(error) = std::fs::rename(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(eyre::Report::new(error).wrap_err("failed to rename active session store"));
        }
        if let Some(dir) = self.path.parent() {
            fsync_dir(dir);
        }
        Ok(())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoredActiveSessions {
    #[serde(default)]
    active: std::collections::HashMap<String, String>,
    #[serde(default)]
    previous: std::collections::HashMap<String, String>,
}

/// Per-process counter for unique active-session-store temp-file names
/// (same collision argument as `REWRITE_TMP_COUNTER` above, for the
/// `active_sessions.json` rewrite in `ActiveSessionStore::save`).
static ACTIVE_SESSIONS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Move a corrupt active-session store aside so the next save cannot
/// overwrite it. Best-effort: if the rename fails we have still logged the
/// corruption, and leaving the file in place is no worse than the pre-#2013
/// behaviour.
fn quarantine_active_session_store(path: &Path) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let quarantined = path.with_extension(format!("corrupt-{stamp}"));
    match std::fs::rename(path, &quarantined) {
        Ok(()) => tracing::error!(
            quarantined = %quarantined.display(),
            "corrupt active session store preserved here — recover topic mappings from it",
        ),
        Err(error) => tracing::error!(
            path = %path.display(),
            %error,
            "could not quarantine the corrupt active session store",
        ),
    }
}

/// Write `json` to `path` and fsync the FILE before it is renamed into place.
fn write_and_sync(path: &Path, json: &str) -> Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::File::create(path)?;
    file.write_all(json.as_bytes())?;
    // `flush()` on a std File is a no-op (no userspace buffer) — `sync_all` is
    // what actually gets the bytes to stable storage.
    file.sync_all()?;
    Ok(())
}

/// fsync a directory so a rename into it is durable. Best-effort: on non-Unix
/// std cannot open a directory for syncing, so the rename there is only as
/// durable as the filesystem makes it (it stays atomic either way).
fn fsync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(handle) = std::fs::File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

/// Validate a topic name. Returns Err with a message if invalid.
///
/// Rejects the literal `"default"` because the per-user storage layout
/// uses `default.jsonl` as the no-topic filename — a user-named `"default"`
/// topic would silently collide with the topic-less mapping.
pub fn validate_topic_name(topic: &str) -> std::result::Result<(), &'static str> {
    if topic.is_empty() {
        return Err("topic name cannot be empty");
    }
    if topic.len() > 50 {
        return Err("topic name too long (max 50 characters)");
    }
    if topic.contains('#') || topic.contains(':') || topic.contains('/') {
        return Err("topic name cannot contain #, :, or /");
    }
    if topic.chars().any(|c| c.is_control()) {
        return Err("topic name cannot contain control characters");
    }
    if topic.eq_ignore_ascii_case("default") {
        return Err("topic name 'default' is reserved (used as the no-topic filename in storage)");
    }
    Ok(())
}

#[path = "session_strict.rs"]
mod strict;
