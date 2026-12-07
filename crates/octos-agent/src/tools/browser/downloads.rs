//! CDP download staging, streaming size enforcement, and canonical workspace
//! persistence for approved session browser downloads (UPCR-2026-R9B3E5C12).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chromiumoxide::browser::Browser;
use chromiumoxide::cdp::browser_protocol::browser::{
    CancelDownloadParams, DownloadProgressState, EventDownloadProgress, EventDownloadWillBegin,
    SetDownloadBehaviorBehavior, SetDownloadBehaviorParams,
};
use chromiumoxide::listeners::EventStream;
use eyre::{Result, WrapErr, bail};
use futures::{Stream, StreamExt};
use tokio::sync::watch;

use super::effects::sanitize_download_filename;
use super::view::{BrowserViewConfig, display_origin};

const STAGED_CHECK_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, PartialEq, Eq)]
pub enum StagedDownloadOutcome {
    Completed {
        guid: String,
        suggested_filename: String,
        staged_path: PathBuf,
        bytes: u64,
    },
    Oversized {
        guid: Option<String>,
        limit: u64,
    },
    DisallowedOrigin {
        guid: Option<String>,
    },
    Interrupted {
        guid: Option<String>,
        reason: String,
    },
    Cancelled {
        guid: Option<String>,
        reason: String,
    },
}

pub struct StagedDownloadWatch<
    'a,
    B = EventStream<EventDownloadWillBegin>,
    P = EventStream<EventDownloadProgress>,
> {
    pub staging_dir: &'a Path,
    pub config: &'a BrowserViewConfig,
    pub expected_origin: Option<&'a str>,
    pub max_bytes: u64,
    pub timeout: Duration,
    pub will_begin: B,
    pub progress: P,
    pub cancel_rx: watch::Receiver<Option<String>>,
}

pub async fn set_download_behavior_deny(browser: &Browser) -> Result<()> {
    let params = SetDownloadBehaviorParams::builder()
        .behavior(SetDownloadBehaviorBehavior::Deny)
        .events_enabled(true)
        .build()
        .map_err(|e| eyre::eyre!("invalid deny download params: {e}"))?;
    browser.execute(params).await?;
    Ok(())
}

pub async fn set_download_behavior_allow(browser: &Browser, staging_dir: &Path) -> Result<()> {
    let params = SetDownloadBehaviorParams::builder()
        .behavior(SetDownloadBehaviorBehavior::AllowAndName)
        .download_path(staging_dir.to_string_lossy().to_string())
        .events_enabled(true)
        .build()
        .map_err(|e| eyre::eyre!("invalid allow download params: {e}"))?;
    browser.execute(params).await?;
    Ok(())
}

pub async fn cancel_cdp_download(browser: &Browser, guid: &str) {
    let _ = browser.execute(CancelDownloadParams::new(guid)).await;
}

fn staging_dir_max_file_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .max()
        .unwrap_or(0)
}

