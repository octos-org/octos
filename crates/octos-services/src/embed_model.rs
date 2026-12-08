//! Provisioning of the default in-process embedding model.
//!
//! octos ships the llama.cpp embedder in its default build (feature
//! `embed-llama`) and uses **EmbeddingGemma-300M** (Q8_0 GGUF, 768-d native,
//! Matryoshka-truncated to 256-d for the Recall index — see
//! `docs/adr/personal-memory-tiers.md`) when no `embedding` section is
//! configured. The 334 MB model file is not compiled into the binary: it is
//! fetched once from the public `ggml-org/embeddinggemma-300M-GGUF` release
//! into `<data_dir>/models/`, verified against a pinned SHA-256, and reused
//! by every profile under that data dir.
//!
//! The download is opt-out (`embedding.auto_download = false` or
//! `OCTOS_NO_MODEL_DOWNLOAD=1`); without the file the runtime stays
//! keyword-only, which every memory path supports. First-use downloads run in
//! the background: session/profile bootstrap never waits for the 334 MB file,
//! and the Recall vector backfill starts after the model is ready.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eyre::{Context, Result, bail};
use sha2::{Digest, Sha256};

/// File name under `<data_dir>/models/`.
pub(crate) const DEFAULT_MODEL_FILE: &str = "embeddinggemma-300M-Q8_0.gguf";
/// Public source (no account needed). The Gemma Terms of Use apply to the
/// weights: <https://ai.google.dev/gemma/terms>.
pub const DEFAULT_MODEL_URL: &str = "https://huggingface.co/ggml-org/embeddinggemma-300M-GGUF/resolve/main/embeddinggemma-300M-Q8_0.gguf";
pub const DEFAULT_MODEL_SHA256: &str =
    "b5ce9d77a3fc4b3b39ccb5643c36777911cc4eb46a66962eadfa3f5f60490d63";
pub const DEFAULT_MODEL_BYTES: u64 = 333_590_944;
/// Native vector width, known without loading the GGUF so the default model
/// can be materialized lazily while its index dimension stays stable.
pub const DEFAULT_MODEL_NATIVE_DIM: usize = 768;
pub const DEFAULT_MODEL_LICENSE_URL: &str = "https://ai.google.dev/gemma/terms";
/// Human-readable identifier recorded with the vectors it produced.
pub const DEFAULT_MODEL_ID: &str = "llamacpp/embeddinggemma-300M-Q8_0";

/// Environment switch that disables the automatic download everywhere.
pub(crate) const NO_DOWNLOAD_ENV: &str = "OCTOS_NO_MODEL_DOWNLOAD";

/// Total wall-clock budget for ONE fetch, shared across its retry attempts
/// (each attempt receives the remaining budget as its own total timeout).
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// A transfer delivering no bytes for this long is dead: CDN hiccups stall
/// mid-body, and without a read deadline the stream sits on one read until
/// the total timeout, starving whatever awaits the file (#2561).
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Fresh-connection attempts for one fetch. A failed transfer is usually a
/// transient network fault (#2561: an oup-lane run died on a first-use
/// download that never finished within the awaiting RPC's budget), and a new
/// connection often does better — but the attempts share ONE budget, so the
/// fetch still gives up after [`DOWNLOAD_TIMEOUT`] overall: the same
/// 15-minute bound a single un-retried download had before.
const DOWNLOAD_ATTEMPTS: usize = 3;

/// Where a model comes from and how to prove it arrived intact. Injectable so
/// the fetch pipeline (stream, hash, rename) is testable against a local
/// server instead of the pinned 334 MB release.
struct ModelSource<'a> {
    url: &'a str,
    sha256: &'a str,
    bytes: u64,
}

const DEFAULT_MODEL_SOURCE: ModelSource<'static> = ModelSource {
    url: DEFAULT_MODEL_URL,
    sha256: DEFAULT_MODEL_SHA256,
    bytes: DEFAULT_MODEL_BYTES,
};

