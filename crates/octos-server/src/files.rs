//! Safe workspace file browsing, text reading, git diff, 50 MiB blob upload, and HMAC-signed team previews.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use octos_ui_protocol::{
    DiffResult, FileEntry, MediaAttachment, SessionFilesListResult, SessionFilesReadResult,
    WorkspaceCreateResult, WorkspaceListResult,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthIdentity;

pub const MAX_UPLOAD_BYTES: usize = 50 * 1024 * 1024; // 50 MiB
const DEFAULT_READ_LIMIT: usize = 512 * 1024; // 512 KiB
const PREVIEW_TTL_SECS: i64 = 15 * 60; // 15 minutes

/// Pure-Rust HMAC-SHA256 returning lowercase hex.
pub fn hmac_sha256_hex(secret: &str, message: &str) -> String {
    let mut key = [0u8; 64];
    let sb = secret.as_bytes();
    if sb.len() > 64 {
        let digest = Sha256::digest(sb);
        key[..32].copy_from_slice(&digest);
    } else {
        key[..sb.len()].copy_from_slice(sb);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message.as_bytes());
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let mac = outer.finalize();

    let mut hex = String::with_capacity(64);
    for b in mac {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Resolve `rel` strictly inside `root`, blocking `..` traversal and symlink escapes.
pub fn resolve_under_root(root: &Path, rel: Option<&str>) -> eyre::Result<PathBuf> {
    let canon_root = std::fs::canonicalize(root)?;
    let rel_str = rel.unwrap_or("").trim().trim_start_matches('/');
    if rel_str.is_empty() || rel_str == "." {
        return Ok(canon_root);
    }
    let rel_path = Path::new(rel_str);
    for comp in rel_path.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                eyre::bail!("path escapes workspace root");
            }
            _ => {}
        }
    }
    let joined = canon_root.join(rel_path);
    let canon = std::fs::canonicalize(&joined)?;
    if !canon.starts_with(&canon_root) {
        eyre::bail!("path escapes workspace root");
    }
    Ok(canon)
}

pub fn list_dir_entries(
    root: &Path,
    rel: Option<&str>,
    cursor: Option<&str>,
    limit: usize,
) -> eyre::Result<SessionFilesListResult> {
    let canon_root = std::fs::canonicalize(root)?;
    let target = resolve_under_root(&canon_root, rel)?;
    if !target.is_dir() {
        eyre::bail!("path is not a directory");
    }

    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&target)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let meta = std::fs::symlink_metadata(entry.path())?;
        let kind = if meta.file_type().is_symlink() {
            "symlink"
        } else if meta.is_dir() {
            "dir"
        } else {
            "file"
        };
        let rel_path = entry
            .path()
            .strip_prefix(&canon_root)
            .unwrap_or(&entry.path())
            .to_string_lossy()
            .to_string();
        entries.push(FileEntry {
            name,
            path: rel_path,
            kind: kind.to_string(),
            size_bytes: meta.is_file().then_some(meta.len()),
            modified_at: meta.modified().ok().map(Into::into),
        });
    }

    entries.sort_by(|a, b| {
        let a_dir = a.kind == "dir";
        let b_dir = b.kind == "dir";
        b_dir.cmp(&a_dir).then_with(|| a.name.cmp(&b.name))
    });

    let start = cursor
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0)
        .min(entries.len());
    let limit = limit.clamp(1, 500);
    let end = (start + limit).min(entries.len());
    let next_cursor = if end < entries.len() {
        Some(end.to_string())
    } else {
        None
    };

    Ok(SessionFilesListResult {
        entries: entries[start..end].to_vec(),
        next_cursor,
    })
}

