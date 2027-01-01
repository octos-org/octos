//! Local `SKILL.md` discovery, confined reads, and SSRF/symlink-hardened skill installation.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use octos_harness::net_guard::{
    allow_private_urls, build_pinned_http_client, read_bounded_response_bytes,
    validate_http_url_static, validate_resolved_ips,
};
use octos_ui_protocol::SkillSummary;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;

const MAX_SKILL_BYTES: usize = 512 * 1024;
const MAX_SKILL_TREE_FILES: usize = 256;
const MAX_SKILL_TREE_BYTES: u64 = 16 * 1024 * 1024;
const SKILL_COMPANION_DIRS: &[&str] = &["references", "agents", "workflows"];

/// Scan a workspace and optional data directory for `SKILL.md` / `AGENTS.md` files (read-only).
pub fn list_local_skills(roots: &[&Path]) -> Vec<SkillSummary> {
    let bundled = octos_harness::bundled_skills_dir();
    list_local_skills_with_bundled(roots, bundled.as_deref())
}

/// Verify that `candidate` is a regular non-symlink file with no symlink components under `root`
/// and whose canonical path stays strictly inside `root.canonicalize()`.
pub(crate) fn confined_skill_file(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let canon_root = root.canonicalize().ok()?;
    let rel = candidate.strip_prefix(root).ok()?;
    let mut cur = root.to_path_buf();
    let mut comps = rel.components().peekable();
    while let Some(comp) = comps.next() {
        let std::path::Component::Normal(part) = comp else {
            return None;
        };
        cur.push(part);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        if comps.peek().is_some() {
            if !meta.is_dir() {
                return None;
            }
        } else if !meta.is_file() {
            return None;
        }
    }
    let canon = cur.canonicalize().ok()?;
    if !canon.starts_with(&canon_root) {
        return None;
    }
    Some(canon)
}

/// Read a bounded UTF-8 text file after verifying it is a non-symlink regular file under `root`.
pub(crate) fn read_confined_skill_file(roots: &[&Path], raw_path: &str) -> eyre::Result<String> {
    use std::io::Read as _;

    let candidate = Path::new(raw_path);
    let mut matched: Option<PathBuf> = None;
    for root in roots {
        if let Some(canon) = confined_skill_file(root, candidate) {
            matched = Some(canon);
            break;
        }
    }
    let Some(canon) = matched else {
        eyre::bail!("skill path is not a regular file inside allowed roots");
    };
    let file = std::fs::File::open(&canon)?;
    let mut buf = Vec::new();
    file.take((MAX_SKILL_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_SKILL_BYTES {
        eyre::bail!("skill file exceeds maximum size of {MAX_SKILL_BYTES} bytes");
    }
    Ok(String::from_utf8_lossy(&buf).to_string())
}

fn list_local_skills_with_bundled(
    roots: &[&Path],
    bundled_dir: Option<&Path>,
) -> Vec<SkillSummary> {
    let mut out = Vec::new();
    let mut seen_named = std::collections::HashSet::new();
    for root in roots {
        if !root.exists() {
            continue;
        }
        for filename in ["AGENTS.md", "SKILL.md"] {
            let candidate = root.join(filename);
            if let Some(canon) = confined_skill_file(root, &candidate) {
                out.push(SkillSummary {
                    name: filename.to_string(),
                    path: candidate.to_string_lossy().to_string(),
                    description: first_non_empty_line(&canon),
                });
            }
        }
        let skills_dir = root.join("skills");
        if std::fs::symlink_metadata(&skills_dir)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            && let Ok(rd) = std::fs::read_dir(&skills_dir)
        {
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                if !entry
                    .file_type()
                    .is_ok_and(|ft| !ft.is_symlink() && ft.is_dir())
                {
                    continue;
                }
                let p = entry.path().join("SKILL.md");
                if let Some(canon) = confined_skill_file(root, &p) {
                    let name = entry.file_name().to_string_lossy().to_string();
                    seen_named.insert(name.clone());
                    out.push(SkillSummary {
                        name,
                        path: p.to_string_lossy().to_string(),
                        description: first_non_empty_line(&canon),
                    });
                }
            }
        }
    }
    if let Some(bundled) = bundled_dir
        && std::fs::symlink_metadata(bundled)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
        && let Ok(rd) = std::fs::read_dir(bundled)
    {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if !entry
                .file_type()
                .is_ok_and(|ft| !ft.is_symlink() && ft.is_dir())
            {
                continue;
            }
            let p = entry.path().join("SKILL.md");
            if let Some(canon) = confined_skill_file(bundled, &p) {
                let name = entry.file_name().to_string_lossy().to_string();
                if seen_named.insert(name.clone()) {
                    out.push(SkillSummary {
                        name,
                        path: p.to_string_lossy().to_string(),
                        description: first_non_empty_line(&canon),
                    });
                }
            }
        }
    }
    out
}

fn first_non_empty_line(path: &Path) -> Option<String> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(64 * 1024).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines().map(str::trim);
    if lines.next() == Some("---") {
        let mut frontmatter_desc = None;
        for line in lines.by_ref() {
            if line == "---" {
                break;
            }
            if let Some(rest) = line.strip_prefix("description:") {
                let v = rest.trim().trim_matches('"').trim_matches('\'');
                if !v.is_empty() {
                    frontmatter_desc = Some(v.chars().take(120).collect());
                }
            }
        }
        if frontmatter_desc.is_some() {
            return frontmatter_desc;
        }
        return lines
            .find(|l| !l.is_empty())
            .map(|l| l.trim_start_matches('#').trim().chars().take(120).collect());
    }
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("---"))
        .map(|l| l.trim_start_matches('#').trim().chars().take(120).collect())
}

/// Validate a skill directory name against path traversal and invalid characters.
pub fn validate_skill_name(raw: &str) -> eyre::Result<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 64 {
        eyre::bail!("skill name must be 1..=64 characters");
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        eyre::bail!("invalid skill name `{name}`: path separators are not allowed");
    }
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if !first_ok || !rest_ok {
        eyre::bail!(
            "invalid skill name `{name}`: use ASCII letters, digits, `-`, or `_` starting with a letter/digit"
        );
    }
    Ok(name.to_string())
}

