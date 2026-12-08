//! Generic remote Git transport, server-side credential resolution, SSRF-safe
//! forge URL validation, and ephemeral-`GIT_ASKPASS` push plumbing (N191,
//! `UPCR-2026-N191`).

use std::collections::HashMap;
use std::fmt;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;

const FORGE_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const USER_AGENT: &str = "octos-remote-git";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgeKind {
    #[serde(rename = "github")]
    GitHub,
    Gitea,
}

impl ForgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::Gitea => "gitea",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenSource {
    Keychain,
    Env,
}

impl TokenSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keychain => "keychain",
            Self::Env => "env",
        }
    }
}

/// Server-side resolved forge credential (`Debug` always redacts `secret`).
#[derive(Clone)]
pub struct ResolvedToken {
    source: TokenSource,
    env_name: String,
    secret: String,
}

impl fmt::Debug for ResolvedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedToken")
            .field("source", &self.source)
            .field("env_name", &self.env_name)
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

impl ResolvedToken {
    pub fn source(&self) -> TokenSource {
        self.source
    }
    pub fn env_name(&self) -> &str {
        &self.env_name
    }
    pub fn as_str(&self) -> &str {
        &self.secret
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteTransport {
    Https,
    Http,
    Ssh,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParsedRemote {
    pub sanitized_url: String,
    pub host: String,
    pub port: u16,
    pub owner: String,
    pub repo: String,
    pub forge_hint: Option<ForgeKind>,
    pub default_api_base: String,
    pub transport: RemoteTransport,
}

#[derive(Debug, Clone)]
pub struct PushRequest {
    pub repo_root: PathBuf,
    pub remote: String,
    pub branch: String,
    pub force_with_lease: bool,
    pub set_upstream: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PushResult {
    pub remote: String,
    pub branch: String,
    pub head_sha: String,
    pub remote_url: String,
}

pub fn validate_branch_name(raw: &str) -> Result<String, String> {
    let b = raw.trim();
    let ok = !b.is_empty()
        && b.len() <= 120
        && !b.starts_with(['-', '/', '.'])
        && !b.ends_with(['/', '.'])
        && !b.ends_with(".lock")
        && !b.contains("..")
        && !b.contains("//")
        && !b.contains("@{")
        && b.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'/'));
    ok.then(|| b.to_owned())
        .ok_or_else(|| "Invalid Git branch name".to_owned())
}

pub fn validate_remote_name(raw: &str) -> Result<String, String> {
    let r = raw.trim();
    let ok = !r.is_empty()
        && r.len() <= 64
        && !r.starts_with('-')
        && r.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'));
    ok.then(|| r.to_owned())
        .ok_or_else(|| "Invalid Git remote name".to_owned())
}

pub fn is_safe_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

fn validate_env_name(raw: &str) -> Result<&str, String> {
    let n = raw.trim();
    let ok = !n.is_empty()
        && n.len() <= 128
        && n.bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_');
    ok.then_some(n)
        .ok_or_else(|| "Invalid credential env variable name".to_owned())
}

pub fn scrub_secret(text: &str, token: Option<&ResolvedToken>) -> String {
    let cleaned = match token {
        Some(tok) if !tok.as_str().is_empty() => text.replace(tok.as_str(), "[REDACTED]"),
        _ => text.to_owned(),
    };
    octos_core::secret_redaction::redact_secrets_in_text(&cleaned).into_owned()
}

pub fn resolve_forge_token(
    profile_env_vars: &HashMap<String, String>,
    forge: ForgeKind,
    explicit_env: Option<&str>,
) -> Result<Option<ResolvedToken>, String> {
    let candidates: Vec<&str> = match explicit_env {
        Some(raw) => vec![validate_env_name(raw)?],
        None => match forge {
            ForgeKind::GitHub => vec!["GITHUB_TOKEN", "GH_TOKEN"],
            ForgeKind::Gitea => vec!["GITEA_TOKEN"],
        },
    };
    for name in &candidates {
        if let Some(raw_val) = profile_env_vars.get(*name)
            && let Some(secret) = crate::auth::keychain::resolve_value(name, raw_val)
            && !secret.trim().is_empty()
        {
            let source = if crate::auth::keychain::is_marker(raw_val) {
                TokenSource::Keychain
            } else {
                TokenSource::Env
            };
            return Ok(Some(ResolvedToken {
                source,
                env_name: (*name).to_owned(),
                secret: secret.trim().to_owned(),
            }));
        }
    }
    for name in candidates {
        if let Ok(secret) = std::env::var(name)
            && !secret.trim().is_empty()
        {
            return Ok(Some(ResolvedToken {
                source: TokenSource::Env,
                env_name: name.to_owned(),
                secret: secret.trim().to_owned(),
            }));
        }
    }
    Ok(None)
}

pub fn allowed_private_hosts_from_env() -> Vec<String> {
    std::env::var("OCTOS_FORGE_ALLOWED_HOSTS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_remote_url(raw: &str) -> Result<ParsedRemote, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err("Empty or invalid Git remote URL".to_owned());
    }
    if trimmed.starts_with("ext::") || trimmed.starts_with("fd::") {
        return Err("Unsupported Git remote transport".to_owned());
    }
    if !trimmed.contains("://")
        && let Some((left, path)) = trimmed.split_once(':')
    {
        let host = left
            .rsplit_once('@')
            .map_or(left, |(_, h)| h)
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if !host.is_empty() && !host.contains('/') && !path.is_empty() {
            let (owner, repo) = split_owner_repo(path)?;
            let forge_hint = infer_forge_kind(&host);
            return Ok(ParsedRemote {
                sanitized_url: format!("ssh://{host}/{owner}/{repo}.git"),
                default_api_base: default_api_base_for("https", &host, 443, forge_hint),
                host,
                port: 22,
                owner,
                repo,
                forge_hint,
                transport: RemoteTransport::Ssh,
            });
        }
    }
    let mut url = Url::parse(trimmed).map_err(|_| "Unsupported Git remote URL".to_owned())?;
    let transport = match url.scheme() {
        "https" => RemoteTransport::Https,
        "http" => RemoteTransport::Http,
        "ssh" => RemoteTransport::Ssh,
        _ => return Err("Unsupported Git remote scheme".to_owned()),
    };
    let host = url
        .host_str()
        .ok_or("Git remote URL is missing a host")?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let port = url
        .port_or_known_default()
        .ok_or("Git remote URL is missing a port")?;
    let (owner, repo) = split_owner_repo(url.path())?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let forge_hint = infer_forge_kind(&host);
    let api_scheme = if transport == RemoteTransport::Http {
        "http"
    } else {
        "https"
    };
    let api_port = if transport == RemoteTransport::Ssh {
        443
    } else {
        port
    };
    Ok(ParsedRemote {
        sanitized_url: url.to_string(),
        default_api_base: default_api_base_for(api_scheme, &host, api_port, forge_hint),
        host,
        port,
        owner,
        repo,
        forge_hint,
        transport,
    })
}

fn split_owner_repo(path: &str) -> Result<(String, String), String> {
    let trimmed = path.trim_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let parts: Vec<&str> = trimmed.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return Err("Git remote URL must include owner/repo".to_owned());
    }
    let (owner, repo) = (parts[parts.len() - 2], parts[parts.len() - 1]);
    if !is_safe_segment(owner) || !is_safe_segment(repo) {
        return Err("Git remote owner or repo contains invalid characters".to_owned());
    }
    Ok((owner.to_owned(), repo.to_owned()))
}

fn infer_forge_kind(host: &str) -> Option<ForgeKind> {
    (host == "github.com" || host.ends_with(".github.com")).then_some(ForgeKind::GitHub)
}

fn default_api_base_for(
    scheme: &str,
    host: &str,
    port: u16,
    forge_hint: Option<ForgeKind>,
) -> String {
    if forge_hint == Some(ForgeKind::GitHub) && host == "github.com" {
        return "https://api.github.com".to_owned();
    }
    let default_port = if scheme == "http" { 80 } else { 443 };
    let hp = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    if port == default_port {
        format!("{scheme}://{hp}")
    } else {
        format!("{scheme}://{hp}:{port}")
    }
}

fn is_metadata_or_unspecified(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast(),
        IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_unicast_link_local()
                || v6.to_ipv4_mapped().is_some_and(|v4| {
                    v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast()
                })
        }
    }
}

