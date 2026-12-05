//! Session summaries for listing a store without opening a writer.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use octos_core::{Message, MessageRole};
use octos_ui_protocol::ui_protocol::SessionForkOrigin;

use super::{
    SessionManager, StoredForkOrigin, assemble_session_messages, content_display_text,
    is_peer_message_record, read_session_meta,
};

/// One row of the title/recency session listing:
/// `(session_key, message_count, title, updated_at, last_prompt, work_mode)`.
/// `title` and `updated_at` are `None` for legacy files that pre-date those meta
/// fields (with `updated_at` falling back to the JSONL mtime when available);
/// `work_mode` is the raw stored [`super::Session::work_mode`].
pub type SessionTitleMetaRow = (
    String,
    usize,
    Option<String>,
    Option<DateTime<Utc>>,
    Option<String>,
    Option<String>,
);

#[derive(Clone)]
struct ListingRow {
    summary: SessionTitleMetaRow,
    created_at: Option<DateTime<Utc>>,
    fork_origin: Option<StoredForkOrigin>,
}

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
    modified: SystemTime,
    row: ListingRow,
}

/// Process-wide listing row cache, keyed by file path. Held off the manager
/// so the per-request managers of the profile-scoped listing paths share one
/// warm map with the process-wide store. Each walk merges its rows under the
/// walk's own root and drops the entries it no longer saw, so rows for
/// deleted files disappear without a separate eviction policy while other
/// roots' warm rows survive the walk.
fn listing_row_cache() -> &'static Mutex<HashMap<PathBuf, CachedListingRow>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedListingRow>>> = OnceLock::new();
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

impl SessionManager {
    /// List sessions with recency and a preview of their most recent user prompt:
    /// - `updated_at`: `SessionMeta.updated_at`, or the JSONL file's mtime when
    ///   the meta line is missing/unparseable (the LATER of the two when both
    ///   exist), or `None` when neither is available. Backs the `updated_at`
    ///   field on the WS `session/list` RPC so clients can sort by recency.
    /// - `last_prompt`: the truncated text of the session's most recent
    ///   user-role message (see [`last_user_prompt_from_jsonl`]), or `None`
    ///   when the session has no user message. Backs the `last_prompt` field on
    ///   `session/list` so the `/resume` picker can preview each session.
    pub fn list_top_level_sessions_with_meta(&self) -> Vec<SessionTitleMetaRow> {
        Self::list_sessions_inner_with_title_at(&self.sessions_dir)
            .into_iter()
            .map(|row| row.summary)
            .collect()
    }

    /// Enumerate top-level history without opening a writer or creating a store.
    /// Reads both `sessions/` and `users/*/sessions/`, including stores where
    /// only the per-user layout exists. A missing store yields an empty list.
    pub fn list_top_level_sessions_with_meta_at(data_dir: &Path) -> Vec<SessionTitleMetaRow> {
        Self::list_sessions_inner_with_title_at(&data_dir.join("sessions"))
            .into_iter()
            .map(|r| r.summary)
            .collect()
    }

    /// Join explicit fork metadata to parents present in this one visible store.
    pub fn list_workspace_sessions_with_origins(
        data_dir: &Path,
        visible: impl Fn(&str) -> bool,
    ) -> Vec<(SessionTitleMetaRow, Option<SessionForkOrigin>)> {
        let mut rows = Self::list_sessions_inner_with_title_at(&data_dir.join("sessions"));
        rows.retain(|row| visible(&row.summary.0));
        let parents: HashMap<_, _> = rows
            .iter()
            .filter_map(|r| Some((r.summary.0.clone(), r.created_at?)))
            .collect();
        rows.into_iter()
            .map(|r| {
                let origin = r
                    .fork_origin
                    .filter(|f| {
                        parents.get(&f.origin.parent_session_id) == Some(&f.parent_created_at)
                    })
                    .map(|f| f.origin);
                (r.summary, origin)
            })
            .collect()
    }

    fn list_sessions_inner_with_title_at(sessions_dir: &Path) -> Vec<ListingRow> {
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
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        // Rows land in a fresh map that merges into the shared cache when
        // the walk ends (scoped to this walk's dirs), so a concurrent
        // listing never waits on this one's cold scans.
        let mut fresh: HashMap<PathBuf, CachedListingRow> = HashMap::new();

        let push_with_title = |path: &Path,
                               session_key: String,
                               seen: &mut HashSet<String>,
                               fresh: &mut HashMap<PathBuf, CachedListingRow>,
                               out: &mut Vec<ListingRow>| {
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
                seen.insert(cached.row.summary.0.clone());
                fresh.insert(path.to_owned(), cached.clone());
                out.push(cached.row);
                return;
            }
            // Read the meta line and the tail of the file, never the whole
            // file: a listing runs under the manager lock and a session file
            // is now allowed to be large (#2392). The persisted key is
            // authoritative when a bounded flat filename cannot be decoded
            // back to the original (truncated + hash-suffixed) wire id.
            let mut stored_meta = read_session_meta(path);
            let session_key = stored_meta
                .as_ref()
                .map(|meta| meta.session_key.clone())
                .unwrap_or(session_key);
            if seen.contains(&session_key) {
                return;
            }
            let created_at = stored_meta.as_ref().map(|meta| meta.created_at);
            let fork_origin = stored_meta
                .as_mut()
                .and_then(|meta| meta.fork_origin.take());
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
            let row = ListingRow {
                created_at,
                fork_origin,
                summary: (
                    session_key,
                    count,
                    title,
                    updated_at,
                    last_prompt,
                    work_mode,
                ),
            };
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
                if Self::is_internal_session_key(&decoded) {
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
                        if Self::is_internal_session_topic(&topic) {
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
}