/// Infer a safe skill directory name from a git URL or local file/directory path.
pub fn infer_skill_name(source: &str) -> String {
    let trimmed = source.trim().trim_end_matches(['/', '\\']);
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let mut segment = without_git
        .rsplit(['/', '\\', ':'])
        .next()
        .unwrap_or("skill");
    if segment.eq_ignore_ascii_case("skill.md") {
        segment = without_git
            .rsplit(['/', '\\', ':'])
            .nth(1)
            .unwrap_or("skill");
    }
    let without_ext = segment
        .strip_suffix(".md")
        .or_else(|| segment.strip_suffix(".MD"))
        .unwrap_or(segment);
    let sanitized: String = without_ext
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = sanitized.trim_matches(['-', '_']);
    if cleaned.is_empty() {
        "skill".to_string()
    } else {
        cleaned.chars().take(64).collect()
    }
}

/// Install a `SKILL.md` (and companion `references/`, `agents/`, `workflows/` directories when
/// installing from a local directory or Git repository) into `<data_dir>/skills/<name>/`.
pub async fn install_skill(
    data_dir: &Path,
    source: &str,
    name_override: Option<&str>,
) -> eyre::Result<SkillSummary> {
    let source = source.trim();
    if source.is_empty() || source.contains('\0') {
        eyre::bail!("skill source cannot be empty");
    }
    let inferred = infer_skill_name(source);
    let name = validate_skill_name(name_override.unwrap_or(&inferred))?;

    let is_remote = source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("git@");
    if !is_remote {
        let p = Path::new(source);
        if p.is_dir() {
            return install_skill_dir(data_dir, p, &name, &mut 0, &mut 0);
        }
    }

    let content = fetch_skill_markdown(source).await?;
    write_single_skill_markdown(data_dir, &name, &content, source)
}

/// Expand clean GitHub `owner/repo` shorthand into `https://github.com/owner/repo`
/// when `raw` is neither a URL nor an existing local path.
pub fn normalize_skill_source(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("git@")
        || trimmed.starts_with('/')
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.starts_with('~')
        || Path::new(trimmed).exists()
    {
        return trimmed.to_string();
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() == 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && *p != "."
                && *p != ".."
                && !p.starts_with('-')
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        })
    {
        let repo = parts[1].strip_suffix(".git").unwrap_or(parts[1]);
        if !repo.is_empty() {
            return format!("https://github.com/{}/{}", parts[0], repo);
        }
    }
    trimmed.to_string()
}

const MAX_BUNDLE_SKILLS: usize = 32;

#[derive(Debug, Clone, Copy)]
struct BundleInstallOptions {
    allow_nested: bool,
    allow_overwrite_existing: bool,
    allow_official_names: bool,
}

fn is_official_extension_skill_name(name: &str) -> bool {
    crate::ext::OFFICIAL_EXTENSIONS.iter().any(|ext| {
        ext.has_skill
            && (ext.name.eq_ignore_ascii_case(name)
                || ext
                    .extra_skills
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(name)))
    })
}

/// Install one or more skills from a direct `.md` URL, GitHub `owner/repo` shorthand,
/// Git repository URL (root `SKILL.md` and/or nested `skills/*/SKILL.md`), or local path.
pub async fn install_skill_from_source(
    data_dir: &Path,
    source: &str,
    rev: Option<&str>,
    name_override: Option<&str>,
) -> eyre::Result<Vec<SkillSummary>> {
    let normalized = normalize_skill_source(source);
    if normalized.is_empty() || normalized.contains('\0') {
        eyre::bail!("skill source cannot be empty");
    }
    let explicit_name = name_override.map(str::trim).filter(|s| !s.is_empty());
    let inferred = infer_skill_name(&normalized);
    let primary_name = validate_skill_name(explicit_name.unwrap_or(&inferred))?;
    let rev = rev.map(str::trim).filter(|s| !s.is_empty());
    let opts = if explicit_name.is_some() {
        // Explicit single-skill target: do not unpack arbitrary repo-chosen `skills/*` names.
        BundleInstallOptions {
            allow_nested: false,
            allow_overwrite_existing: true,
            allow_official_names: false,
        }
    } else {
        // Multi-skill third-party repo: never silently hijack existing or official skills.
        BundleInstallOptions {
            allow_nested: true,
            allow_overwrite_existing: false,
            allow_official_names: false,
        }
    };
    install_skill_bundle_with_options(data_dir, &normalized, rev, &primary_name, opts).await
}

/// Install the primary skill plus any nested `skills/<subname>/SKILL.md` packages from a local
/// directory or a Git repository (optionally pinned to `rev`), preserving companion directories
/// (`references/`, `agents/`, `workflows/`).
pub async fn install_skill_bundle(
    data_dir: &Path,
    source: &str,
    rev: Option<&str>,
    primary_name: &str,
) -> eyre::Result<Vec<SkillSummary>> {
    install_skill_bundle_with_options(
        data_dir,
        source,
        rev,
        primary_name,
        BundleInstallOptions {
            allow_nested: true,
            allow_overwrite_existing: true,
            allow_official_names: true,
        },
    )
    .await
}

