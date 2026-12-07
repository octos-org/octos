//! Self-update module: download, verify, backup, replace, rollback.
//!
//! Fetches release tarballs from GitHub Releases for `octos-org/octos`,
//! verifies each download against the release's `.sha256` sidecar and the
//! API-reported asset size — corruption protection only: the sidecar ships
//! from the same release, so a compromised release channel is out of scope
//! (nothing signs these artifacts yet). Backs up existing binaries, replaces
//! only the whitelisted bundle entries, and ad-hoc-signs the entries that
//! shipped without a valid code signature (macOS) so they stay executable.

use std::path::{Path, PathBuf};

use eyre::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

const GITHUB_REPO: &str = "octos-org/octos";
const ASSET_NAME: &str = "octos-bundle-aarch64-apple-darwin.tar.gz";

/// The top-level files a release bundle is allowed to install, mirroring
/// `scripts/bundle-release.sh` (the single source of truth for what ships).
/// Anything else found in the archive is refused: an update must never plant
/// unlisted executables next to the octos binary. Pinned by
/// `bundle_whitelist_matches_bundle_release_script` below.
const BUNDLE_ENTRIES: &[&str] = &[
    "octos",
    "octos-sandbox",
    "deep-search",
    "deep_crawl",
    "voice",
    "weather",
    "office",
    "smart_home",
    "model_catalog.json",
];

/// Information about a GitHub release.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub published_at: String,
    pub asset_url: String,
    pub asset_size: u64,
}

/// Result of a successful update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateResult {
    pub old_version: String,
    pub new_version: String,
    pub binaries_updated: Vec<String>,
}

pub struct Updater {
    bin_dir: PathBuf,
    http: reqwest::Client,
    github_token: Option<String>,
}

impl Updater {
    /// Create an updater. If `github_token` is provided it's used for auth;
    /// otherwise falls back to `GITHUB_TOKEN` env var.
    pub fn new(github_token: Option<String>) -> Result<Self> {
        let exe = std::env::current_exe().wrap_err("cannot locate current executable")?;
        let bin_dir = exe
            .parent()
            .ok_or_else(|| eyre::eyre!("exe has no parent dir"))?
            .to_path_buf();

        let github_token = github_token.or_else(|| std::env::var("GITHUB_TOKEN").ok());

        let http = reqwest::Client::builder()
            .user_agent("octos-updater/1.0")
            .build()
            .wrap_err("failed to build HTTP client")?;

        Ok(Self {
            bin_dir,
            http,
            github_token,
        })
    }

    /// Build a GET request with the requested Accept header and optional GitHub token auth.
    fn authed_get(&self, url: &str, accept: &str) -> reqwest::RequestBuilder {
        let req = self.http.get(url).header("Accept", accept);
        match &self.github_token {
            Some(token) => req.bearer_auth(token),
            None => req,
        }
    }

    async fn fetch_release(
        &self,
        url: &str,
        fetch_err: &str,
        status_err: &str,
    ) -> Result<ReleaseInfo> {
        let resp: serde_json::Value = self
            .authed_get(url, "application/vnd.github+json")
            .send()
            .await
            .wrap_err_with(|| fetch_err.to_string())?
            .error_for_status()
            .wrap_err_with(|| status_err.to_string())?
            .json()
            .await?;
        Self::parse_release(&resp)
    }

    /// Check the latest release on GitHub.
    pub async fn check_latest(&self) -> Result<ReleaseInfo> {
        self.fetch_release(
            &format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest"),
            "failed to fetch latest release",
            "GitHub API error",
        )
        .await
    }

    /// Fetch a specific release by tag (e.g. "v0.2.0").
    pub async fn check_version(&self, tag: &str) -> Result<ReleaseInfo> {
        self.fetch_release(
            &format!("https://api.github.com/repos/{GITHUB_REPO}/releases/tags/{tag}"),
            "failed to fetch release",
            "GitHub API error (tag not found?)",
        )
        .await
    }