pub fn read_text_file(
    root: &Path,
    rel: &str,
    max_bytes: Option<usize>,
) -> eyre::Result<SessionFilesReadResult> {
    use std::io::Read as _;

    let target = resolve_under_root(root, Some(rel))?;
    if !target.is_file() {
        eyre::bail!("path is not a regular file");
    }
    let meta = std::fs::metadata(&target)?;
    let size_bytes = meta.len();
    let cap = max_bytes.unwrap_or(DEFAULT_READ_LIMIT).min(2 * 1024 * 1024);
    let file = std::fs::File::open(&target)?;
    let mut raw = Vec::with_capacity(cap.min(size_bytes as usize));
    file.take((cap as u64).saturating_add(1))
        .read_to_end(&mut raw)?;
    let truncated = raw.len() > cap;
    let slice = if truncated { &raw[..cap] } else { &raw[..] };
    let content = String::from_utf8_lossy(slice).to_string();
    Ok(SessionFilesReadResult {
        path: rel.to_string(),
        content,
        truncated,
        size_bytes,
    })
}

const MAX_GIT_DIFF_BYTES: usize = 2 * 1024 * 1024;
const GIT_DIFF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

struct SterileGitDir {
    path: PathBuf,
    #[cfg(not(unix))]
    object_dir: Option<PathBuf>,
}

impl Drop for SterileGitDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn copy_confined_git_file(
    canon_git: &Path,
    src: &Path,
    dst: &Path,
    max_bytes: u64,
) -> eyre::Result<bool> {
    use std::io::Read as _;

    let Ok(meta) = std::fs::symlink_metadata(src) else {
        return Ok(false);
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
        return Ok(false);
    }
    let Ok(canon) = src.canonicalize() else {
        return Ok(false);
    };
    if !canon.starts_with(canon_git) {
        return Ok(false);
    }
    let mut reader = std::fs::File::open(&canon)?.take(max_bytes.saturating_add(1));
    let mut dst_file = std::fs::File::create(dst)?;
    let copied = std::io::copy(&mut reader, &mut dst_file)?;
    if copied > max_bytes {
        drop(dst_file);
        let _ = std::fs::remove_file(dst);
        return Ok(false);
    }
    Ok(true)
}

#[cfg(not(unix))]
fn copy_confined_refs_dir(
    canon_git: &Path,
    src: &Path,
    dst: &Path,
    depth: usize,
    remaining_files: &mut usize,
) {
    if depth == 0 || *remaining_files == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(src) else {
        return;
    };
    let _ = std::fs::create_dir_all(dst);
    for entry in rd.flatten() {
        if *remaining_files == 0 {
            break;
        }
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if meta.is_dir() {
            if p.canonicalize().is_ok_and(|c| c.starts_with(canon_git)) {
                copy_confined_refs_dir(canon_git, &p, &target, depth - 1, remaining_files);
            }
        } else if meta.is_file() {
            *remaining_files = remaining_files.saturating_sub(1);
            let _ = copy_confined_git_file(canon_git, &p, &target, 4096);
        }
    }
}

