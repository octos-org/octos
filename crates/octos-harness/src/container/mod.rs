//! Multi-tenant OCI container sandbox backed by the standard Docker Engine API
//! (compatible with Kiri, Docker Engine, containerd/Kata, and gVisor).
//!
//! Security invariants enforced on every managed container:
//! - Workspace-only bind mount at `/workspace:rw` (never host `/` or `~/.octos` or Docker socket).
//! - Read-only rootfs by default with a size-capped `nosuid,nodev` tmpfs at `/tmp`.
//! - `CapDrop: ["ALL"]`, `no-new-privileges:true`, `Privileged: false`, `IpcMode: "private"`.
//! - Hard cgroup limits: `Memory` + `MemorySwap` (no swap), `NanoCpus`, `PidsLimit`.
//! - Zero host credentials passed into container environment.
//! - `NetworkMode: "none"` unless an explicit domain allowlist proxy is active; when active,
//!   egress is routed through Octos's authenticated `SandboxNetProxy` with SSRF checks.
//! - Per-`(tenant_id, session_id, workspace, network_mode)` container isolation so tenants
//!   never share containers, with deterministic process-group kill on timeout/cancellation.

pub mod docker_api;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eyre::{Result, ensure, eyre};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use self::docker_api::{DockerClient, StreamStopReason};

pub const DEFAULT_CONTAINER_IMAGE: &str = "python:3.12-slim";
pub const DEFAULT_MEMORY_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB
pub const DEFAULT_NANO_CPUS: u64 = 2_000_000_000; // 2.0 vCPU
pub const DEFAULT_PIDS_LIMIT: i64 = 256;
pub const DEFAULT_TMPFS_MB: u64 = 256;
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(600);

const CONTAINER_WORKSPACE: &str = "/workspace";

static EXEC_SEQ: AtomicU64 = AtomicU64::new(1);
static CONTAINER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration for running sandboxed shell commands inside isolated tenant containers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSandboxConfig {
    /// Unix socket path for Kiri / Docker Engine API.
    pub socket_path: PathBuf,
    /// OCI image name (e.g. `octos-sandbox:latest`, `python:3.12-slim`).
    pub image: String,
    /// Optional OCI runtime name (`runc`, `kata`, `runsc`). `None` uses the daemon default.
    pub runtime: Option<String>,
    /// Tenant owner identifier (user ID / org / profile) stored in container labels and pool key.
    pub tenant_id: String,
    /// Session identifier scoping warm container reuse and teardown.
    pub session_id: String,
    /// Hard RAM limit in bytes (also applied to `MemorySwap` to disable swap).
    pub memory_bytes: u64,
    /// Hard CPU quota in nanocpus (`1_000_000_000` = 1 vCPU).
    pub nano_cpus: u64,
    /// Maximum PIDs allowed inside the container.
    pub pids_limit: i64,
    /// Ephemeral `/tmp` tmpfs cap in MiB.
    pub tmpfs_mb: u64,
    /// Mount container root filesystem read-only (default `true`).
    pub read_only_rootfs: bool,
    /// Optional container network name used when `sandbox_network_allowlist` is non-empty
    /// (recommended: an `--internal` network with `enable_icc=false`). Defaults to `"bridge"`.
    pub proxy_network: Option<String>,
    /// Hostname/IP the container uses to reach Octos's `SandboxNetProxy` (default `host.docker.internal`).
    pub proxy_host: String,
    /// Host bind address for `SandboxNetProxy` in container mode (default `0.0.0.0`).
    pub proxy_bind_addr: String,
    /// Idle TTL before warm containers are reaped.
    pub idle_ttl: Duration,
}

