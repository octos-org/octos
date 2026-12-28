//! Bounded LRU file-read cache keyed by `(canonical_path, offset, limit)` and
//! validated strictly by OS filesystem metadata `(mtime, file_len)` — never by
//! hashing file contents.
//!
//! Stops exploratory loops from re-reading the same unchanged slice dozens of
//! times inside an active context window by returning a compact `[FILE_UNCHANGED]`
//! stub, while automatically invalidating on edits/writes or after compaction.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Mutex,
    time::UNIX_EPOCH,
};

const MAX_CACHE_ENTRIES: usize = 100;
const MAX_TRACKED_BYTES: u64 = 25 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    canonical_path: PathBuf,
    offset: usize,
    limit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) mtime_secs: u64,
    pub(crate) mtime_nanos: u32,
    pub(crate) file_len: u64,
}

impl FileStamp {
    pub(crate) fn from_metadata(meta: &std::fs::Metadata) -> Self {
        let (mtime_secs, mtime_nanos) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
        Self {
            mtime_secs,
            mtime_nanos,
            file_len: meta.len(),
        }
    }
}

#[derive(Debug, Clone)]
struct CacheEntry {
    stamp: FileStamp,
    total_lines: usize,
    shown_start: usize,
    shown_end: usize,
    tracked_bytes: u64,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<CacheKey, CacheEntry>,
    lru: VecDeque<CacheKey>,
    tracked_bytes: u64,
}

/// Per-session bounded LRU cache of recently read file ranges.
#[derive(Default)]
pub(crate) struct FileStateCache {
    inner: Mutex<Inner>,
}

impl FileStateCache {
    /// If `(canonical_path, offset, limit)` was already read in the current
    /// uncompacted context and its `(mtime, len)` matches `stamp`, return a
    /// compact `[FILE_UNCHANGED]` stub so the model does not re-ingest identical
    /// file slices repeatedly.
    pub(crate) fn check_unchanged(
        &self,
        canonical_path: &Path,
        display_path: &str,
        offset: usize,
        limit: usize,
        stamp: FileStamp,
    ) -> Option<String> {
        let key = CacheKey {
            canonical_path: canonical_path.to_path_buf(),
            offset,
            limit,
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.entries.get(&key)?.clone();
        if entry.stamp != stamp {
            return None;
        }
        // Promote key in LRU.
        if let Some(pos) = inner.lru.iter().position(|k| k == &key) {
            inner.lru.remove(pos);
        }
        inner.lru.push_back(key);
        Some(format!(
            "[FILE_UNCHANGED] {display_path} (lines {}-{} of {}, {} bytes) has not changed since you already read it in this session; reuse the contents already in context or read a different offset/limit.",
            entry.shown_start, entry.shown_end, entry.total_lines, stamp.file_len
        ))
    }

    /// Record a completed `read_file` slice in the bounded LRU cache.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_read(
        &self,
        canonical_path: PathBuf,
        offset: usize,
        limit: usize,
        stamp: FileStamp,
        total_lines: usize,
        shown_start: usize,
        shown_end: usize,
        rendered_bytes: usize,
    ) {
        let key = CacheKey {
            canonical_path,
            offset,
            limit,
        };
        let tracked = (rendered_bytes as u64).max(1);
        if tracked > MAX_TRACKED_BYTES {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = inner.entries.remove(&key) {
            inner.tracked_bytes = inner.tracked_bytes.saturating_sub(old.tracked_bytes);
            if let Some(pos) = inner.lru.iter().position(|k| k == &key) {
                inner.lru.remove(pos);
            }
        }
        while inner.entries.len() >= MAX_CACHE_ENTRIES
            || inner.tracked_bytes.saturating_add(tracked) > MAX_TRACKED_BYTES
        {
            let Some(oldest) = inner.lru.pop_front() else {
                break;
            };
            if let Some(removed) = inner.entries.remove(&oldest) {
                inner.tracked_bytes = inner.tracked_bytes.saturating_sub(removed.tracked_bytes);
            }
        }
        inner.tracked_bytes = inner.tracked_bytes.saturating_add(tracked);
        inner.lru.push_back(key.clone());
        inner.entries.insert(
            key,
            CacheEntry {
                stamp,
                total_lines,
                shown_start,
                shown_end,
                tracked_bytes: tracked,
            },
        );
    }

    /// Invalidate every cached range for `canonical_path` (called after writes/edits).
    pub(crate) fn invalidate_path(&self, canonical_path: &Path) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let doomed: Vec<CacheKey> = inner
            .entries
            .keys()
            .filter(|k| k.canonical_path == canonical_path)
            .cloned()
            .collect();
        for key in doomed {
            if let Some(removed) = inner.entries.remove(&key) {
                inner.tracked_bytes = inner.tracked_bytes.saturating_sub(removed.tracked_bytes);
            }
            inner.lru.retain(|k| k != &key);
        }
    }

