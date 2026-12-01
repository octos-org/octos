//! Bounded, read-only access to catalog headers and rollback-folded transcripts.
use super::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};

const HEADER_BYTES: u64 = 64 * 1024;
const DIRECTORY_ENTRIES: usize = 8192;
const HISTORY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SEGMENTS: u32 = 128;

fn regular_file(path: &Path) -> io::Result<File> {
    if dunce::canonicalize(path)? != path || !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::other(
            "history is not a regular file in this store",
        ));
    }
    File::open(path)
}

fn header(file: &File) -> Result<SessionMeta> {
    let mut line = Vec::new();
    BufReader::new(file.take(HEADER_BYTES)).read_until(b'\n', &mut line)?;
    eyre::ensure!(
        line.len() < HEADER_BYTES as usize,
        "session header too large"
    );
    let meta: SessionMeta = serde_json::from_slice(&line)?;
    eyre::ensure!(
        meta.schema_version <= CURRENT_SESSION_SCHEMA,
        "unknown session schema"
    );
    Ok(meta)
}

fn paths(root: &Path, key: &SessionKey) -> [PathBuf; 2] {
    [
        SessionManager::session_path_static(&root.join("sessions"), key),
        root.join("users")
            .join(encode_path_component(key.base_key()))
            .join("sessions")
            .join(SessionHandle::topic_filename(key)),
    ]
}

/// The first page captures only identity and catalog recency. No listing
/// previews, message counts or transcript bodies are needed for this pass.
pub fn candidates(root: &Path, profile: &str) -> (Vec<SessionKey>, bool) {
    let mut remaining = DIRECTORY_ENTRIES;
    let mut incomplete = false;
    let mut candidates = HashMap::new();
    let mut dirs = vec![(root.join("sessions"), false), (root.join("users"), true)];
    while let Some((dir, users)) = dirs.pop() {
        match dunce::canonicalize(&dir) {
            Ok(canonical) if canonical == dir => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(&dir).is_ok()
                    || std::fs::symlink_metadata(root).is_ok_and(|m| m.is_symlink())
                {
                    incomplete = true;
                }
                continue;
            }
            _ => {
                incomplete = true;
                continue;
            }
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        for entry in entries {
            if remaining == 0 {
                incomplete = true;
                break;
            }
            remaining -= 1;
            let Ok(entry) = entry else {
                incomplete = true;
                continue;
            };
            let path = entry.path();
            if users {
                dirs.push((path.join("sessions"), false));
                continue;
            }
            if path.extension().is_some_and(|ext| ext == "segments")
                && !path.with_extension("jsonl").is_file()
            {
                incomplete = true; // interrupted seal; search never repairs it
            }
            if path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            let row = (|| -> Result<_> {
                let file = regular_file(&path)?;
                let meta = header(&file)?;
                eyre::ensure!(meta.session_key.len() <= 4096, "session identity too large");
                let key = SessionKey(meta.session_key);
                if key.profile_id() != Some(profile)
                    || SessionManager::is_internal_session_key(&key.0)
                    || !paths(root, &key).contains(&path)
                {
                    return Ok(None);
                }
                Ok(Some((
                    key,
                    meta.updated_at.max(file.metadata()?.modified()?.into()),
                )))
            })();
            match row {
                Ok(Some((key, at))) => {
                    let time = candidates.entry(key).or_insert(at);
                    *time = at.max(*time);
                }
                Ok(None) => {}
                Err(_) => incomplete = true,
            }
        }
        if remaining == 0 {
            incomplete = true;
            break;
        }
    }
    let mut rows = candidates.into_iter().collect::<Vec<_>>();
    rows.sort_unstable_by(|(a, at), (b, bt)| bt.cmp(at).then_with(|| a.0.cmp(&b.0)));
    (rows.into_iter().map(|(key, _)| key).collect(), incomplete)
}

/// Read one complete logical transcript. Fail closed on a damaged, too large,
/// redirected or partially migrated layout. A rollback can span both layouts.
pub fn read(root: &Path, key: &SessionKey) -> Result<Option<Session>> {
    let [flat, user] = paths(root, key);
    let mut remaining = HISTORY_BYTES;
    let mut window = |path: &Path| -> Result<Option<SessionWindow>> {
        let file = match regular_file(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                eyre::ensure!(
                    !segments_dir(path).try_exists()?,
                    "active segment unavailable"
                );
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        let mut segment = |file: File, path: &Path| -> Result<_> {
            let mut text = String::new();
            file.take(remaining + 1).read_to_string(&mut text)?;
            remaining = remaining
                .checked_sub(text.len() as u64)
                .ok_or_else(|| eyre::eyre!("session exceeds search budget"))?;
            let (meta, items, _) = strict::parse_strict_segment(&text, path, false)?;
            eyre::ensure!(meta.session_key == key.0, "session membership changed");
            Ok((meta, items))
        };
        let (meta, active) = segment(file, path)?;
        let count = meta.sealed_segments;
        eyre::ensure!(count <= MAX_SEGMENTS, "too many sealed segments");
        let mut timeline = Vec::new();
        for i in 1..=count {
            let sealed = segment_path(&segments_dir(path), i);
            timeline.extend(segment(regular_file(&sealed)?, &sealed)?.1);
        }
        timeline.extend(active);
        Ok(Some(SessionWindow {
            meta,
            timeline,
            base_seq: 0,
            sealed_segments: count,
            loaded_sealed: count,
        }))
    };
    // A candidate must still name the same transcript in both physical layouts.
    for path in [&flat, &user] {
        match regular_file(path) {
            Ok(file) => {
                let meta = header(&file)?;
                if meta.session_key != key.0 {
                    return Ok(None);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(SessionManager::merge_session_windows(
        key,
        window(&flat)?,
        window(&user)?,
    ))
}