impl ContainerSandboxConfig {
    /// Load container sandbox configuration from environment variables when
    /// `OCTOS_SANDBOX_BACKEND=container` is enabled.
    ///
    /// Returns `None` when container mode is not requested so local OS sandboxes remain default.
    pub fn from_env() -> Option<Self> {
        let backend = std::env::var("OCTOS_SANDBOX_BACKEND").ok()?;
        if !backend.trim().eq_ignore_ascii_case("container") {
            return None;
        }
        let socket_path = std::env::var("OCTOS_CONTAINER_SOCKET")
            .ok()
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(discover_container_socket);
        let image = std::env::var("OCTOS_CONTAINER_IMAGE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_CONTAINER_IMAGE.to_string());
        let runtime = std::env::var("OCTOS_CONTAINER_RUNTIME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let memory_bytes = std::env::var("OCTOS_CONTAINER_MEMORY_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&mb| mb >= 64)
            .map(|mb| mb.saturating_mul(1024 * 1024))
            .unwrap_or(DEFAULT_MEMORY_BYTES);
        let nano_cpus = std::env::var("OCTOS_CONTAINER_CPUS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|&c| c.is_finite() && c >= 0.1)
            .map(|c| (c * 1_000_000_000.0) as u64)
            .unwrap_or(DEFAULT_NANO_CPUS);
        let pids_limit = std::env::var("OCTOS_CONTAINER_PIDS_LIMIT")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|&n| n >= 16)
            .unwrap_or(DEFAULT_PIDS_LIMIT);
        let tmpfs_mb = std::env::var("OCTOS_CONTAINER_TMPFS_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&mb| mb >= 16)
            .unwrap_or(DEFAULT_TMPFS_MB);
        let read_only_rootfs = std::env::var("OCTOS_CONTAINER_READONLY_ROOTFS")
            .ok()
            .map(|v| !matches!(v.trim(), "0" | "false" | "FALSE"))
            .unwrap_or(true);
        let proxy_network = std::env::var("OCTOS_CONTAINER_PROXY_NETWORK")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let proxy_host = std::env::var("OCTOS_CONTAINER_PROXY_HOST")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "host.docker.internal".to_string());
        let proxy_bind_addr = std::env::var("OCTOS_CONTAINER_PROXY_BIND")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0.0.0.0".to_string());
        let idle_ttl = std::env::var("OCTOS_CONTAINER_IDLE_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&s| s >= 10)
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_IDLE_TTL);

        Some(Self {
            socket_path,
            image,
            runtime,
            tenant_id: "local".to_string(),
            session_id: "default".to_string(),
            memory_bytes,
            nano_cpus,
            pids_limit,
            tmpfs_mb,
            read_only_rootfs,
            proxy_network,
            proxy_host,
            proxy_bind_addr,
            idle_ttl,
        })
    }

    pub fn with_tenant_session(
        mut self,
        tenant_id: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        let tenant = tenant_id.into();
        let session = session_id.into();
        if !tenant.trim().is_empty() {
            self.tenant_id = tenant;
        }
        if !session.trim().is_empty() {
            self.session_id = session;
        }
        self
    }
}

/// Prefer Kiri's socket when present, falling back to the standard Docker Engine socket.
pub fn discover_container_socket() -> PathBuf {
    let mut candidates = Vec::new();
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        candidates.push(PathBuf::from(home).join(".kiri/run/docker.sock"));
    }
    candidates.push(PathBuf::from("/run/kiri/docker.sock"));
    candidates.push(PathBuf::from("/var/run/docker.sock"));
    for path in &candidates {
        if path.exists() {
            return path.clone();
        }
    }
    candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("/var/run/docker.sock"))
}

/// Proxy endpoint passed into a container exec invocation when domain-allowlisted network is enabled.
#[derive(Debug, Clone)]
pub(crate) struct ContainerProxyEndpoint {
    pub(crate) proxy_url: String,
}

/// Map a validated host `cwd` inside `root` to its container `/workspace/...` path.
pub fn map_container_cwd(root: &Path, cwd: &Path) -> Result<String> {
    let canon_root = root.canonicalize().map_err(|err| {
        eyre!(
            "failed to canonicalize workspace root {}: {err}",
            root.display()
        )
    })?;
    let canon_cwd = cwd.canonicalize().map_err(|err| {
        eyre!(
            "failed to canonicalize working dir {}: {err}",
            cwd.display()
        )
    })?;
    let rel = canon_cwd.strip_prefix(&canon_root).map_err(|_| {
        eyre!(
            "working directory {} escapes workspace root {}",
            canon_cwd.display(),
            canon_root.display()
        )
    })?;
    if rel.as_os_str().is_empty() {
        return Ok(CONTAINER_WORKSPACE.to_string());
    }
    let mut mapped = String::from(CONTAINER_WORKSPACE);
    for comp in rel.components() {
        let part = comp
            .as_os_str()
            .to_str()
            .ok_or_else(|| eyre!("non-UTF-8 path component in container working directory"))?;
        mapped.push('/');
        mapped.push_str(part);
    }
    Ok(mapped)
}

