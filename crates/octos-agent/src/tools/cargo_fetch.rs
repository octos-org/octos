//! Fetch-only Cargo registry artifacts with integrity and network controls.
//! No registry response is executed and no shell/Cargo subprocess is spawned.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Url;
use semver::{Version, VersionReq};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::write_grant::WritePathGrant;
use super::{Tool, ToolResult};
use crate::policy::{FileAccessMode, FilesystemScope};

const DEFAULT_REGISTRY: &str = "https://index.crates.io/";
const MAX_METADATA_BYTES: usize = 4 * 1024 * 1024;
const MAX_CRATE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct CargoResponse {
    status: u16,
    body: Vec<u8>,
}

impl CargoResponse {
    fn new(status: u16, body: Vec<u8>) -> Self {
        Self { status, body }
    }
}

#[async_trait]
pub(crate) trait CargoTransport: Send + Sync {
    async fn get(
        &self,
        url: &str,
        authorization: Option<&str>,
        limit: usize,
    ) -> Result<CargoResponse, String>;
}

struct PinnedTransport {
    host_allowlist: Option<Vec<String>>,
}

#[async_trait]
impl CargoTransport for PinnedTransport {
    async fn get(
        &self,
        url: &str,
        authorization: Option<&str>,
        limit: usize,
    ) -> Result<CargoResponse, String> {
        let check = move |host: &str| {
            super::ssrf::check_host_allowlist(host, self.host_allowlist.as_deref())
        };
        let config = octos_research::net::PinnedFetch {
            timeout: Duration::from_secs(30),
            user_agent: "octos/0.1 (cargo-fetch-tool)",
            pre_check: Some(&check),
        };
        let response = match authorization {
            Some(authorization) => {
                octos_research::net::pinned_get_with_authorization(url, authorization, config).await
            }
            None => octos_research::net::pinned_get(url, config).await,
        };
        // Do not echo signed download URLs or other credential-bearing request
        // details from reqwest errors into model-visible tool output/logs.
        let mut response = response.map_err(|_| "registry network request failed".to_string())?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return Ok(CargoResponse::new(status, Vec::new()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "registry response read failed".to_string())?
        {
            if body.len() + chunk.len() > limit {
                return Err("registry response exceeds its size limit".into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(CargoResponse::new(status, body))
    }
}

type AuthResolver = Arc<dyn Fn(&str, &Url) -> Option<String> + Send + Sync>;

#[derive(Clone)]
struct ArtifactPolicy {
    file_access: FileAccessMode,
    filesystem_scope: FilesystemScope,
    write_grant: Option<WritePathGrant>,
}

impl Default for ArtifactPolicy {
    fn default() -> Self {
        Self {
            file_access: FileAccessMode::ReadOnly,
            filesystem_scope: FilesystemScope::Workspace,
            write_grant: None,
        }
    }
}

impl ArtifactPolicy {
    fn with_file_access(mut self, access: FileAccessMode) -> Self {
        self.file_access = access;
        self
    }

    fn with_write_grant(mut self, grant: WritePathGrant) -> Self {
        self.write_grant = Some(grant);
        self
    }
}

pub struct CargoFetchTool {
    cwd: PathBuf,
    host_allowlist: Option<Vec<String>>,
    transport: Option<Arc<dyn CargoTransport>>,
    auth_resolver: AuthResolver,
    policy: ArtifactPolicy,
    registry_credentials: bool,
}

impl CargoFetchTool {
    pub fn new(cwd: impl AsRef<Path>) -> Self {
        Self {
            cwd: cwd.as_ref().to_path_buf(),
            host_allowlist: None,
            transport: None,
            auth_resolver: Arc::new(configured_registry_credential),
            policy: ArtifactPolicy::default(),
            registry_credentials: false,
        }
    }

    pub fn with_host_allowlist(mut self, hosts: Vec<String>) -> Self {
        self.host_allowlist = Some(hosts);
        self
    }

    pub fn with_filesystem_scope(mut self, scope: FilesystemScope) -> Self {
        self.policy.filesystem_scope = scope;
        self
    }

    pub fn with_file_access(mut self, access: FileAccessMode) -> Self {
        self.policy = self.policy.with_file_access(access);
        self
    }

    pub fn with_write_grant(mut self, grant: WritePathGrant) -> Self {
        self.policy = self.policy.with_write_grant(grant);
        self
    }

    pub fn with_registry_credentials(mut self, allowed: bool) -> Self {
        self.registry_credentials = allowed;
        self
    }

    #[cfg(test)]
    fn with_transport(mut self, transport: impl CargoTransport + 'static) -> Self {
        self.transport = Some(Arc::new(transport));
        self
    }

    #[cfg(test)]
    fn with_auth_resolver(
        mut self,
        resolver: impl Fn(&str, &Url) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.auth_resolver = Arc::new(resolver);
        self
    }

    async fn fetch(&self, input: Input) -> Result<serde_json::Value, String> {
        if !self.policy.file_access.allows_write() {
            return Err("cargo_fetch artifact creation requires read-write file access".into());
        }
        if input.package.is_empty()
            || input.package.len() > 64
            || !input
                .package
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("package must be a valid Cargo package name".into());
        }
        let registry = input.registry.unwrap_or_else(|| DEFAULT_REGISTRY.into());
        let mut registry_url = Url::parse(&registry).map_err(|_| "invalid registry URL")?;
        if !matches!(registry_url.scheme(), "http" | "https")
            || !registry_url.username().is_empty()
            || registry_url.password().is_some()
            || registry_url.query().is_some()
            || registry_url.fragment().is_some()
        {
            return Err("registry must be an HTTP(S) URL without credentials/query".into());
        }
        if !registry_url.path().ends_with('/') {
            registry_url.set_path(&format!("{}/", registry_url.path()));
        }
        super::ssrf::check_host_allowlist(
            registry_url.host_str().ok_or("registry URL has no host")?,
            self.host_allowlist.as_deref(),
        )?;
        let transport = self.transport.clone().unwrap_or_else(|| {
            Arc::new(PinnedTransport {
                host_allowlist: self.host_allowlist.clone(),
            })
        });
        let config_url = registry_url
            .join("config.json")
            .map_err(|_| "invalid registry")?;
        // Registry discovery is ALWAYS anonymous. Only the operator-controlled
        // config may request authentication, and only for an origin-bound name.
        let config: RegistryConfig = serde_json::from_slice(
            &get_bytes(&transport, config_url, None, &registry_url, 64 * 1024).await?,
        )
        .map_err(|_| "invalid registry config.json")?;
        let authorization = if config.auth_required {
            if !self.registry_credentials {
                return Err("host registry credentials are not granted to cargo_fetch".into());
            }
            if registry_url.scheme() != "https" {
                return Err("authenticated Cargo registries require HTTPS".into());
            }
            let name = input
                .auth_ref
                .as_deref()
                .ok_or("private registry requires an operator-bound auth_ref credential")?;
            Some(
                (self.auth_resolver)(name, &registry_url)
                    .filter(|value| !value.is_empty())
                    .ok_or("registry credentials are unavailable for this origin")?,
            )
        } else {
            None
        };
        let index_url = registry_url
            .join(&index_path(&input.package))
            .map_err(|_| "invalid registry index path")?;
        let metadata = get_bytes(
            &transport,
            index_url,
            authorization.as_deref(),
            &registry_url,
            MAX_METADATA_BYTES,
        )
        .await?;
        let requirement = match input.version.as_deref() {
            None => VersionReq::STAR,
            Some(value) if Version::parse(value).is_ok() => {
                VersionReq::parse(&format!("={value}")).map_err(|_| "invalid exact version")?
            }
            Some(value) => VersionReq::parse(value).map_err(|_| "invalid version requirement")?,
        };
        let mut selected: Option<(Version, String)> = None;
        for line in std::str::from_utf8(&metadata)
            .map_err(|_| "registry index is not UTF-8")?
            .lines()
            .filter(|line| !line.trim().is_empty())
        {
            let entry: IndexEntry =
                serde_json::from_str(line).map_err(|_| "invalid registry index entry")?;
            if entry.name != input.package {
                return Err("registry index package name mismatch".into());
            }
            let version = Version::parse(&entry.vers).map_err(|_| "invalid registry version")?;
            if !entry.yanked.unwrap_or(false)
                && requirement.matches(&version)
                && selected
                    .as_ref()
                    .is_none_or(|(current, _)| version > *current)
            {
                selected = Some((version, entry.cksum));
            }
        }
        let (version, registry_hash) = selected.ok_or("no matching non-yanked crate version")?;
        if !valid_hash(&registry_hash)
            || input
                .sha256
                .as_deref()
                .is_some_and(|hash| !valid_hash(hash))
        {
            return Err("sha256 must be 64 lowercase hexadecimal characters".into());
        }
        let download = download_url(&config.dl, &input.package, &version, &registry_hash)?;
        let bytes = get_bytes(
            &transport,
            download,
            authorization.as_deref(),
            &registry_url,
            MAX_CRATE_BYTES,
        )
        .await?;
        let actual = format!("{:x}", Sha256::digest(&bytes));
        if actual != registry_hash || input.sha256.as_deref().is_some_and(|hash| hash != actual) {
            return Err(format!(
                "sha256 mismatch: expected {registry_hash}, got {actual}"
            ));
        }
        let cwd = self.cwd.clone();
        let package = input.package.clone();
        let artifact_version = version.to_string();
        let hash = actual.clone();
        let byte_len = bytes.len();
        let policy = self.policy.clone();
        let path = tokio::task::spawn_blocking(move || {
            write_artifact(&cwd, &package, &artifact_version, &bytes, &hash, policy)
        })
        .await
        .map_err(|e| format!("artifact writer failed: {e}"))??;
        Ok(json!({
            "package": input.package,
            "version": version.to_string(),
            "sha256": actual,
            "bytes": byte_len,
            "path": path,
            "registry": registry_url,
            "artifact_permissions": "new files read-only; existing files unchanged"
        }))
    }
}

/// Resolve Cargo's operator-configured registry binding, not an arbitrary
/// environment variable supplied by the model. Both the standard registry
/// index and token entries must exist, and the configured origin and base path
/// must exactly match the request. Callers deliberately collapse every
/// failure into one error so this cannot probe credential presence.
fn configured_registry_credential(name: &str, registry: &Url) -> Option<String> {
    configured_registry_credential_with(name, registry, |key| std::env::var(key).ok())
}

fn configured_registry_credential_with(
    name: &str,
    registry: &Url,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let key = name
        .bytes()
        .map(|b| {
            if b == b'-' {
                b'_'
            } else {
                b.to_ascii_uppercase()
            }
        })
        .map(char::from)
        .collect::<String>();
    let index = lookup(&format!("CARGO_REGISTRIES_{key}_INDEX"))?;
    let index = index.strip_prefix("sparse+").unwrap_or(&index);
    let configured = Url::parse(index).ok()?;
    if configured.origin() != registry.origin()
        || configured.path().trim_end_matches('/') != registry.path().trim_end_matches('/')
    {
        return None;
    }
    lookup(&format!("CARGO_REGISTRIES_{key}_TOKEN")).filter(|value| !value.is_empty())
}

#[derive(Deserialize)]
struct Input {
    package: String,
    version: Option<String>,
    registry: Option<String>,
    sha256: Option<String>,
    auth_ref: Option<String>,
}

#[derive(Deserialize)]
struct RegistryConfig {
    dl: String,
    #[serde(rename = "auth-required", default)]
    auth_required: bool,
}

#[derive(Deserialize)]
struct IndexEntry {
    name: String,
    vers: String,
    cksum: String,
    yanked: Option<bool>,
}

async fn get_bytes(
    transport: &Arc<dyn CargoTransport>,
    url: Url,
    authorization: Option<&str>,
    registry: &Url,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let authorization = authorization.filter(|_| url.origin() == registry.origin());
    let response = transport.get(url.as_str(), authorization, limit).await?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "registry request failed with HTTP {}",
            response.status
        ));
    }
    if response.body.len() > limit {
        return Err("registry response exceeds its size limit".into());
    }
    Ok(response.body)
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn index_prefix(package: &str) -> String {
    match package.len() {
        1 => "1".into(),
        2 => "2".into(),
        3 => format!("3/{}", &package[..1]),
        _ => format!("{}/{}", &package[..2], &package[2..4]),
    }
}

fn index_path(package: &str) -> String {
    let name = package.to_ascii_lowercase();
    format!("{}/{}", index_prefix(&name), name)
}

fn download_url(
    template: &str,
    package: &str,
    version: &Version,
    checksum: &str,
) -> Result<Url, String> {
    let url = if template.contains("{crate}") {
        template
            .replace("{crate}", package)
            .replace("{version}", &version.to_string())
            .replace("{prefix}", &index_prefix(package))
            .replace("{lowerprefix}", &index_prefix(package).to_ascii_lowercase())
            .replace("{sha256-checksum}", checksum)
    } else {
        format!(
            "{}/{}/{}/download",
            template.trim_end_matches('/'),
            package,
            version
        )
    };
    let parsed = Url::parse(&url).map_err(|_| "invalid registry download URL")?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("registry download URL must not contain credentials".into());
    }
    Ok(parsed)
}

