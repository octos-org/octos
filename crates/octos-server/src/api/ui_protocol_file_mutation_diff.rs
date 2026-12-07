fn materialize_file_mutation_diff(
    notice: &UiFileMutationNotice,
    workspace_root: Option<&Path>,
) -> Option<String> {
    let path = PathBuf::from(&notice.path);
    let absolute_path = if path.is_absolute() {
        path
    } else if let Some(workspace_root) = workspace_root {
        workspace_root.join(path)
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let Some(git_root) = find_git_root_for_path(&absolute_path) else {
        let root = workspace_root
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())?;
        return render_non_git_file_mutation_diff(notice, &root, &absolute_path);
    };
    let relative_path = absolute_path.strip_prefix(&git_root).ok()?;

    // Primary: working-tree vs index for a TRACKED file — the common edit case.
    let output = Command::new("git")
        .arg("-C")
        .arg(&git_root)
        .arg("diff")
        .arg("--")
        .arg(relative_path)
        .output()
        .ok()?;
    // A non-zero exit is a genuine git error (a corrupt/overridden index, or a
    // path git rejects) — NOT "the file is untracked". Give up rather than
    // mis-render a tracked file as wholly-added through the fallback below.
    if !output.status.success() {
        return None;
    }
    if let Some(diff) = finish_diff_preview(output.stdout) {
        return Some(diff);
    }

    // Fallback: a brand-new file the agent just created is UNTRACKED, so the
    // plain `git diff` above reports nothing and the preview would render an
    // empty "ready" box with no hunks. Render the whole file as additions.
    render_untracked_file_as_additions(&git_root, relative_path, &absolute_path)
}

include!("ui_protocol_non_git_diff.rs");

/// Trim, cap, and drop-if-empty a raw `git diff` stdout into a preview body.
/// `None` means "no renderable diff".
fn finish_diff_preview(stdout: Vec<u8>) -> Option<String> {
    let diff = String::from_utf8(stdout).ok()?;
    let diff = truncate_utf8(diff.trim_end().to_owned(), MAX_DIFF_PREVIEW_BYTES);
    (!diff.is_empty()).then_some(diff)
}

/// Render a newly-created UNTRACKED file as an all-additions diff.
///
/// The bytes are read through a handle opened *beneath* a directory handle
/// for the canonical git root (cap-primitives: `openat2(RESOLVE_BENEATH)` on
/// Linux, per-component `O_NOFOLLOW` walk elsewhere), and the diff is
/// synthesized from those bytes. Nothing re-opens the file by path after the
/// containment check, so swapping a parent directory for an outside-pointing
/// symlink between validation and read cannot leak outside content (#1646).
fn render_untracked_file_as_additions(
    git_root: &Path,
    relative_path: &Path,
    absolute_path: &Path,
) -> Option<String> {
    if !file_is_untracked(git_root, relative_path) {
        return None;
    }
    // Resolve BOTH sides (so a symlinked repo root, e.g. macOS `/tmp` ->
    // `/private/tmp`, still matches) and derive the repo-relative path from the
    // canonical file: `strip_prefix` rejects `..` and pre-existing escaping
    // symlinks up front. The beneath-only open below enforces it again.
    let canonical_root = git_root.canonicalize().ok()?;
    let canonical_file = absolute_path.canonicalize().ok()?;
    let safe_relative = canonical_file.strip_prefix(&canonical_root).ok()?;
    render_contained_file_as_additions(&canonical_root, safe_relative)
}

