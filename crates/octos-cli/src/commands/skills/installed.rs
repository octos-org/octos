//! Account-installed package metadata (UPCR-2026-R54FDFF12).

use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::Path;

use cap_primitives::fs::{self, FollowSymlinks, OpenOptions};
use serde::Deserialize;

use super::{
    REVIEWED_INSTALL_RECEIPT_FILE, ReviewedInstallReceipt, SkillEntry, SourceInfo, extract_fm_value,
};

const HEADER_BYTES: usize = 16 * 1024;
const MANIFEST_BYTES: usize = 64 * 1024;
const DESCRIPTION_BYTES: usize = 1024;

fn plain_text(text: &str) -> Option<String> {
    if text
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    let text = text.trim();
    (!text.is_empty() && text.len() <= DESCRIPTION_BYTES).then(|| text.to_owned())
}

// Ok(None) means the key is absent and permits the manifest fallback.
// An explicit, unreadable or ambiguous value suppresses the field.
fn header_description(header: &str) -> Result<Option<String>, ()> {
    let mut lines = header.lines();
    if lines.next() != Some("---") {
        return Ok(None);
    }
    let mut mapping = String::new();
    let mut description = None;
    for line in lines {
        if line == "---" {
            if mapping.trim().is_empty() {
                return Ok(None);
            }
            let yaml: serde_norway::Mapping = serde_norway::from_str(&mapping).map_err(|_| ())?;
            return match yaml.get("description") {
                None => Ok(None),
                Some(value) if value.as_str() == description.as_deref() => description
                    .and_then(|s: String| plain_text(&s))
                    .map(Some)
                    .ok_or(()),
                Some(_) => Err(()),
            };
        }
        if let Some(raw) = line.strip_prefix("description:") {
            if description.is_some() {
                return Err(());
            }
            let raw = raw.trim();
            if raw.is_empty() || raw.starts_with(['|', '>', '!', '&', '*', '[', '{']) {
                return Err(());
            }
            // Octos also ships a single-line unquoted "Triggers: ..." sentence.
            // Quote that value for YAML, keeping a trailing YAML comment out.
            if raw.starts_with(char::is_alphanumeric) && raw.contains(": ") {
                let sentence = raw.split_once(" #").map_or(raw, |(text, _)| text);
                description = Some(sentence.to_owned());
                mapping.push_str("description: ");
                mapping.push_str(&serde_json::to_string(sentence).map_err(|_| ())?);
            } else {
                // Parse just this line too: a quoted scalar cannot span lines.
                let scalar: serde_norway::Value = serde_norway::from_str(raw).map_err(|_| ())?;
                description = Some(scalar.as_str().ok_or(())?.to_owned());
                mapping.push_str(line);
            }
        } else {
            mapping.push_str(line);
        }
        mapping.push('\n');
    }
    Err(())
}

fn regular_file(dir: &File, name: &str) -> io::Result<File> {
    let path = Path::new(name);
    if !fs::stat(dir, path, FollowSymlinks::No)?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut options = OpenOptions::new();
    options.read(true)._cap_fs_ext_follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_primitives::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = fs::open(dir, path, &options)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

struct Header {
    version: Option<String>,
    description: Result<Option<String>, ()>,
}

fn skill_header(mut file: File) -> io::Result<Header> {
    let mut bytes = Vec::new();
    file.by_ref()
        .take(HEADER_BYTES as u64)
        .read_to_end(&mut bytes)?;
    // Decode only the header. A split UTF-8 character in a long Markdown body
    // is irrelevant. Require the closing delimiter to be a complete line.
    let at_eof = bytes.len() < HEADER_BYTES || file.metadata()?.len() <= HEADER_BYTES as u64;
    let mut end = 0;
    let mut closed = false;
    for (index, line) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
        end += line.len();
        let text = line.strip_suffix(b"\n").unwrap_or(line);
        if index > 0
            && text.strip_suffix(b"\r").unwrap_or(text) == b"---"
            && (line.ends_with(b"\n") || at_eof)
        {
            closed = true;
            break;
        }
    }
    let header = std::str::from_utf8(&bytes[..end]);
    let starts_header = bytes.starts_with(b"---\n") || bytes.starts_with(b"---\r\n");
    let description = if starts_header && closed {
        header.map_err(|_| ()).and_then(header_description)
    } else if bytes.trim_ascii_start().starts_with(b"---") || bytes.contains(&0) {
        Err(())
    } else {
        // No frontmatter: a valid Markdown document can use the manifest.
        // A partial last character at the read limit is still valid input.
        match std::str::from_utf8(&bytes) {
            Ok(_) => Ok(None),
            Err(e) if !at_eof && e.error_len().is_none() => Ok(None),
            Err(_) => Err(()),
        }
    };
    let version = if !closed && !at_eof && bytes.trim_ascii_start().starts_with(b"---") {
        // Keep legacy version discovery for unusually large headers. Such a
        // header is ineligible for the optional description.
        file.rewind()?;
        let mut original = String::new();
        file.read_to_string(&mut original)?;
        extract_fm_value(&original, "version")
    } else {
        header.ok().and_then(|s| extract_fm_value(s, "version"))
    };
    Ok(Header {
        version,
        description,
    })
}