/// Where the default model lives for `data_dir`.
pub fn default_model_path(data_dir: &Path) -> PathBuf {
    data_dir.join("models").join(DEFAULT_MODEL_FILE)
}

/// What is on disk for the default model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelStatus {
    pub path: PathBuf,
    pub present: bool,
    /// Bytes on disk (0 when absent).
    pub bytes: u64,
    /// Present AND the expected size (a partial download is not complete).
    pub complete: bool,
}

pub fn model_status(data_dir: &Path) -> ModelStatus {
    let path = default_model_path(data_dir);
    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let present = bytes > 0;
    ModelStatus {
        path,
        present,
        bytes,
        complete: present && bytes == DEFAULT_MODEL_BYTES,
    }
}

/// Whether automatic downloads are allowed for this process.
pub fn downloads_allowed(config_flag: Option<bool>) -> bool {
    if std::env::var_os(NO_DOWNLOAD_ENV).is_some_and(|v| !v.is_empty() && v != "0") {
        return false;
    }
    config_flag.unwrap_or(true)
}

fn active_downloads() -> std::sync::MutexGuard<'static, std::collections::HashSet<PathBuf>> {
    static ACTIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    ACTIVE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// Start a background download of the default model without blocking a
/// session/profile bootstrap. Existing fetch locking and SHA verification are
/// shared with the synchronous path, and duplicate first-use callers coalesce.
pub fn spawn_default_model_download(data_dir: &Path, download: bool) {
    if !downloads_allowed(Some(download)) || model_status(data_dir).complete {
        return;
    }
    let key = data_dir.to_path_buf();
    if !active_downloads().insert(key.clone()) {
        return;
    }
    if let Err(error) = std::thread::Builder::new()
        .name("octos-model-download-background".into())
        .spawn(move || {
            if let Err(error) = ensure_default_model(&key, true) {
                tracing::warn!(%error, "background default embedding model download failed");
            }
            active_downloads().remove(&key);
        })
    {
        tracing::warn!(%error, "failed to spawn background model download");
        active_downloads().remove(data_dir);
    }
}

/// Make sure the default model exists under `data_dir`, downloading it when
/// `download` is true. Returns the model path. Fails when the file is absent
/// and downloading is not allowed, or when the download does not verify.
pub fn ensure_default_model(data_dir: &Path, download: bool) -> Result<PathBuf> {
    let status = model_status(data_dir);
    if status.complete {
        return Ok(status.path);
    }
    if status.present {
        tracing::warn!(
            path = %status.path.display(),
            bytes = status.bytes,
            expected = DEFAULT_MODEL_BYTES,
            "default embedding model is incomplete; fetching it again"
        );
    }
    if !download {
        bail!(
            "embedding model {} is not present at {} and automatic download is disabled \
             (set embedding.auto_download = true, unset {NO_DOWNLOAD_ENV}, or run \
             `octos memory embedder --fetch`)",
            DEFAULT_MODEL_FILE,
            status.path.display()
        );
    }
    // Serialize fetches within this process. The `.part.<pid>` suffix already
    // keeps separate processes apart, but threads in one process share a pid,
    // so without this lock two overlapping first-use calls — parallel tests, or
    // a gateway starting several profiles — write the same part file, and
    // `File::create` truncates it under the other writer. Each download still
    // passes its own hash (it hashes what it streamed, not the file on disk),
    // so the corrupt file is renamed into place and llama.cpp aborts the whole
    // process loading it. A poisoned lock is recovered: the guard protects no
    // data, only ordering.
    static FETCH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = FETCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Re-check under the lock: whoever held it may have just finished, and
    // then there is nothing left to fetch.
    let status = model_status(data_dir);
    if status.complete {
        return Ok(status.path);
    }
    let deadline = Instant::now() + DOWNLOAD_TIMEOUT;
    let mut last_err = None;
    for attempt in 1..=DOWNLOAD_ATTEMPTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            tracing::warn!("default embedding model fetch budget exhausted; giving up");
            break;
        }
        match download_default_model(&status.path, remaining) {
            Ok(()) => return Ok(status.path),
            Err(err) => {
                tracing::warn!(attempt, attempts = DOWNLOAD_ATTEMPTS, error = %err, "default embedding model fetch failed");
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        eyre::eyre!("default embedding model fetch budget exhausted before any attempt")
    }))
}