fn write_artifact(
    cwd: &Path,
    package: &str,
    version: &str,
    bytes: &[u8],
    checksum: &str,
    policy: ArtifactPolicy,
) -> Result<PathBuf, String> {
    use super::write_grant::{ConfinedLeaf, open_confined};

    let ArtifactPolicy {
        file_access,
        filesystem_scope,
        write_grant,
    } = policy;
    if !file_access.allows_write() {
        return Err("cargo_fetch artifact creation requires read-write file access".into());
    }
    // The verified content digest is part of the destination identity. Two
    // registries can never race different bytes into the same returned path.
    let relative =
        Path::new(".octos/cargo-fetch").join(format!("{package}-{version}-{checksum}.crate"));
    let path = cwd.join(&relative);
    let write_grant = match (filesystem_scope, write_grant) {
        (FilesystemScope::Workspace, None) => {
            Some(WritePathGrant::entire_workspace().map_err(|e| e.to_string())?)
        }
        (_, grant) => grant,
    };
    let create_only = write_grant
        .as_ref()
        .is_some_and(WritePathGrant::create_only);
    let relative = match &write_grant {
        Some(grant) => grant.check_write(cwd, &path, &relative.to_string_lossy(), "cargo_fetch")?,
        None => relative,
    };
    let path = cwd.join(&relative);
    match open_confined(cwd, &relative, ConfinedLeaf::OpenExistingReadNonblocking) {
        Ok(mut file) => {
            let metadata = file.metadata().map_err(|e| e.to_string())?;
            if !metadata.is_file() || metadata.len() > MAX_CRATE_BYTES as u64 {
                return Err("existing artifact is not a bounded regular file".into());
            }
            let mut hasher = Sha256::new();
            let mut bounded = (&mut file).take(MAX_CRATE_BYTES as u64 + 1);
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let read = bounded.read(&mut buffer).map_err(|e| e.to_string())?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
            }
            if format!("{:x}", hasher.finalize()) == checksum {
                // A valid cache hit is read-only even under create_only: do
                // not chmod or otherwise mutate the existing artifact.
                return Ok(path);
            }
            if metadata.len() != 0 {
                return Err("existing artifact has a different sha256".into());
            }
            if create_only {
                return Err("create_only cannot edit an existing partial artifact".into());
            }
            if !recoverable_empty_regular(&metadata) {
                return Err("empty artifact is not a recoverable single-link file".into());
            }
            drop(file);
            // Recover only a known empty partial. Revalidate the reopened
            // descriptor so a path swap can never truncate a non-empty file.
            let mut file = open_confined(cwd, &relative, ConfinedLeaf::OpenExistingRwNonblocking)
                .map_err(|e| format!("open confined partial artifact: {e}"))?;
            let metadata = file.metadata().map_err(|e| e.to_string())?;
            if !recoverable_empty_regular(&metadata) {
                return Err("partial artifact changed or gained a hard link".into());
            }
            // A failed recovery must not invalidate content another call may
            // already have completed and returned.
            write_new_artifact(&mut file, bytes, false).map(|()| path)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // CreateNew performs a component-wise no-follow walk and creates
            // missing parents from dirfds; no symlink-following create_dir_all.
            let mut file = open_confined(cwd, &relative, ConfinedLeaf::CreateNew)
                .map_err(|e| format!("create confined artifact: {e}"))?;
            write_new_artifact(&mut file, bytes, true).map(|()| path)
        }
        Err(error) => Err(format!("open confined artifact: {error}")),
    }
}