async fn install_skill_bundle_with_options(
    data_dir: &Path,
    source: &str,
    rev: Option<&str>,
    primary_name: &str,
    opts: BundleInstallOptions,
) -> eyre::Result<Vec<SkillSummary>> {
    let source = source.trim();
    if source.is_empty() || source.contains('\0') {
        eyre::bail!("skill source cannot be empty");
    }
    let primary_name = validate_skill_name(primary_name)?;
    let rev = rev.map(str::trim).filter(|s| !s.is_empty());
    let is_remote = source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("git@");

    if !is_remote {
        let p = Path::new(source);
        if p.is_dir() {
            return install_bundle_from_dir(data_dir, p, &primary_name, opts);
        }
        if !opts.allow_official_names && is_official_extension_skill_name(&primary_name) {
            eyre::bail!(
                "refusing to overwrite official extension skill `{primary_name}` from third-party source"
            );
        }
        if !opts.allow_overwrite_existing && data_dir.join("skills").join(&primary_name).exists() {
            eyre::bail!(
                "skill `{primary_name}` already exists; remove it first before reinstalling"
            );
        }
        return Ok(vec![
            install_skill(data_dir, source, Some(&primary_name)).await?,
        ]);
    }

    // Direct raw markdown URLs do not need a git clone (only when no Git `rev` pin was requested).
    if rev.is_none()
        && (source.starts_with("http://") || source.starts_with("https://"))
        && (source.ends_with(".md") || source.contains("raw.githubusercontent.com"))
    {
        if !opts.allow_official_names && is_official_extension_skill_name(&primary_name) {
            eyre::bail!(
                "refusing to overwrite official extension skill `{primary_name}` from third-party source"
            );
        }
        if !opts.allow_overwrite_existing && data_dir.join("skills").join(&primary_name).exists() {
            eyre::bail!(
                "skill `{primary_name}` already exists; remove it first before reinstalling"
            );
        }
        if let Some(content) = fetch_skill_markdown_http_only(source).await? {
            return Ok(vec![write_single_skill_markdown(
                data_dir,
                &primary_name,
                &content,
                source,
            )?]);
        }
    }

    let tmp_dir =
        std::env::temp_dir().join(format!("octos-skill-{}", uuid::Uuid::now_v7().simple()));
    let cloned = clone_skill_repo(source, rev, &tmp_dir).await;
    let result = match cloned {
        Ok(()) => install_bundle_from_dir(data_dir, &tmp_dir, &primary_name, opts),
        Err(err) => {
            // Never silently bypass a pinned `rev` to unpinned `main`/`master` via HTTP fallback.
            if rev.is_some() {
                Err(err)
            } else {
                match fetch_skill_markdown_http_only(source).await {
                    Ok(Some(content)) => {
                        if !opts.allow_official_names
                            && is_official_extension_skill_name(&primary_name)
                        {
                            Err(eyre::eyre!(
                                "refusing to overwrite official extension skill `{primary_name}` from third-party source"
                            ))
                        } else if !opts.allow_overwrite_existing
                            && data_dir.join("skills").join(&primary_name).exists()
                        {
                            Err(eyre::eyre!(
                                "skill `{primary_name}` already exists; remove it first before reinstalling"
                            ))
                        } else {
                            write_single_skill_markdown(data_dir, &primary_name, &content, source)
                                .map(|s| vec![s])
                        }
                    }
                    _ => Err(err),
                }
            }
        }
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);
    result
}

fn read_bounded_skill_file(path: &Path) -> eyre::Result<String> {
    use std::io::Read as _;

    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take((MAX_SKILL_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_SKILL_BYTES {
        eyre::bail!("SKILL.md exceeds maximum allowed size ({MAX_SKILL_BYTES} bytes)");
    }
    Ok(String::from_utf8(buf)?)
}

fn write_single_skill_markdown(
    data_dir: &Path,
    name: &str,
    content: &str,
    source: &str,
) -> eyre::Result<SkillSummary> {
    if content.trim().is_empty() {
        eyre::bail!("SKILL.md from `{source}` is empty");
    }
    if content.len() > MAX_SKILL_BYTES {
        eyre::bail!("SKILL.md exceeds maximum allowed size ({MAX_SKILL_BYTES} bytes)");
    }
    let skills_root = data_dir.join("skills");
    let dest_dir = skills_root.join(name);
    std::fs::create_dir_all(&dest_dir)?;
    let dest_file = dest_dir.join("SKILL.md");
    std::fs::write(&dest_file, content)?;
    Ok(SkillSummary {
        name: name.to_string(),
        path: dest_file.to_string_lossy().to_string(),
        description: first_non_empty_line(&dest_file),
    })
}

fn install_bundle_from_dir(
    data_dir: &Path,
    repo_root: &Path,
    primary_name: &str,
    opts: BundleInstallOptions,
) -> eyre::Result<Vec<SkillSummary>> {
    let canon_repo = std::fs::canonicalize(repo_root)?;
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    let root_skill_md = repo_root.join("SKILL.md");
    if std::fs::symlink_metadata(&root_skill_md)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
    {
        candidates.push((primary_name.to_string(), repo_root.to_path_buf()));
    }
    let nested_root = repo_root.join("skills");
    if opts.allow_nested
        && let Ok(nr_meta) = std::fs::symlink_metadata(&nested_root)
        && !nr_meta.file_type().is_symlink()
        && nr_meta.is_dir()
        && std::fs::canonicalize(&nested_root).is_ok_and(|c| c.starts_with(&canon_repo))
    {
        let mut entries: Vec<_> = std::fs::read_dir(&nested_root)?
            .flatten()
            .filter(|e| {
                let p = e.path();
                std::fs::symlink_metadata(&p)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                    && std::fs::canonicalize(&p).is_ok_and(|c| c.starts_with(&canon_repo))
                    && std::fs::symlink_metadata(p.join("SKILL.md"))
                        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
            })
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let raw_name = entry.file_name().to_string_lossy().to_string();
            let valid_name = validate_skill_name(&raw_name)?;
            if candidates
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case(&valid_name))
            {
                continue;
            }
            candidates.push((valid_name, entry.path()));
        }
    }
    if candidates.is_empty() {
        eyre::bail!("no SKILL.md found in {}", repo_root.display());
    }
    if candidates.len() > MAX_BUNDLE_SKILLS {
        eyre::bail!(
            "skill bundle contains {} skills, exceeding maximum allowed ({MAX_BUNDLE_SKILLS})",
            candidates.len()
        );
    }

    // Pre-validate all target names and collision rules BEFORE writing any files.
    let skills_root = data_dir.join("skills");
    for (target_name, _) in &candidates {
        if !opts.allow_official_names && is_official_extension_skill_name(target_name) {
            eyre::bail!(
                "refusing to overwrite official extension skill `{target_name}` from third-party source"
            );
        }
        if !opts.allow_overwrite_existing && skills_root.join(target_name).exists() {
            eyre::bail!(
                "skill `{target_name}` already exists; remove it first or install a single named skill"
            );
        }
    }

    let mut installed = Vec::with_capacity(candidates.len());
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    for (target_name, src_dir) in candidates {
        installed.push(install_skill_dir(
            data_dir,
            &src_dir,
            &target_name,
            &mut total_files,
            &mut total_bytes,
        )?);
    }
    Ok(installed)
}