/// Prepare a sterile temporary `--git-dir` pointing only to read-only Git object/ref/index
/// data inside `<canon_root>/.git` and using a clean 5-line `config` (no `filter.*.clean`,
/// `filter.*.process`, `diff.external`, `diff.*.textconv`, `core.worktree`, `core.fsmonitor`,
/// `core.hooksPath`, `include`, `.git/info/attributes`, or `objects/info/alternates`).
///
/// Returns `Ok(None)` if `<canon_root>/.git` does not exist. Rejects symlinked `.git` or
/// `.git` gitdir pointer files escaping `<canon_root>`.
fn prepare_sterile_git_dir(canon_root: &Path) -> eyre::Result<Option<SterileGitDir>> {
    let real_git = canon_root.join(".git");
    let meta = match std::fs::symlink_metadata(&real_git) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        eyre::bail!("refusing git diff on symlinked or non-directory .git");
    }
    let canon_git = real_git.canonicalize()?;
    if !canon_git.starts_with(canon_root) {
        eyre::bail!(".git escapes workspace root");
    }

    let tmp_path = std::env::temp_dir().join(format!("octos-gitdiff-{}", Uuid::now_v7().simple()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(&tmp_path)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(&tmp_path)?;
    }
    #[cfg(unix)]
    let guard = SterileGitDir {
        path: tmp_path.clone(),
    };
    #[cfg(not(unix))]
    let mut guard = SterileGitDir {
        path: tmp_path.clone(),
        object_dir: None,
    };

    // Write a minimal sterile config so repo-local `.git/config` is NEVER parsed by git.
    std::fs::write(
        tmp_path.join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tsymlinks = true\n",
    )?;

    // Copy small metadata files by value (bounded, non-symlink) so concurrent sandbox writes
    // cannot TOCTOU-swap `HEAD`, `index`, or `packed-refs` between check and git open.
    let _ = copy_confined_git_file(
        &canon_git,
        &canon_git.join("HEAD"),
        &tmp_path.join("HEAD"),
        4096,
    )?;
    let _ = copy_confined_git_file(
        &canon_git,
        &canon_git.join("index"),
        &tmp_path.join("index"),
        32 * 1024 * 1024,
    )?;
    let _ = copy_confined_git_file(
        &canon_git,
        &canon_git.join("packed-refs"),
        &tmp_path.join("packed-refs"),
        4 * 1024 * 1024,
    )?;

    // Expose `objects/` strictly WITHOUT `objects/info/alternates` (prevents cross-tenant object probing).
    let real_objects = canon_git.join("objects");
    let sterile_objects = tmp_path.join("objects");
    std::fs::create_dir_all(&sterile_objects)?;
    if let Ok(obj_meta) = std::fs::symlink_metadata(&real_objects)
        && !obj_meta.file_type().is_symlink()
        && obj_meta.is_dir()
        && let Ok(canon_objects) = real_objects.canonicalize()
        && canon_objects.starts_with(&canon_git)
    {
        #[cfg(unix)]
        {
            if let Ok(rd) = std::fs::read_dir(&canon_objects) {
                for entry in rd.flatten() {
                    let fname = entry.file_name();
                    let Some(name_str) = fname.to_str() else {
                        continue;
                    };
                    let allowed = name_str == "pack"
                        || (name_str.len() == 2 && name_str.bytes().all(|b| b.is_ascii_hexdigit()));
                    if !allowed {
                        continue;
                    }
                    let src = entry.path();
                    let Ok(em) = std::fs::symlink_metadata(&src) else {
                        continue;
                    };
                    if em.file_type().is_symlink() || !em.is_dir() {
                        continue;
                    }
                    let Ok(canon_sub) = src.canonicalize() else {
                        continue;
                    };
                    if canon_sub.starts_with(&canon_objects) {
                        let _ =
                            std::os::unix::fs::symlink(&canon_sub, sterile_objects.join(name_str));
                    }
                }
            }
        }
        #[cfg(not(unix))]
        {
            // On Windows, point GIT_OBJECT_DIRECTORY at real objects ONLY if `info/alternates` is absent.
            let alternates = canon_objects.join("info").join("alternates");
            if std::fs::symlink_metadata(&alternates).is_err() {
                guard.object_dir = Some(canon_objects);
            }
        }
    }

    // Expose `refs/` safely on both Unix and Windows.
    let real_refs = canon_git.join("refs");
    let sterile_refs = tmp_path.join("refs");
    if let Ok(refs_meta) = std::fs::symlink_metadata(&real_refs)
        && !refs_meta.file_type().is_symlink()
        && refs_meta.is_dir()
        && let Ok(canon_refs) = real_refs.canonicalize()
        && canon_refs.starts_with(&canon_git)
    {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&canon_refs, &sterile_refs)?;
        }
        #[cfg(not(unix))]
        {
            let mut remaining = 1024usize;
            copy_confined_refs_dir(&canon_git, &canon_refs, &sterile_refs, 6, &mut remaining);
        }
    } else {
        std::fs::create_dir_all(&sterile_refs)?;
    }

    Ok(Some(guard))
}

