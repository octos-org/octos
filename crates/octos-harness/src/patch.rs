use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
};

use eyre::{Result, bail, eyre};

use crate::workspace::{Location, Workspace};

fn normalize_patch_key(workspace: &Workspace, path: &Path) -> PathBuf {
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.root().join(path)
    };
    let mut normalized = PathBuf::new();
    for component in full.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

pub(crate) fn apply(
    workspace: &Workspace,
    input_path: Option<&str>,
    patch: &str,
    confined: bool,
) -> Result<String> {
    if let Some(path) = input_path
        && !patch.trim_start().starts_with("*** Begin Patch")
    {
        let location = workspace.locate(Path::new(path), confined)?;
        let old = location.text()?;
        let new = hunks(&old, &patch.lines().collect::<Vec<_>>())?;
        location.write(new.as_bytes(), false, false)?;
        return Ok(format!("Updated {path}"));
    }
    let mut lines = patch.trim_end_matches(['\r', '\n']).lines().peekable();
    if lines.next().map(str::trim) != Some("*** Begin Patch") {
        bail!("expected *** Begin Patch followed by file operations");
    }
    let mut changes = Vec::new();
    let mut touched = HashSet::<PathBuf>::new();
    loop {
        let header = lines
            .next()
            .ok_or_else(|| eyre!("expected *** End Patch"))?;
        if header == "*** End Patch" {
            if lines.any(|line| !line.trim().is_empty()) {
                bail!("unexpected text after *** End Patch");
            }
            break;
        }
        let (verb, path) = header
            .strip_prefix("*** ")
            .and_then(|line| line.split_once(": "))
            .ok_or_else(|| eyre!("invalid patch operation: {header}"))?;
        let path = Path::new(path);
        if !touched.insert(normalize_patch_key(workspace, path)) {
            bail!("duplicate patch path {}", path.display());
        }
        let source = workspace.locate(path, confined)?;
        let name = path.display().to_string();
        let destination = if let Some(next) = lines
            .peek()
            .and_then(|line| line.strip_prefix("*** Move to: "))
        {
            if verb != "Update File" {
                bail!("only updates may move files");
            }
            lines.next();
            let path = Path::new(next);
            if !touched.insert(normalize_patch_key(workspace, path)) {
                bail!("duplicate patch path {}", path.display());
            }
            let destination = workspace.locate(path, confined)?;
            if destination.exists()? {
                bail!("move target already exists: {next}");
            }
            Some((destination, path.display().to_string()))
        } else {
            None
        };
        let mut body = Vec::new();
        while let Some(line) = lines.peek() {
            if line.starts_with("*** ") && *line != "*** End of File" {
                break;
            }
            body.push(lines.next().unwrap());
        }
        let next = match verb {
            "Add File" => {
                if source.exists()? {
                    bail!("add target already exists: {name}");
                }
                let mut text = String::new();
                for line in body {
                    text.push_str(
                        line.strip_prefix('+')
                            .ok_or_else(|| eyre!("added lines must begin with +"))?,
                    );
                    text.push('\n');
                }
                Change::Write(source, name, text, true)
            }
            "Delete File" => {
                if !body.is_empty() {
                    bail!("unexpected content in delete operation");
                }
                source.ensure_regular_file()?;
                Change::Delete(source, name)
            }
            "Update File" => {
                let old = source.text()?;
                let text = if body.is_empty() && destination.is_some() {
                    old
                } else {
                    hunks(&old, &body)?
                };
                match destination {
                    Some((destination, target)) => {
                        Change::Move(source, destination, name, target, text)
                    }
                    None => Change::Write(source, name, text, false),
                }
            }
            _ => return Err(eyre!("unknown patch operation {verb}")),
        };
        changes.push(next);
    }
    if changes.is_empty() {
        bail!("patch contains no file operations");
    }
    let mut applied = Vec::new();
    for change in changes {
        let (name, result) = match change {
            Change::Write(location, name, text, create) => {
                (name, location.write(text.as_bytes(), create, create))
            }
            Change::Delete(location, name) => (name, location.remove()),
            Change::Move(source, destination, name, target, text) => {
                let result = source
                    .permissions()
                    .and_then(|perms| {
                        destination.write_with_permissions(text.as_bytes(), true, true, Some(perms))
                    })
                    .and_then(|()| {
                        source.remove().map_err(|error| {
                            eyre!("wrote {target} but could not remove {name}: {error}")
                        })
                    });
                (format!("{name} -> {target}"), result)
            }
        };
        if let Err(error) = result {
            bail!(
                "patch failed at {name}: {error}. Already applied: {}",
                applied.join(", ")
            );
        }
        applied.push(name);
    }
    Ok(format!("Updated {}", applied.join(", ")))
}