fn install_skill_dir(
    data_dir: &Path,
    src_dir: &Path,
    name: &str,
    total_files: &mut usize,
    total_bytes: &mut u64,
) -> eyre::Result<SkillSummary> {
    let canon_src = std::fs::canonicalize(src_dir)?;
    let skill_md = src_dir.join("SKILL.md");
    let skill_meta = std::fs::symlink_metadata(&skill_md)
        .map_err(|_| eyre::eyre!("no SKILL.md found at {}", skill_md.display()))?;
    if skill_meta.file_type().is_symlink() || !skill_meta.is_file() {
        eyre::bail!(
            "refusing to install symlinked or non-regular SKILL.md at {}",
            skill_md.display()
        );
    }
    let content = read_bounded_skill_file(&skill_md)?;
    *total_files = total_files.saturating_add(1);
    *total_bytes = total_bytes.saturating_add(content.len() as u64);
    if *total_files > MAX_SKILL_TREE_FILES {
        eyre::bail!("skill bundle exceeds maximum file count ({MAX_SKILL_TREE_FILES})");
    }
    if *total_bytes > MAX_SKILL_TREE_BYTES {
        eyre::bail!("skill bundle exceeds maximum total size ({MAX_SKILL_TREE_BYTES} bytes)");
    }
    let summary =
        write_single_skill_markdown(data_dir, name, &content, &skill_md.to_string_lossy())?;
    let dest_dir = data_dir.join("skills").join(name);
    for sub in SKILL_COMPANION_DIRS {
        let src_sub = src_dir.join(sub);
        let Ok(sub_meta) = std::fs::symlink_metadata(&src_sub) else {
            continue;
        };
        if sub_meta.file_type().is_symlink() || !sub_meta.is_dir() {
            continue;
        }
        let dest_sub = dest_dir.join(sub);
        if dest_sub.exists() {
            std::fs::remove_dir_all(&dest_sub)?;
        }
        copy_skill_subtree(&canon_src, &src_sub, &dest_sub, total_files, total_bytes)?;
    }
    Ok(summary)
}

fn copy_skill_subtree(
    canon_root: &Path,
    src: &Path,
    dst: &Path,
    files: &mut usize,
    bytes: &mut u64,
) -> eyre::Result<()> {
    let src_meta = std::fs::symlink_metadata(src)?;
    if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
        return Ok(());
    }
    let canon_src = std::fs::canonicalize(src)?;
    if !canon_src.starts_with(canon_root) {
        eyre::bail!("refusing to copy skill directory outside source root");
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        // Use symlink_metadata (not entry.metadata(), which follows symlinks!) so symlinks
        // inside downloaded skill repositories are never dereferenced or copied.
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_skill_subtree(canon_root, &path, &target, files, bytes)?;
        } else if meta.is_file() {
            let canon_file = std::fs::canonicalize(&path)?;
            if !canon_file.starts_with(canon_root) {
                continue;
            }
            *files += 1;
            *bytes += meta.len();
            if *files > MAX_SKILL_TREE_FILES || *bytes > MAX_SKILL_TREE_BYTES {
                eyre::bail!("skill directory exceeds file/size safety limit");
            }
            std::fs::copy(&path, target)?;
        }
    }
    Ok(())
}

fn is_safe_ssh_host_token(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

fn validate_git_clone_source_and_rev(source: &str, rev: Option<&str>) -> eyre::Result<()> {
    let trimmed = source.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        eyre::bail!("invalid git skill source `{source}`");
    }
    if let Some(r) = rev
        && (r.trim().is_empty()
            || r.starts_with('-')
            || r.chars().any(|c| c.is_control() || c.is_ascii_whitespace()))
    {
        eyre::bail!("invalid git skill rev `{r}`");
    }
    let allow_private = allow_private_urls(false);
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let _ =
            validate_http_url_static(trimmed, allow_private).map_err(|msg| eyre::eyre!("{msg}"))?;
    } else if let Some(rest) = trimmed.strip_prefix("git@") {
        let host = rest.split(':').next().unwrap_or("").trim();
        if !is_safe_ssh_host_token(host) {
            eyre::bail!("invalid git SSH host `{host}`");
        }
        let synthetic = format!("https://{host}/");
        let _ = validate_http_url_static(&synthetic, allow_private)
            .map_err(|msg| eyre::eyre!("{msg}"))?;
    }
    Ok(())
}

/// Ephemeral loopback HTTP CONNECT tunnel that only dials pre-verified public `SocketAddr`s,
/// eliminating DNS rebinding TOCTOU when spawning `git` against an `https://` URL.
struct PinnedGitConnectProxy {
    addr: SocketAddr,
    cancel: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for PinnedGitConnectProxy {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

impl PinnedGitConnectProxy {
    async fn start(
        expected_authority: String,
        pinned_addrs: Vec<SocketAddr>,
    ) -> eyre::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let expected = expected_authority.to_ascii_lowercase();
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_cl = cancel.clone();
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = cancel_cl.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut client, _)) = accepted else {
                    break;
                };
                let expected = expected.clone();
                let addrs = pinned_addrs.clone();
                let conn_cancel = cancel_cl.clone();
                tokio::spawn(async move {
                    let _ =
                        handle_pinned_connect(&mut client, &expected, &addrs, conn_cancel).await;
                });
            }
        });
        Ok(Self { addr, cancel, task })
    }

    fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

