//! Publish complete files without replacing a cache entry. A racing winner is
//! opened for the same content check as an ordinary cache hit.
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

fn ready(mut file: &File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    #[cfg(unix)]
    let permissions = std::os::unix::fs::PermissionsExt::from_mode(0o400);
    #[cfg(not(unix))]
    let permissions = {
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(true);
        permissions
    };
    file.set_permissions(permissions)?;
    file.sync_all()
}

fn existing_or_new(
    open: impl Fn() -> io::Result<File>,
    publish: impl FnOnce() -> io::Result<()>,
) -> io::Result<Option<File>> {
    match open() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => match publish() {
            Ok(()) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => open().map(Some),
            Err(e) => Err(e),
        },
        result => result.map(Some),
    }
}

#[cfg(unix)]
pub(super) fn open_or_publish(
    root: &Path,
    relative: &Path,
    bytes: &[u8],
) -> io::Result<Option<File>> {
    use super::super::write_grant::confined_parent;
    use rustix::fs::{Mode, OFlags, openat};

    let (parent, name) = confined_parent(root, relative, true)?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    existing_or_new(
        || Ok(File::from(openat(&parent, name, flags, Mode::empty())?)),
        || publish_unix(&parent, name, root, bytes),
    )
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn publish_unix(
    parent: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    _: &Path,
    bytes: &[u8],
) -> io::Result<()> {
    use rustix::fs::{AtFlags, CWD, Mode, OFlags, linkat, openat};
    use std::os::fd::AsRawFd;

    let file = File::from(openat(
        parent,
        ".",
        OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    ready(&file, bytes)?;
    let source = format!("/proc/self/fd/{}", file.as_raw_fd());
    Ok(linkat(
        CWD,
        source.as_str(),
        parent,
        name,
        AtFlags::SYMLINK_FOLLOW,
    )?)
}

#[cfg(target_vendor = "apple")]
fn publish_unix(
    parent: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    root: &Path,
    bytes: &[u8],
) -> io::Result<()> {
    let file = tempfile::tempfile_in(host_temp(root)?)?;
    ready(&file, bytes)?;
    Ok(rustix::fs::fclonefileat(
        &file,
        parent,
        name,
        rustix::fs::CloneFlags::NOFOLLOW,
    )?)
}

#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "android", target_vendor = "apple"))
))]
fn publish_unix(
    _: &std::os::fd::OwnedFd,
    _: &std::ffi::OsStr,
    _: &Path,
    _: &[u8],
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic cache publication unavailable on this platform",
    ))
}

#[cfg(any(windows, target_vendor = "apple"))]
fn host_temp(root: &Path) -> io::Result<std::path::PathBuf> {
    let temp = std::env::temp_dir().canonicalize()?;
    if temp.starts_with(root.canonicalize()?) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cargo staging requires a host temporary directory outside the workspace",
        ));
    }
    Ok(temp)
}

#[cfg(not(any(unix, windows)))]
pub(super) fn open_or_publish(_: &Path, _: &Path, _: &[u8]) -> io::Result<Option<File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic cache publication unavailable",
    ))
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::open_or_publish;