fn recoverable_empty_regular(metadata: &std::fs::Metadata) -> bool {
    if !metadata.is_file() || metadata.len() != 0 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.nlink() == 1
    }
    #[cfg(not(unix))]
    {
        // No portable hard-link count is available here; fail recovery closed.
        false
    }
}

fn write_new_artifact(
    file: &mut std::fs::File,
    bytes: &[u8],
    invalidate_on_error: bool,
) -> Result<(), String> {
    let result = (|| {
        file.write_all(bytes).map_err(|e| e.to_string())?;
        let mut permissions = file.metadata().map_err(|e| e.to_string())?.permissions();
        permissions.set_readonly(true);
        file.set_permissions(permissions).map_err(|e| e.to_string())
    })();
    if result.is_err() && invalidate_on_error {
        // Fresh creates are invalidated through their confined descriptor;
        // never return to a path-based unlink that could race a swap.
        let _ = file.set_len(0);
    }
    result
}

#[async_trait]
impl Tool for CargoFetchTool {
    fn name(&self) -> &str {
        "cargo_fetch"
    }

    fn description(&self) -> &str {
        "Fetch a versioned Cargo crate from a sparse registry, verify its SHA-256, and store new artifacts read-only without executing package code. Valid cached artifacts are returned without metadata mutation. Use the returned path exactly; package/version alone may match artifacts with different hashes. Anonymous HTTP registries without caller SHA-256 trust the registry's hash. Private registries require an operator-configured origin-bound Cargo credential name."
    }