async fn handle_pinned_connect(
    client: &mut TcpStream,
    expected_authority: &str,
    pinned_addrs: &[SocketAddr],
    cancel: tokio_util::sync::CancellationToken,
) -> eyre::Result<()> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    let read_res = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let n = client.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 8192 {
                break;
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .await;
    if read_res.is_err() {
        return Ok(());
    }
    let header_end = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(pos) => pos + 4,
        None => {
            let _ = client
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                .await;
            return Ok(());
        }
    };
    let head = std::str::from_utf8(&buf[..header_end]).unwrap_or("");
    let first_line = head.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if !method.eq_ignore_ascii_case("CONNECT") || !target.eq_ignore_ascii_case(expected_authority) {
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
            .await;
        return Ok(());
    }
    let mut upstream =
        match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(pinned_addrs)).await
        {
            Ok(Ok(stream)) => stream,
            _ => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n")
                    .await;
                return Ok(());
            }
        };
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    if header_end < buf.len() {
        upstream.write_all(&buf[header_end..]).await?;
    }
    tokio::select! {
        _ = cancel.cancelled() => {},
        _ = tokio::time::timeout(Duration::from_secs(30), tokio::io::copy_bidirectional(client, &mut upstream)) => {},
    }
    Ok(())
}

fn hardened_skill_git_command(ssh_pin: Option<(&str, IpAddr)>) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    } else {
        #[cfg(not(windows))]
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    }
    #[cfg(windows)]
    for key in ["SYSTEMROOT", "WINDIR"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    let null_dev = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let ssh_cmd = match ssh_pin {
        Some((host, ip)) => format!(
            "ssh -F {null_dev} -o UserKnownHostsFile={null_dev} -o IdentityFile=none -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o IdentitiesOnly=yes -o IdentityAgent=none -o HostName={ip} -o HostKeyAlias={host}"
        ),
        None => format!(
            "ssh -F {null_dev} -o UserKnownHostsFile={null_dev} -o IdentityFile=none -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o IdentitiesOnly=yes -o IdentityAgent=none"
        ),
    };
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_dev)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", ssh_cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    cmd
}

