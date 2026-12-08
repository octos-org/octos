//! Private pre/post images taken on the descriptor used for the mutation.
//! Unfinished or lost captures cannot authorize a review. File content
//! never passes through a model-facing result or a serialized progress event.

use std::{io, path::Path};

use super::{CheckedWrite, ToolContext, read_window::ViewEpoch};
use crate::progress::FileImage;

// The shell tools check the execution backend for each command. Other built-ins
// can keep a turn reviewable only if they record writes or have no write effects.
pub(super) fn accounts_for_builtin(name: &str, tool: &dyn super::Tool) -> bool {
    tool.records_turn_writes()
        || matches!(
            name,
            "read_file"
                | "list_dir"
                | "glob"
                | "grep"
                | "code_structure"
                | "tool_search"
                | "tool_suggest"
                | "update_plan"
                | "ask_user_question"
                | "request_user_input"
                | "shell"
                | "bash"
                | "exec_command"
        )
}

pub(super) fn unsupported(ctx: &ToolContext) {
    if let Some(sink) = ctx.reporter.turn_write_sink() {
        sink.invalidate();
    }
}

/// Shared post-write sequence for `write_file`, `edit_file`, and `diff_edit`:
/// optional post-edit formatting (skipped under a write fence), file-state
/// cache invalidation, and best-effort workspace git snapshotting (also
/// skipped under a write fence).
///
/// `fenced` — #1976 SECURITY ROUND 2 (codex): under a per-path write fence the
/// post-write processors that re-resolve the LEXICAL path are SKIPPED — a
/// fenced edit is a leaf-file operation, not a project mutation. Formatting
/// would run an external tool on a lexical filename, and
/// `snapshot_workspace_change` lexically derives a repo root and
/// unconditionally creates dirs/`.git`/objects/commits at NON-granted sibling
/// paths (reopening the ancestor-swap window the confined edit just closed).
/// Cache invalidation stays (pure in-memory, path-keyed).
pub(super) async fn finalize_file_write(
    ctx: &ToolContext,
    base_dir: &Path,
    path: &Path,
    user_path: &str,
    content: &str,
    tool_name: &str,
    fenced: bool,
) -> Option<String> {
    // #1774: opt-in post-edit formatting. Runs BEFORE cache invalidation
    // and the git snapshot so both observe the final on-disk content.
    // Best-effort by contract — a formatter failure never fails the write.
    // Never runs under a fence (see above).
    let format_note = if ctx.format_after_edit && !fenced {
        crate::format::post_edit_format_note(path, content).await
    } else {
        None
    };
    // M8.4: invalidate any stale cache entry for this path — the file's
    // contents (and mtime) just changed, so previous reads must not serve
    // a [FILE_UNCHANGED] stub on the next read.
    if let Some(cache) = ctx.file_state_cache.as_ref() {
        cache.invalidate(path);
    }
    if !fenced
        && let Err(error) =
            crate::workspace_git::snapshot_workspace_change(base_dir, path, tool_name)
    {
        tracing::warn!(
            path = %user_path,
            error = %error,
            "workspace git snapshot failed after {tool_name}"
        );
    }
    format_note
}

/// A Git status probe can consult configured clean filters. During a
/// reviewed turn, confine the receipt's probes to the same read-only view.
pub(super) async fn snapshot_command_paths(
    ctx: &ToolContext,
    sandbox: &dyn crate::sandbox::Sandbox,
    cwd: &Path,
) -> Option<Vec<String>> {
    if let Some(sink) = ctx.reporter.turn_write_sink() {
        if let Some(mut probe) = sandbox.wrap_read_only_command(
            "git --no-optional-locks status --porcelain --untracked-files=all --ignore-submodules=all",
            cwd,
        ) {
            crate::subprocess_env::sanitize_command_env(&mut probe, &crate::subprocess_env::EnvAllowlist::empty());
            return super::shell::dirty_paths(probe.output().await.ok()?);
        }
        sink.invalidate();
    }
    super::shell::snapshot_dirty_paths(cwd)
}

