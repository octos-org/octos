//! Resolve each component against its open directory. Renaming the staged file
//! by handle needs no workspace scratch name, even for an exact-file grant.
use fs_at::os::windows::{FileExt, OpenOptionsExt as NtOpenOptionsExt};
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path};
use windows_sys::Wdk::Storage::FileSystem::{FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
};

fn plain(file: File) -> io::Result<File> {
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cache path contains a reparse point",
        ));
    }
    Ok(file)
}

pub(in crate::tools::cargo_fetch) fn open_or_publish(
    root: &Path,
    relative: &Path,
    bytes: &[u8],
) -> io::Result<Option<File>> {
    let mut directory = plain(
        File::options()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(root.canonicalize()?)?,
    )?;
    let mut components = relative.components();
    let Some(Component::Normal(name)) = components.next_back() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing cache filename",
        ));
    };
    let mut lookup = fs_at::OpenOptions::default();
    // Request the reparse point itself from NT. Validate the owned handle in
    // plain(), including non-symlink reparse tags.
    lookup.read(true).create_options(FILE_OPEN_REPARSE_POINT);
    let mut directories = fs_at::OpenOptions::default();
    directories
        .read(true)
        .create(true)
        .create_options(FILE_OPEN_REPARSE_POINT | FILE_DIRECTORY_FILE);
    for component in components {
        let Component::Normal(part) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid cache path component",
            ));
        };
        directory = plain(directories.open_at(&directory, part)?)?;
    }
    super::existing_or_new(
        || plain(lookup.open_at(&directory, name)?),
        || {
            // After a successful rename, pathname cleanup would target a stale name.
            // On failure delete the unpublished object through its original handle.
            let staged = tempfile::Builder::new()
                .prefix("octos-cargo-")
                .disable_cleanup(true)
                .make_in(super::host_temp(root)?, |path| {
                    File::options()
                        .create_new(true)
                        .write(true)
                        .access_mode(FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE)
                        .share_mode(FILE_SHARE_READ)
                        .open(path)
                })?
                .into_file();
            let result =
                super::ready(&staged, bytes).and_then(|()| publish(&staged, &directory, name));
            if result.is_err() {
                staged.delete_by_handle().map_err(|(_, e)| e)?;
            }
            result
        },
    )
}

// The Win32 rename helper accepts paths. This synchronous NT call accepts an
// open destination directory and a single leaf, including on a concurrent move.
#[allow(unsafe_code)]
fn publish(staged: &File, directory: &File, name: &OsStr) -> io::Result<()> {
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_RENAME_INFORMATION, FileRenameInformation, NtSetInformationFile,
    };
    use windows_sys::Win32::Foundation::{HANDLE, RtlNtStatusToDosError};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    #[repr(C)]
    struct Rename {
        flags: u32,
        directory: HANDLE,
        name_len: u32,
        name: [u16; 255],
    }
    const {
        assert!(
            std::mem::offset_of!(Rename, name)
                == std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName)
        );
    }
    let mut info = Rename {
        flags: 0,
        directory: directory.as_raw_handle(),
        name_len: 0,
        name: [0; 255],
    };
    for (i, ch) in name.encode_wide().enumerate() {
        *info.name.get_mut(i).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "cache filename too long")
        })? = ch;
        info.name_len += 2;
    }
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: both handles are live, staged was opened synchronously, and the
    // aligned input and output buffers remain valid until the call returns.
    // Zero flags select create-only. The name comes from Component::Normal.
    let status = unsafe {
        NtSetInformationFile(
            staged.as_raw_handle(),
            &mut iosb,
            (&raw const info).cast(),
            size_of::<Rename>() as u32,
            FileRenameInformation,
        )
    };
    if status < 0 {
        // SAFETY: pure NTSTATUS-to-Win32 error translation.
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    Ok(())
}