pub async fn monitor_staged_download<B, P, F>(
    mut watch: StagedDownloadWatch<'_, B, P>,
    mut on_progress: F,
) -> StagedDownloadOutcome
where
    B: Stream<Item = Arc<EventDownloadWillBegin>> + Unpin,
    P: Stream<Item = Arc<EventDownloadProgress>> + Unpin,
    F: FnMut(Option<&str>, u64, Option<u64>),
{
    let deadline = tokio::time::sleep(watch.timeout);
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(STAGED_CHECK_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut guid: Option<String> = None;
    let mut name: Option<String> = None;
    let mut begin_verified = false;
    let mut last_received = 0u64;
    let mut last_total: Option<u64> = None;
    let mut completed_staged: Option<(PathBuf, u64)> = None;
    let mut progress_closed = false;
    let max_bytes = watch.max_bytes;
    let staging_dir = watch.staging_dir;
    loop {
        if let Some(reason) = watch.cancel_rx.borrow().clone() {
            return StagedDownloadOutcome::Cancelled { guid, reason };
        }
        tokio::select! {
            _ = &mut deadline => {
                let reason = if completed_staged.is_some() {
                    "Download origin could not be verified before timeout"
                } else {
                    "Download timed out"
                };
                return StagedDownloadOutcome::Interrupted {
                    guid,
                    reason: reason.into(),
                };
            }
            changed = watch.cancel_rx.changed() => {
                if changed.is_ok()
                    && let Some(reason) = watch.cancel_rx.borrow().clone()
                {
                    return StagedDownloadOutcome::Cancelled { guid, reason };
                }
            }
            _ = tick.tick() => {
                if staging_dir_max_file_bytes(staging_dir) > max_bytes {
                    return StagedDownloadOutcome::Oversized {
                        guid,
                        limit: max_bytes,
                    };
                }
            }
            ev = watch.will_begin.next() => {
                let Some(ev) = ev else {
                    return StagedDownloadOutcome::Interrupted {
                        guid,
                        reason: "Browser download stream closed".into(),
                    };
                };
                if guid.as_deref() != Some(ev.guid.as_str()) {
                    if guid.is_none() {
                        guid = Some(ev.guid.clone());
                    } else {
                        continue;
                    }
                }
                let origin_ok = watch.config.allows(&ev.url)
                    && watch
                        .expected_origin
                        .is_none_or(|exp| display_origin(&ev.url).as_deref() == Some(exp));
                if !origin_ok {
                    return StagedDownloadOutcome::DisallowedOrigin { guid };
                }
                begin_verified = true;
                let safe = sanitize_download_filename(&ev.suggested_filename);
                name = Some(safe.clone());
                on_progress(Some(&safe), last_received, last_total);
                if let Some((staged_path, bytes)) = completed_staged.take() {
                    return StagedDownloadOutcome::Completed {
                        guid: ev.guid.clone(),
                        suggested_filename: safe,
                        staged_path,
                        bytes,
                    };
                }
            }
            ev = watch.progress.next(), if !progress_closed => {
                let Some(ev) = ev else {
                    if completed_staged.is_some() {
                        progress_closed = true;
                        continue;
                    }
                    return StagedDownloadOutcome::Interrupted {
                        guid,
                        reason: "Browser download progress closed".into(),
                    };
                };
                if guid.as_deref() != Some(ev.guid.as_str()) {
                    if guid.is_none() {
                        guid = Some(ev.guid.clone());
                    } else {
                        continue;
                    }
                }
                let total = (ev.total_bytes > 0.0 && ev.total_bytes.is_finite())
                    .then_some(ev.total_bytes as u64);
                let received = if ev.received_bytes > 0.0 && ev.received_bytes.is_finite() {
                    ev.received_bytes as u64
                } else {
                    0
                };
                if received > max_bytes || total.is_some_and(|t| t > max_bytes) {
                    return StagedDownloadOutcome::Oversized {
                        guid: Some(ev.guid.clone()),
                        limit: max_bytes,
                    };
                }
                last_received = received;
                last_total = total;
                on_progress(name.as_deref(), received, total);
                match ev.state {
                    DownloadProgressState::InProgress => {}
                    DownloadProgressState::Canceled => {
                        return StagedDownloadOutcome::Interrupted {
                            guid: Some(ev.guid.clone()),
                            reason: "Download interrupted".into(),
                        };
                    }
                    DownloadProgressState::Completed => {
                        let path = ev
                            .file_path
                            .as_deref()
                            .map(PathBuf::from)
                            .filter(|p| p.starts_with(staging_dir) && p.is_file())
                            .unwrap_or_else(|| staging_dir.join(&ev.guid));
                        let Ok(meta) = std::fs::metadata(&path) else {
                            return StagedDownloadOutcome::Interrupted {
                                guid: Some(ev.guid.clone()),
                                reason: "Completed download missing from staging".into(),
                            };
                        };
                        if !meta.is_file() || meta.len() > max_bytes {
                            return StagedDownloadOutcome::Oversized {
                                guid: Some(ev.guid.clone()),
                                limit: max_bytes,
                            };
                        }
                        if begin_verified {
                            return StagedDownloadOutcome::Completed {
                                guid: ev.guid.clone(),
                                suggested_filename: name
                                    .unwrap_or_else(|| "download.bin".into()),
                                staged_path: path,
                                bytes: meta.len(),
                            };
                        }
                        completed_staged = Some((path, meta.len()));
                    }
                }
            }
        }
    }
}

pub fn persist_staged_download(
    staged_path: &Path,
    workspace_root: &Path,
    filename: &str,
    max_bytes: u64,
) -> Result<(PathBuf, String, u64)> {
    let src_file = std::fs::File::open(staged_path).wrap_err("staged download missing")?;
    let meta = src_file
        .metadata()
        .wrap_err("staged download metadata unavailable")?;
    if !meta.is_file() || meta.len() > max_bytes {
        bail!("download exceeds maximum allowed size of {max_bytes} bytes");
    }
    let root = dunce::canonicalize(workspace_root).wrap_err("workspace root unavailable")?;
    let dir = root.join("downloads");
    std::fs::create_dir_all(&dir).wrap_err("failed to create downloads directory")?;
    let canonical_dir = dunce::canonicalize(&dir).wrap_err("downloads directory unavailable")?;
    if !canonical_dir.starts_with(&root) {
        bail!("downloads directory resolves outside the authorized workspace");
    }
    let safe = sanitize_download_filename(filename);
    let stem = Path::new(&safe)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("download");
    let ext = Path::new(&safe)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let mut tmp = tempfile::Builder::new()
        .prefix(".octos-dl-tmp-")
        .tempfile_in(&canonical_dir)
        .wrap_err("failed to create temporary download file")?;
    let mut limited = src_file.take(max_bytes.saturating_add(1));
    let mut buf = [0u8; 32 * 1024];
    let mut copied = 0u64;
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        copied = copied.saturating_add(n as u64);
        if copied > max_bytes {
            bail!("download exceeds maximum allowed size of {max_bytes} bytes");
        }
        tmp.as_file_mut().write_all(&buf[..n])?;
    }
    tmp.as_file_mut().flush()?;
    tmp.as_file_mut().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o644))
            .wrap_err("failed to set non-executable download permissions")?;
    }
    let mut pending = Some(tmp);
    for i in 0u32..1000 {
        let name = if i == 0 {
            safe.clone()
        } else {
            format!("{stem}-{i}{ext}")
        };
        let dest_path = canonical_dir.join(&name);
        match pending
            .take()
            .expect("temporary download file present")
            .persist_noclobber(&dest_path)
        {
            Ok(_) => return Ok((dest_path, name, copied)),
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                pending = Some(err.file);
            }
            Err(err) => {
                return Err(err.error).wrap_err("failed to atomically persist download");
            }
        }
    }
    bail!("could not allocate unique download filename")
}