/// Only select the read-only backend for literal inspection requests. The
/// filesystem boundary, not command classification or porcelain status, is
/// what proves that the caller could not have changed working files.
pub(super) fn shell_inspection(
    ctx: &ToolContext,
    sandbox: &dyn crate::sandbox::Sandbox,
    command: &str,
    cwd: &Path,
) -> Option<tokio::process::Command> {
    let sink = ctx.reporter.turn_write_sink()?;
    let request = command.trim();
    let literal_query = matches!(
        request,
        "pwd"
            | "ls"
            | "git status"
            | "git status -s"
            | "git status --short"
            | "git status --porcelain"
            | "git status --porcelain=v1"
    ) || request.strip_prefix("cat ").is_some_and(|path| {
        !path.is_empty()
            && path
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '/' | '.' | '-' | '_'))
    });
    if literal_query && let Some(isolated) = sandbox.wrap_read_only_command(command, cwd) {
        return Some(isolated);
    }
    // A writable command may change an already-dirty or ignored file, even
    // when the porcelain receipt reports zero. Shell output is not evidence.
    sink.invalidate();
    None
}

/// The input used by an edit or a patch plan must still be the bytes the
/// writer actually replaced. A whole-file write has no source to compare.
#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    WholeFileWrite,
    Absent,
    Text(&'a str),
    Unknown,
}

impl<'a> Source<'a> {
    pub(super) fn edited(text: Option<&'a str>) -> Self {
        text.map_or(Self::Unknown, Self::Text)
    }
}

pub(super) struct TurnWriter<'a> {
    ctx: &'a ToolContext,
    root: &'a Path,
    base: &'a Path,
    path: &'a Path,
    source: Source<'a>,
}

impl<'a> TurnWriter<'a> {
    pub(super) fn new(ctx: &'a ToolContext, base: &'a Path, path: &'a Path) -> Self {
        let root = ctx.session_scope.as_ref().map_or(base, |s| s.workspace());
        Self {
            ctx,
            root,
            base,
            path,
            source: Source::WholeFileWrite,
        }
    }

    pub(super) fn with_source(mut self, source: Source<'a>) -> Self {
        self.source = source;
        self
    }

    pub(super) async fn write(
        &self,
        content: &str,
        epoch: Option<ViewEpoch>,
    ) -> io::Result<CheckedWrite> {
        if let Some(result) = self.mutate(Some(content), epoch).await? {
            return Ok(result);
        }
        if let Some(expected) = epoch {
            super::write_no_follow_checked(self.path, content.as_bytes(), expected).await
        } else {
            super::write_no_follow(self.path, content.as_bytes()).await?;
            Ok(CheckedWrite::Written)
        }
    }

    pub(super) async fn remove(&self) -> io::Result<()> {
        if self.mutate(None, None).await?.is_none() {
            let path = self.path.to_owned();
            super::spawn_file_write(move || std::fs::remove_file(path))
                .await
                .map_err(io::Error::other)??;
        }
        Ok(())
    }

    async fn mutate(
        &self,
        content: Option<&str>,
        epoch: Option<ViewEpoch>,
    ) -> io::Result<Option<CheckedWrite>> {
        let Some(sink) = self.ctx.reporter.turn_write_sink() else {
            return Ok(None);
        };
        if matches!(self.source, Source::Unknown)
            || self.ctx.format_after_edit
            || crate::workspace_git::detect_workspace_repo(self.base, self.path).is_some()
        {
            sink.invalidate();
            return Ok(None);
        }
        // Start before obtaining a create-capable handle. If we cannot retain
        // a proof, the existing write may proceed, but the turn is unreviewable.
        let Some(token) = sink.begin(self.path) else {
            sink.invalidate();
            return Ok(None);
        };
        #[cfg(unix)]
        let observation = {
            if let Err(reason) = super::refuse_git_internal_path(self.path) {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
            }
            let Ok(rel) = self.path.strip_prefix(self.root) else {
                return Ok(None);
            };
            let (root, rel, content) = (
                self.root.to_owned(),
                rel.to_owned(),
                content.map(str::to_owned),
            );
            super::spawn_file_write(move || mutate_confined(&root, &rel, content.as_deref(), epoch))
                .await
                .map_err(io::Error::other)??
        };
        #[cfg(not(unix))]
        let observation: Option<WriteObservation> = {
            let _ = (content, epoch, self.root);
            None
        };
        let Some((result, proof)) = observation else {
            return Ok(None);
        };
        if let Some((before, after)) = proof {
            let matches_source = match (self.source, &before) {
                (Source::WholeFileWrite, _) | (Source::Absent, FileImage::Absent) => true,
                (Source::Text(source), FileImage::File { content, .. }) => source == content,
                _ => false,
            };
            if matches_source {
                sink.finish(&token, before, after);
            }
        }
        Ok(Some(result))
    }
}