    fn parse_release(resp: &serde_json::Value) -> Result<ReleaseInfo> {
        let tag = resp["tag_name"]
            .as_str()
            .ok_or_else(|| eyre::eyre!("missing tag_name"))?
            .to_string();
        let version = tag.strip_prefix('v').unwrap_or(&tag).to_string();
        let published_at = resp["published_at"].as_str().unwrap_or("").to_string();

        let assets = resp["assets"]
            .as_array()
            .ok_or_else(|| eyre::eyre!("missing assets array"))?;

        let asset = assets
            .iter()
            .find(|a| a["name"].as_str() == Some(ASSET_NAME))
            .ok_or_else(|| eyre::eyre!("release {} has no asset named {}", tag, ASSET_NAME))?;

        let asset_url = asset["browser_download_url"]
            .as_str()
            .ok_or_else(|| eyre::eyre!("missing download URL"))?
            .to_string();
        let asset_size = asset["size"].as_u64().unwrap_or(0);

        Ok(ReleaseInfo {
            tag,
            version,
            published_at,
            asset_url,
            asset_size,
        })
    }

    /// Download and install a release. Returns the update result on success.
    pub async fn update(&self, release: &ReleaseInfo) -> Result<UpdateResult> {
        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let old_version = env!("CARGO_PKG_VERSION").to_string();
        let tmp_dir = std::env::temp_dir().join(format!("octos-update-{}", release.tag));

        // Clean up any previous attempt
        if tmp_dir.exists() {
            std::fs::remove_dir_all(&tmp_dir)?;
        }
        std::fs::create_dir_all(&tmp_dir)?;
        let _cleanup = DirGuard(tmp_dir.clone());

        let tarball_path = tmp_dir.join(ASSET_NAME);

        // 1. Stream-download the tarball
        tracing::info!(url = %release.asset_url, "downloading release tarball");
        let status = self
            .download_file(&release.asset_url, &tarball_path)
            .await
            .wrap_err("failed to download release tarball")?;
        if !status.is_success() {
            return Err(eyre::eyre!("download HTTP error: {status}")
                .wrap_err("failed to download release tarball"));
        }

        // 2. Verify the download before anything is installed
        self.verify_download(release, &tarball_path)
            .await
            .wrap_err("update refused before install")?;

        // 3. Extract tarball
        tracing::info!(path = %tarball_path.display(), "extracting tarball");
        let extract_dir = tmp_dir.join("extracted");
        std::fs::create_dir_all(&extract_dir).wrap_err("failed to extract release tarball")?;
        Self::extract_tarball(&tarball_path, &extract_dir)
            .wrap_err("failed to extract release tarball")?;

        // 4. Replace binaries with backup + rollback support
        let mut updated = Vec::new();
        let mut backed_up = Vec::new();
        if let Err(e) = self.replace_binaries(&extract_dir, &mut updated, &mut backed_up) {
            // Rollback: restore all backed up files
            tracing::error!(error = %e, "update failed, rolling back");
            self.rollback(&backed_up);
            return Err(e.wrap_err("update failed, rolled back"));
        }

        // 5. Clean skill dirs (bootstrap recreates them on next start)
        self.clean_skills();

        // 6. Clean up .bak files (tmp_dir is cleaned by `_cleanup`)
        for name in &backed_up {
            let _ = std::fs::remove_file(self.bin_dir.join(format!("{name}.bak")));
        }

        Ok(UpdateResult {
            old_version,
            new_version: release.version.clone(),
            binaries_updated: updated,
        })
    }

    /// Stream-download a URL to a file path, returning the final HTTP status
    /// so callers can distinguish a clean miss from other failures.
    async fn download_file(&self, url: &str, dest: &Path) -> Result<reqwest::StatusCode> {
        let resp = self
            .authed_get(url, "application/octet-stream")
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            return Ok(status);
        }

        let mut file = tokio::fs::File::create(dest).await?;
        let mut stream = resp.bytes_stream();