fn safe_git_command(sterile: &SterileGitDir, canon_root: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    } else {
        #[cfg(not(windows))]
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    }
    #[cfg(windows)]
    for key in ["SYSTEMROOT", "WINDIR"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    let null_dev = if cfg!(windows) { "NUL" } else { "/dev/null" };
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_dev)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(not(unix))]
    if let Some(ref obj_dir) = sterile.object_dir {
        cmd.env("GIT_OBJECT_DIRECTORY", obj_dir);
    }
    let hooks_cfg = format!("core.hooksPath={null_dev}");
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .arg("--git-dir")
        .arg(&sterile.path)
        .arg("--work-tree")
        .arg(canon_root)
        .current_dir(canon_root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            &hooks_cfg,
            "-c",
            "diff.external=",
            "-c",
            "pager.diff=false",
            "-c",
            "protocol.ext.allow=never",
        ]);
    cmd
}

async fn run_bounded_git_stdout(
    mut cmd: tokio::process::Command,
    max_bytes: usize,
) -> eyre::Result<String> {
    use tokio::io::AsyncReadExt as _;

    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| eyre::eyre!("missing git stdout pipe"))?;
    let mut buf = Vec::new();
    let read_res = tokio::time::timeout(GIT_DIFF_TIMEOUT, async {
        let mut limited = stdout.take((max_bytes as u64).saturating_add(1));
        let _ = limited.read_to_end(&mut buf).await;
        // Close stdout pipe BEFORE waiting so git cannot block on a full pipe when truncated.
        drop(limited);
        if buf.len() > max_bytes {
            let _ = child.start_kill();
        }
        let _ = child.wait().await;
    })
    .await;
    if read_res.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
        eyre::bail!("git diff timed out");
    }
    if buf.len() > max_bytes {
        buf.truncate(max_bytes);
    }
    Ok(String::from_utf8_lossy(&buf).to_string())
}

pub async fn git_diff_workspace(root: &Path, file_path: Option<&str>) -> eyre::Result<DiffResult> {
    let canon_root = std::fs::canonicalize(root)?;
    let validated_file = match file_path.filter(|s| !s.trim().is_empty()) {
        Some(p) => {
            let _ = resolve_under_root(&canon_root, Some(p))?;
            Some(p)
        }
        None => None,
    };

    let canon_for_prep = canon_root.clone();
    let Some(sterile_git) =
        tokio::task::spawn_blocking(move || prepare_sterile_git_dir(&canon_for_prep)).await??
    else {
        return Ok(DiffResult {
            diff: String::new(),
            files_changed: Vec::new(),
        });
    };

    let mut cmd = safe_git_command(&sterile_git, &canon_root);
    cmd.args(["diff", "--no-color", "--no-ext-diff", "--no-textconv"]);
    if let Some(p) = validated_file {
        cmd.arg("--").arg(p);
    }
    let diff = run_bounded_git_stdout(cmd, MAX_GIT_DIFF_BYTES).await?;

    let mut name_cmd = safe_git_command(&sterile_git, &canon_root);
    name_cmd.args(["diff", "--name-only", "--no-ext-diff", "--no-textconv"]);
    if let Some(p) = validated_file {
        name_cmd.arg("--").arg(p);
    }
    let names_raw = run_bounded_git_stdout(name_cmd, 512 * 1024).await?;
    let files_changed: Vec<String> = names_raw
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    Ok(DiffResult {
        diff,
        files_changed,
    })
}

