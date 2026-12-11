use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use eyre::{Result, bail, eyre};

use crate::workspace::{Location, Workspace};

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
        if !touched.insert(path.to_owned()) {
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
            if !touched.insert(path.to_owned()) {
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
                source.read()?;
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
                let result = destination
                    .write(text.as_bytes(), true, true)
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

fn hunks(old: &str, patch: &[&str]) -> Result<String> {
    let mut lines: Vec<String> = old.lines().map(str::to_owned).collect();
    let mut index = 0;
    while index < patch.len()
        && (patch[index].starts_with("--- ") || patch[index].starts_with("+++ "))
    {
        index += 1;
    }
    let mut cursor = 0;
    let mut changed = false;
    let mut newline = old.ends_with('\n');
    while index < patch.len() {
        let header = patch[index];
        let anchor = header
            .strip_prefix("@@")
            .ok_or_else(|| eyre!("expected @@ hunk header"))?
            .trim();
        index += 1;
        let content = index;
        while index < patch.len() && !patch[index].starts_with("@@") {
            index += 1;
        }
        let mut expected = Vec::new();
        let mut replacement = Vec::new();
        let mut end = false;
        let mut no_newline = false;
        let mut last_added = false;
        for line in &patch[content..index] {
            if *line == "*** End of File" {
                end = true;
                continue;
            }
            if *line == "\\ No newline at end of file" {
                no_newline = last_added;
                continue;
            }
            match line.as_bytes().first() {
                Some(b'+') => {
                    replacement.push(&line[1..]);
                    last_added = true;
                }
                Some(b'-') => {
                    expected.push(&line[1..]);
                    last_added = false;
                }
                Some(b' ') => {
                    expected.push(&line[1..]);
                    replacement.push(&line[1..]);
                    last_added = true;
                }
                _ => return Err(eyre!("hunk lines must start with a space, +, or -")),
            }
        }
        if expected.is_empty() && replacement.is_empty() {
            bail!("empty hunk");
        }
        let unified_line = anchor
            .strip_prefix('-')
            .and_then(|header| header.split([',', ' ']).next()?.parse::<usize>().ok());
        if !anchor.is_empty() && unified_line.is_none() {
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
        let start = if expected.is_empty() {
            if end {
                lines.len()
            } else {
                unified_line.unwrap_or(cursor).min(lines.len())
            }
        } else if let Some(line) = unified_line
            .map(|line| line.saturating_sub(1))
            .filter(|&line| fits(line, false))
        {
            line
        } else {
            (cursor..lines.len())
                .find(|&line| fits(line, false))
                .or_else(|| (cursor..lines.len()).find(|&line| fits(line, true)))
                .ok_or_else(|| eyre!("hunk context not found: {}", expected.join("\n")))?
        };
        if start + expected.len() == lines.len() && (!replacement.is_empty() || end) {
            newline = !no_newline;
        }
        lines.splice(
            start..start + expected.len(),
            replacement.iter().map(|line| (*line).to_owned()),
        );
        cursor = start + replacement.len();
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
}