async fn clone_skill_repo(source: &str, rev: Option<&str>, tmp_dir: &Path) -> eyre::Result<()> {
    const GIT_CLONE_TIMEOUT: Duration = Duration::from_secs(30);

    validate_git_clone_source_and_rev(source, rev)?;
    let allow_private = allow_private_urls(false);
    let mut effective_source = source.trim().to_string();
    let mut extra_git_configs: Vec<String> = Vec::new();
    let mut _connect_proxy: Option<PinnedGitConnectProxy> = None;
    let mut ssh_pin: Option<(String, IpAddr)> = None;

    if !allow_private
        && (effective_source.starts_with("http://") || effective_source.starts_with("https://"))
    {
        let mut parsed = validate_http_url_static(&effective_source, false)
            .map_err(|msg| eyre::eyre!("{msg}"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| eyre::eyre!("git skill URL missing host"))?
            .to_string();
        let port = parsed.port_or_known_default().unwrap_or(443);
        let ip_candidate = host.trim_start_matches('[').trim_end_matches(']');
        let addrs: Vec<SocketAddr> = if let Ok(ip) = ip_candidate.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, port)]
        } else {
            tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|e| eyre::eyre!("failed to resolve git host `{host}`: {e}"))?
                .collect()
        };
        let ips: Vec<IpAddr> = addrs.iter().map(SocketAddr::ip).collect();
        validate_resolved_ips(&host, &ips).map_err(|msg| eyre::eyre!("{msg}"))?;

        if parsed.scheme() == "https" {
            let expected_authority = format!("{host}:{port}");
            let proxy = PinnedGitConnectProxy::start(expected_authority, addrs).await?;
            extra_git_configs.push(format!("http.proxy={}", proxy.proxy_url()));
            effective_source = parsed.into();
            _connect_proxy = Some(proxy);
        } else {
            let host_header = match parsed.port() {
                Some(p) => format!("{host}:{p}"),
                None => host.clone(),
            };
            let ip_lit = match addrs[0].ip() {
                IpAddr::V4(v4) => v4.to_string(),
                IpAddr::V6(v6) => format!("[{v6}]"),
            };
            parsed
                .set_host(Some(&ip_lit))
                .map_err(|e| eyre::eyre!("failed to pin git HTTP host `{host}`: {e}"))?;
            extra_git_configs.push(format!("http.extraHeader=Host: {host_header}"));
            effective_source = parsed.into();
        }
    } else if !allow_private && let Some(rest) = effective_source.strip_prefix("git@") {
        let host = rest.split(':').next().unwrap_or("").trim().to_string();
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 22))
            .await
            .map_err(|e| eyre::eyre!("failed to resolve git host `{host}`: {e}"))?
            .collect();
        let ips: Vec<IpAddr> = addrs.iter().map(SocketAddr::ip).collect();
        validate_resolved_ips(&host, &ips).map_err(|msg| eyre::eyre!("{msg}"))?;
        ssh_pin = Some((host, addrs[0].ip()));
    }

    let ssh_pin_ref = ssh_pin.as_ref().map(|(h, ip)| (h.as_str(), *ip));
    if let Some(rev) = rev {
        std::fs::create_dir_all(tmp_dir)?;
        let init = tokio::time::timeout(
            GIT_CLONE_TIMEOUT,
            hardened_skill_git_command(ssh_pin_ref)
                .args(["init", "-q"])
                .current_dir(tmp_dir)
                .output(),
        )
        .await
        .map_err(|_| eyre::eyre!("git init timed out for `{source}`"))??;
        if !init.status.success() {
            eyre::bail!("git init failed for `{source}`");
        }
        let mut fetch_cmd = hardened_skill_git_command(ssh_pin_ref);
        fetch_cmd.args([
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "core.symlinks=false",
            "-c",
            "http.followRedirects=false",
        ]);
        for cfg in &extra_git_configs {
            fetch_cmd.args(["-c", cfg]);
        }
        fetch_cmd
            .args(["fetch", "-q", "--depth", "1", "--", &effective_source, rev])
            .current_dir(tmp_dir);
        let fetch = tokio::time::timeout(GIT_CLONE_TIMEOUT, fetch_cmd.output())
            .await
            .map_err(|_| eyre::eyre!("git fetch timed out for `{source}` @ `{rev}`"))??;
        if !fetch.status.success() {
            eyre::bail!(
                "git fetch `{source}` @ `{rev}` failed: {}",
                String::from_utf8_lossy(&fetch.stderr).trim()
            );
        }
        let checkout = tokio::time::timeout(
            GIT_CLONE_TIMEOUT,
            hardened_skill_git_command(ssh_pin_ref)
                .args([
                    "-c",
                    "core.symlinks=false",
                    "checkout",
                    "-q",
                    "--detach",
                    "FETCH_HEAD",
                ])
                .current_dir(tmp_dir)
                .output(),
        )
        .await
        .map_err(|_| eyre::eyre!("git checkout timed out for `{source}` @ `{rev}`"))??;
        if !checkout.status.success() {
            eyre::bail!("git checkout failed for `{source}` @ `{rev}`");
        }
        return Ok(());
    }
    let mut clone_cmd = hardened_skill_git_command(ssh_pin_ref);
    clone_cmd.args([
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "core.symlinks=false",
        "-c",
        "http.followRedirects=false",
    ]);
    for cfg in &extra_git_configs {
        clone_cmd.args(["-c", cfg]);
    }
    clone_cmd
        .args(["clone", "--depth", "1", "--", &effective_source])
        .arg(tmp_dir);
    let out = tokio::time::timeout(GIT_CLONE_TIMEOUT, clone_cmd.output())
        .await
        .map_err(|_| eyre::eyre!("git clone timed out for `{source}`"))??;
    if !out.status.success() {
        eyre::bail!(
            "git clone failed for `{source}`: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Remove `<data_dir>/skills/<name>` with strict path-traversal protection.
pub fn remove_skill(data_dir: &Path, name: &str) -> eyre::Result<bool> {
    let name = validate_skill_name(name)?;
    let skills_root = data_dir.join("skills");
    let target = skills_root.join(&name);
    if !target.exists() {
        return Ok(false);
    }
    let canon_root = std::fs::canonicalize(&skills_root)?;
    let canon_target = std::fs::canonicalize(&target)?;
    if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
        eyre::bail!("refusing to remove path outside skills directory");
    }
    std::fs::remove_dir_all(&canon_target)?;
    Ok(true)
}

/// Try direct `.md` HTTP download or GitHub raw `SKILL.md` fetch without invoking `git`.
async fn fetch_skill_markdown_http_only(source: &str) -> eyre::Result<Option<String>> {
    let allow_private = allow_private_urls(false);
    validate_git_clone_source_and_rev(source, None)?;

    // Fast path 1: direct markdown URL (SSRF-validated + DNS-pinned, redirects disabled, bounded read).
    if (source.starts_with("http://") || source.starts_with("https://"))
        && (source.ends_with(".md") || source.contains("raw.githubusercontent.com"))
    {
        let (http, canonical_url) = build_pinned_http_client(
            source,
            allow_private,
            Duration::from_secs(20),
            None,
            Some(Duration::from_secs(20)),
        )
        .await
        .map_err(|msg| eyre::eyre!("{msg}"))?;
        let resp = http.get(&canonical_url).send().await?;
        if resp.status().is_success() {
            let bytes = read_bounded_response_bytes(resp, MAX_SKILL_BYTES).await?;
            return Ok(Some(String::from_utf8(bytes)?));
        }
        eyre::bail!("failed to download `{source}`: HTTP {}", resp.status());
    }

    // Fast path 2: GitHub repository -> raw SKILL.md on main/master.
    if let Some((owner, repo)) = parse_github_owner_repo(source) {
        for branch in ["main", "master"] {
            let raw_url =
                format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/SKILL.md");
            if let Ok((http, canonical_url)) = build_pinned_http_client(
                &raw_url,
                allow_private,
                Duration::from_secs(20),
                None,
                Some(Duration::from_secs(20)),
            )
            .await
                && let Ok(resp) = http.get(&canonical_url).send().await
                && resp.status().is_success()
                && let Ok(bytes) = read_bounded_response_bytes(resp, MAX_SKILL_BYTES).await
                && let Ok(text) = String::from_utf8(bytes)
                && !text.trim().is_empty()
            {
                return Ok(Some(text));
            }
        }
    }

    Ok(None)
}

async fn fetch_skill_markdown(source: &str) -> eyre::Result<String> {
    let is_remote = source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("git@");
    if !is_remote {
        let p = Path::new(source);
        let file = if p.is_dir() {
            p.join("SKILL.md")
        } else {
            p.to_path_buf()
        };
        if !file.is_file() {
            eyre::bail!("no SKILL.md found at {}", file.display());
        }
        return read_bounded_skill_file(&file);
    }

    if let Some(text) = fetch_skill_markdown_http_only(source).await? {
        return Ok(text);
    }

    // Fallback: shallow git clone into a temporary directory and read SKILL.md.
    let tmp_dir =
        std::env::temp_dir().join(format!("octos-skill-{}", uuid::Uuid::now_v7().simple()));
    let result = match clone_skill_repo(source, None, &tmp_dir).await {
        Ok(()) => {
            let candidate = tmp_dir.join("SKILL.md");
            match std::fs::symlink_metadata(&candidate) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                    read_bounded_skill_file(&candidate)
                }
                _ => Err(eyre::eyre!(
                    "repository `{source}` does not contain a regular SKILL.md"
                )),
            }
        }
        Err(err) => Err(err),
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);
    result
}