/// Download + verify on a dedicated thread with its own HTTP client, so this
/// can be called from sync code, from inside a tokio runtime, or from the FFI
/// without caring about the caller's executor. `total` bounds the attempt.
fn download_default_model(dest: &Path, total: Duration) -> Result<()> {
    let dest = dest.to_path_buf();
    tracing::info!(
        url = DEFAULT_MODEL_URL,
        dest = %dest.display(),
        bytes = DEFAULT_MODEL_BYTES,
        license = DEFAULT_MODEL_LICENSE_URL,
        "fetching the default embedding model (EmbeddingGemma-300M; Gemma Terms of Use apply)"
    );
    let handle = std::thread::Builder::new()
        .name("octos-model-download".into())
        .spawn(move || download_and_verify(&DEFAULT_MODEL_SOURCE, &dest, READ_TIMEOUT, total))
        .wrap_err("failed to spawn the model download thread")?;
    handle
        .join()
        .map_err(|_| eyre::eyre!("model download thread panicked"))?
}

/// Stream `source.url` into `dest`, verifying the pinned SHA-256, under a
/// `read_timeout` under a `total` budget. The download runs on a private
/// single-thread runtime: the async client exposes a read deadline, which the
/// blocking client lacks, and a transfer that goes silent mid-body must error
/// out instead of hanging until the total timeout (#2561 — such a transfer
/// starves whatever bootstrap awaits the model for the rest of the budget).
/// Bounding the failure is all this does: it cannot make a stalled or slow
/// transfer finish within a caller's own deadline.
fn download_and_verify(
    source: &ModelSource,
    dest: &Path,
    read_timeout: Duration,
    total: Duration,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
    }
    let part = dest.with_extension(format!("gguf.part.{}", std::process::id()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .wrap_err("failed to build the download runtime")?;
    let budget = total;
    runtime.block_on(async move {
        let deadline = tokio::time::Instant::now() + budget;
        let on_timeout = || {
            let _ = std::fs::remove_file(&part);
            eyre::eyre!("model download timed out after {}ms", budget.as_millis())
        };
        let client = reqwest::Client::builder()
            .read_timeout(read_timeout)
            .user_agent(concat!("octos/", env!("CARGO_PKG_VERSION")))
            .build()
            .wrap_err("failed to build the download client")?;
        // A leftover prefix from an earlier failed attempt in THIS process
        // (`.part.<pid>` is process-scoped). Only trust it when its size is
        // nonzero and strictly smaller than the pinned total.
        let prefix_bytes = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        let mut request = client.get(source.url);
        if prefix_bytes > 0 && prefix_bytes < source.bytes {
            tracing::info!(
                prefix_mb = prefix_bytes / (1024 * 1024),
                "resuming the embedding model download from the leftover prefix"
            );
            request = request.header(reqwest::header::RANGE, format!("bytes={prefix_bytes}-"));
        }
        let mut response = tokio::time::timeout_at(deadline, request.send())
            .await
            .map_err(|_| on_timeout())?
            .wrap_err("model download request failed")?
            .error_for_status()
            .wrap_err("model download refused")?;
        let mut resuming = false;
        if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            let (start, end, total_len) = parse_content_range(
                response
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok()),
            );
            // A 206 is usable only as the exact resume remainder we asked
            // for: a nonzero prefix, Content-Range starting at the prefix,
            // ending at total-1, and the pinned total size. A 206 on a plain
            // GET (no prefix) or with any other shape is NOT trusted — the
            // fallback below fetches the full file instead.
            let valid_resume = prefix_bytes > 0
                && start == Some(prefix_bytes)
                && end == Some(source.bytes.saturating_sub(1))
                && total_len == Some(source.bytes);
            if valid_resume {
                resuming = true;
            } else {
                // Discard the mismatched response and fetch the full file
                // with a plain GET within the remaining budget. The fallback
                // response must pass the SAME strict gate: only an exact 200
                // is usable — a second 206 (even with a well-formed body) is
                // not a safe source and would bypass verification.
                tracing::warn!(
                    "unexpected Content-Range on resume — fetching the full file instead"
                );
                drop(response);
                if tokio::time::Instant::now() >= deadline {
                    return Err(on_timeout());
                }
                response = tokio::time::timeout_at(deadline, client.get(source.url).send())
                    .await
                    .map_err(|_| on_timeout())?
                    .wrap_err("model download request failed")?
                    .error_for_status()
                    .wrap_err("model download refused")?;
                if response.status() != reqwest::StatusCode::OK {
                    bail!(
                        "model download fallback returned {}; refusing to continue unverified",
                        response.status()
                    );
                }
            }
        }
        let mut file = if resuming {
            std::fs::OpenOptions::new()
                .append(true)
                .open(&part)
                .wrap_err_with(|| format!("failed to append to {}", part.display()))?
        } else {
            std::fs::File::create(&part)
                .wrap_err_with(|| format!("failed to create {}", part.display()))?
        };
        let mut hasher = Sha256::new();
        let mut total: u64 = 0;
        let mut next_report: u64 = 0;
        if resuming {
            // Seed the running hash state from the prefix so the final
            // whole-file value still matches the pinned release hash.
            let mut prefix_file = std::fs::File::open(&part)
                .wrap_err_with(|| format!("failed to read {}", part.display()))?;
            std::io::copy(&mut prefix_file, &mut hasher).wrap_err("prefix hash read failed")?;
            total = prefix_bytes;
        }
        while let Some(chunk) = match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(res) => res.wrap_err("model download read failed")?,
            Err(_) => {
                drop(file);
                return Err(on_timeout());
            }
        } {
            hasher.update(&chunk);
            file.write_all(&chunk)
                .wrap_err("model download write failed")?;
            total += chunk.len() as u64;
            if total >= next_report {
                tracing::info!(
                    downloaded_mb = total / (1024 * 1024),
                    total_mb = DEFAULT_MODEL_BYTES / (1024 * 1024),
                    "embedding model download progress"
                );
                next_report += 64 * 1024 * 1024;
            }
        }
        file.flush()?;
        drop(file);
        let digest = format!("{:x}", hasher.finalize());
        if digest != source.sha256 || total != source.bytes {
            let _ = std::fs::remove_file(&part);
            bail!(
                "downloaded embedding model does not match the pinned release \
                 (sha256 {digest}, {total} bytes; expected {}, {}) — \
                 the file was discarded",
                source.sha256,
                source.bytes
            );
        }
        std::fs::rename(&part, dest).wrap_err_with(|| {
            format!("failed to move the model into place at {}", dest.display())
        })?;
        tracing::info!(path = %dest.display(), "default embedding model ready");
        Ok(())
    })
}

/// Parse a `Content-Range: bytes <start>-<end>/<total>` header. Returns
/// `(start, end, total)`; any field is `None` when the header is absent or
/// malformed. All three numbers must be present for a 206 to be usable.
fn parse_content_range(value: Option<&str>) -> (Option<u64>, Option<u64>, Option<u64>) {
    let Some(((start, end), total)) = value
        .and_then(|v| v.trim().strip_prefix("bytes "))
        .and_then(|b| b.split_once('/'))
        .and_then(|(r, t)| r.split_once('-').map(|se| (se, t)))
    else {
        return (None, None, None);
    };
    (start.parse().ok(), end.parse().ok(), total.parse().ok())
}
