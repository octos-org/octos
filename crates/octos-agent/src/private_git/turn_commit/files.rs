//! Repository writes use directory-relative file descriptors. Each parent is
//! opened without following links. Never open an existing workspace file for
//! truncation: it may be a hard link outside the workspace.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path};

use rustix::fs::{AtFlags, Mode, OFlags, linkat, mkdirat, openat, unlinkat};

use super::{Result, UNAVAILABLE};

const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);
const DIR: OFlags = READ.union(OFlags::DIRECTORY);

pub(super) fn directory(path: &Path) -> Result<File> {
    rustix::fs::open(path, DIR, Mode::empty())
        .map(File::from)
        .map_err(|_| UNAVAILABLE)
}

/// A child Git process needs a pathname for a file or directory opened without
/// following workspace links. Keep the File alive while Git uses this path.
pub(super) fn file_path(dir: &File) -> Result<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        Ok(format!("/proc/{}/fd/{}", std::process::id(), dir.as_raw_fd()).into())
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStringExt;
        let path = rustix::fs::getpath(dir).map_err(|_| UNAVAILABLE)?;
        Ok(OsString::from_vec(path.into_bytes()).into())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = dir;
        Err(UNAVAILABLE)
    }
}

pub(super) struct Entry {
    pub parent: File,
    pub name: OsString,
}

impl Entry {
    pub fn at(root: &File, path: &Path, create_dirs: bool) -> io::Result<Self> {
        let mut parent = root.try_clone()?;
        let mut parts = path.components().peekable();
        while let Some(Component::Normal(name)) = parts.next() {
            if parts.peek().is_none() {
                return Ok(Self {
                    parent,
                    name: name.to_owned(),
                });
            }
            let fd = match openat(&parent, name, DIR, Mode::empty()) {
                Err(rustix::io::Errno::NOENT) if create_dirs => {
                    match mkdirat(&parent, name, Mode::from_raw_mode(0o755)) {
                        Ok(()) => parent.sync_all()?,
                        Err(rustix::io::Errno::EXIST) => {}
                        Err(err) => return Err(err.into()),
                    }
                    openat(&parent, name, DIR, Mode::empty())?
                }
                other => other?,
            };
            parent = File::from(fd);
        }
        Err(io::Error::other("invalid relative repository path"))
    }

    fn read_name(&self, name: &OsStr, limit: usize) -> io::Result<(Vec<u8>, u32)> {
        let file = File::from(openat(&self.parent, name, READ, Mode::empty())?);
        let m = file.metadata()?;
        if !m.is_file() || m.len() > limit as u64 {
            return Err(io::Error::other("unsupported repository entry"));
        }
        let mut bytes = Vec::with_capacity(m.len() as usize);
        file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            return Err(io::Error::other("repository entry too large"));
        }
        Ok((bytes, m.permissions().mode() & 0o777))
    }

    pub fn read(&self, limit: usize) -> io::Result<(Vec<u8>, u32)> {
        self.read_name(&self.name, limit)
    }

    pub fn open_reflog(root: &File, path: &Path, create: bool) -> Result<Option<File>> {
        let open = || -> io::Result<File> {
            let entry = Self::at(root, path, create)?;
            let flags = OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC
                | if create {
                    OFlags::CREATE
                } else {
                    OFlags::empty()
                };
            Ok(File::from(openat(
                &entry.parent,
                &entry.name,
                flags,
                Mode::from_raw_mode(0o644),
            )?))
        };
        match open() {
            Ok(file) => {
                let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
                if !meta.is_file() || meta.nlink() != 1 {
                    return Err(UNAVAILABLE);
                }
                Ok(Some(file))
            }
            Err(e) if !create && e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(UNAVAILABLE),
        }
    }

    /// Publish a loose Git object by linking a complete read-only file.
    pub fn install_object(&self, bytes: &[u8]) -> io::Result<()> {
        let tmp = format!(
            ".octos-{}.tmp",
            octos_ui_protocol::ui_protocol::TurnId::new().0
        );
        let mut f = File::from(openat(
            &self.parent,
            tmp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o444),
        )?);
        let result = (|| {
            f.write_all(bytes)?;
            f.sync_all()?;
            linkat(
                &self.parent,
                tmp.as_str(),
                &self.parent,
                &self.name,
                AtFlags::empty(),
            )?;
            self.parent.sync_all()
        })();
        let _ = unlinkat(&self.parent, tmp.as_str(), AtFlags::empty());
        result
    }
}

pub(super) fn maybe_read(root: &File, path: &Path, limit: usize) -> Result<Option<(Vec<u8>, u32)>> {
    match Entry::at(root, path, false).and_then(|e| e.read(limit)) {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(UNAVAILABLE),
    }
}

/// Project only ordinary loose objects and pack/index pairs into a private
/// alternate. Git never opens the writable repository's object metadata,
/// recursive alternates, commit graph, multi-pack-index or symlink targets.
/// Bound the temporary storage consumed while inspecting an untrusted repo.
pub(super) fn snapshot_objects(source: &File, target: &Path) -> Result<()> {
    use rustix::fs::{Dir, FileType};
    let walk = |dir: &File| Dir::read_from(dir).map_err(|_| UNAVAILABLE);
    let mut bytes_left = 512 * 1024 * 1024_u64;
    let mut files_left = 32_768_u32;
    std::fs::create_dir(target).map_err(|_| UNAVAILABLE)?;
    for bucket in walk(source)? {
        let bucket = bucket.map_err(|_| UNAVAILABLE)?;
        let name = bucket.file_name().to_str().map_err(|_| UNAVAILABLE)?;
        let pack = name == "pack";
        if !pack && !(name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit())) {
            continue;
        }
        let dir = File::from(
            openat(source, bucket.file_name(), DIR, Mode::empty()).map_err(|_| UNAVAILABLE)?,
        );
        let dst = target.join(name);
        std::fs::create_dir(&dst).map_err(|_| UNAVAILABLE)?;
        for entry in walk(&dir)? {
            files_left = files_left.checked_sub(1).ok_or(UNAVAILABLE)?;
            let entry = entry.map_err(|_| UNAVAILABLE)?;
            let name = entry.file_name().to_str().map_err(|_| UNAVAILABLE)?;
            let hash = if pack {
                let Some(("pack", rest)) = name.split_once('-') else {
                    continue;
                };
                let Some((hash, "pack" | "idx")) = rest.split_once('.') else {
                    continue;
                };
                if ![40, 64].contains(&hash.len()) {
                    continue;
                }
                hash
            } else {
                if ![38, 62].contains(&name.len()) {
                    continue;
                }
                name
            };
            if !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if entry.file_type() == FileType::Symlink {
                return Err(UNAVAILABLE);
            }
            let input = File::from(
                openat(&dir, entry.file_name(), READ, Mode::empty()).map_err(|_| UNAVAILABLE)?,
            );
            let metadata = input.metadata().map_err(|_| UNAVAILABLE)?;
            if !metadata.is_file() || metadata.len() > bytes_left {
                return Err(UNAVAILABLE);
            }
            let mut output = File::create_new(dst.join(name)).map_err(|_| UNAVAILABLE)?;
            let copied = io::copy(&mut input.take(metadata.len() + 1), &mut output)
                .map_err(|_| UNAVAILABLE)?;
            if copied != metadata.len() {
                return Err(UNAVAILABLE);
            }
            bytes_left -= copied;
        }
    }
    Ok(())
}