#[derive(Deserialize)]
struct ManifestSummary {
    description: Option<String>,
}

fn manifest_info(file: File) -> Option<(usize, Option<String>)> {
    let length = file.metadata().ok()?.len();
    let (manifest, description): (serde_json::Value, _) = if length <= MANIFEST_BYTES as u64 {
        let bytes = octos_core::bounded_read::read_to_end_capped(file, MANIFEST_BYTES).ok()?;
        let description = serde_json::from_slice::<ManifestSummary>(&bytes)
            .ok()
            .and_then(|m| plain_text(m.description.as_deref()?));
        (serde_json::from_slice(&bytes).ok()?, description)
    } else {
        // Older clients still receive their historical tool count.
        (
            serde_json::from_reader(io::BufReader::new(file)).ok()?,
            None,
        )
    };
    let count = manifest
        .get("tools")
        .and_then(|v| v.as_array())
        .map_or(0, Vec::len);
    Some((count, description))
}

pub(super) fn list(skills: &Path) -> io::Result<Vec<SkillEntry>> {
    let path = std::path::absolute(skills)?;
    let direct = path
        .parent()
        .zip(path.file_name())
        .and_then(|(parent, name)| {
            let account = fs::open_ambient_dir(parent, cap_primitives::ambient_authority()).ok()?;
            fs::open_dir_nofollow(&account, Path::new(name)).ok()
        });
    let local_root = direct.is_some();
    let root = match direct {
        Some(dir) => dir,
        None => fs::open_ambient_dir(&path, cap_primitives::ambient_authority())?,
    };
    // Dot-directories include unpublished staging and rollback copies.
    let mut names: Vec<_> = fs::read_dir(&root, Path::new("."))?
        .filter_map(|entry| entry.ok().map(|e| e.file_name()))
        .filter(|name| !name.to_string_lossy().starts_with('.'))
        .collect();
    names.sort();
    Ok(names
        .iter()
        .filter_map(|name| entry(&root, local_root, &path, name))
        .collect())
}

