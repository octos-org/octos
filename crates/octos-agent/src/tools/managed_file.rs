//! File targets retained between a managed tool's approval and its actual I/O.
use eyre::{Result, ensure};
use octos_core::resource_rules::{Operation, Selector};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
use std::ffi::OsString;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};

/// An existing regular file, or an absent leaf in an existing directory.
/// Binding does not read, create, truncate or remove a file.
pub struct ManagedFile {
    pub(super) root: PathBuf,
    pub(super) relative: PathBuf,
    parent: OwnedFd,
    leaf: OsString,
    file: Option<File>,
    operation: Operation,
}

impl ManagedFile {
    pub fn bind(root: &Path, relative: &Path, operation: Operation) -> Result<Self> {
        ensure!(
            matches!(operation, Operation::Read | Operation::Write),
            "expected a file operation"
        );
        ensure!(
            root.is_absolute()
                && !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|c| matches!(c, Component::Normal(_))),
            "expected a workspace-relative file"
        );
        if operation != Operation::Read {
            super::refuse_git_internal_path(&root.join(relative)).map_err(eyre::Report::msg)?;
        }
        let (parent, leaf) = super::write_grant::confined_parent(root, relative, false)?;
        let file = match statat(&parent, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                ensure!(
                    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                        && stat.st_nlink == 1,
                    "expected a single-link regular file"
                );
                let access = if operation == Operation::Write {
                    OFlags::WRONLY
                } else {
                    OFlags::RDONLY
                };
                let fd = openat(
                    &parent,
                    leaf,
                    access | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                    Mode::empty(),
                )?;
                let opened = fstat(&fd)?;
                ensure!(
                    (stat.st_dev, stat.st_ino) == (opened.st_dev, opened.st_ino),
                    "file changed during binding"
                );
                Some(File::from(fd))
            }
            Err(rustix::io::Errno::NOENT) if operation == Operation::Write => None,
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            root: root.into(),
            relative: relative.into(),
            parent,
            leaf: leaf.into(),
            file,
            operation,
        })
    }

    pub fn effect(&self) -> (Operation, Selector) {
        (
            self.operation,
            Selector::Path {
                relative: self.relative.clone(),
                subtree: false,
            },
        )
    }

    fn check(&self, operation: Operation) -> Result<()> {
        ensure!(
            self.operation == operation,
            "file operation differs from approved scope"
        );
        let (current, _) = super::write_grant::confined_parent(&self.root, &self.relative, false)?;
        let bound = fstat(&self.parent)?;
        let current = fstat(&current)?;
        ensure!(
            (bound.st_dev, bound.st_ino) == (current.st_dev, current.st_ino),
            "approved directory changed"
        );
        let current = statat(&self.parent, &self.leaf, AtFlags::SYMLINK_NOFOLLOW);
        match (&self.file, current) {
            (Some(file), Ok(stat)) => {
                let opened = fstat(file)?;
                ensure!(
                    stat.st_nlink == 1
                        && (stat.st_dev, stat.st_ino) == (opened.st_dev, opened.st_ino),
                    "approved file changed"
                );
            }
            (None, Err(rustix::io::Errno::NOENT)) => {}
            _ => eyre::bail!("approved file changed"),
        }
        Ok(())
    }

    pub(super) fn reader(&self) -> Result<File> {
        self.check(Operation::Read)?;
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| eyre::eyre!("file is missing"))?;
        Ok(file.try_clone()?)
    }

    pub(super) fn is_new(&self) -> bool {
        self.file.is_none()
    }

    pub(super) fn write(
        &self,
        content: &[u8],
        expected: Option<super::read_window::ViewEpoch>,
    ) -> Result<()> {
        self.check(Operation::Write)?;
        let mut file = match &self.file {
            Some(file) => file.try_clone()?,
            None => File::from(openat(
                &self.parent,
                &self.leaf,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o666),
            )?),
        };
        if let Some(expected) = expected {
            ensure!(
                super::read_window::ViewEpoch::from_metadata(&file.metadata()?) == Some(expected),
                "file changed since reading"
            );
        }
        file.seek(SeekFrom::Start(0))?;
        file.write_all(content)?;
        file.set_len(content.len() as u64)?;
        Ok(())
    }
}