        use futures::StreamExt;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.wrap_err("stream error")?;
            file.write_all(&chunk).await?;
        }
        file.flush().await?;

        Ok(status)
    }

    /// Verify a downloaded tarball before anything is installed.
    ///
    /// The API-reported asset size must match exactly (when known), and the
    /// tarball must match the release's `<asset>.sha256` sidecar — the same
    /// sha256sum-format sidecar `scripts/install.sh` verifies. A checksum
    /// mismatch, an unreachable sidecar, a sidecar that does not cover this
    /// asset, or a MISSING sidecar all refuse — releases since rc.12 always
    /// publish one, so its absence is an anomaly, not a legacy release. The
    /// sidecar ships over the same channel as the tarball, so this protects
    /// against a corrupted download, not a compromised release channel.
    async fn verify_download(&self, release: &ReleaseInfo, tarball: &Path) -> Result<()> {
        let downloaded = tokio::fs::metadata(tarball)
            .await
            .wrap_err("downloaded tarball is missing")?
            .len();
        if release.asset_size > 0 && downloaded != release.asset_size {
            eyre::bail!(
                "downloaded {} bytes but the release asset reports {}",
                downloaded,
                release.asset_size
            );
        }

        let sidecar_path = tarball.with_file_name(format!(
            "{}.sha256",
            tarball.file_name().unwrap_or_default().to_string_lossy()
        ));
        let sidecar_url = format!("{}.sha256", release.asset_url);
        let status = self
            .download_file(&sidecar_url, &sidecar_path)
            .await
            .wrap_err("checksum sidecar request failed")?;
        if !status.is_success() {
            eyre::bail!("checksum sidecar request returned HTTP {status}");
        }

        // An unreadable (e.g. non-UTF-8) sidecar parses as not covering the
        // asset below.
        let sidecar = std::fs::read_to_string(&sidecar_path).unwrap_or_default();
        let Some(expected) = sidecar_hash_for(&sidecar, ASSET_NAME) else {
            eyre::bail!("checksum sidecar does not cover {ASSET_NAME} — refusing to install");
        };

        let actual = sha256_hex(tarball)?;
        if !actual.eq_ignore_ascii_case(&expected) {
            eyre::bail!(
                "checksum MISMATCH for {ASSET_NAME} — the download does not match the \
                 published checksum. Refusing to install."
            );
        }
        tracing::info!("checksum verified for {ASSET_NAME}");
        Ok(())
    }

    /// Extract a .tar.gz to a directory.
    fn extract_tarball(tarball: &Path, dest: &Path) -> Result<()> {
        let file = std::fs::File::open(tarball)?;
        let decoder = flate2::read::GzDecoder::new(file);
        let mut archive = tar::Archive::new(decoder);
        archive.unpack(dest)?;
        Ok(())
    }

    /// Replace binaries in bin_dir with files from extract_dir.
    /// Tracks updated and backed-up names for rollback.
    fn replace_binaries(
        &self,
        extract_dir: &Path,
        updated: &mut Vec<String>,
        backed_up: &mut Vec<String>,
    ) -> Result<()> {
        let entries =
            std::fs::read_dir(extract_dir).wrap_err("failed to read extracted directory")?;

        for entry in entries {
            let entry = entry?;
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy().to_string();

            // Skip non-files
            if !entry.file_type()?.is_file() {
                continue;
            }

            // Only install files the bundle is known to ship
            // (scripts/bundle-release.sh). A planted extra executable in the
            // archive must not land next to the octos binary.
            if !BUNDLE_ENTRIES.contains(&name.as_str()) {
                tracing::warn!(
                    entry = %name,
                    "refusing to install non-bundle entry from release archive"
                );
                continue;
            }

            let target = self.bin_dir.join(&name);
            let backup = self.bin_dir.join(format!("{name}.bak"));

            // Backup existing binary if it exists
            if target.exists() {
                std::fs::rename(&target, &backup)
                    .wrap_err_with(|| format!("failed to backup {name}"))?;
                backed_up.push(name.clone());
            }

            // Copy new binary
            std::fs::copy(entry.path(), &target)
                .wrap_err_with(|| format!("failed to copy {name}"))?;

            // Make executable
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
            }

            // Sign on macOS, but never overwrite a valid incoming signature:
            // the artifact's own signature (Developer ID or ad-hoc) is its
            // Gatekeeper provenance, and a `--force -s -` re-sign would
            // replace it with a fresh ad-hoc one (#2559). Only the installed
            // copy that arrived without a valid signature gets the ad-hoc
            // sign that lets arm64 macOS execute it.
            #[cfg(target_os = "macos")]
            {
                if has_valid_code_signature(&target) {
                    tracing::debug!(binary = %name, "incoming code signature kept");
                } else {
                    // Nothing valid to preserve here (unsigned or corrupt
                    // signature): `--force` re-signs it either way, keeping
                    // today's recovery path for a corrupt one.
                    let status = std::process::Command::new("codesign")
                        .args(["--force", "-s", "-"])
                        .arg(&target)
                        .status();
                    match status {
                        Ok(s) if s.success() => {
                            tracing::debug!(binary = %name, "codesigned");
                        }
                        Ok(s) => {
                            tracing::warn!(binary = %name, code = ?s.code(), "codesign failed");
                        }
                        Err(e) => {
                            tracing::warn!(binary = %name, error = %e, "codesign command failed");
                        }
                    }
                }
            }

            updated.push(name);
        }

        if updated.is_empty() {
            // The signature of whitelist/bundle drift (or a non-bundle
            // archive) — reporting success here would mask a no-op install.
            eyre::bail!("extracted archive contains none of the whitelisted bundle entries");
        }

        Ok(())
    }

    /// Rollback: restore .bak files.
    fn rollback(&self, backed_up: &[String]) {
        for name in backed_up {
            let target = self.bin_dir.join(name);
            let backup = self.bin_dir.join(format!("{name}.bak"));
            if backup.exists() {
                if let Err(e) = std::fs::rename(&backup, &target) {
                    tracing::error!(binary = %name, error = %e, "rollback failed");
                }
            }
        }
    }

    /// Clean skill dirs so bootstrap recreates them on next start.
    fn clean_skills(&self) {
        if let Some(skills_dir) = dirs::home_dir().map(|h| h.join(".octos").join("skills")) {
            if skills_dir.exists() {
                let skills = [
                    "deep-search",
                    "deep-crawl",
                    "voice",
                    "weather",
                    "smart-home",
                ];
                for skill in &skills {
                    let dir = skills_dir.join(skill);
                    if dir.exists() {
                        if let Err(e) = std::fs::remove_dir_all(&dir) {
                            tracing::warn!(skill = %skill, error = %e, "failed to clean skill dir");
                        }
                    }
                }
            }
        }
    }

    /// Get the current version string.
    pub fn current_version() -> String {
        let version = env!("CARGO_PKG_VERSION");
        match (
            option_env!("OCTOS_GIT_HASH"),
            option_env!("OCTOS_BUILD_DATE"),
        ) {
            (Some(hash), Some(date)) => format!("{version} ({hash} {date})"),
            _ => version.to_string(),
        }
    }
}