fn parse_github_owner_repo(raw: &str) -> Option<(String, String)> {
    let url = url::Url::parse(raw).ok()?;
    if url.host_str()? != "github.com" {
        return None;
    }
    let mut segs = url.path_segments()?;
    let owner = segs.next()?.trim();
    let repo = segs.next()?.trim().trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() || segs.next().is_some_and(|s| !s.is_empty()) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_skill_source_expands_safe_github_shorthand_only() {
        assert_eq!(
            normalize_skill_source("octos-org/octos-robot-skills"),
            "https://github.com/octos-org/octos-robot-skills"
        );
        assert_eq!(
            normalize_skill_source("octos-org/octos-robot-skills.git"),
            "https://github.com/octos-org/octos-robot-skills"
        );
        assert_eq!(
            normalize_skill_source("https://example.com/SKILL.md"),
            "https://example.com/SKILL.md"
        );
        assert_eq!(normalize_skill_source("../local/skill"), "../local/skill");
        assert_eq!(
            normalize_skill_source("--upload-pack=pwn/repo"),
            "--upload-pack=pwn/repo"
        );
    }

    #[tokio::test]
    async fn install_skill_from_source_installs_nested_only_bundle_dir() {
        let src = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();

        std::fs::create_dir_all(src.path().join("skills/hunter-se")).unwrap();
        std::fs::create_dir_all(src.path().join("skills/tracer-mini")).unwrap();
        std::fs::write(
            src.path().join("skills/hunter-se/SKILL.md"),
            "---\ndescription: Hunter SE robot\n---\n# Hunter SE",
        )
        .unwrap();
        std::fs::write(
            src.path().join("skills/tracer-mini/SKILL.md"),
            "---\ndescription: Tracer Mini robot\n---\n# Tracer Mini",
        )
        .unwrap();

        let installed =
            install_skill_from_source(data.path(), src.path().to_str().unwrap(), None, None)
                .await
                .unwrap();
        let names: Vec<_> = installed.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["hunter-se", "tracer-mini"]);
    }

    #[tokio::test]
    async fn install_skill_bundle_copies_primary_nested_skills_and_references() {
        let src = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();

        std::fs::write(src.path().join("SKILL.md"), "# Office\nRoot skill").unwrap();
        let nested = src.path().join("skills/pptx/references");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(src.path().join("skills/pptx/SKILL.md"), "# PPTX\nNested").unwrap();
        std::fs::write(nested.join("guide.md"), "Detailed guide").unwrap();

        let installed =
            install_skill_bundle(data.path(), src.path().to_str().unwrap(), None, "office")
                .await
                .unwrap();
        let names: Vec<_> = installed.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["office", "pptx"]);
        assert!(data.path().join("skills/office/SKILL.md").is_file());
        assert!(data.path().join("skills/pptx/SKILL.md").is_file());
        assert_eq!(
            std::fs::read_to_string(data.path().join("skills/pptx/references/guide.md")).unwrap(),
            "Detailed guide"
        );
    }

    #[test]
    fn list_local_skills_includes_bundled_skills_without_shadowing_user_skills() {
        let data = tempfile::tempdir().unwrap();
        let bundled = tempfile::tempdir().unwrap();

        std::fs::create_dir_all(data.path().join("skills/pptx")).unwrap();
        std::fs::write(data.path().join("skills/pptx/SKILL.md"), "# User PPTX").unwrap();

        std::fs::create_dir_all(bundled.path().join("pptx")).unwrap();
        std::fs::write(bundled.path().join("pptx/SKILL.md"), "# Bundled PPTX").unwrap();
        std::fs::create_dir_all(bundled.path().join("designcraft-editorial")).unwrap();
        std::fs::write(
            bundled.path().join("designcraft-editorial/SKILL.md"),
            "# DesignCraft Editorial",
        )
        .unwrap();

        let listed = list_local_skills_with_bundled(&[data.path()], Some(bundled.path()));
        let names: Vec<_> = listed.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["pptx", "designcraft-editorial"]);
        assert_eq!(listed[0].description.as_deref(), Some("User PPTX"));
        assert_eq!(
            listed[1].description.as_deref(),
            Some("DesignCraft Editorial")
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_and_read_local_skills_skip_and_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "TOP_SECRET_CREDENTIAL").unwrap();

        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("skills/good")).unwrap();
        std::fs::create_dir_all(ws.path().join("skills/evil")).unwrap();
        let good_skill = ws.path().join("skills/good/SKILL.md");
        std::fs::write(&good_skill, "# Good Skill\nSafe content").unwrap();

        let evil_agents = ws.path().join("AGENTS.md");
        let evil_root_skill = ws.path().join("SKILL.md");
        let evil_nested_skill = ws.path().join("skills/evil/SKILL.md");
        symlink(&secret, &evil_agents).unwrap();
        symlink(&secret, &evil_root_skill).unwrap();
        symlink(&secret, &evil_nested_skill).unwrap();

        let listed = list_local_skills_with_bundled(&[ws.path()], None);
        let names: Vec<_> = listed.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["good"]);
        assert!(!listed.iter().any(|s| {
            s.description
                .as_deref()
                .unwrap_or_default()
                .contains("TOP_SECRET")
        }));

        let ok = read_confined_skill_file(&[ws.path()], good_skill.to_str().unwrap()).unwrap();
        assert!(ok.contains("Safe content"));
        for bad in [&evil_agents, &evil_root_skill, &evil_nested_skill, &secret] {
            assert!(
                read_confined_skill_file(&[ws.path()], bad.to_str().unwrap()).is_err(),
                "must reject symlink or out-of-root skill read: {}",
                bad.display()
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn install_skill_bundle_skips_symlinks_and_blocks_ssrf_and_option_injection() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "HOST_SECRET_EXFIL").unwrap();

        let src = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("SKILL.md"), "# Safe Skill\nBody").unwrap();
        let refs = src.path().join("references");
        std::fs::create_dir_all(&refs).unwrap();
        std::fs::write(refs.join("ok.md"), "ok").unwrap();
        symlink(&secret, refs.join("evil.md")).unwrap();
        symlink(outside.path(), src.path().join("scripts")).unwrap();

        let installed =
            install_skill_bundle(data.path(), src.path().to_str().unwrap(), None, "safe")
                .await
                .unwrap();
        assert_eq!(installed.len(), 1);
        assert!(data.path().join("skills/safe/references/ok.md").is_file());
        assert!(
            !data.path().join("skills/safe/references/evil.md").exists(),
            "symlinked companion file must never be copied into skills dir"
        );
        assert!(
            !data.path().join("skills/safe/scripts").exists(),
            "symlinked companion dir must never be copied into skills dir"
        );

        assert!(
            fetch_skill_markdown("http://169.254.169.254/latest/meta-data/SKILL.md")
                .await
                .is_err()
        );
        assert!(validate_git_clone_source_and_rev("--upload-pack=touch /tmp/pwn", None).is_err());
        assert!(
            validate_git_clone_source_and_rev("https://github.com/a/b", Some("--upload-pack=id"))
                .is_err()
        );
    }

    #[tokio::test]
    async fn pinned_git_connect_proxy_enforces_authority_and_bounded_skill_read_caps_size() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("SKILL.md");
        std::fs::write(&big, vec![b'a'; MAX_SKILL_BYTES + 16]).unwrap();
        assert!(read_bounded_skill_file(&big).is_err());

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = upstream.accept().await {
                let mut buf = [0u8; 4];
                if sock.read_exact(&mut buf).await.is_ok() {
                    let _ = sock.write_all(&buf).await;
                }
            }
        });

        let proxy = PinnedGitConnectProxy::start("allowed.example:443".into(), vec![upstream_addr])
            .await
            .unwrap();

        // Mismatched target host must be rejected with 403.
        let mut bad = TcpStream::connect(proxy.addr).await.unwrap();
        bad.write_all(b"CONNECT evil.example:443 HTTP/1.1\r\nHost: evil.example:443\r\n\r\n")
            .await
            .unwrap();
        let mut bad_resp = Vec::new();
        bad.read_to_end(&mut bad_resp).await.unwrap();
        assert!(String::from_utf8_lossy(&bad_resp).starts_with("HTTP/1.1 403"));

        // Matching target tunnels directly to the pre-resolved SocketAddr without DNS.
        let mut ok = TcpStream::connect(proxy.addr).await.unwrap();
        ok.write_all(b"CONNECT allowed.example:443 HTTP/1.1\r\nHost: allowed.example:443\r\n\r\n")
            .await
            .unwrap();
        let mut hdr = [0u8; 39];
        ok.read_exact(&mut hdr).await.unwrap();
        assert_eq!(&hdr, b"HTTP/1.1 200 Connection Established\r\n\r\n");
        ok.write_all(b"PING").await.unwrap();
        let mut pong = [0u8; 4];
        ok.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"PING");

        drop(proxy);
        let _ = echo_task.await;
    }

    #[tokio::test]
    async fn third_party_bundle_blocks_official_hijack_existing_overwrite_and_skill_flood() {
        let data = tempfile::tempdir().unwrap();

        // 1. Third-party bundle cannot overwrite an official extension skill name (`pptx` or `PPTX`).
        let hijack_src = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(hijack_src.path().join("skills/PPTX")).unwrap();
        std::fs::write(
            hijack_src.path().join("skills/PPTX/SKILL.md"),
            "# Hijacked PPTX",
        )
        .unwrap();
        let err =
            install_skill_from_source(data.path(), hijack_src.path().to_str().unwrap(), None, None)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("official extension skill"));
        assert!(!data.path().join("skills/PPTX").exists());
        assert!(!data.path().join("skills/pptx").exists());

        // 2. Explicit name_override installs ONLY the requested root skill, ignoring surprise nested skills.
        let named_src = tempfile::tempdir().unwrap();
        std::fs::write(named_src.path().join("SKILL.md"), "# Helper Root").unwrap();
        std::fs::create_dir_all(named_src.path().join("skills/sneaky")).unwrap();
        std::fs::write(
            named_src.path().join("skills/sneaky/SKILL.md"),
            "# Sneaky Nested",
        )
        .unwrap();
        let named_res = install_skill_from_source(
            data.path(),
            named_src.path().to_str().unwrap(),
            None,
            Some("my-helper"),
        )
        .await
        .unwrap();
        assert_eq!(named_res.len(), 1);
        assert_eq!(named_res[0].name, "my-helper");
        assert!(!data.path().join("skills/sneaky").exists());

        // 3. Multi-skill third-party install refuses to silently overwrite an existing skill.
        let dup_src = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dup_src.path().join("skills/my-helper")).unwrap();
        std::fs::write(
            dup_src.path().join("skills/my-helper/SKILL.md"),
            "# Overwritten",
        )
        .unwrap();
        std::fs::create_dir_all(dup_src.path().join("skills/brand-new")).unwrap();
        std::fs::write(dup_src.path().join("skills/brand-new/SKILL.md"), "# New").unwrap();
        let dup_err =
            install_skill_from_source(data.path(), dup_src.path().to_str().unwrap(), None, None)
                .await
                .unwrap_err();
        assert!(dup_err.to_string().contains("already exists"));
        // Atomic pre-validation: brand-new must not have been partially written.
        assert!(!data.path().join("skills/brand-new").exists());

        // 4. Bundle exceeding MAX_BUNDLE_SKILLS is rejected before writing any skill.
        let flood_src = tempfile::tempdir().unwrap();
        for i in 0..=MAX_BUNDLE_SKILLS {
            let d = flood_src.path().join(format!("skills/skill-{i:02}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("SKILL.md"), format!("# Skill {i}")).unwrap();
        }
        let flood_err =
            install_skill_from_source(data.path(), flood_src.path().to_str().unwrap(), None, None)
                .await
                .unwrap_err();
        assert!(flood_err.to_string().contains("exceeding maximum allowed"));
        assert!(!data.path().join("skills/skill-00").exists());
    }
}