pub async fn validate_forge_api_url(
    raw: &str,
    allowed_private_hosts: &[String],
) -> Result<(Url, String, u16, Vec<SocketAddr>), String> {
    let url = Url::parse(raw.trim()).map_err(|_| "Invalid forge API base URL".to_owned())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Forge API URL must not embed credentials".to_owned());
    }
    let host = url
        .host_str()
        .ok_or("Forge API URL is missing a host")?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let port = url
        .port_or_known_default()
        .ok_or("Forge API URL is missing a port")?;
    let with_port = format!("{host}:{port}");
    let allowlisted = allowed_private_hosts
        .iter()
        .any(|e| e == &host || e == &with_port);
    match url.scheme() {
        "https" => {}
        "http" if allowlisted => {}
        "http" => {
            return Err("Plaintext HTTP forge API requires OCTOS_FORGE_ALLOWED_HOSTS".to_owned());
        }
        _ => return Err("Forge API URL must use https".to_owned()),
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|e| format!("Failed to resolve forge host {host}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("Forge host {host} resolved to no addresses"));
    }
    for addr in &addrs {
        if is_metadata_or_unspecified(addr.ip()) {
            return Err(format!(
                "Forge host {host} resolves to blocked link-local/metadata IP"
            ));
        }
        if octos_agent::tools::ssrf::is_private_ip(&addr.ip()) && !allowlisted {
            return Err(format!(
                "Forge host {host} is private/loopback; allowlist via OCTOS_FORGE_ALLOWED_HOSTS"
            ));
        }
    }
    if octos_agent::tools::ssrf::is_private_host(&host) && !allowlisted {
        return Err(format!(
            "Forge host {host} is private/loopback; allowlist via OCTOS_FORGE_ALLOWED_HOSTS"
        ));
    }
    Ok((url, host, port, addrs))
}