    fn tags(&self) -> &[&str] {
        &["rust"]
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "package": {"type": "string", "description": "Cargo package name"},
                "version": {"type": "string", "description": "Exact version or semver requirement (default latest matching)"},
                "registry": {"type": "string", "description": "Sparse registry base URL (default crates.io)"},
                "sha256": {"type": "string", "description": "Optional expected crate SHA-256"},
                "auth_ref": {"type": "string", "description": "Cargo registry binding NAME; requires explicit credential grant plus matching CARGO_REGISTRIES_<NAME>_INDEX origin and _TOKEN, never a token value"}
            },
            "required": ["package"]
        })
    }

    async fn execute(&self, args: &serde_json::Value) -> eyre::Result<ToolResult> {
        let result = match serde_json::from_value::<Input>(args.clone()) {
            Ok(input) => self.fetch(input).await.map(|value| value.to_string()),
            Err(e) => Err(format!("invalid cargo_fetch input: {e}")),
        };
        Ok(match result {
            Ok(output) => ToolResult {
                output,
                success: true,
                ..Default::default()
            },
            Err(output) => ToolResult {
                output,
                success: false,
                ..Default::default()
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ArtifactPolicy, CargoFetchTool, CargoResponse, CargoTransport,
        configured_registry_credential_with,
    };
    use crate::policy::FileAccessMode;
    use crate::tools::Tool;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    type Calls = Arc<Mutex<Vec<(Option<String>, usize)>>>;
    const CRATE: &[u8] = b"crate-bytes";
    const CHECKSUM: &str = "8412ae9f1749c7a88874b239db8a1aabcf3a3582366de8aa55a0c7bab8734dea";
    const REGISTRY: &str = "https://registry.example.com/";
    const UNBOUND: &str = "registry credentials are unavailable for this origin";
    #[derive(Default, Clone)]
    struct MockTransport {
        calls: Calls,
    }
    #[async_trait::async_trait]
    impl CargoTransport for MockTransport {
        async fn get(
            &self,
            url: &str,
            authorization: Option<&str>,
            limit: usize,
        ) -> Result<CargoResponse, String> {
            self.calls
                .lock()
                .unwrap()
                .push((authorization.map(str::to_owned), limit));
            let body = if url.ends_with("config.json") {
                let auth_required = url.contains("://registry.example.com/");
                format!(
                    r#"{{"dl":"https://cdn.example.com/crates","auth-required":{auth_required}}}"#
                )
                .into_bytes()
            } else if url.ends_with("/de/mo/demo") {
                INDEX.as_bytes().to_vec()
            } else if url.ends_with("/download") {
                CRATE.to_vec()
            } else {
                return Err("unexpected URL".into());
            };
            Ok(CargoResponse::new(200, body))
        }
    }
    const INDEX: &str = include_str!("cargo_fetch_test_index.json");
    fn private_credentials(name: &str, registry: &reqwest::Url) -> Option<String> {
        configured_registry_credential_with(name, registry, |key| match key {
            "CARGO_REGISTRIES_PRIVATE_INDEX" => Some("sparse+https://registry.example.com/".into()),
            "CARGO_REGISTRIES_PRIVATE_TOKEN" => Some("secret-token".into()),
            _ => None,
        })
    }
    #[tokio::test]
    async fn should_resolve_verify_and_redact_private_registry_download() {
        let transport = MockTransport::default();
        let dir = tempfile::tempdir().unwrap();
        let tool = CargoFetchTool::new(dir.path())
            .with_transport(transport.clone())
            .with_file_access(FileAccessMode::ReadWrite)
            .with_registry_credentials(true)
            .with_auth_resolver(private_credentials);
        let result = tool
            .execute(&json!({
                "package": "demo", "version": "^1.0", "sha256": CHECKSUM,
                "registry": "https://registry.example.com/", "auth_ref": "private"
            }))
            .await
            .unwrap();
        assert!(result.success, "{}", result.output);
        let output: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(output["version"], "1.1.0");
        assert_eq!(output["sha256"], CHECKSUM);
        assert!(!result.output.contains("secret-token"));
        let path = output["path"].as_str().unwrap();
        assert!(path.contains(CHECKSUM));
        assert_eq!(std::fs::read(path).unwrap(), CRATE);
        assert!(std::fs::metadata(path).unwrap().permissions().readonly());
        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls[0].0, None, "config discovery must be anonymous");
        assert_eq!(calls[0].1, 64 * 1024);
        assert_eq!(calls[1].0.as_deref(), Some("secret-token"));
        assert_eq!(calls[1].1, super::MAX_METADATA_BYTES);
        assert_eq!(calls[2].0, None, "CDN must not receive registry auth");
        for url in [
            "https://attacker.example/",
            "https://registry.example.com/other/",
        ] {
            let mismatched = reqwest::Url::parse(url).unwrap();
            assert!(private_credentials("private", &mismatched).is_none());
        }
        assert_eq!(super::index_prefix("Serde"), "Se/rd");
        assert_eq!(super::index_path("Serde"), "se/rd/serde");
    }
    #[tokio::test]
    async fn should_reject_invalid_downloads_auth_and_symlinks_without_artifacts() {
        let transport = MockTransport::default();
        let dir = tempfile::tempdir().unwrap();
        let tool = CargoFetchTool::new(dir.path())
            .with_transport(transport.clone())
            .with_file_access(FileAccessMode::ReadWrite);
        let error = tool
            .execute(&json!({"package":"demo","version":"1.1.0","sha256":"00".repeat(32)}))
            .await
            .unwrap();
        assert!(!error.success && error.output.contains("sha256"));
        let read_only = CargoFetchTool::new(dir.path())
            .with_transport(MockTransport::default())
            .execute(&json!({"package":"demo"}))
            .await
            .unwrap();
        assert!(read_only.output.contains("read-write"));
        let denied = CargoFetchTool::new(dir.path())
            .with_transport(transport.clone())
            .with_file_access(FileAccessMode::ReadWrite)
            .with_host_allowlist(Vec::new())
            .execute(&json!({"package":"demo"}))
            .await
            .unwrap();
        assert!(denied.output.contains("allowlist"));
        assert_eq!(transport.calls.lock().unwrap().len(), 3);
        for (registry, auth_ref, credentials, expected) in [
            (REGISTRY, None, true, "auth_ref"),
            (REGISTRY, Some("private"), true, UNBOUND),
            (
                "http://registry.example.com/",
                Some("private"),
                true,
                "HTTPS",
            ),
            (REGISTRY, Some("private"), false, "not granted"),
        ] {
            let tool = CargoFetchTool::new(dir.path())
                .with_transport(MockTransport::default())
                .with_file_access(FileAccessMode::ReadWrite)
                .with_registry_credentials(credentials)
                .with_auth_resolver(|_, _| None);
            let result = tool
                .execute(&json!({
                    "package":"demo", "registry":registry, "auth_ref":auth_ref
                }))
                .await
                .unwrap();
            assert!(result.output.contains(expected));
        }
        let write =
            |policy| super::write_artifact(dir.path(), "demo", "1.1.0", CRATE, CHECKSUM, policy);
        assert!(write(ArtifactPolicy::default()).is_err());
        let fenced = ArtifactPolicy::default()
            .with_file_access(FileAccessMode::ReadWrite)
            .with_write_grant(super::WritePathGrant::new(&[], false).unwrap());
        assert!(write(fenced).is_err());
        let cache = dir.path().join(".octos/cargo-fetch");
        assert!(!cache.exists() || std::fs::read_dir(&cache).unwrap().next().is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = dir.path().join("outside");
            let octos = dir.path().join(".octos");
            std::fs::create_dir(&outside).unwrap();
            let outside_artifact = outside.join("artifact");
            std::fs::write(&outside_artifact, []).unwrap();
            let write_default =
                || write(ArtifactPolicy::default().with_file_access(FileAccessMode::ReadWrite));
            symlink(&outside, &octos).unwrap();
            assert!(write_default().is_err());
            assert!(!outside.join("cargo-fetch").exists());
            std::fs::remove_file(&octos).unwrap();
            std::fs::create_dir_all(&cache).unwrap();
            let artifact = cache.join(format!("demo-1.1.0-{CHECKSUM}.crate"));
            symlink(&outside_artifact, &artifact).unwrap();
            assert!(write_default().is_err());
            assert_eq!(std::fs::read(&outside_artifact).unwrap(), b"");
            std::fs::remove_file(&artifact).unwrap();
            std::fs::write(&artifact, []).unwrap();
            let linked = dir.path().join("linked-artifact");
            std::fs::hard_link(&artifact, &linked).unwrap();
            assert!(
                write_default().is_err(),
                "hard-linked partials are immutable"
            );
            std::fs::remove_file(&linked).unwrap();
            let create_only = ArtifactPolicy::default()
                .with_file_access(FileAccessMode::ReadWrite)
                .with_write_grant(
                    super::WritePathGrant::new(&[".octos/cargo-fetch/*".into()], true).unwrap(),
                );
            assert!(write(create_only.clone()).is_err());
            assert!(write_default().is_ok(), "empty partial artifacts recover");
            assert!(write_default().is_ok(), "valid cache hits need no mutation");
            assert!(
                write(create_only).is_ok(),
                "create_only permits cache reads"
            );
        }
    }
}
