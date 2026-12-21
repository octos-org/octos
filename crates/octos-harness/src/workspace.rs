use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use cap_primitives::{ambient_authority, fs as cap};
use eyre::{Result, bail, eyre};

const MAX_FILE: u64 = 8 * 1024 * 1024;
const MAX_MEMORY_BYTES: usize = 16 * 1024;
static TEMP_FILE_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub(crate) struct Workspace {
    root: PathBuf,
    dir: Arc<File>,
    read_roots: Vec<(PathBuf, Arc<File>)>,
}

pub(crate) struct Location {
    dir: File,
    relative: PathBuf,
}

impl Workspace {
    pub(crate) fn new(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        let dir = cap::open_ambient_dir(&root, ambient_authority())?;
        Ok(Self {
            root,
            dir: Arc::new(dir),
            read_roots: Vec::new(),
        })
    }

    pub(crate) fn with_read_roots(mut self, roots: Vec<PathBuf>) -> Self {
        let mut opened = Vec::new();
        for raw in roots {
            if let Ok(canon) = raw.canonicalize()
                && canon != self.root
                && !opened.iter().any(|(existing, _)| existing == &canon)
                && let Ok(dir) = cap::open_ambient_dir(&canon, ambient_authority())
            {
                opened.push((canon, Arc::new(dir)));
            }
        }
        self.read_roots = opened;
        self
    }