pub fn build_pinned_client(host: &str, addrs: &[SocketAddr]) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(FORGE_HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .user_agent(USER_AGENT)
        .resolve_to_addrs(host, addrs)
        .build()
        .map_err(|e| format!("Failed to build forge HTTP client: {e}"))
}

fn git_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dunce::simplified(dir))
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    cmd
}

pub fn current_branch(repo_root: &Path) -> Result<String, String> {
    let out = git_cmd(repo_root)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .map_err(|e| format!("git failed: {e}"))?;
    if !out.status.success() {
        return Err("Repository HEAD is detached; specify a branch explicitly".to_owned());
    }
    validate_branch_name(&String::from_utf8_lossy(&out.stdout))
}

pub fn remote_url(repo_root: &Path, remote: &str) -> Result<String, String> {
    let remote = validate_remote_name(remote)?;
    let out = git_cmd(repo_root)
        .args(["remote", "get-url", "--", &remote])
        .output()
        .map_err(|e| format!("git failed: {e}"))?;
    let url = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !out.status.success() || url.is_empty() {
        return Err(format!("Git remote '{remote}' is not configured"));
    }
    Ok(url)
}

pub fn default_base_branch(repo_root: &Path, remote: &str) -> String {
    let Ok(remote) = validate_remote_name(remote) else {
        return "main".to_owned();
    };
    let sym = format!("refs/remotes/{remote}/HEAD");
    git_cmd(repo_root)
        .args(["symbolic-ref", "--quiet", "--short", &sym])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let txt = String::from_utf8_lossy(&o.stdout);
            txt.trim()
                .strip_prefix(&format!("{remote}/"))
                .and_then(|b| validate_branch_name(b).ok())
        })
        .unwrap_or_else(|| "main".to_owned())
}