    /// Clear all cached entries (called after history compaction so post-compaction
    /// turns can legitimately re-read files whose content was compacted away).
    pub(crate) fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.clear();
        inner.lru.clear();
        inner.tracked_bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_unchanged_stub_until_mtime_changes_or_invalidated_or_compacted() {
        let cache = FileStateCache::default();
        let path = PathBuf::from("/tmp/example/lib.rs");
        let stamp1 = FileStamp {
            mtime_secs: 1_700_000_000,
            mtime_nanos: 123,
            file_len: 4_096,
        };
        assert!(
            cache
                .check_unchanged(&path, "lib.rs", 0, 1500, stamp1)
                .is_none()
        );
        cache.record_read(path.clone(), 0, 1500, stamp1, 120, 1, 120, 4_096);

        let stub = cache
            .check_unchanged(&path, "lib.rs", 0, 1500, stamp1)
            .expect("second identical read returns unchanged stub");
        assert!(stub.contains("[FILE_UNCHANGED]"));
        assert!(stub.contains("lines 1-120 of 120"));

        // Different offset is a cache miss.
        assert!(
            cache
                .check_unchanged(&path, "lib.rs", 120, 1500, stamp1)
                .is_none()
        );

        // Modified mtime/len invalidates transparently.
        let stamp2 = FileStamp {
            mtime_secs: 1_700_000_001,
            mtime_nanos: 0,
            file_len: 4_200,
        };
        assert!(
            cache
                .check_unchanged(&path, "lib.rs", 0, 1500, stamp2)
                .is_none()
        );

        // Explicit invalidate_path removes entry.
        cache.invalidate_path(&path);
        assert!(
            cache
                .check_unchanged(&path, "lib.rs", 0, 1500, stamp1)
                .is_none()
        );

        // Clear (on compaction) resets everything.
        cache.record_read(path.clone(), 0, 1500, stamp1, 120, 1, 120, 4_096);
        cache.clear();
        assert!(
            cache
                .check_unchanged(&path, "lib.rs", 0, 1500, stamp1)
                .is_none()
        );
    }

    #[test]
    fn enforces_max_100_entries_lru_eviction() {
        let cache = FileStateCache::default();
        let stamp = FileStamp {
            mtime_secs: 1,
            mtime_nanos: 0,
            file_len: 64,
        };
        for i in 0..105 {
            cache.record_read(
                PathBuf::from(format!("/tmp/f_{i}.rs")),
                0,
                100,
                stamp,
                10,
                1,
                10,
                64,
            );
        }
        assert!(
            cache
                .check_unchanged(Path::new("/tmp/f_0.rs"), "f_0.rs", 0, 100, stamp)
                .is_none()
        );
        assert!(
            cache
                .check_unchanged(Path::new("/tmp/f_104.rs"), "f_104.rs", 0, 100, stamp)
                .is_some()
        );
    }
}