/// Extract the expected sha256 for `asset_name` from a sha256sum-format
/// sidecar (`"<64-hex><blank><name>"` lines). Returns `None` when no line
/// names the asset — a present-but-non-covering sidecar, which the caller
/// treats as an anomaly and refuses.
fn sidecar_hash_for(sidecar: &str, asset_name: &str) -> Option<String> {
    // `lines()` already strips a trailing `\r`, so CRLF sidecars parse like
    // the LF originals (install.sh normalizes them for the same reason).
    sidecar.lines().find_map(|line| {
        let (hash, name) = line.split_once(char::is_whitespace)?;
        let name = name.trim().trim_start_matches('*').trim();
        let valid_hash = hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit());
        (valid_hash && name == asset_name).then(|| hash.to_ascii_lowercase())
    })
}

/// True when `path` carries a valid code signature (`codesign --verify`).
/// Ad-hoc signatures count: the goal is to keep whatever signature the
/// release artifact shipped with, since re-signing with `--force -s -`
/// replaces a Developer ID / notarized signature with an ad-hoc one and
/// destroys its Gatekeeper provenance. Unsigned data files (the model
/// catalog) fail this too, and take the re-sign path — `codesign` signs
/// them as generic format entries, same as it always has.
#[cfg(target_os = "macos")]
fn has_valid_code_signature(path: &Path) -> bool {
    use std::process::{Command, Stdio};

    Command::new("codesign")
        .args(["--verify", "--strict"])
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// SHA-256 of a file, lower-case hex.
fn sha256_hex(path: &Path) -> Result<String> {
    use sha2::Digest;
    let file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut std::io::BufReader::new(file), &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}