    pub(crate) fn read_root_paths(&self) -> Vec<PathBuf> {
        self.read_roots.iter().map(|(p, _)| p.clone()).collect()
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Locate a file for read-only access, permitting configured read-only roots
    /// (such as installed skill directories) in addition to the session workspace.
    pub(crate) fn locate_read(&self, input: &Path, confined: bool) -> Result<Location> {
        match self.locate(input, confined) {
            Ok(loc) => Ok(loc),
            Err(err) if confined && input.is_absolute() => {
                for (root, dir) in &self.read_roots {
                    if let Ok(relative) = input.strip_prefix(root)
                        && relative
                            .components()
                            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
                    {
                        return Ok(Location {
                            dir: dir.try_clone()?,
                            relative: if relative.as_os_str().is_empty() {
                                ".".into()
                            } else {
                                relative.to_owned()
                            },
                        });
                    }
                }
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    pub(crate) fn locate(&self, input: &Path, confined: bool) -> Result<Location> {
        let input = if input.as_os_str().is_empty() {
            Path::new(".")
        } else {
            input
        };
        if !confined
            && (input.is_absolute() || input.components().any(|c| c == Component::ParentDir))
        {
            let absolute = self.root.join(input);
            let mut components = absolute.components();
            let drive = components
                .next()
                .ok_or_else(|| eyre!("invalid absolute path"))?;
            let mut separator = PathBuf::from(drive.as_os_str());
            if matches!(drive, Component::Prefix(_)) {
                separator.push(std::path::MAIN_SEPARATOR.to_string());
                components.next();
            }
            let relative = components.as_path();
            return Ok(Location {
                dir: cap::open_ambient_dir(&separator, ambient_authority())?,
                relative: if relative.as_os_str().is_empty() {
                    ".".into()
                } else {
                    relative.to_owned()
                },
            });
        }
        let relative = if input.is_absolute() {
            input.strip_prefix(&self.root)?
        } else {
            input
        };
        if relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        {
            bail!("path must stay inside the session workspace");
        }
        Ok(Location {
            dir: self.dir.try_clone()?,
            relative: if relative.as_os_str().is_empty() {
                ".".into()
            } else {
                relative.to_owned()
            },
        })
    }
}

impl Location {
    pub(crate) fn read(&self) -> Result<Vec<u8>> {
        let mut options = cap::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        cap::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
        let file = cap::open(&self.dir, &self.relative, &options)?;
        if !file.metadata()?.is_file() {
            bail!("path is not a regular file");
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE {
            bail!("file exceeds 8 MiB; inspect a range with exec_command");
        }
        Ok(bytes)
    }

    pub(crate) fn text(&self) -> Result<String> {
        Ok(String::from_utf8(self.read()?)?)
    }

    pub(crate) fn exists(&self) -> Result<bool> {
        match cap::stat(&self.dir, &self.relative, cap::FollowSymlinks::No) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn ensure_regular_file(&self) -> Result<()> {
        let meta = cap::stat(&self.dir, &self.relative, cap::FollowSymlinks::No)?;
        if !meta.is_file() {
            bail!("path is not a regular file");
        }
        Ok(())
    }

    pub(crate) fn permissions(&self) -> Result<cap::Permissions> {
        let meta = cap::stat(&self.dir, &self.relative, cap::FollowSymlinks::No)?;
        Ok(meta.permissions())
    }

    pub(crate) fn is_dir(&self) -> Result<bool> {
        Ok(cap::stat(&self.dir, &self.relative, cap::FollowSymlinks::Yes)?.is_dir())
    }

    pub(crate) fn list(&self) -> Result<String> {
        let entries: Vec<_> = cap::read_dir(&self.dir, &self.relative)?
            .take(201)
            .map(|entry| {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let suffix = if entry.file_type()?.is_dir() { "/" } else { "" };
                Ok(format!("{name}{suffix}"))
            })
            .collect::<io::Result<_>>()?;
        let mut entries = entries;
        entries.sort_unstable();
        if entries.len() > 200 {
            entries.truncate(200);
            entries.push("[directory listing truncated]".into());
        }
        Ok(entries.join("\n"))
    }

    pub(crate) fn write(
        &self,
        bytes: &[u8],
        create_parents: bool,
        create_only: bool,
    ) -> Result<()> {
        self.write_with_permissions(bytes, create_parents, create_only, None)
    }

    pub(crate) fn write_with_permissions(
        &self,
        bytes: &[u8],
        create_parents: bool,
        create_only: bool,
        explicit_permissions: Option<cap::Permissions>,
    ) -> Result<()> {
        let parent = self
            .relative
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = self
            .relative
            .file_name()
            .ok_or_else(|| eyre!("a filename is required"))?;
        if create_parents {
            for directory in parent.ancestors().collect::<Vec<_>>().into_iter().rev() {
                if directory.as_os_str().is_empty() || directory == Path::new(".") {
                    continue;
                }
                if let Err(error) = cap::create_dir(&self.dir, directory, &cap::DirOptions::new())
                    && error.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(error.into());
                }
            }
        }
        let parent = cap::open_dir(&self.dir, parent)?;
        let name = Path::new(name);
        let existing_permissions = match cap::stat(&parent, name, cap::FollowSymlinks::No) {
            Ok(metadata) if metadata.is_file() && !create_only => Some(metadata.permissions()),
            Ok(_) if create_only => return Err(eyre!("file already exists")),
            Ok(_) => return Err(eyre!("write target must be a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let permissions = explicit_permissions.or(existing_permissions);
        let temp = format!(
            ".octos-write-{}-{}",
            std::process::id(),
            TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed)
        );
        let temp = Path::new(&temp);
        let mut file = cap::open(
            &parent,
            temp,
            cap::OpenOptions::new().write(true).create_new(true),
        )?;
        let result = (|| -> io::Result<()> {
            file.write_all(bytes)?;
            drop(file);
            if let Some(permissions) = permissions {
                cap::set_permissions(&parent, temp, permissions)?;
            }
            if create_only {
                cap::hard_link(&parent, temp, &parent, name)?;
                cap::remove_file(&parent, temp)
            } else {
                cap::rename(&parent, temp, &parent, name)
            }
        })();
        if result.is_err() {
            let _ = cap::remove_file(&parent, temp);
        }
        result?;
        Ok(())
    }

    pub(crate) fn remove(&self) -> Result<()> {
        cap::remove_file(&self.dir, &self.relative)?;
        Ok(())
    }
}

/// Return existing installed skill directories that may be opened read-only
/// (for reading `SKILL.md` and `references/*.md` under workspace confinement).
pub fn skill_read_roots(workspace: &Path, data_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for rel in [".octos/skills", ".agents/skills"] {
        let p = workspace.join(rel);
        if p.is_dir() {
            roots.push(p);
        }
    }
    if let Some(data) = data_dir {
        let p = data.join("skills");
        if p.is_dir() {
            roots.push(p);
        }
    }
    roots
}

/// Load root instructions, optional `MEMORY.md` files, and a bounded catalog of skills.
/// Always includes the long-term memory maintenance hint (for interactive REPL and `octos serve`).
pub fn instructions(workspace: &Path, data_dir: Option<&Path>) -> Result<String> {
    build_instructions(workspace, data_dir, true)
}

/// Same as [`instructions`], but omits the long-term memory write hint unless an existing
/// `MEMORY.md` file was loaded (for one-shot/headless runs to avoid unsolicited `.octos/MEMORY.md` files).
pub fn instructions_without_memory_hint(
    workspace: &Path,
    data_dir: Option<&Path>,
) -> Result<String> {
    build_instructions(workspace, data_dir, false)
}

fn build_instructions(
    workspace: &Path,
    data_dir: Option<&Path>,
    hint_when_absent: bool,
) -> Result<String> {
    let mut text = String::new();
    let workspace = Workspace::new(workspace)?;
    load_instruction(
        &workspace,
        Path::new("AGENTS.md"),
        "Workspace AGENTS.md",
        &mut text,
    );
    let mut has_memory = load_memory(
        &workspace,
        Path::new(".octos/MEMORY.md"),
        "Project MEMORY.md",
        &mut text,
    );
    add_skills(&workspace, Path::new(".octos/skills"), &mut text);
    add_skills(&workspace, Path::new(".agents/skills"), &mut text);
    if let Some(data_dir) = data_dir {
        match Workspace::new(data_dir) {
            Ok(data) => {
                let ws_octos = workspace
                    .root()
                    .join(".octos")
                    .canonicalize()
                    .unwrap_or_else(|_| workspace.root().join(".octos"));
                let same_as_ws_octos = data.root() == ws_octos;
                if data.root() != workspace.root() {
                    load_instruction(
                        &data,
                        Path::new("AGENTS.md"),
                        "Operator AGENTS.md",
                        &mut text,
                    );
                }
                if !same_as_ws_octos {
                    has_memory |=
                        load_memory(&data, Path::new("MEMORY.md"), "User MEMORY.md", &mut text);
                    add_skills(&data, Path::new("skills"), &mut text);
                }
            }
            Err(error) => {
                let not_found = error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound);
                if !not_found {
                    eprintln!(
                        "warning: skipping unreadable data_dir {}: {error}",
                        data_dir.display()
                    );
                }
            }
        }
    }
    if hint_when_absent || has_memory {
        text.push_str(
            "\nLong-term Memory\nYou may maintain concise persistent project memory in `.octos/MEMORY.md` (and global user memory in `<data_dir>/MEMORY.md` when available) directly with `edit_file` or `write_file`.\n",
        );
    }
    Ok(text)
}

fn load_memory(workspace: &Workspace, path: &Path, label: &str, text: &mut String) -> bool {
    let Ok(file) = workspace.locate(path, true) else {
        return false;
    };
    if !matches!(file.exists(), Ok(true)) {
        return false;
    }
    if let Ok(body) = file.text() {
        let trimmed = body.trim();
        if !trimmed.is_empty() {
            text.push_str(&format!(
                "\n{label}\n{}\n",
                crate::context::shorten(trimmed, MAX_MEMORY_BYTES)
            ));
            return true;
        }
    }
    false
}

fn load_instruction(workspace: &Workspace, path: &Path, label: &str, text: &mut String) {
    let Ok(file) = workspace.locate(path, true) else {
        return;
    };
    if !matches!(file.exists(), Ok(true)) {
        return;
    }
    match file.text() {
        Ok(body) => {
            text.push_str(&format!(
                "\n{label}\n{}\n",
                crate::context::shorten(&body, 16_000)
            ));
        }
        Err(error) => {
            eprintln!(
                "warning: skipping unreadable instruction {}: {error}",
                workspace.root().join(path).display()
            );
        }
    }
}

fn add_skills(workspace: &Workspace, dir: &Path, text: &mut String) {
    let Ok(location) = workspace.locate(dir, true) else {
        return;
    };
    if !matches!(location.exists(), Ok(true)) {
        return;
    }
    let read = match cap::read_dir(&workspace.dir, dir) {
        Ok(read) => read,
        Err(error) => {
            eprintln!(
                "warning: skipping unreadable skills directory {}: {error}",
                workspace.root().join(dir).display()
            );
            return;
        }
    };
    let mut entries = Vec::new();
    for entry in read.take(32) {
        match entry {
            Ok(entry) => entries.push(entry),
            Err(error) => {
                eprintln!(
                    "warning: skipping unreadable entry in {}: {error}",
                    workspace.root().join(dir).display()
                );
            }
        }
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if !matches!(entry.file_type(), Ok(ft) if ft.is_dir()) {
            continue;
        }
        let path = dir.join(entry.file_name()).join("SKILL.md");
        let Ok(skill) = workspace.locate(&path, true) else {
            continue;
        };
        if !matches!(skill.exists(), Ok(true)) {
            continue;
        }
        match skill.text() {
            Ok(content) => {
                const TOTAL_SKILL_BUDGET: usize = 40_000;
                const PER_SKILL_BUDGET: usize = 12_000;
                if text.len() >= TOTAL_SKILL_BUDGET {
                    break;
                }
                let skill_dir = dir.join(entry.file_name());
                let full_skill_path = workspace.root().join(&path);
                text.push_str(&format!(
                    "\nSkill {}\n{}\n",
                    full_skill_path.display(),
                    crate::context::shorten(
                        &content,
                        (TOTAL_SKILL_BUDGET - text.len()).min(PER_SKILL_BUDGET)
                    )
                ));
                let refs_dir = workspace.root().join(&skill_dir).join("references");
                if refs_dir.is_dir() {
                    let mut ref_files = Vec::new();
                    collect_reference_files(&refs_dir, &refs_dir, &mut ref_files, 2);
                    ref_files.sort();
                    if !ref_files.is_empty() && text.len() < TOTAL_SKILL_BUDGET {
                        let list = ref_files
                            .iter()
                            .take(40)
                            .map(|rel| refs_dir.join(rel).display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ");
                        text.push_str(&format!(
                            "Skill references (read on demand with read_file): {}\n",
                            crate::context::shorten(
                                &list,
                                (TOTAL_SKILL_BUDGET - text.len()).min(2000)
                            )
                        ));
                    }
                }
            }
            Err(error) => {
                eprintln!(
                    "warning: skipping unreadable skill {}: {error}",
                    workspace.root().join(&path).display()
                );
            }
        }
    }
}

fn collect_reference_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_reference_files(root, &p, out, depth - 1);
        } else if p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            && let Ok(rel) = p.strip_prefix(root)
        {
            out.push(rel.to_path_buf());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_loads_global_and_project_memory_and_caps_at_16k() {
        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();

        // Interactive/serve default preserves the Long-term Memory hint even before any file exists.
        let base = instructions(ws.path(), Some(data.path())).unwrap();
        assert!(base.contains("Long-term Memory"));
        assert!(!base.contains("Project MEMORY.md"));
        assert!(!base.contains("User MEMORY.md"));

        // One-shot mode skips the Long-term Memory write hint when no MEMORY.md file exists.
        let one_shot_base = instructions_without_memory_hint(ws.path(), Some(data.path())).unwrap();
        assert!(!one_shot_base.contains("Long-term Memory"));
        assert!(!one_shot_base.contains("Project MEMORY.md"));
        assert!(!one_shot_base.contains("User MEMORY.md"));

        // Present files are loaded, truncated to 16 KiB, and include the maintenance hint in both modes.
        std::fs::create_dir_all(ws.path().join(".octos")).unwrap();
        std::fs::write(
            ws.path().join(".octos/MEMORY.md"),
            "Remember: run cargo clippy",
        )
        .unwrap();
        let big_global = "x".repeat(MAX_MEMORY_BYTES + 2048);
        std::fs::write(data.path().join("MEMORY.md"), &big_global).unwrap();

        for loaded in [
            instructions(ws.path(), Some(data.path())).unwrap(),
            instructions_without_memory_hint(ws.path(), Some(data.path())).unwrap(),
        ] {
            assert!(loaded.contains("Long-term Memory"));
            assert!(loaded.contains("Project MEMORY.md\nRemember: run cargo clippy"));
            assert!(loaded.contains("User MEMORY.md"));
            assert!(loaded.len() < MAX_MEMORY_BYTES + 2048);
        }
    }

    #[test]
    fn instructions_skips_missing_data_dir_dangling_symlinks_non_utf8_and_dedups_ws_octos() {
        let ws = tempfile::tempdir().unwrap();
        let octos_dir = ws.path().join(".octos");
        let bad_skill = octos_dir.join("skills/bad-utf8");
        let good_skill = octos_dir.join("skills/good");
        let dangling_skill = octos_dir.join("skills/dangling");
        std::fs::create_dir_all(&bad_skill).unwrap();
        std::fs::create_dir_all(&good_skill).unwrap();
        std::fs::create_dir_all(&dangling_skill).unwrap();

        std::fs::write(octos_dir.join("MEMORY.md"), "unique-project-memory").unwrap();
        std::fs::write(bad_skill.join("SKILL.md"), [0xff, 0xfe, 0x00]).unwrap();
        std::fs::write(good_skill.join("SKILL.md"), "good-skill-body").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                ws.path().join("does-not-exist"),
                dangling_skill.join("SKILL.md"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                ws.path().join("missing-agents"),
                ws.path().join("AGENTS.md"),
            )
            .unwrap();
        }

        // Missing data_dir does not error.
        let missing_data = ws.path().join("nonexistent-data-dir");
        let loaded = instructions(ws.path(), Some(&missing_data)).unwrap();
        assert!(loaded.contains("good-skill-body"));
        assert!(loaded.contains("unique-project-memory"));

        // Passing data_dir == <workspace>/.octos does not double-load MEMORY.md or skills.
        let deduped = instructions(ws.path(), Some(&octos_dir)).unwrap();
        assert_eq!(deduped.matches("unique-project-memory").count(), 1);
        assert_eq!(deduped.matches("good-skill-body").count(), 1);
    }

    #[test]
    fn read_roots_allow_reading_installed_skill_references_without_allowing_writes() {
        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let ref_file = data.path().join("skills/demo/references/guide.md");
        std::fs::create_dir_all(ref_file.parent().unwrap()).unwrap();
        std::fs::write(data.path().join("skills/demo/SKILL.md"), "# Demo skill").unwrap();
        std::fs::write(&ref_file, "Reference details").unwrap();

        let roots = skill_read_roots(ws.path(), Some(data.path()));
        let workspace = Workspace::new(ws.path()).unwrap().with_read_roots(roots);

        let canon_ref = ref_file.canonicalize().unwrap();
        let loc = workspace.locate_read(&canon_ref, true).unwrap();
        assert_eq!(loc.text().unwrap(), "Reference details");

        // Regular locate (used by write_file/edit_file) must still reject paths outside workspace.
        assert!(workspace.locate(&canon_ref, true).is_err());

        // Instructions include reference path hints.
        let loaded = instructions(ws.path(), Some(data.path())).unwrap();
        assert!(loaded.contains("Skill references (read on demand with read_file):"));
        assert!(loaded.contains("guide.md"));
    }
}