struct EphemeralAskpass {
    _dir: tempfile::TempDir,
    script: PathBuf,
}

#[cfg(unix)]
fn create_askpass(token: &ResolvedToken) -> Result<EphemeralAskpass, String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let dir = tempfile::Builder::new()
        .prefix("octos-askpass-")
        .tempdir()
        .map_err(|e| format!("askpass tempdir: {e}"))?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("askpass chmod: {e}"))?;
    let secret_path = dir.path().join("secret");
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&secret_path)
        .and_then(|mut f| f.write_all(token.as_str().as_bytes()))
        .map_err(|e| format!("askpass secret write: {e}"))?;
    let script = dir.path().join("askpass.sh");
    let quoted = secret_path.to_string_lossy().replace('\'', "'\\''");
    let body = format!(
        "#!/bin/sh\ncase \"$1\" in\n  *Username*|*username*) printf '%s\\n' 'x-access-token' ;;\n  *) cat '{quoted}' ;;\nesac\n"
    );
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o700)
        .open(&script)
        .and_then(|mut f| f.write_all(body.as_bytes()))
        .map_err(|e| format!("askpass script write: {e}"))?;
    Ok(EphemeralAskpass { _dir: dir, script })
}

#[cfg(not(unix))]
fn create_askpass(_token: &ResolvedToken) -> Result<EphemeralAskpass, String> {
    Err("Ephemeral GIT_ASKPASS credential injection requires a Unix host".to_owned())
}

pub fn git_push_with_token(
    req: &PushRequest,
    token: Option<&ResolvedToken>,
) -> Result<PushResult, String> {
    let remote = validate_remote_name(&req.remote)?;
    let branch = validate_branch_name(&req.branch)?;
    let raw_url = remote_url(&req.repo_root, &remote)?;
    let sanitized_url = match parse_remote_url(&raw_url) {
        Ok(p) => p.sanitized_url,
        Err(_) if !raw_url.starts_with("ext::") && !raw_url.starts_with("fd::") => {
            scrub_secret(&raw_url, token)
        }
        Err(e) => return Err(e),
    };
    let head_ref = format!("refs/heads/{branch}");
    let head_out = git_cmd(&req.repo_root)
        .args(["rev-parse", "--verify", "--quiet", &head_ref])
        .output()
        .map_err(|e| format!("git failed: {e}"))?;
    if !head_out.status.success() {
        return Err(format!("Local branch '{branch}' does not exist"));
    }
    let head_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_owned();
    let is_http = raw_url.starts_with("https://") || raw_url.starts_with("http://");
    let askpass = match (token, is_http) {
        (Some(tok), true) => Some(create_askpass(tok)?),
        _ => None,
    };
    let mut cmd = git_cmd(&req.repo_root);
    cmd.args(["-c", "credential.helper="]);
    if let Some(helper) = &askpass {
        cmd.env("GIT_ASKPASS", &helper.script)
            .env("SSH_ASKPASS", &helper.script)
            .env("GCM_INTERACTIVE", "never");
    }
    cmd.arg("push");
    if req.set_upstream {
        cmd.arg("--set-upstream");
    }
    if req.force_with_lease {
        cmd.arg("--force-with-lease");
    }
    cmd.args(["--", &remote, &format!("{head_ref}:{head_ref}")]);
    let output = cmd.output().map_err(|e| {
        let msg = if e.kind() == ErrorKind::NotFound {
            "git not installed".into()
        } else {
            format!("git push failed: {e}")
        };
        scrub_secret(&msg, token)
    })?;
    drop(askpass);
    if !output.status.success() {
        let err_s = String::from_utf8_lossy(&output.stderr);
        let out_s = String::from_utf8_lossy(&output.stdout);
        let detail = if !err_s.trim().is_empty() {
            err_s.trim()
        } else {
            out_s.trim()
        };
        return Err(format!("git push failed: {}", scrub_secret(detail, token)));
    }
    Ok(PushResult {
        remote,
        branch,
        head_sha,
        remote_url: sanitized_url,
    })
}
