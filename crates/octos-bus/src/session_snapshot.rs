use super::{
    CURRENT_SESSION_SCHEMA, Session, SessionManager, SessionMeta, SessionTimelineItem,
    SessionWindow, lifecycle, parse_timeline_row, persist_lock_for, segment_path, segments_dir,
};
use eyre::{Result, WrapErr, ensure, eyre};
use octos_core::SessionKey;
use std::{
    fs::{File, Metadata},
    io::{BufRead, BufReader, ErrorKind, Read},
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

/// Read the complete durable transcript for an already authorized storage key.
/// The callback runs with both the process and storage lifecycle locks held so
/// publication is serialized with canonical deletes and appends. It must not
/// call back into session storage. The byte budget covers both layouts.
pub async fn with_session_snapshot<T: Send + 'static>(
    data_dir: PathBuf,
    key: SessionKey,
    input_bytes: u64,
    publish: impl FnOnce(Session) -> Result<T> + Send + 'static,
) -> Result<T> {
    let writer = persist_lock_for(&key).lock_owned().await;
    tokio::task::spawn_blocking(move || {
        let _writer = writer;
        let lifecycle = lifecycle::Guard::acquire(&data_dir, &key)?;
        lifecycle.check_live(&lifecycle.epoch())?;

        let reader = SessionManager {
            sessions_dir: data_dir.join("sessions"),
            cache: lru::LruCache::new(NonZeroUsize::MIN),
            epochs: Default::default(),
        };
        let mut remaining = input_bytes;
        let flat = read_window(&reader.session_path(&key), &key, &mut remaining)?;
        let per_user = read_window(&reader.per_user_session_path(&key), &key, &mut remaining)?;
        let session = SessionManager::merge_session_windows(&key, flat, per_user)
            .ok_or_else(|| eyre!("session has no durable transcript"))?;
        publish(session)
    })
    .await
    .wrap_err("read complete session task")?
}

fn read_window(
    active: &Path,
    key: &SessionKey,
    remaining: &mut u64,
) -> Result<Option<SessionWindow>> {
    let segments = segments_dir(active);
    let metadata = match active.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            ensure!(
                !segments.try_exists()?,
                "session transcript has no active segment"
            );
            return Ok(None);
        }
        Err(error) => return Err(error).wrap_err("inspect active session segment"),
    };
    let (meta, active_rows) = read_segment(active, metadata, key, remaining)?;
    let sealed_segments = meta.sealed_segments;
    let mut timeline = Vec::new();
    for index in 1..=sealed_segments {
        let path = segment_path(&segments, index);
        let metadata = path.metadata().wrap_err("inspect sealed session segment")?;
        let (segment, rows) = read_segment(&path, metadata, key, remaining)?;
        ensure!(
            segment.sealed_segments == index - 1 && (index != 1 || segment.base_seq == 0),
            "session transcript has a broken segment chain"
        );
        timeline.extend(rows);
    }
    ensure!(
        sealed_segments != 0 || meta.base_seq == 0,
        "session transcript starts after its first row"
    );
    timeline.extend(active_rows);
    Ok(Some(SessionWindow {
        meta,
        timeline,
        base_seq: 0,
        sealed_segments,
        loaded_sealed: sealed_segments,
    }))
}

fn read_segment(
    path: &Path,
    metadata: Metadata,
    key: &SessionKey,
    remaining: &mut u64,
) -> Result<(SessionMeta, Vec<SessionTimelineItem>)> {
    ensure!(metadata.is_file(), "session segment is not a regular file");
    let size = metadata.len();
    *remaining = remaining
        .checked_sub(size)
        .ok_or_else(|| eyre!("session transcript exceeds the snapshot input limit"))?;
    let mut reader = BufReader::new(File::open(path)?.take(size.saturating_add(1)));
    let mut line = String::new();
    let mut read = reader.read_line(&mut line)? as u64;
    let meta: SessionMeta =
        serde_json::from_str(&line).wrap_err("decode session segment metadata")?;
    ensure!(
        meta.session_key == key.0 && meta.schema_version <= CURRENT_SESSION_SCHEMA,
        "session segment identity or schema does not match"
    );
    let mut timeline = Vec::new();
    loop {
        line.clear();
        let len = reader.read_line(&mut line)?;
        if len == 0 {
            break;
        }
        read += len as u64;
        if !line.trim().is_empty() {
            timeline.push(parse_timeline_row(&line).ok_or_else(|| eyre!("invalid session row"))?);
        }
    }
    ensure!(
        read == size,
        "session segment changed during the snapshot read"
    );
    Ok((meta, timeline))
}