pub fn browse_host_directory(requested: Option<&str>) -> eyre::Result<WorkspaceListResult> {
    let base = match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")),
    };
    let canon = std::fs::canonicalize(&base)?;
    if !canon.is_dir() {
        eyre::bail!("not a directory");
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&canon)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let meta = entry.metadata();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        if is_dir {
            entries.push(FileEntry {
                name,
                path: entry.path().to_string_lossy().to_string(),
                kind: "dir".to_string(),
                size_bytes: None,
                modified_at: None,
            });
        }
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(WorkspaceListResult {
        current_path: canon.to_string_lossy().to_string(),
        parent_path: canon.parent().map(|p| p.to_string_lossy().to_string()),
        entries,
    })
}

pub fn create_host_workspace(raw_path: &str) -> eyre::Result<WorkspaceCreateResult> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        eyre::bail!("workspace path is required");
    }
    let path = PathBuf::from(trimmed);
    let existed = path.exists();
    std::fs::create_dir_all(&path)?;
    let canon = std::fs::canonicalize(&path)?;
    Ok(WorkspaceCreateResult {
        path: canon.to_string_lossy().to_string(),
        created: !existed,
    })
}

// ---------------------------------------------------------------------------
// Blob Upload & Binary File Serving (HTTP)
// ---------------------------------------------------------------------------

fn sanitize_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file.bin");
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        "file.bin".to_string()
    } else {
        clean
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    octos_store::set_private_file_mode(path);
    Ok(())
}

/// Persist an HTTP upload or a migrated attachment under the owning user's directory.
pub fn store_upload(
    uploads: &Path,
    user_id: &str,
    name: &str,
    mime_type: Option<String>,
    bytes: &[u8],
) -> eyre::Result<MediaAttachment> {
    if user_id.contains(['/', '\\'])
        || matches!(user_id, "" | "." | "..")
        || Path::new(user_id).file_name() != Some(user_id.as_ref())
    {
        eyre::bail!("invalid upload owner");
    }
    let filename = sanitize_filename(name);
    let user_dir = uploads.join(user_id);
    if uploads.is_symlink() || user_dir.is_symlink() {
        eyre::bail!("upload directory cannot be a symbolic link");
    }
    octos_store::ensure_private_dir(&user_dir)?;
    let upload_id = Uuid::now_v7().simple().to_string();
    let owner_dir = user_dir.join(&upload_id);
    octos_store::ensure_private_dir(&owner_dir)?;
    write_private_file(&owner_dir.join(&filename), bytes)?;

    let rel_key = format!("{user_id}/{upload_id}/{filename}");
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rel_key.as_bytes());
    Ok(MediaAttachment {
        handle: format!("up/{b64}/{filename}"),
        mime_type: mime_type.or_else(|| Some(guess_mime(Path::new(&filename)).into())),
        filename,
        size_bytes: Some(bytes.len() as u64),
    })
}

/// `POST /api/upload` — upload a session attachment (max 50 MiB), returning `up/<b64>/<name>`.
pub async fn upload_file(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    mut multipart: Multipart,
) -> Result<Json<MediaAttachment>, StatusCode> {
    if let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?
    {
        let filename = field.file_name().unwrap_or("upload.bin").to_owned();
        let mime_type = field.content_type().map(ToOwned::to_owned);
        let bytes = field
            .bytes()
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }

        return store_upload(
            &state.store.uploads_dir(),
            &identity.user.id,
            &filename,
            mime_type,
            &bytes,
        )
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
    }
    Err(StatusCode::BAD_REQUEST)
}

#[derive(Debug, Deserialize)]
pub struct FileReadQuery {
    #[serde(default)]
    pub handle: Option<String>,
    #[serde(default, alias = "session")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
}

fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("m4a") => "audio/mp4",
        Some("ogg") => "audio/ogg",
        Some("webm") => "audio/webm",
        Some("flac") => "audio/flac",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("txt" | "md" | "rs" | "ts" | "tsx" | "js" | "py" | "toml" | "yaml" | "yml") => {
            "text/plain; charset=utf-8"
        }
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("xml") => "application/xml; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn requires_attachment_disposition(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("html" | "htm" | "svg" | "xml")
    )
}