fn entry(
    root: &File,
    local_root: bool,
    skills: &Path,
    name: &std::ffi::OsStr,
) -> Option<SkillEntry> {
    // An older local installation can be a symlink. Preserve its legacy
    // projection, but never attribute text reached through a link to a package.
    let path = skills.join(name);
    let direct = fs::open_dir_nofollow(root, Path::new(name)).ok();
    let eligible = local_root && direct.is_some();
    let dir =
        direct.or_else(|| fs::open_ambient_dir(&path, cap_primitives::ambient_authority()).ok())?;
    let file = |name: &str| {
        if let Ok(file) = regular_file(&dir, name) {
            return Some((file, eligible));
        }
        let linked = path.join(name);
        if linked.symlink_metadata().ok()?.is_symlink() && linked.metadata().ok()?.is_file() {
            return Some((File::open(linked).ok()?, false));
        }
        None
    };
    let skill = file("SKILL.md");
    if skill.is_none() && !path.join("SKILL.md").exists() {
        return None;
    }
    let (version, summary) = match skill.and_then(|(f, local)| Some((skill_header(f).ok()?, local)))
    {
        Some((header, local)) => (
            header.version,
            if local { header.description } else { Err(()) },
        ),
        None => (None, Err(())),
    };
    let (tool_count, fallback) = file("manifest.json")
        .and_then(|(f, local)| {
            let (count, summary) = manifest_info(f)?;
            Some((count, summary.filter(|_| local)))
        })
        .unwrap_or_default();
    let source: Option<SourceInfo> =
        file(".source").and_then(|(f, _)| serde_json::from_reader(io::BufReader::new(f)).ok());
    let receipt: Option<ReviewedInstallReceipt> = file(REVIEWED_INSTALL_RECEIPT_FILE)
        .and_then(|(f, _)| serde_json::from_reader(io::BufReader::new(f)).ok());
    Some(SkillEntry {
        name: name.to_string_lossy().into_owned(),
        description: summary.ok().and_then(|d| d.or(fallback)),
        version,
        tool_count,
        source_repo: source.map(|s| s.repo),
        source_commit: receipt.as_ref().map(|r| r.source_commit.clone()),
        reviewed_at: receipt.as_ref().map(|r| r.reviewed_at.clone()),
        artifact_sha256: receipt.and_then(|r| r.artifact_sha256),
    })
}

#[cfg(test)]
mod tests {
    use super::super::list_skills;
    use serde_json::{Value, json};
    use std::fs;

    #[test]
    fn installed_description_tracks_package_source_and_omits_invalid_values() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("demo");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("README.md"), "not a summary").unwrap();
        let header = dir.join("SKILL.md");
        let manifest = dir.join("manifest.json");
        let row = || serde_json::to_value(&list_skills(tmp.path()).unwrap()[0]).unwrap();
        fs::write(&header, "---\nname: demo\n---\n").unwrap();
        assert!(row().get("description").is_none());
        fs::write(
            &manifest,
            r#"{"tools":[{}], "description":"from manifest"}"#,
        )
        .unwrap();
        assert_eq!(row()["description"], "from manifest");
        fs::write(&header, b"broken \xff").unwrap();
        assert!(row().get("description").is_none());
        for (field, expected) in [
            (
                "description: Test. Triggers: rain, 天气",
                json!("Test. Triggers: rain, 天气"),
            ),
            (
                "description: 'Read C# <b>as text</b>'",
                json!("Read C# <b>as text</b>"),
            ),
            ("description: [bad]", Value::Null),
            ("description: one\ndescription: two", Value::Null),
            ("description: \"unfinished", Value::Null),
            ("description: line\n  continued", Value::Null),
            ("description: |\n  paragraph", Value::Null),
        ] {
            fs::write(&header, format!("---\nversion: 2\n{field}\n---\n")).unwrap();
            let skill = row();
            assert_eq!(skill["version"], "2");
            assert_eq!(skill["tool_count"], 1);
            assert_eq!(
                skill.get("description"),
                (!expected.is_null()).then_some(&expected)
            );
        }
        let boundary = "雨".repeat(341) + "a";
        for (text, allowed) in [(boundary.clone(), true), (boundary + "b", false)] {
            fs::write(
                &header,
                format!("---\ndescription: {text}\n---\n{}", "x".repeat(24000)),
            )
            .unwrap();
            assert_eq!(row().get("description").is_some(), allowed);
        }
        fs::write(&header, format!("---\nname: {}\n---\n", "x".repeat(16384))).unwrap();
        assert!(row().get("description").is_none());
        fs::write(&header, "plain body").unwrap();
        fs::write(&manifest, r#"{"description":"a","description":"b"}"#).unwrap();
        assert!(row().get("description").is_none());
        fs::write(
            &manifest,
            format!(
                r#"{{"description":"a","padding":"{}","tools":[1]}}"#,
                "x".repeat(65536)
            ),
        )
        .unwrap();
        assert_eq!(
            (row().get("description"), row()["tool_count"].as_u64()),
            (None, Some(1))
        );
    }
}