enum Change {
    Write(Location, String, String, bool),
    Delete(Location, String),
    Move(Location, Location, String, String, String),
}

enum HunkLine<'a> {
    Context(&'a str),
    Remove,
    Add(&'a str),
}

struct UnifiedHeader {
    old_start: usize,
    old_count: usize,
    new_count: usize,
}

fn parse_unified_range(spec: &str) -> Option<(usize, usize)> {
    if let Some((start_s, count_s)) = spec.split_once(',') {
        Some((
            start_s.parse::<usize>().ok()?,
            count_s.parse::<usize>().ok()?,
        ))
    } else {
        Some((spec.parse::<usize>().ok()?, 1))
    }
}

/// Parse a unified diff hunk header (`@@ -old_start[,old_count] +new_start[,new_count] @@ ...`).
/// Returns `Ok(None)` for Codex context headers (`@@` or `@@ fn foo()`), `Ok(Some(_))` for valid
/// unified diff headers, and `Err(_)` for malformed unified diff headers.
fn parse_unified_header(header: &str) -> Result<Option<UnifiedHeader>> {
    let Some(after_open) = header.strip_prefix("@@") else {
        bail!("expected @@ hunk header");
    };
    let Some((inner, _trailing)) = after_open.split_once("@@") else {
        return Ok(None);
    };
    let inner = inner.trim();
    if !inner.starts_with('-') {
        return Ok(None);
    }
    let mut parts = inner.split_whitespace();
    let old_part = parts
        .next()
        .and_then(|s| s.strip_prefix('-'))
        .ok_or_else(|| eyre!("invalid unified diff hunk header: {header:?}"))?;
    let new_part = parts
        .next()
        .and_then(|s| s.strip_prefix('+'))
        .ok_or_else(|| eyre!("invalid unified diff hunk header: {header:?}"))?;
    if parts.next().is_some() {
        bail!("invalid unified diff hunk header: {header:?}");
    }
    let (old_start, old_count) = parse_unified_range(old_part)
        .ok_or_else(|| eyre!("invalid unified diff old range in {header:?}"))?;
    let (_new_start, new_count) = parse_unified_range(new_part)
        .ok_or_else(|| eyre!("invalid unified diff new range in {header:?}"))?;
    Ok(Some(UnifiedHeader {
        old_start,
        old_count,
        new_count,
    }))
}

fn hunks(old: &str, patch: &[&str]) -> Result<String> {
    let mut lines: Vec<String> = old.lines().map(str::to_owned).collect();
    let mut index = 0;
    while index < patch.len()
        && (patch[index].starts_with("diff --git ")
            || patch[index].starts_with("index ")
            || patch[index].starts_with("old mode ")
            || patch[index].starts_with("new mode ")
            || patch[index].starts_with("--- ")
            || patch[index].starts_with("+++ "))
    {
        index += 1;
    }
    let mut cursor = 0usize;
    let mut delta: isize = 0;
    let mut last_orig_end = 0usize;
    let mut changed = false;
    let mut newline = old.ends_with('\n');
    let mut hunk_idx = 0usize;
    while index < patch.len() {
        let header = patch[index];
        let anchor = header
            .strip_prefix("@@")
            .ok_or_else(|| eyre!("expected @@ hunk header"))?
            .trim();
        hunk_idx += 1;
        index += 1;
        let content = index;
        while index < patch.len() && !patch[index].starts_with("@@") {
            index += 1;
        }
        let mut ops = Vec::new();
        let mut expected = Vec::new();
        let mut replacement_len = 0usize;
        let mut end = false;
        let mut saw_no_newline = false;
        let mut no_newline = false;
        let mut last_added = false;
        let mut last_orig_was_remove = false;
        let mut last_kept_was_context = false;
        for line in &patch[content..index] {
            if *line == "*** End of File" {
                end = true;
                continue;
            }
            if *line == "\\ No newline at end of file" {
                saw_no_newline = true;
                no_newline = last_added;
                continue;
            }
            match line.as_bytes().first() {
                Some(b'+') => {
                    ops.push(HunkLine::Add(&line[1..]));
                    replacement_len += 1;
                    last_added = true;
                    last_kept_was_context = false;
                }
                Some(b'-') => {
                    ops.push(HunkLine::Remove);
                    expected.push(&line[1..]);
                    last_added = false;
                    last_orig_was_remove = true;
                }
                Some(b' ') => {
                    ops.push(HunkLine::Context(&line[1..]));
                    expected.push(&line[1..]);
                    replacement_len += 1;
                    last_added = true;
                    last_orig_was_remove = false;
                    last_kept_was_context = true;
                }
                _ => return Err(eyre!("hunk lines must start with a space, +, or -")),
            }
        }
        if expected.is_empty() && replacement_len == 0 {
            bail!("empty hunk #{hunk_idx}");
        }
        let unified_header = parse_unified_header(header)?;
        if let Some(ref uh) = unified_header {
            if expected.len() != uh.old_count || replacement_len != uh.new_count {
                bail!(
                    "unified diff hunk #{hunk_idx} line count mismatch: header declares -{},+{} but body has -{},+{}",
                    uh.old_count,
                    uh.new_count,
                    expected.len(),
                    replacement_len
                );
            }
            if uh.old_count > 0 && uh.old_start == 0 {
                bail!("invalid unified diff hunk #{hunk_idx}: old start line cannot be 0");
            }
        }
        if !anchor.is_empty() && unified_header.is_none() {
            let position = lines
                .iter()
                .enumerate()
                .skip(cursor)
                .find(|(_, line)| line.trim_end() == anchor)
                .map(|(position, _)| position)
                .ok_or_else(|| eyre!("could not find hunk anchor {anchor:?}"))?;
            cursor = position + 1;
        }
        let fits = |from: usize, trim: bool| {
            let to = from.saturating_add(expected.len());
            (!end || to == lines.len())
                && lines.get(from..to).is_some_and(|candidate| {
                    candidate.iter().zip(&expected).all(|(a, b)| {
                        if trim {
                            a.trim_end() == b.trim_end()
                        } else {
                            a == b
                        }
                    })
                })
        };
        // Compute cumulative-delta-adjusted target line for unified diff hunks so prior
        // insertions/deletions never shift a later hunk onto a wrong duplicate line.
        let adjusted_hint = if let Some(ref uh) = unified_header {
            let orig_0 = if expected.is_empty() {
                uh.old_start
            } else {
                uh.old_start.saturating_sub(1)
            };
            if orig_0 < last_orig_end {
                bail!("overlapping or out-of-order unified diff hunk #{hunk_idx}");
            }
            let shifted = orig_0 as isize + delta;
            if shifted < 0 {
                bail!("unified diff hunk #{hunk_idx} line offset underflow");
            }
            let hint = shifted as usize;
            if hint < cursor {
                bail!("overlapping or out-of-order unified diff hunk #{hunk_idx}");
            }
            Some(hint)
        } else {
            None
        };
        let (start, preserve_context_bytes) = if expected.is_empty() {
            let pos = if end {
                lines.len()
            } else if let Some(hint) = adjusted_hint {
                if hint < cursor || hint > lines.len() {
                    bail!(
                        "hunk #{hunk_idx} insertion line {hint} is out of range ({cursor}..={})",
                        lines.len()
                    );
                }
                hint
            } else {
                cursor.min(lines.len())
            };
            (pos, false)
        } else if let Some(hint) = adjusted_hint.filter(|&h| fits(h, false)) {
            (hint, false)
        } else if let Some(hint) = adjusted_hint.filter(|&h| fits(h, true)) {
            (hint, true)
        } else {
            let max_start = lines.len().saturating_sub(expected.len());
            let exact: Vec<usize> = (cursor..=max_start)
                .filter(|&pos| fits(pos, false))
                .collect();
            if exact.len() == 1 {
                (exact[0], false)
            } else if exact.len() > 1 {
                bail!(
                    "ambiguous hunk #{hunk_idx} context: matched {} locations; provide more surrounding context",
                    exact.len()
                );
            } else {
                let loose: Vec<usize> = (cursor..=max_start)
                    .filter(|&pos| fits(pos, true))
                    .collect();
                if loose.len() == 1 {
                    (loose[0], true)
                } else if loose.len() > 1 {
                    bail!(
                        "ambiguous hunk #{hunk_idx} context: matched {} locations; provide more surrounding context",
                        loose.len()
                    );
                } else {
                    bail!(
                        "hunk #{hunk_idx} context not found near line {}",
                        adjusted_hint.unwrap_or(cursor) + 1
                    );
                }
            }
        };
        let mut replacement = Vec::with_capacity(replacement_len);
        let mut orig_cursor = start;
        for op in ops {
            match op {
                HunkLine::Context(text) => {
                    if preserve_context_bytes && let Some(existing) = lines.get(orig_cursor) {
                        replacement.push(existing.clone());
                    } else {
                        replacement.push(text.to_owned());
                    }
                    orig_cursor += 1;
                }
                HunkLine::Remove => {
                    orig_cursor += 1;
                }
                HunkLine::Add(text) => {
                    replacement.push(text.to_owned());
                }
            }
        }
        // Track actual consumed original-file end across BOTH Codex and unified hunks so
        // a later unified hunk cannot backtrack into an already-edited region.
        let actual_orig_start = (start as isize - delta).max(0) as usize;
        last_orig_end = last_orig_end.max(actual_orig_start + expected.len());
        if start + expected.len() == lines.len() {
            if saw_no_newline {
                newline = !no_newline;
            } else if end || old.is_empty() {
                newline = true;
            } else if !newline
                && last_orig_was_remove
                && ((replacement_len == 0 && start > 0) || last_kept_was_context)
            {
                // Deleting the final line of a no-trailing-newline file (e.g. "A\nB" with
                // `@@\n-B` or `@@\n A\n-B` -> "A\n") leaves an earlier line that originally
                // ended with a newline separator.
                newline = true;
            }
        }
        delta += replacement.len() as isize - expected.len() as isize;
        lines.splice(start..start + expected.len(), replacement);
        cursor = start + replacement_len;
        changed = true;
    }
    if !changed {
        bail!("patch has no hunks");
    }
    let ends = if old.contains("\r\n") { "\r\n" } else { "\n" };
    let mut text = lines.join(ends);
    if newline && !lines.is_empty() {
        text.push_str(ends);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_later_hunk_before_applying_earlier_changes() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let patch = "*** Begin Patch\n*** Add File: new.txt\n+new\n*** Update File: existing.txt\n@@\n-wrong\n+replacement\n*** End Patch";
        std::fs::write(directory.path().join("existing.txt"), "original\n").unwrap();
        assert!(apply(&workspace, None, patch, true).is_err());
        assert!(!directory.path().join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(directory.path().join("existing.txt")).unwrap(),
            "original\n"
        );
        let valid = patch.replace("-wrong", "-original");
        assert!(apply(&workspace, None, &valid, true).is_ok());
        assert_eq!(
            std::fs::read_to_string(directory.path().join("existing.txt")).unwrap(),
            "replacement\n"
        );
    }

    #[test]
    fn duplicate_path_normalization_large_delete_and_move_executable_mode() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();

        // 1. Normalized duplicate path detection catches `foo.txt` vs `./foo.txt`.
        std::fs::write(directory.path().join("foo.txt"), "hello\n").unwrap();
        let dup_patch = "*** Begin Patch\n*** Update File: foo.txt\n@@\n-hello\n+one\n*** Update File: ./foo.txt\n@@\n-one\n+two\n*** End Patch";
        let err = apply(&workspace, None, dup_patch, true).unwrap_err();
        assert!(err.to_string().contains("duplicate patch path"));

        // 2. Delete File succeeds on >8 MiB files without reading them into memory.
        let large_path = directory.path().join("big.bin");
        let large_file = std::fs::File::create(&large_path).unwrap();
        large_file.set_len(9 * 1024 * 1024).unwrap();
        drop(large_file);
        let del_patch = "*** Begin Patch\n*** Delete File: big.bin\n*** End Patch";
        apply(&workspace, None, del_patch, true).unwrap();
        assert!(!large_path.exists());

        // 3. Move to preserves executable mode bits on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let src = directory.path().join("run.sh");
            std::fs::write(&src, "#!/bin/sh\necho old\n").unwrap();
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
            let move_patch = "*** Begin Patch\n*** Update File: run.sh\n*** Move to: bin/run.sh\n@@\n-echo old\n+echo new\n*** End Patch";
            apply(&workspace, None, move_patch, true).unwrap();
            assert!(!src.exists());
            let dst = directory.path().join("bin/run.sh");
            assert_eq!(
                std::fs::read_to_string(&dst).unwrap(),
                "#!/bin/sh\necho new\n"
            );
            let mode = std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[test]
    fn unified_diff_accumulates_hunk_delta_and_refuses_ambiguous_context() {
        // 1. Astra63a's exact A/X/X counterexample: hunk 1 inserts I after A; hunk 2
        // replaces original line 3 (second X) -> must produce A/I/X/Y, NOT A/I/Y/X!
        let old = "A\nX\nX\n";
        let diff = "--- a/f\n+++ b/f\n@@ -1,0 +2 @@\n+I\n@@ -3 +4 @@\n-X\n+Y";
        let out = hunks(old, &diff.lines().collect::<Vec<_>>()).unwrap();
        assert_eq!(out, "A\nI\nX\nY\n");

        // 2. Prior deletion shifts later hunk upward cleanly.
        let old2 = "L1\nDEL1\nDEL2\nX\nX\n";
        let diff2 = "@@ -2,2 +2,0 @@\n-DEL1\n-DEL2\n@@ -5 +3 @@\n-X\n+Z";
        let out2 = hunks(old2, &diff2.lines().collect::<Vec<_>>()).unwrap();
        assert_eq!(out2, "L1\nX\nZ\n");

        // 3. Ambiguous Codex hunk with duplicate context MUST fail rather than patching the first.
        let dup = "fn a() {\n    return 1;\n}\nfn b() {\n    return 1;\n}\n";
        let ambig = "@@\n-    return 1;\n+    return 2;";
        let err = hunks(dup, &ambig.lines().collect::<Vec<_>>()).unwrap_err();
        assert!(err.to_string().contains("ambiguous"), "{err}");

        // 4. Loose trim_end match preserves untouched context trailing whitespace and no-newline EOF.
        let trailing = "keep   \nold\nno_eol";
        let loose = "@@\n keep\n-old\n+new";
        let out4 = hunks(trailing, &loose.lines().collect::<Vec<_>>()).unwrap();
        assert_eq!(out4, "keep   \nnew\nno_eol");

        // 5. Mixed Codex hunk followed by overlapping unified hunk MUST be rejected (not silently match later line).
        let mixed = "@@\n A\n-X\n+Z\n@@ -2 +2 @@\n-X\n+Y";
        assert!(hunks(old, &mixed.lines().collect::<Vec<_>>()).is_err());

        // 6. Wrong unified line hint with multiple matching lines MUST fail as ambiguous (not silently pick nearest).
        let multi = "A\nX\nB\nC\nX\n";
        let wrong_hint = "@@ -1 +1 @@\n-X\n+Y";
        let err6 = hunks(multi, &wrong_hint.lines().collect::<Vec<_>>()).unwrap_err();
        assert!(err6.to_string().contains("ambiguous"), "{err6}");

        // 7. Deleting the last line of a no-trailing-newline file (with or without leading context)
        // preserves the prior line's newline, while explicit EOF markers and trailing adds remain respected.
        assert_eq!(hunks("A\nB", &["@@", "-B"]).unwrap(), "A\n");
        assert_eq!(hunks("A\nB", &["@@", " A", "-B"]).unwrap(), "A\n");
        assert_eq!(hunks("A\nB", &["@@", " A", "-B", "+C"]).unwrap(), "A\nC");
        assert_eq!(
            hunks(
                "A\nB",
                &["@@", " A", "-B", "\\ No newline at end of file", "+C"]
            )
            .unwrap(),
            "A\nC\n"
        );
        assert_eq!(
            hunks(
                "A\nB\n",
                &["@@", " A", "-B", "+C", "\\ No newline at end of file"]
            )
            .unwrap(),
            "A\nC"
        );
        assert_eq!(hunks("B", &["@@", "-B"]).unwrap(), "");

        // 8. Truncated unified diff hunk whose declared old/new counts disagree with body MUST fail.
        let truncated = "@@ -1,2 +1,2 @@\n-A\n+Z";
        let err8 = hunks("A\nB\n", &truncated.lines().collect::<Vec<_>>()).unwrap_err();
        assert!(err8.to_string().contains("line count mismatch"), "{err8}");
    }
}