type WriteObservation = (CheckedWrite, Option<(FileImage, FileImage)>);

#[cfg(unix)]
fn mutate_confined(
    root: &Path,
    rel: &Path,
    content: Option<&str>,
    expected: Option<ViewEpoch>,
) -> io::Result<Option<WriteObservation>> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat, unlinkat};
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    // Parents have already been created by the normal writer. Refuse proof
    // across a symlinked ancestor or a path granted outside the admitted root.
    let Ok((dir, leaf)) = super::write_grant::confined_parent(root, rel, false) else {
        return Ok(None);
    };
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mode = Mode::from_raw_mode(0o666);
    let (fd, created) = match statat(&dir, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st)
            if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile && st.st_nlink == 1 =>
        {
            let access = if content.is_some() {
                OFlags::RDWR
            } else {
                OFlags::RDONLY
            };
            let Ok(fd) = openat(&dir, leaf, flags | access, Mode::empty()) else {
                return Ok(None);
            };
            (fd, false)
        }
        Err(rustix::io::Errno::NOENT) if content.is_some() && expected.is_none() => {
            let Ok(fd) = openat(
                &dir,
                leaf,
                flags | OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
                mode,
            ) else {
                return Ok(None);
            };
            (fd, true)
        }
        _ => return Ok(None),
    };
    let mut file = std::fs::File::from(fd);
    let identity = rustix::fs::fstat(&file)?;
    let initial = file.metadata()?;
    if !initial.is_file() || initial.nlink() != 1 {
        return Ok(None);
    }
    let before = if created {
        Some(FileImage::Absent)
    } else {
        image(&file, 1)
    };
    if let Some(expected) = expected {
        let found = ViewEpoch::from_metadata(&file.metadata()?)
            .ok_or_else(|| io::Error::other("descriptor metadata unavailable"))?;
        if found != expected {
            return Ok(Some((CheckedWrite::EpochChanged { found }, None)));
        }
    }
    let after = if let Some(text) = content {
        file.set_len(0)?;
        file.write_all(text.as_bytes())?;
        // A concurrent writer can also hold this file open. Only our exact
        // bytes and the original executable bit can be attributed to us.
        let same_leaf = statat(&dir, leaf, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|s| s.st_dev == identity.st_dev && s.st_ino == identity.st_ino);
        if same_leaf && before.is_some() {
            image(&file, 1).filter(|img| {
                matches!(img, FileImage::File { content, executable }
                if content == text && *executable == (initial.mode() & 0o100 != 0))
            })
        } else {
            None
        }
    } else {
        unlinkat(&dir, leaf, AtFlags::empty())?;
        // Hold the victim open through unlink. A different leaf removed by
        // this call cannot stand in for the bytes we captured.
        (before.is_some()
            && image(&file, 0) == before
            && matches!(
                statat(&dir, leaf, AtFlags::SYMLINK_NOFOLLOW),
                Err(rustix::io::Errno::NOENT)
            ))
        .then_some(FileImage::Absent)
    };
    Ok(Some((CheckedWrite::Written, before.zip(after))))
}

#[cfg(unix)]
fn image(file: &std::fs::File, links: u64) -> Option<FileImage> {
    use std::os::unix::fs::{FileExt, MetadataExt};
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.nlink() != links
        || meta.len() > super::file_mutation_metadata::FILE_MUTATION_PREVIEW_MAX_BYTES as u64
    {
        return None;
    }
    let mut bytes = vec![0; meta.len() as usize];
    file.read_exact_at(&mut bytes, 0).ok()?;
    let epoch = ViewEpoch::from_metadata(&meta)?;
    if ViewEpoch::from_metadata(&file.metadata().ok()?) != Some(epoch) {
        return None;
    }
    let content = super::file_mutation_previous_text(String::from_utf8(bytes).ok()?)?;
    Some(FileImage::File {
        content,
        executable: meta.mode() & 0o100 != 0,
    })
}