fn render_contained_file_as_additions(root: &Path, relative: &Path) -> Option<String> {
    use std::io::Read;
    let display_path = relative.to_str()?;
    #[cfg(windows)]
    let display_path = &display_path.replace('\\', "/");
    // Control characters in a unified header could forge files or hunks.
    if display_path.chars().any(char::is_control) {
        return None;
    }
    let root_dir =
        cap_primitives::fs::open_ambient_dir(root, cap_primitives::ambient_authority()).ok()?;
    let mut options = cap_primitives::fs::OpenOptions::new();
    options.read(true);
    // O_NONBLOCK: an untracked FIFO must not block this thread in open()
    // waiting for a writer; the handle check below then refuses it.
    #[cfg(unix)]
    cap_primitives::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = cap_primitives::fs::open(&root_dir, relative, &options).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    let executable = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let executable = false;
    let mode = if executable { "100755" } else { "100644" };
    let mut bytes = Vec::new();
    file.take(MAX_DIFF_PREVIEW_BYTES as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        // Only a multi-byte character cut by the size cap is tolerated.
        Err(error) if error.utf8_error().error_len().is_none() => {
            let valid = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).ok()?
        }
        Err(_) => return None,
    };
    // Quote like git: only paths with `"`, `\` or non-printable-ASCII bytes.
    let (a, b) = if display_path
        .bytes()
        .all(|b| b.is_ascii_graphic() || b == b' ')
        && !display_path.contains(['"', '\\'])
    {
        (format!("a/{display_path}"), format!("b/{display_path}"))
    } else {
        let escaped = display_path.replace('\\', "\\\\").replace('"', "\\\"");
        (format!("\"a/{escaped}\""), format!("\"b/{escaped}\""))
    };
    let mut diff = format!("diff --git {a} {b}\nnew file mode {mode}\n--- /dev/null\n+++ {b}\n");
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if !lines.is_empty() {
        diff.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
        for line in &lines {
            diff.push('+');
            diff.push_str(line);
        }
        if !text.ends_with('\n') {
            diff.push_str("\n\\ No newline at end of file\n");
        }
    }
    finish_diff_preview(diff.into_bytes())
}

/// True when git is not tracking `relative_path` (newly created, never
/// `git add`ed). `git ls-files --error-unmatch` exits 0 when the path IS
/// tracked, 1 when it is not, and 128 on a genuine git error. Treat ONLY the
/// explicit unmatched code (1) as untracked, so a repo-level failure is never
/// mistaken for "new file" (which would wrongly render it as wholly-added).
fn file_is_untracked(git_root: &Path, relative_path: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(git_root)
        .arg("ls-files")
        .arg("--error-unmatch")
        .arg("--")
        .arg(relative_path)
        .output()
        .map(|output| output.status.code() == Some(1))
        .unwrap_or(false)
}

fn find_git_root_for_path(path: &Path) -> Option<PathBuf> {
    let start = if path.is_dir() { path } else { path.parent()? };
    start
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .map(Path::to_path_buf)
}

#[cfg(any(test, feature = "test-util"))]
#[cfg(unix)]
pub mod file_mutation_diff_toctou_tests {
    // #1646: validate, THEN swap `app/` for an outside symlink, THEN read.
    #[cfg_attr(test, test)]
    pub fn untracked_preview_never_follows_a_parent_swapped_after_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, outside) = (tmp.path().join("repo"), tmp.path().join("outside"));
        std::fs::create_dir_all(repo.join("app")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(repo.join("app/new.txt"), "SAFE_IN_REPO\nend").unwrap();
        std::fs::write(outside.join("new.txt"), "OUTSIDE_SECRET\n").unwrap();
        let root = repo.canonicalize().unwrap();
        let relative = std::path::Path::new("app/new.txt");
        let diff = super::render_contained_file_as_additions(&root, relative).unwrap();
        assert!(diff.contains("new file mode 100644\n--- /dev/null\n+++ b/app/new.txt"));
        // An untracked FIFO is refused without blocking in open().
        let mkfifo = std::process::Command::new("mkfifo")
            .arg(repo.join("app/pipe"))
            .status()
            .unwrap();
        assert!(mkfifo.success(), "mkfifo failed: {mkfifo}");
        let fifo = std::path::Path::new("app/pipe");
        assert_eq!(super::render_contained_file_as_additions(&root, fifo), None);
        assert!(diff.contains("@@ -0,0 +1,2 @@\n+SAFE_IN_REPO\n+end\n\\ No newline"));
        std::fs::rename(repo.join("app"), repo.join("app.bak")).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("app")).unwrap();
        assert_eq!(
            super::render_contained_file_as_additions(&root, relative),
            None
        );
    }
}