/// Build the Docker Engine `POST /containers/create` JSON body with strict multi-tenant isolation.
pub fn build_container_create_body(
    config: &ContainerSandboxConfig,
    host_workspace: &Path,
    allow_proxy_network: bool,
) -> Result<Value> {
    ensure!(
        !config.image.trim().is_empty()
            && !config
                .image
                .chars()
                .any(|c| c.is_whitespace() || c.is_control()),
        "container image must be a non-empty OCI image reference without whitespace"
    );
    let canon_ws = host_workspace.canonicalize().map_err(|err| {
        eyre!(
            "container workspace root {} does not exist: {err}",
            host_workspace.display()
        )
    })?;
    ensure!(
        canon_ws.is_dir(),
        "container workspace root {} must be a directory",
        canon_ws.display()
    );
    let ws_str = canon_ws
        .to_str()
        .ok_or_else(|| eyre!("container workspace path must be valid UTF-8"))?;

    let network_mode = if allow_proxy_network {
        config
            .proxy_network
            .as_deref()
            .unwrap_or("bridge")
            .to_string()
    } else {
        "none".to_string()
    };

    let mut host_config = json!({
        "Binds": [format!("{ws_str}:{CONTAINER_WORKSPACE}:rw")],
        "ReadonlyRootfs": config.read_only_rootfs,
        "Tmpfs": {
            "/tmp": format!("rw,nosuid,nodev,size={}m", config.tmpfs_mb)
        },
        "CapDrop": ["ALL"],
        "SecurityOpt": ["no-new-privileges:true"],
        "Privileged": false,
        "IpcMode": "private",
        "NetworkMode": network_mode,
        "Memory": config.memory_bytes,
        "MemorySwap": config.memory_bytes,
        "NanoCpus": config.nano_cpus,
        "PidsLimit": config.pids_limit,
    });

    if allow_proxy_network {
        host_config["ExtraHosts"] = json!(["host.docker.internal:host-gateway"]);
    }
    if let Some(ref runtime) = config.runtime {
        host_config["Runtime"] = json!(runtime);
    }

    Ok(json!({
        "Image": config.image,
        "Cmd": [
            "sh",
            "-c",
            "trap 'exit 0' TERM INT; while :; do sleep 3600 & wait $!; done"
        ],
        "WorkingDir": CONTAINER_WORKSPACE,
        "Env": [
            "HOME=/tmp",
            "TMPDIR=/tmp",
            "LANG=C.UTF-8",
            "LC_ALL=C.UTF-8",
            "TERM=dumb",
            "OCTOS_SANDBOX=container"
        ],
        "Labels": {
            "octos.managed": "true",
            "octos.tenant": config.tenant_id,
            "octos.session": config.session_id,
            "octos.workspace": ws_str,
        },
        "HostConfig": host_config,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    socket_path: PathBuf,
    image: String,
    runtime: Option<String>,
    tenant_id: String,
    session_id: String,
    workspace_root: PathBuf,
    network_mode: String,
}

#[derive(Debug, Clone)]
struct WarmContainer {
    id: String,
    last_used: Instant,
    idle_ttl: Duration,
}

#[derive(Default)]
struct PoolSlot {
    entry: Option<WarmContainer>,
}

/// Thread-safe pool of warm per-`(tenant, session, workspace, network_mode)` containers.
#[derive(Default)]
pub struct ContainerPool {
    slots: Mutex<HashMap<PoolKey, Arc<AsyncMutex<PoolSlot>>>>,
}

impl ContainerPool {
    fn slot_for(&self, key: PoolKey) -> Arc<AsyncMutex<PoolSlot>> {
        let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(PoolSlot::default())))
            .clone()
    }

    fn pool_key(
        config: &ContainerSandboxConfig,
        canon_root: &Path,
        allow_proxy_network: bool,
    ) -> PoolKey {
        let network_mode = if allow_proxy_network {
            config
                .proxy_network
                .clone()
                .unwrap_or_else(|| "bridge".to_string())
        } else {
            "none".to_string()
        };
        PoolKey {
            socket_path: config.socket_path.clone(),
            image: config.image.clone(),
            runtime: config.runtime.clone(),
            tenant_id: config.tenant_id.clone(),
            session_id: config.session_id.clone(),
            workspace_root: canon_root.to_path_buf(),
            network_mode,
        }
    }

    /// Acquire a running warm container for this `(tenant, session, workspace, network_mode)`,
    /// creating and starting it if none exists or if the previous container exited.
    async fn acquire(
        &self,
        config: &ContainerSandboxConfig,
        canon_root: &Path,
        allow_proxy_network: bool,
    ) -> Result<(PoolKey, DockerClient, String)> {
        let key = Self::pool_key(config, canon_root, allow_proxy_network);
        let slot = self.slot_for(key.clone());
        let client = DockerClient::new(&config.socket_path);
        let mut guard = slot.lock().await;

        if let Some(ref mut warm) = guard.entry {
            if client
                .inspect_container_running(&warm.id)
                .await
                .unwrap_or(false)
            {
                warm.last_used = Instant::now();
                return Ok((key, client, warm.id.clone()));
            }
            let _ = client.remove_container_force(&warm.id).await;
            guard.entry = None;
        }

        let body = build_container_create_body(config, canon_root, allow_proxy_network)?;
        let name = container_name(&config.tenant_id, &config.session_id);
        let id = client.create_container(&name, &body).await?;
        if let Err(err) = client.start_container(&id).await {
            let _ = client.remove_container_force(&id).await;
            return Err(err);
        }
        guard.entry = Some(WarmContainer {
            id: id.clone(),
            last_used: Instant::now(),
            idle_ttl: config.idle_ttl,
        });
        Ok((key, client, id))
    }

    async fn evict(&self, key: &PoolKey, expected_id: &str) {
        let slot = {
            let map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            map.get(key).cloned()
        };
        if let Some(slot) = slot {
            let mut guard = slot.lock().await;
            if guard.entry.as_ref().is_some_and(|w| w.id == expected_id) {
                let client = DockerClient::new(&key.socket_path);
                let _ = client.kill_container(expected_id).await;
                let _ = client.remove_container_force(expected_id).await;
                guard.entry = None;
            }
        }
    }

    /// Execute one shell command inside the tenant's isolated container, streaming stdout/stderr
    /// into callbacks and guaranteeing process-group kill on timeout or cancellation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec_streaming<FOut, FErr>(
        &self,
        config: &ContainerSandboxConfig,
        root: &Path,
        cwd: &Path,
        script: &str,
        proxy: Option<&ContainerProxyEndpoint>,
        mut on_stdout: FOut,
        mut on_stderr: FErr,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<String>
    where
        FOut: FnMut(&[u8]),
        FErr: FnMut(&[u8]),
    {
        let canon_root = root.canonicalize().map_err(|err| {
            eyre!(
                "failed to canonicalize workspace root {}: {err}",
                root.display()
            )
        })?;
        let container_cwd = map_container_cwd(&canon_root, cwd)?;
        let (key, client, container_id) =
            self.acquire(config, &canon_root, proxy.is_some()).await?;

        let exec_tag = EXEC_SEQ.fetch_add(1, Ordering::Relaxed);
        let pidfile = format!("/tmp/.octos-exec-{exec_tag}.pid");

        let mut env = vec![
            "HOME=/tmp".to_string(),
            "TMPDIR=/tmp".to_string(),
            "LANG=C.UTF-8".to_string(),
            "LC_ALL=C.UTF-8".to_string(),
            "TERM=dumb".to_string(),
            "OCTOS_SANDBOX=container".to_string(),
        ];
        if let Some(proxy_ep) = proxy {
            env.push(format!("HTTP_PROXY={}", proxy_ep.proxy_url));
            env.push(format!("HTTPS_PROXY={}", proxy_ep.proxy_url));
            env.push(format!("http_proxy={}", proxy_ep.proxy_url));
            env.push(format!("https_proxy={}", proxy_ep.proxy_url));
            env.push("NO_PROXY=".to_string());
            env.push("no_proxy=".to_string());
        }

        // Write the container-namespace PID before running the command so cancellation or
        // timeout can deterministically SIGKILL its entire process group inside the container.
        let exec_body = json!({
            "AttachStdout": true,
            "AttachStderr": true,
            "AttachStdin": false,
            "Tty": false,
            "WorkingDir": container_cwd,
            "Env": env,
            "Cmd": [
                "sh",
                "-c",
                "printf '%s\\n' \"$$\" > \"$1\"; trap 'rm -f \"$1\"' EXIT; eval \"$2\"",
                "octos-exec",
                &pidfile,
                script
            ]
        });

        let exec_id = client.create_exec(&container_id, &exec_body).await?;
        let stop = client
            .start_exec_streaming(&exec_id, &mut on_stdout, &mut on_stderr, cancel, deadline)
            .await?;

        match stop {
            StreamStopReason::Eof => {
                let inspected = client.inspect_exec(&exec_id).await?;
                Ok(inspected.exit_code.to_string())
            }
            StreamStopReason::Cancelled | StreamStopReason::TimedOut => {
                let killed = kill_exec_process_group(&client, &container_id, &pidfile).await;
                if !killed {
                    // Fail closed: if the process group could not be terminated cleanly,
                    // destroy the warm container so no runaway child keeps consuming resources.
                    self.evict(&key, &container_id).await;
                }
                if stop == StreamStopReason::Cancelled {
                    Ok("cancelled".to_string())
                } else {
                    let mut status =
                        format!("time limit exceeded (timeout_ms={})", deadline.as_millis());
                    if deadline < Duration::from_secs(5) {
                        status.push_str(". timeout_ms is in milliseconds (60000 for 60 seconds).");
                    }
                    Ok(status)
                }
            }
        }
    }

    /// Reap containers idle longer than their configured TTL.
    pub async fn reap_idle(&self) -> usize {
        let entries: Vec<(PoolKey, Arc<AsyncMutex<PoolSlot>>)> = {
            let map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        let now = Instant::now();
        let mut removed = 0usize;
        for (key, slot) in entries {
            let mut guard = slot.lock().await;
            let expired = guard
                .entry
                .as_ref()
                .is_some_and(|w| now.saturating_duration_since(w.last_used) >= w.idle_ttl);
            if expired && let Some(warm) = guard.entry.take() {
                let client = DockerClient::new(&key.socket_path);
                let _ = client.kill_container(&warm.id).await;
                let _ = client.remove_container_force(&warm.id).await;
                removed += 1;
            }
        }
        removed
    }

    /// Force-stop and remove all containers owned by a specific `(tenant_id, session_id)`.
    pub async fn remove_session(&self, tenant_id: &str, session_id: &str) -> usize {
        let matching: Vec<(PoolKey, Arc<AsyncMutex<PoolSlot>>)> = {
            let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<PoolKey> = map
                .keys()
                .filter(|k| k.tenant_id == tenant_id && k.session_id == session_id)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|k| map.remove(&k).map(|slot| (k, slot)))
                .collect()
        };
        let mut removed = 0usize;
        for (key, slot) in matching {
            let mut guard = slot.lock().await;
            if let Some(warm) = guard.entry.take() {
                let client = DockerClient::new(&key.socket_path);
                let _ = client.kill_container(&warm.id).await;
                let _ = client.remove_container_force(&warm.id).await;
                removed += 1;
            }
        }
        removed
    }

    /// Force-stop and remove every warm container tracked by this pool.
    pub async fn shutdown_all(&self) -> usize {
        let all: Vec<(PoolKey, Arc<AsyncMutex<PoolSlot>>)> = {
            let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().collect()
        };
        let mut removed = 0usize;
        for (key, slot) in all {
            let mut guard = slot.lock().await;
            if let Some(warm) = guard.entry.take() {
                let client = DockerClient::new(&key.socket_path);
                let _ = client.kill_container(&warm.id).await;
                let _ = client.remove_container_force(&warm.id).await;
                removed += 1;
            }
        }
        removed
    }

    /// Best-effort non-blocking cleanup for synchronous `Drop` paths.
    pub(crate) fn spawn_shutdown_all(&self) {
        let all: Vec<(PoolKey, Arc<AsyncMutex<PoolSlot>>)> = {
            let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().collect()
        };
        if all.is_empty() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                for (key, slot) in all {
                    let mut guard = slot.lock().await;
                    if let Some(warm) = guard.entry.take() {
                        let client = DockerClient::new(&key.socket_path);
                        let _ = client.kill_container(&warm.id).await;
                        let _ = client.remove_container_force(&warm.id).await;
                    }
                }
            });
        }
    }
}