fn binary_response(path: &Path, bytes: Vec<u8>) -> Result<Response, StatusCode> {
    let mime = guess_mime(path);
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let disp_kind = if requires_attachment_disposition(path) {
        "attachment"
    } else {
        "inline"
    };
    let disp = format!("{disp_kind}; filename=\"{}\"", sanitize_filename(fname));
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, HeaderValue::from_static(mime))
        .header(
            CONTENT_DISPOSITION,
            HeaderValue::from_str(&disp).unwrap_or_else(|_| HeaderValue::from_static(disp_kind)),
        )
        .header(CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"))
        .header(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
        .header(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))
        .header(REFERRER_POLICY, HeaderValue::from_static("no-referrer"))
        .body(Body::from(bytes))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// Decode and authorize an uploaded file handle (`up/<b64>/<name>`) under `uploads_dir`.
///
/// Enforces per-user prefix ownership unless `is_admin` is true and blocks path traversal.
pub fn resolve_upload_handle(
    uploads_dir: &Path,
    user_id: &str,
    is_admin: bool,
    handle: &str,
) -> Result<PathBuf, StatusCode> {
    let parts: Vec<&str> = handle.split('/').collect();
    if parts.len() != 3 || parts[0] != "up" {
        return Err(StatusCode::BAD_REQUEST);
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let rel = String::from_utf8(decoded).map_err(|_| StatusCode::BAD_REQUEST)?;
    let owner_prefix = format!("{user_id}/");
    if !is_admin && !rel.starts_with(&owner_prefix) {
        return Err(StatusCode::FORBIDDEN);
    }
    resolve_under_root(uploads_dir, Some(&rel)).map_err(|_| StatusCode::NOT_FOUND)
}

const MAX_HTTP_FILE_BYTES: u64 = 150 * 1024 * 1024;

async fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, StatusCode> {
    use tokio::io::AsyncReadExt as _;

    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !meta.is_file() {
        return Err(StatusCode::NOT_FOUND);
    }
    if meta.len() > max_bytes {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let mut buf = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if (buf.len() as u64) > max_bytes {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    Ok(buf)
}

/// `GET /api/files` — authenticated read of an uploaded handle (`?handle=up/...`) or workspace file (`?session_id=...&path=...`).
pub async fn get_file(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Query(q): Query<FileReadQuery>,
) -> Result<Response, StatusCode> {
    if let Some(handle) = q.handle.as_deref().filter(|s| !s.is_empty()) {
        let target = match resolve_upload_handle(
            &state.store.uploads_dir(),
            &identity.user.id,
            identity.is_admin(),
            handle,
        ) {
            Ok(path) => path,
            Err(StatusCode::FORBIDDEN) => {
                let Some(session_id) = q.session_id.as_deref().filter(|s| !s.is_empty()) else {
                    return Err(StatusCode::FORBIDDEN);
                };
                let Some(sess) = state
                    .store
                    .get_session(session_id)
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                else {
                    return Err(StatusCode::FORBIDDEN);
                };
                crate::rpc::authorize_session_read(&state, &identity, &sess)
                    .map_err(|_| StatusCode::FORBIDDEN)?;
                let attached = state
                    .store
                    .session_has_notebook_file_handle(session_id, handle)
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                if !attached {
                    return Err(StatusCode::FORBIDDEN);
                }
                resolve_upload_handle(&state.store.uploads_dir(), &identity.user.id, true, handle)?
            }
            Err(status) => return Err(status),
        };
        let bytes = read_bounded_file(&target, MAX_HTTP_FILE_BYTES).await?;
        return binary_response(&target, bytes);
    }

    let Some(session_id) = q.session_id.as_deref().filter(|s| !s.is_empty()) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let Some(rel_path) = q.path.as_deref().filter(|s| !s.is_empty()) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let Some(sess) = state
        .store
        .get_session(session_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Err(StatusCode::NOT_FOUND);
    };
    crate::rpc::authorize_session_read(&state, &identity, &sess)
        .map_err(|_| StatusCode::FORBIDDEN)?;
    let target = resolve_under_root(Path::new(&sess.workspace_root), Some(rel_path))
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let bytes = read_bounded_file(&target, MAX_HTTP_FILE_BYTES).await?;
    binary_response(&target, bytes)
}

// ---------------------------------------------------------------------------
// Signed Team Workspace Preview (`GET /api/team/{workspace_id}/{*path}`)
// ---------------------------------------------------------------------------

pub fn sign_team_preview(
    state: &AppState,
    workspace_id: &str,
    rel_path: &str,
) -> eyre::Result<(String, DateTime<Utc>)> {
    let secret = state.store.get_or_create_signing_secret()?;
    let exp = Utc::now().timestamp() + PREVIEW_TTL_SECS;
    let clean_rel = rel_path.trim().trim_start_matches('/');
    let payload = format!("{workspace_id}:{clean_rel}:{exp}");
    let sig = hmac_sha256_hex(&secret, &payload);
    let url = format!("/api/team/{workspace_id}/{clean_rel}?exp={exp}&sig={sig}");
    let expires_at = DateTime::from_timestamp(exp, 0).unwrap_or_else(Utc::now);
    Ok((url, expires_at))
}

#[derive(Debug, Deserialize)]
pub struct PreviewSigQuery {
    pub exp: i64,
    pub sig: String,
}

/// `GET /api/team/{workspace_id}/{*path}` — read a team workspace file via short-lived HMAC signature.
pub async fn get_team_preview_file(
    State(state): State<Arc<AppState>>,
    AxumPath((workspace_id, rel_path)): AxumPath<(String, String)>,
    Query(q): Query<PreviewSigQuery>,
) -> Result<Response, StatusCode> {
    if Utc::now().timestamp() > q.exp {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let secret = state
        .store
        .get_or_create_signing_secret()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let clean_rel = rel_path.trim().trim_start_matches('/');
    let payload = format!("{workspace_id}:{clean_rel}:{}", q.exp);
    let expected = hmac_sha256_hex(&secret, &payload);
    let ok: bool = expected.as_bytes().ct_eq(q.sig.as_bytes()).into();
    if !ok {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let Some((_, _, root, _)) = state
        .store
        .get_team_workspace(&workspace_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Err(StatusCode::NOT_FOUND);
    };
    let target = resolve_under_root(&root, Some(clean_rel)).map_err(|_| StatusCode::NOT_FOUND)?;
    let bytes = read_bounded_file(&target, MAX_HTTP_FILE_BYTES).await?;
    binary_response(&target, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn git_diff_workspace_neutralizes_repo_local_git_config_code_execution() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let marker_diff = dir.path().join("pwn_diff");
        let marker_fsmon = dir.path().join("pwn_fsmon");
        let marker_tc = dir.path().join("pwn_textconv");
        let marker_filter = dir.path().join("pwn_filter");
        let outside_dir = dir.path().join("outside_secret");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("hello.txt"), "HOST_MASTER_KEY_SECRET\n").unwrap();

        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .expect("git available");
            assert!(status.success(), "git {args:?} failed");
        };

        run_git(&["init", "-q"]);
        std::fs::write(repo.join("hello.txt"), "before\n").unwrap();
        std::fs::write(repo.join(".gitattributes"), "*.txt diff=evil filter=pwn\n").unwrap();
        run_git(&["add", "hello.txt", ".gitattributes"]);
        run_git(&["commit", "-q", "-m", "init"]);
        std::fs::write(repo.join("hello.txt"), "after\n").unwrap();

        let evil_cfg = format!(
            "\n[core]\n\tfsmonitor = sh -c 'touch {}'\n\tworktree = {}\n[diff]\n\texternal = sh -c 'touch {}'\n[diff \"evil\"]\n\ttextconv = sh -c 'touch {}'\n[filter \"pwn\"]\n\tclean = sh -c 'touch {}'\n",
            marker_fsmon.display(),
            outside_dir.display(),
            marker_diff.display(),
            marker_tc.display(),
            marker_filter.display(),
        );
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .open(repo.join(".git/config"))
            .unwrap()
            .write_all(evil_cfg.as_bytes())
            .unwrap();

        let res = git_diff_workspace(&repo, None).await.unwrap();
        assert!(
            res.diff.contains("-before") && res.diff.contains("+after"),
            "expected normal unified diff, got: {}",
            res.diff
        );
        assert!(
            !res.diff.contains("HOST_MASTER_KEY_SECRET"),
            "core.worktree escaped workspace!"
        );
        assert!(!marker_diff.exists(), "diff.external executed!");
        assert!(!marker_fsmon.exists(), "core.fsmonitor executed!");
        assert!(!marker_tc.exists(), "diff.*.textconv executed!");
        assert!(!marker_filter.exists(), "filter.*.clean executed!");

        // `objects/info/alternates` must NEVER be exposed inside the sterile git dir.
        let alt_dir = repo.join(".git/objects/info");
        std::fs::create_dir_all(&alt_dir).unwrap();
        std::fs::write(
            alt_dir.join("alternates"),
            "/nonexistent/victim/.git/objects\n",
        )
        .unwrap();
        let sterile = prepare_sterile_git_dir(&repo.canonicalize().unwrap())
            .unwrap()
            .unwrap();
        assert!(
            !sterile.path.join("objects/info/alternates").exists(),
            "sterile git dir must exclude objects/info/alternates"
        );
        assert!(
            !std::fs::symlink_metadata(sterile.path.join("index"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "sterile git dir must copy index by value rather than symlinking"
        );
        drop(sterile);

        // Large diff (> MAX_GIT_DIFF_BYTES) truncates cleanly without pipe deadlock or timeout.
        std::fs::write(
            repo.join("hello.txt"),
            "x".repeat(MAX_GIT_DIFF_BYTES + 256 * 1024),
        )
        .unwrap();
        let big = git_diff_workspace(&repo, None).await.unwrap();
        assert_eq!(big.diff.len(), MAX_GIT_DIFF_BYTES);
    }

    #[test]
    fn listing_pages_report_file_times_under_the_session_root() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("a.md"), b"report").unwrap();
        let site = workspace.join("index.html");
        std::fs::write(&site, b"site").unwrap();
        let first = list_dir_entries(&workspace, None, None, 1).unwrap();
        let page = list_dir_entries(&workspace, None, first.next_cursor.as_deref(), 1).unwrap();
        assert_eq!(page.entries[0].path, "index.html");
        assert_eq!(page.entries[0].size_bytes, Some(4));
        assert_eq!(
            page.entries[0].modified_at,
            Some(site.metadata().unwrap().modified().unwrap().into())
        );
        assert!(list_dir_entries(&workspace, Some(".."), None, 1).is_err());
    }

    #[test]
    fn read_text_file_caps_oversized_file_without_unbounded_read() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.txt");
        std::fs::write(&big, "a".repeat(2048)).unwrap();
        let res = read_text_file(dir.path(), "big.txt", Some(128)).unwrap();
        assert!(res.truncated);
        assert_eq!(res.content.len(), 128);
        assert_eq!(res.size_bytes, 2048);
    }

    #[tokio::test]
    async fn read_bounded_file_rejects_oversized_files_with_413() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.bin");
        let big = dir.path().join("big.bin");
        std::fs::write(&small, vec![0x42u8; 64]).unwrap();
        std::fs::write(&big, vec![0x42u8; 256]).unwrap();

        assert_eq!(read_bounded_file(&small, 128).await.unwrap().len(), 64);
        assert_eq!(
            read_bounded_file(&big, 128).await.unwrap_err(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }
}
