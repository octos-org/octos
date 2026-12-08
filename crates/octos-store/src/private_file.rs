//! Atomic owner-private (`0600`) file writes for credentials, tokens, and profiles.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use eyre::{Result, WrapErr, ensure};
use rusqlite::{Connection, OpenFlags};
use serde::de::DeserializeOwned;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_temp_path(target: &Path) -> std::io::Result<PathBuf> {
    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path has no parent directory: {}", target.display()),
        )
    })?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(".{file_name}.tmp.{pid}.{seq}")))
}

/// Write `bytes` to `path` atomically with `0600` permissions set at file creation time.
///
/// Uses a unique temp file in the target directory (eliminating concurrent `.tmp` collisions),
/// sets mode `0o600` via `OpenOptionsExt::mode` on Unix before writing any bytes (eliminating
/// any world-readable window), fsyncs the temp file, and atomically renames it into place.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = unique_temp_path(path)?;

    let write_result = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub(crate) fn read_json_optional<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let body = match std::fs::read_to_string(path) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).wrap_err_with(|| format!("failed to read {}", path.display())),
    };
    let value = serde_json::from_str(&body)
        .wrap_err_with(|| format!("failed to parse {}", path.display()))?;
    Ok(Some(value))
}

pub(crate) fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).wrap_err_with(|| format!("failed to delete {}", path.display())),
    }
}

pub(crate) fn ensure_private_dir(dir: &Path, label: &str) -> Result<()> {
    std::fs::create_dir_all(dir)
        .wrap_err_with(|| format!("create {label} dir {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub(crate) fn verify_private_dir(dir: &Path, label: &str) -> Result<()> {
    let meta = dir.symlink_metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
            "{label} directory must be private"
        );
    }
    #[cfg(not(unix))]
    ensure!(meta.is_dir(), "{label} directory must exist");
    Ok(())
}

pub(crate) fn verify_private_regular_file(
    path: &Path,
    require_private_parent: bool,
    label: &str,
) -> Result<()> {
    if require_private_parent && let Some(parent) = path.parent() {
        verify_private_dir(parent, label)?;
    }
    let meta = path.symlink_metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.is_file() && meta.permissions().mode() & 0o077 == 0,
            "{label} must be a private regular file"
        );
    }
    #[cfg(not(unix))]
    ensure!(meta.is_file(), "{label} must be a regular file");
    Ok(())
}

pub(crate) fn prepare_private_sqlite_file(
    path: &Path,
    require_private_parent: bool,
    label: &str,
) -> Result<()> {
    if require_private_parent && let Some(parent) = path.parent() {
        verify_private_dir(parent, label)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Err(err) = opts.open(path)
        && err.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(err).wrap_err_with(|| format!("prepare {label}"));
    }
    verify_private_regular_file(path, require_private_parent, label)
}

pub(crate) fn open_private_sqlite(
    path: &Path,
    access: OpenFlags,
    busy_timeout_secs: u64,
) -> Result<Connection> {
    let db = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    db.busy_timeout(Duration::from_secs(busy_timeout_secs))?;
    Ok(db)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_write_private_file_atomically_with_0600_and_no_leftover_tmp() {
        let dir = std::env::temp_dir().join(format!(
            "octos-store-private-file-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let target = dir.join("secret.json");
        write_private_atomic(&target, b"{\"secret\":\"value\"}").expect("write");

        assert_eq!(
            std::fs::read_to_string(&target).expect("read"),
            "{\"secret\":\"value\"}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .expect("readdir")
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(entries.len(), 1, "no temporary files should remain");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