async fn kill_exec_process_group(client: &DockerClient, container_id: &str, pidfile: &str) -> bool {
    let body = json!({
        "AttachStdout": false,
        "AttachStderr": false,
        "Tty": false,
        "Cmd": [
            "sh",
            "-c",
            "p=$(cat \"$1\" 2>/dev/null); rm -f \"$1\"; [ -n \"$p\" ] && kill -KILL -- -\"$p\" \"$p\" 2>/dev/null; exit 0",
            "octos-kill",
            pidfile
        ]
    });
    let fut = async {
        let exec_id = client.create_exec(container_id, &body).await?;
        let stop = client
            .start_exec_streaming(
                &exec_id,
                |_| {},
                |_| {},
                CancellationToken::new(),
                Duration::from_secs(2),
            )
            .await?;
        Ok::<bool, eyre::Report>(stop == StreamStopReason::Eof)
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(2), fut).await,
        Ok(Ok(true))
    )
}

fn sanitize_name_part(raw: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    for ch in raw.chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "x".to_string()
    } else {
        trimmed.to_string()
    }
}

fn container_name(tenant_id: &str, session_id: &str) -> String {
    let seq = CONTAINER_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let t = sanitize_name_part(tenant_id, 18);
    let s = sanitize_name_part(session_id, 18);
    format!("octos-sb-{t}-{s}-{pid}-{seq}")
}

/// Remove orphaned containers labeled `octos.managed=true` on a container daemon (e.g. after crash).
pub async fn sweep_orphan_containers(
    socket_path: &Path,
    tenant_filter: Option<&str>,
) -> Result<usize> {
    let client = DockerClient::new(socket_path);
    let list = client.list_managed_containers(tenant_filter).await?;
    let mut removed = 0usize;
    for ctr in list {
        if client.remove_container_force(&ctr.id).await.is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config(sock: PathBuf) -> ContainerSandboxConfig {
        ContainerSandboxConfig {
            socket_path: sock,
            image: "python:3.12-slim".into(),
            runtime: Some("kata".into()),
            tenant_id: "org-acme/alice".into(),
            session_id: "web-sess-01".into(),
            memory_bytes: 512 * 1024 * 1024,
            nano_cpus: 1_500_000_000,
            pids_limit: 128,
            tmpfs_mb: 64,
            read_only_rootfs: true,
            proxy_network: Some("octos-internal-egress".into()),
            proxy_host: "host.docker.internal".into(),
            proxy_bind_addr: "0.0.0.0".into(),
            idle_ttl: Duration::from_secs(300),
        }
    }

    #[test]
    fn container_spec_enforces_hard_isolation_and_zero_host_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = sample_config(dir.path().join("docker.sock"));
        let body = build_container_create_body(&cfg, dir.path(), false).unwrap();

        let hc = &body["HostConfig"];
        assert_eq!(hc["ReadonlyRootfs"], true);
        assert_eq!(hc["Privileged"], false);
        assert_eq!(hc["CapDrop"], json!(["ALL"]));
        assert_eq!(hc["SecurityOpt"], json!(["no-new-privileges:true"]));
        assert_eq!(hc["IpcMode"], "private");
        assert_eq!(hc["NetworkMode"], "none");
        assert!(hc.get("ExtraHosts").is_none());
        assert_eq!(hc["Memory"], 512 * 1024 * 1024);
        assert_eq!(hc["MemorySwap"], 512 * 1024 * 1024);
        assert_eq!(hc["NanoCpus"], 1_500_000_000);
        assert_eq!(hc["PidsLimit"], 128);
        assert_eq!(hc["Runtime"], "kata");
        assert_eq!(hc["Tmpfs"]["/tmp"], "rw,nosuid,nodev,size=64m");

        let binds = hc["Binds"].as_array().unwrap();
        assert_eq!(binds.len(), 1);
        assert!(binds[0].as_str().unwrap().ends_with(":/workspace:rw"));

        // Ensure labels carry tenant + session ownership and env carries zero secrets.
        assert_eq!(body["Labels"]["octos.managed"], "true");
        assert_eq!(body["Labels"]["octos.tenant"], "org-acme/alice");
        assert_eq!(body["Labels"]["octos.session"], "web-sess-01");
        let env_list: Vec<&str> = body["Env"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            env_list
                .iter()
                .all(|e| !e.contains("KEY") && !e.contains("TOKEN"))
        );

        // With proxy network enabled, uses configured internal network + host-gateway.
        let net_body = build_container_create_body(&cfg, dir.path(), true).unwrap();
        assert_eq!(
            net_body["HostConfig"]["NetworkMode"],
            "octos-internal-egress"
        );
        assert_eq!(
            net_body["HostConfig"]["ExtraHosts"],
            json!(["host.docker.internal:host-gateway"])
        );
    }

    #[test]
    fn map_container_cwd_maps_subdirs_and_rejects_escape() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("src/nested");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            map_container_cwd(dir.path(), dir.path()).unwrap(),
            "/workspace"
        );
        assert_eq!(
            map_container_cwd(dir.path(), &sub).unwrap(),
            "/workspace/src/nested"
        );

        let outside = tempfile::tempdir().unwrap();
        assert!(map_container_cwd(dir.path(), outside.path()).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn container_pool_isolates_tenants_reuses_warm_container_and_cleans_up() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let sock = dir.path().join("kiri.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        #[derive(Default)]
        struct MockState {
            created: Vec<(String, Value)>,
            execs: Vec<(String, Value)>,
            removed: Vec<String>,
            running: HashMap<String, bool>,
        }
        let state = Arc::new(Mutex::new(MockState::default()));
        let srv_state = state.clone();

        let server = tokio::spawn(async move {
            let mut next_ctr = 0usize;
            let mut next_exec = 0usize;
            loop {
                let Ok((mut conn, _)) = listener.accept().await else {
                    break;
                };
                let srv_state = srv_state.clone();
                let mut reader = BufReader::new(&mut conn);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" || h == "\n"
                    {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body).await;
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("");
                let method = req_line.split_whitespace().next().unwrap_or("");

                if method == "POST" && path.starts_with("/containers/create") {
                    next_ctr += 1;
                    let id = format!("ctr_{next_ctr}");
                    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    {
                        let mut st = srv_state.lock().unwrap();
                        st.created.push((id.clone(), val));
                        st.running.insert(id.clone(), false);
                    }
                    let resp = json!({"Id": id}).to_string();
                    let raw = format!(
                        "HTTP/1.1 201 Created\r\nContent-Length: {}\r\n\r\n{resp}",
                        resp.len()
                    );
                    let _ = conn.write_all(raw.as_bytes()).await;
                } else if method == "POST"
                    && path.ends_with("/start")
                    && path.starts_with("/containers/")
                {
                    let id = path
                        .trim_start_matches("/containers/")
                        .trim_end_matches("/start")
                        .to_string();
                    srv_state.lock().unwrap().running.insert(id, true);
                    let _ = conn.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;
                } else if method == "GET"
                    && path.ends_with("/json")
                    && path.starts_with("/containers/")
                {
                    let id = path
                        .trim_start_matches("/containers/")
                        .trim_end_matches("/json");
                    let running = srv_state
                        .lock()
                        .unwrap()
                        .running
                        .get(id)
                        .copied()
                        .unwrap_or(false);
                    let resp = json!({"State": {"Running": running}}).to_string();
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{resp}",
                        resp.len()
                    );
                    let _ = conn.write_all(raw.as_bytes()).await;
                } else if method == "POST" && path.ends_with("/exec") {
                    next_exec += 1;
                    let exec_id = format!("ex_{next_exec}");
                    let cid = path
                        .trim_start_matches("/containers/")
                        .trim_end_matches("/exec")
                        .to_string();
                    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    srv_state.lock().unwrap().execs.push((cid, val));
                    let resp = json!({"Id": exec_id}).to_string();
                    let raw = format!(
                        "HTTP/1.1 201 Created\r\nContent-Length: {}\r\n\r\n{resp}",
                        resp.len()
                    );
                    let _ = conn.write_all(raw.as_bytes()).await;
                } else if method == "POST" && path.starts_with("/exec/") && path.ends_with("/start")
                {
                    let msg = b"container-ok\n";
                    let mut frame = Vec::with_capacity(8 + msg.len());
                    frame.push(1);
                    frame.extend_from_slice(&[0, 0, 0]);
                    frame.extend_from_slice(&(msg.len() as u32).to_be_bytes());
                    frame.extend_from_slice(msg);
                    let _ = conn
                        .write_all(
                            b"HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n",
                        )
                        .await;
                    let _ = conn.write_all(&frame).await;
                } else if method == "GET" && path.starts_with("/exec/") && path.ends_with("/json") {
                    let resp = r#"{"Running":false,"ExitCode":0}"#;
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{resp}",
                        resp.len()
                    );
                    let _ = conn.write_all(raw.as_bytes()).await;
                } else if method == "POST" && path.contains("/kill") {
                    let _ = conn.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;
                } else if method == "DELETE" && path.starts_with("/containers/") {
                    let id = path
                        .trim_start_matches("/containers/")
                        .split('?')
                        .next()
                        .unwrap_or("")
                        .to_string();
                    {
                        let mut st = srv_state.lock().unwrap();
                        st.running.remove(&id);
                        st.removed.push(id);
                    }
                    let _ = conn.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;
                }
            }
        });

        let pool = ContainerPool::default();
        let cfg_alice = sample_config(sock.clone()).with_tenant_session("alice", "sess-1");
        let cfg_bob = sample_config(sock.clone()).with_tenant_session("bob", "sess-1");

        // 1. Two calls for Alice reuse ONE warm container (`ctr_1`).
        let mut out1 = Vec::new();
        let status1 = pool
            .exec_streaming(
                &cfg_alice,
                &ws,
                &ws,
                "echo one",
                None,
                |b| out1.extend_from_slice(b),
                |_| {},
                CancellationToken::new(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(status1, "0");
        assert_eq!(String::from_utf8(out1).unwrap(), "container-ok\n");

        let status2 = pool
            .exec_streaming(
                &cfg_alice,
                &ws,
                &ws,
                "echo two",
                None,
                |_| {},
                |_| {},
                CancellationToken::new(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(status2, "0");

        // 2. Bob on the same workspace gets a SEPARATE container (`ctr_2`) — zero cross-tenant reuse.
        let status3 = pool
            .exec_streaming(
                &cfg_bob,
                &ws,
                &ws,
                "echo bob",
                None,
                |_| {},
                |_| {},
                CancellationToken::new(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(status3, "0");

        {
            let st = state.lock().unwrap();
            assert_eq!(
                st.created.len(),
                2,
                "Alice and Bob must get distinct containers"
            );
            assert_eq!(st.execs.len(), 3);
            assert_eq!(st.execs[0].0, "ctr_1");
            assert_eq!(st.execs[1].0, "ctr_1", "Alice second exec must reuse ctr_1");
            assert_eq!(st.execs[2].0, "ctr_2", "Bob must run in separate ctr_2");
        }

        // 3. Removing Alice's session tears down ONLY Alice's container.
        let removed_alice = pool.remove_session("alice", "sess-1").await;
        assert_eq!(removed_alice, 1);
        let removed_rest = pool.shutdown_all().await;
        assert_eq!(removed_rest, 1);
        assert_eq!(state.lock().unwrap().removed, vec!["ctr_1", "ctr_2"]);

        server.abort();
    }
}
