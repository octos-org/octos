//! Gateway child process lifecycle management.
//!
//! Spawns `octos gateway` as child processes, monitors their output, and
//! provides start/stop/status/log-streaming capabilities.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use eyre::{Result, bail};
use octos_agent::sandbox::BLOCKED_ENV_VARS;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
#[cfg(feature = "api")]
use tokio::sync::mpsc;
use tokio::sync::{Mutex, Notify, RwLock, broadcast, watch};

use crate::profiles::{ChannelCredentials, HOST_ASR_LANGUAGE_ENV, ProfileStore, UserProfile};

/// Base port for auto-assigned Feishu webhook servers.
const WEBHOOK_BASE_PORT: u16 = 9321;

/// Base port for auto-assigned API channel servers (serve mode).
const API_BASE_PORT: u16 = 9401;

/// Fallback startup observation window when a child does not emit `[gateway] ready`.
const STARTUP_WAIT_WINDOW: Duration = Duration::from_secs(2);

/// Bounded post-ready stability window to catch processes that crash right after
/// emitting `[gateway] ready` (or exited while readiness was buffered in the reader).
const READY_STABILITY_WINDOW: Duration = Duration::from_millis(250);

/// Upper bound for draining stdout/stderr readers after an early child exit.
const STARTUP_LOG_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Upper bound for waiting on child termination in `stop()`.
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Readiness marker printed by `octos gateway` once initialization completes.
const GATEWAY_READY_LINE: &str = "[gateway] ready";

#[derive(Default)]
struct LiveConfigError {
    refused: Option<String>,
    config_error: Option<String>,
}

impl LiveConfigError {
    fn observe_line(&mut self, line: &str) {
        if self.refused.is_none()
            && (line.contains(crate::bot_owner::REFUSED)
                || line.contains("feishu channel refused:"))
        {
            self.refused = Some(line.trim().to_string());
        } else if let Some(err) = classify_startup_configuration_error(line) {
            self.config_error = Some(err);
        }
    }

    fn classification(&self) -> Option<String> {
        self.refused.clone().or_else(|| self.config_error.clone())
    }
}

async fn classify_process_config_error(
    live_config_error: &Arc<std::sync::Mutex<LiveConfigError>>,
    history: &Arc<Mutex<VecDeque<String>>>,
) -> Option<String> {
    if let Some(err) = live_config_error
        .lock()
        .ok()
        .and_then(|s| s.classification())
    {
        return Some(err);
    }
    let buf = history.lock().await;
    if let Some(refused) = buf.iter().find(|line| {
        line.contains(crate::bot_owner::REFUSED) || line.contains("feishu channel refused:")
    }) {
        return Some(refused.trim().to_string());
    }
    let tail = buf.iter().cloned().collect::<Vec<_>>().join("\n");
    classify_startup_configuration_error(&tail)
}

#[derive(Clone)]
struct LogReaderContext {
    profile_id: String,
    tx: broadcast::Sender<String>,
    hist: Arc<Mutex<VecDeque<String>>>,
    ready: Arc<Notify>,
    live_config_error: Arc<std::sync::Mutex<LiveConfigError>>,
    readers_remaining: watch::Sender<usize>,
}

fn spawn_log_reader<R>(stream: R, is_stderr: bool, ctx: LogReaderContext)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let label = if is_stderr { "stderr" } else { "stdout" };
        tracing::debug!(profile = %ctx.profile_id, "{label} reader started");
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if is_stderr {
                tracing::warn!(profile = %ctx.profile_id, "{line}");
            } else {
                tracing::info!(profile = %ctx.profile_id, "{line}");
            }
            if let Ok(mut slot) = ctx.live_config_error.lock() {
                slot.observe_line(&line);
            }
            if line.trim() == GATEWAY_READY_LINE {
                ctx.ready.notify_one();
            }
            let _ = ctx.tx.send(line.clone());
            let mut buf = ctx.hist.lock().await;
            buf.push_back(line);
            if buf.len() > LOG_HISTORY_MAX {
                buf.pop_front();
            }
        }
        ctx.readers_remaining
            .send_modify(|remaining| *remaining = remaining.saturating_sub(1));
        tracing::debug!(profile = %ctx.profile_id, "{label} reader ended");
    });
}

#[cfg(feature = "api")]
fn gateway_api_auth_token(profile: &UserProfile, command: &Command) -> Option<String> {
    let channel_token = profile
        .config
        .channels
        .iter()
        .find_map(|channel| match channel {
            ChannelCredentials::Api { auth_token, .. } => Some(auth_token.as_deref()),
            _ => None,
        })
        .flatten();
    octos_bus::api_channel::resolve_api_token_with_env(channel_token, |name| {
        let value = match command.as_std().get_envs().find(|(key, _)| *key == name) {
            Some((_, value)) => value.and_then(|value| value.to_str().map(str::to_owned)),
            None => std::env::var(name).ok(),
        }?;
        // Relative config roots are interpreted from the child's cwd.
        if matches!(name, "HOME" | "OCTOS_DATA_DIR")
            && !value.is_empty()
            && Path::new(&value).is_relative()
            && let Some(cwd) = command.as_std().get_current_dir()
        {
            return Some(cwd.join(value).to_string_lossy().into_owned());
        }
        Some(value)
    })
}

#[derive(Default)]
struct LifecycleState {
    processes: HashMap<String, GatewayProcess>,
    /// Monotonic generation per profile, incremented on every start attempt and
    /// explicit stop so stale monitor/auto-restart tasks cannot poison or
    /// replace a newer generation.
    generations: HashMap<String, u64>,
    /// Non-retryable configuration failures keyed by profile id.
    configuration_errors: HashMap<String, ProcessConfigurationError>,
}

/// Manages gateway child processes — one per user profile.
pub struct ProcessManager {
    state: Arc<RwLock<LifecycleState>>,
    profile_store: Arc<ProfileStore>,
    /// Optional channel for sending admin alerts when gateways exit.
    #[cfg(feature = "api")]
    alert_tx: std::sync::Mutex<Option<mpsc::Sender<crate::monitor::AdminAlert>>>,
    /// Port that `octos serve` is listening on (for admin mode gateways).
    serve_port: Option<u16>,
    /// Admin token for API access (passed to admin mode gateways).
    admin_token: Option<String>,
    /// Weak self-reference for auto-restart from spawned tasks.
    self_ref: std::sync::Mutex<Option<std::sync::Weak<ProcessManager>>>,
    /// Section B (codex review round-5 P1.2): host-level
    /// `plugins.require_signed` policy that spawned gateway processes
    /// must inherit. When `true`, every gateway gets
    /// `OCTOS_PLUGINS_REQUIRE_SIGNED=1` in its env so its `Config::from_file`
    /// OR-merges the flag onto whatever the profile JSON declared.
    host_plugins_require_signed: bool,
    /// Host-level `memory.max_inject_tokens` that spawned gateways inherit
    /// via `OCTOS_MEMORY_MAX_INJECT_TOKENS` (field-level: a profile's own
    /// explicit value wins; the env only fills the gap).
    host_max_inject_tokens: Option<usize>,
    /// Host-level `memory.refresh.enabled` forwarded via
    /// `OCTOS_MEMORY_REFRESH_ENABLED` under the same field-level rule.
    host_memory_refresh_enabled: bool,
    /// Host-level `voice.asr_language` forwarded to spawned profile gateways.
    /// `None` preserves automatic language detection.
    host_asr_language: Option<String>,
    /// Solo in-process serve hosts profiles itself, so a gateway child for
    /// the same profile would open its episodes.redb a second time and lock
    /// `session/open` out of the profile. Mirrors the `!solo_in_process`
    /// gate on serve's auto-start loop for the manual start/restart routes.
    solo_in_process: bool,
}

#[cfg(feature = "api")]
pub(crate) struct GatewayApiEndpoint {
    pub(crate) port: u16,
    pub(crate) token: Option<String>,
    pub(crate) data_dir: PathBuf,
}

struct GatewayProcess {
    pid: u32,
    generation: u64,
    started_at: DateTime<Utc>,
    log_tx: broadcast::Sender<String>,
    stop_tx: watch::Sender<bool>,
    exited_rx: watch::Receiver<bool>,
    /// Feishu webhook port this gateway is listening on (if any).
    webhook_port: Option<u16>,
    /// API channel port this gateway is listening on (if any).
    api_port: Option<u16>,
    /// Credential captured with the child's channel config and environment.
    #[cfg(feature = "api")]
    api_auth_token: Option<String>,
    /// Store captured at spawn, not a later edit of the profile configuration.
    #[cfg(feature = "api")]
    data_dir: PathBuf,
    /// Ring buffer of recent log lines so new subscribers can see history.
    log_history: Arc<Mutex<VecDeque<String>>>,
}

#[derive(Debug, Clone)]
struct ProcessConfigurationError {
    message: String,
    since: DateTime<Utc>,
}

/// Max number of log lines to retain per gateway process.
const LOG_HISTORY_MAX: usize = 500;

/// High-level state of a gateway process.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    Running,
    Stopped,
    ConfigurationError,
}

/// Status of a gateway process.
#[derive(Debug, Clone, Serialize)]
pub struct ProcessStatus {
    pub status: ProcessState,
    pub running: bool,
    pub pid: Option<u32>,
    pub started_at: Option<String>,
    pub uptime_secs: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_since: Option<String>,
}

impl ProcessStatus {
    fn running(pid: u32, started_at: DateTime<Utc>) -> Self {
        let uptime = Utc::now() - started_at;
        Self {
            status: ProcessState::Running,
            running: true,
            pid: Some(pid),
            started_at: Some(started_at.to_rfc3339()),
            uptime_secs: Some(uptime.num_seconds()),
            error: None,
            error_since: None,
        }
    }

    pub fn stopped() -> Self {
        Self {
            status: ProcessState::Stopped,
            running: false,
            pid: None,
            started_at: None,
            uptime_secs: None,
            error: None,
            error_since: None,
        }
    }

    fn configuration_error(error: ProcessConfigurationError) -> Self {
        Self {
            status: ProcessState::ConfigurationError,
            running: false,
            pid: None,
            started_at: None,
            uptime_secs: None,
            error: Some(error.message),
            error_since: Some(error.since.to_rfc3339()),
        }
    }
}

fn classify_startup_configuration_error(detail: &str) -> Option<String> {
    let lower = detail.to_ascii_lowercase();
    let is_env_failure = lower.contains("environment variable not found")
        || lower.contains("environment variable not set")
        || lower.contains(" not set. run `octos auth login");

    if !is_env_failure {
        return None;
    }

    let var_name = missing_env_var_from_detail(detail);
    Some(match var_name {
        Some(var_name) => format!("missing environment variable {var_name}"),
        None => "missing required environment variable".to_string(),
    })
}

fn missing_env_var_from_detail(detail: &str) -> Option<String> {
    for line in detail.lines() {
        let trimmed = line.trim();
        if let Some((candidate, _)) = trimmed.split_once(" not set") {
            if let Some(name) = candidate.split_whitespace().last() {
                if looks_like_env_var(name) {
                    return Some(name.trim_matches(['`', '\'', '"']).to_string());
                }
            }
        }
        if let Some((candidate, _)) = trimmed.split_once(" environment variable not set") {
            if let Some(name) = candidate.split_whitespace().last() {
                if looks_like_env_var(name) {
                    return Some(name.trim_matches(['`', '\'', '"']).to_string());
                }
            }
        }
    }
    None
}

fn looks_like_env_var(candidate: &str) -> bool {
    let candidate = candidate.trim_matches(['`', '\'', '"']);
    !candidate.is_empty()
        && candidate
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && candidate.contains('_')
}

impl ProcessManager {
    /// Create a new process manager backed by the given profile store.
    pub fn new(profile_store: Arc<ProfileStore>) -> Self {
        Self {
            state: Arc::new(RwLock::new(LifecycleState::default())),
            profile_store,
            #[cfg(feature = "api")]
            alert_tx: std::sync::Mutex::new(None),
            serve_port: None,
            admin_token: None,
            self_ref: std::sync::Mutex::new(None),
            host_plugins_require_signed: false,
            host_max_inject_tokens: None,
            // Matches the product default (memory refresh DEFAULT-ON);
            // serve overwrites from the resolved host config.
            host_memory_refresh_enabled: true,
            host_asr_language: None,
            solo_in_process: false,
        }
    }

    /// Section B (codex review round-5 P1.2): mirror the host's
    /// `plugins.require_signed` onto every spawned gateway via
    /// `OCTOS_PLUGINS_REQUIRE_SIGNED=1`. Default is `false` (legacy
    /// permissive path).
    pub fn with_host_plugins_require_signed(mut self, require_signed: bool) -> Self {
        self.host_plugins_require_signed = require_signed;
        self
    }

    /// Mirror the host's `memory.max_inject_tokens` onto every spawned
    /// gateway via `OCTOS_MEMORY_MAX_INJECT_TOKENS`, so profiles that omit
    /// the memory block inherit the host injection budget.
    pub fn with_host_max_inject_tokens(mut self, max_inject_tokens: Option<usize>) -> Self {
        self.host_max_inject_tokens = max_inject_tokens;
        self
    }

    /// Mirror the host's `memory.refresh.enabled` onto spawned gateways via
    /// `OCTOS_MEMORY_REFRESH_ENABLED` (field-level: profile value wins).
    pub fn with_host_memory_refresh_enabled(mut self, enabled: bool) -> Self {
        self.host_memory_refresh_enabled = enabled;
        self
    }

    /// Mirror the serve-level ASR language default to spawned profile
    /// gateways. The profile's structured override is still resolved from its
    /// JSON on every voice message and takes precedence over this value.
    pub fn with_host_asr_language(mut self, language: Option<String>) -> Self {
        self.host_asr_language = language;
        self
    }

    /// Mark this manager as belonging to a solo in-process serve: every
    /// gateway start is refused (see the field docs). Covers the manual
    /// admin/self-service start and restart routes the same way serve's
    /// auto-start loop is already gated.
    pub fn with_solo_in_process(mut self, solo_in_process: bool) -> Self {
        self.solo_in_process = solo_in_process;
        self
    }

    /// Store a weak self-reference for auto-restart from spawned monitor tasks.
    /// Must be called after wrapping in `Arc`.
    pub fn set_self_ref(self: &Arc<Self>) {
        *self.self_ref.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(self));
    }

    /// Set the serve port and admin token (for admin mode gateways).
    pub fn with_serve_config(mut self, port: u16, token: Option<String>) -> Self {
        self.serve_port = Some(port);
        self.admin_token = token;
        self
    }

    /// Set the alert sender for monitor notifications.
    #[cfg(feature = "api")]
    pub fn set_alert_sender(&self, tx: mpsc::Sender<crate::monitor::AdminAlert>) {
        *self.alert_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    }

    // ── Gateway lifecycle ──────────────────────────────────────────────

    /// The solo in-process refusal shared by the manual gateway lifecycle
    /// entries: a gateway child would open the profile's episodes.redb a
    /// second time and lock `session/open` out of the profile.
    fn ensure_gateway_start_allowed(&self, profile: &UserProfile) -> Result<()> {
        if self.solo_in_process {
            bail!(
                "gateway start refused for profile '{}': this solo serve hosts profiles \
                 in-process — a gateway child would open the same data dir and lock \
                 session/open out of the profile; restart the serve without --solo to \
                 run profile gateways",
                profile.id
            );
        }
        Ok(())
    }

    /// Start the gateway for a profile. Returns an error if already running.
    pub async fn start(&self, profile: &UserProfile) -> Result<()> {
        self.start_inner(profile, None).await
    }

    async fn start_inner(
        &self,
        profile: &UserProfile,
        expected_generation: Option<u64>,
    ) -> Result<()> {
        self.ensure_gateway_start_allowed(profile)?;

        // Hold the lifecycle write lock across generation check, config-error
        // reset, port allocation, spawn, and insertion so delayed auto-restarts
        // and manual start/stop/restart cannot race or poison a newer generation.
        tracing::debug!(profile = %profile.id, "start: acquiring lifecycle write lock");
        let mut state = self.state.write().await;
        tracing::debug!(profile = %profile.id, "start: write lock acquired");
        if let Some(expected_gen) = expected_generation {
            let current_gen = state.generations.get(&profile.id).copied().unwrap_or(0);
            if current_gen != expected_gen {
                tracing::debug!(
                    profile = %profile.id,
                    expected_gen,
                    current_gen,
                    "skipping stale auto-restart: superseded by newer lifecycle generation"
                );
                return Ok(());
            }
            if state.configuration_errors.contains_key(&profile.id) {
                tracing::warn!(
                    profile = %profile.id,
                    "skipping auto-restart: profile has configuration error"
                );
                return Ok(());
            }
            if state.processes.contains_key(&profile.id) {
                return Ok(());
            }
        } else {
            if state.processes.contains_key(&profile.id) {
                bail!("gateway for '{}' is already running", profile.id);
            }
            state.configuration_errors.remove(&profile.id);
        }

        let generation = {
            let entry = state.generations.entry(profile.id.clone()).or_insert(0);
            *entry += 1;
            *entry
        };

        // Auto-assign Feishu webhook port if needed
        let feishu_port = match crate::profiles::profile_webhook_port(profile) {
            Some(Some(port)) => Some(port),
            Some(None) => Some(Self::allocate_port(
                &state.processes,
                WEBHOOK_BASE_PORT,
                |p| p.webhook_port,
            )),
            None => None,
        };

        // Detect API channel port from profile config.
        // In serve mode, auto-allocate an API port so the serve API can proxy
        // chat/session requests to the child gateway.
        let api_port = crate::profiles::api_channel_port(profile).or_else(|| {
            if self.serve_port.is_some() {
                let port = Self::allocate_port(&state.processes, API_BASE_PORT, |p| p.api_port);
                tracing::info!(
                    profile = %profile.id,
                    port,
                    "auto-allocated API port for serve mode"
                );
                Some(port)
            } else {
                None
            }
        });

        // Resolve data directory and ensure subdirs exist
        tracing::debug!(profile = %profile.id, "start: resolving data dir");
        let data_dir = self.profile_store.resolve_data_dir(profile);
        for sub in ["memory", "sessions", "research", "skills", "history"] {
            std::fs::create_dir_all(data_dir.join(sub))?;
        }

        // Spawn the gateway as a child process, pointing at the profile JSON directly
        tracing::debug!(profile = %profile.id, "start: building command");
        let exe = std::env::current_exe()?;
        let profile_path = self.profile_store.profile_path(&profile.id);
        let mut cmd = Command::new(&exe);
        cmd.arg("gateway")
            .arg("--profile")
            .arg(&profile_path)
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("--cwd")
            .arg(&data_dir)
            .current_dir(&data_dir) // OS-level cwd matches logical --cwd for consistent path resolution
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        if let Some(port) = feishu_port {
            cmd.arg("--feishu-port").arg(port.to_string());
        }
        if let Some(port) = api_port {
            cmd.arg("--api-port").arg(port.to_string());
        }

        // Pass octos home dir so gateway can open ProfileStore for /account commands
        cmd.arg("--octos-home")
            .arg(self.profile_store.octos_home_dir());

        // Sub-account: pass parent profile path and merge parent env vars
        tracing::debug!(profile = %profile.id, "start: checking sub-account");
        if let Some(ref parent_id) = profile.parent_id {
            let parent_path = self.profile_store.profile_path(parent_id);
            cmd.arg("--parent-profile").arg(&parent_path);

            // Merge parent env_vars (API keys) into child process,
            // resolving keychain markers.
            if let Ok(Some(parent)) = self.profile_store.get(parent_id) {
                let resolved_parent =
                    crate::auth::keychain::resolve_env_vars(&parent.config.env_vars);
                for (key, value) in &resolved_parent {
                    // Sub-account's own env_vars take priority
                    if !profile.config.env_vars.contains_key(key)
                        && !BLOCKED_ENV_VARS
                            .iter()
                            .any(|blocked| key.eq_ignore_ascii_case(blocked))
                    {
                        // Section B (codex review round-7 P3): the
                        // host's strict-signing env var is reserved
                        // for the parent serve. Refuse a parent
                        // profile env_vars entry that would override
                        // it (sub-account inheritance otherwise lets
                        // a parent silently flip strict signing on).
                        if key.eq_ignore_ascii_case("OCTOS_PLUGINS_REQUIRE_SIGNED") {
                            tracing::warn!(
                                profile = %profile.id,
                                parent = %parent_id,
                                var = %key,
                                "skipping parent env var that would override host plugin policy"
                            );
                            continue;
                        }
                        // The host memory envs are equally
                        // host-reserved: a parent profile must not
                        // impersonate them toward sub-accounts.
                        if key.eq_ignore_ascii_case("OCTOS_MEMORY_MAX_INJECT_TOKENS")
                            || key.eq_ignore_ascii_case("OCTOS_MEMORY_REFRESH_ENABLED")
                            || key.eq_ignore_ascii_case(HOST_ASR_LANGUAGE_ENV)
                        {
                            tracing::warn!(
                                profile = %profile.id,
                                parent = %parent_id,
                                var = %key,
                                "skipping parent env var that would override host memory settings"
                            );
                            continue;
                        }
                        cmd.env(key, value);
                    }
                }
            }
        }

        // Inject OminiX API URL for all gateways (platform-wide, not per-profile)
        let ominix_url = crate::skills_scope::discover_ominix_url()
            .unwrap_or_else(|| "http://127.0.0.1:8081".to_string());
        cmd.env("OMINIX_API_URL", &ominix_url);

        // Admin mode: inject OCTOS_SERVE_URL and OCTOS_ADMIN_TOKEN
        if profile.config.admin_mode {
            if let Some(port) = self.serve_port {
                cmd.env("OCTOS_SERVE_URL", format!("http://127.0.0.1:{}", port));
            }
            if let Some(ref token) = self.admin_token {
                cmd.env("OCTOS_ADMIN_TOKEN", token);
            }
        }

        // (Section B host-signing env is set AFTER the profile env loop
        // below so a profile cannot silently override it — see
        // `cmd.env("OCTOS_PLUGINS_REQUIRE_SIGNED", "1")` further down.)

        // Inject email config as env vars for the send_email plugin.
        // The dashboard sets email config in the profile JSON, but the
        // send_email app-skill reads SMTP_HOST / SMTP_PASSWORD / etc.
        // from env vars. Bridge the gap here.
        if let Some(ref email) = profile.config.email {
            for (key, value) in email.to_env_vars(&profile.config.env_vars) {
                // Don't override if already set explicitly in env_vars
                if !profile.config.env_vars.contains_key(&key) {
                    cmd.env(&key, &value);
                }
            }
        }

        // Inject smart-home bridge config as env vars, same gap-bridging as
        // the email block above. The smart-home skill resolves
        // SMART_HOME_BRIDGE_URL/TOKEN first (before its profile-JSON
        // fallback); the gateway's own `profile_plugin_env` also forwards
        // these per-profile, so this process-level injection matters for
        // spawn paths that bypass that template.
        if let Some(ref smart_home) = profile.config.smart_home {
            for (key, value) in smart_home.to_env_vars(&profile.config.env_vars) {
                if !profile.config.env_vars.contains_key(&key) {
                    cmd.env(&key, &value);
                }
            }
        }

        // Pass env vars from profile config, resolving keychain markers and
        // filtering out dangerous ones.
        tracing::debug!(profile = %profile.id, "start: resolving env vars");
        let resolved_env_vars = crate::auth::keychain::resolve_env_vars(&profile.config.env_vars);
        for (key, value) in &resolved_env_vars {
            if BLOCKED_ENV_VARS
                .iter()
                .any(|blocked| key.eq_ignore_ascii_case(blocked))
            {
                tracing::warn!(
                    profile = %profile.id,
                    var = %key,
                    "skipping blocked environment variable"
                );
                continue;
            }
            // Section B (codex review round-6 P1): the host's strict-signing
            // env is reserved for the parent serve to control. A profile
            // env_vars entry with this key would otherwise silently turn
            // off the host policy in the spawned gateway — refuse it.
            if key.eq_ignore_ascii_case("OCTOS_PLUGINS_REQUIRE_SIGNED") {
                tracing::warn!(
                    profile = %profile.id,
                    var = %key,
                    "skipping profile env var that would override host plugin policy"
                );
                continue;
            }
            // Same reservation for the host memory settings: profiles
            // override them via their own `memory` config block, not by
            // spoofing the host-controlled env vars.
            if key.eq_ignore_ascii_case("OCTOS_MEMORY_MAX_INJECT_TOKENS")
                || key.eq_ignore_ascii_case("OCTOS_MEMORY_REFRESH_ENABLED")
                || key.eq_ignore_ascii_case(HOST_ASR_LANGUAGE_ENV)
            {
                tracing::warn!(
                    profile = %profile.id,
                    var = %key,
                    "skipping profile env var that would override host memory settings"
                );
                continue;
            }
            cmd.env(key, value);
        }

        // Section B (codex review round-5 P1.2 + round-6 P1): mirror the
        // host's strict-signing policy to every spawned gateway AFTER the
        // profile env loop so a profile env_vars entry can never silently
        // disable the host policy. `Config::from_file` OR-merges the env
        // var onto whatever the profile JSON declares.
        if self.host_plugins_require_signed {
            cmd.env("OCTOS_PLUGINS_REQUIRE_SIGNED", "1");
        }
        // Set-or-CLEAR: `Command` inherits the parent environment, so when
        // the host does not forward a memory setting we must remove any
        // inherited value — otherwise a stale env var from the serve
        // process's own environment would re-enable a feature the host
        // config explicitly turned off.
        match self.host_max_inject_tokens {
            Some(n) => {
                cmd.env("OCTOS_MEMORY_MAX_INJECT_TOKENS", n.to_string());
            }
            None => {
                cmd.env_remove("OCTOS_MEMORY_MAX_INJECT_TOKENS");
            }
        }
        if self.host_memory_refresh_enabled {
            cmd.env("OCTOS_MEMORY_REFRESH_ENABLED", "1");
        } else {
            // DEFAULT-ON semantics: an absent var means enabled, so a
            // disabled host must mirror an explicit OFF — env_remove would
            // let the child fall back to on.
            cmd.env("OCTOS_MEMORY_REFRESH_ENABLED", "0");
        }
        match self.host_asr_language.as_deref() {
            Some(language) => {
                cmd.env(HOST_ASR_LANGUAGE_ENV, language);
            }
            None => {
                cmd.env_remove(HOST_ASR_LANGUAGE_ENV);
            }
        }

        #[cfg(feature = "api")]
        let api_auth_token = gateway_api_auth_token(profile, &cmd);
        tracing::debug!(profile = %profile.id, "start: spawning gateway subprocess");
        let mut child = cmd.spawn()?;
        tracing::debug!(profile = %profile.id, "start: gateway subprocess spawned");

        let pid = child.id().unwrap_or(0);
        let (log_tx, _) = broadcast::channel::<String>(1024);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (exited_tx, exited_rx) = watch::channel(false);
        let ready = Arc::new(Notify::new());
        let log_history: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let live_config_error: Arc<std::sync::Mutex<LiveConfigError>> =
            Arc::new(std::sync::Mutex::new(LiveConfigError::default()));

        let process = GatewayProcess {
            pid,
            generation,
            started_at: Utc::now(),
            log_tx: log_tx.clone(),
            stop_tx,
            exited_rx: exited_rx.clone(),
            webhook_port: feishu_port,
            api_port,
            #[cfg(feature = "api")]
            api_auth_token,
            #[cfg(feature = "api")]
            data_dir,
            log_history: log_history.clone(),
        };

        state.processes.insert(profile.id.clone(), process);
        // Release the write lock now that the entry is inserted.
        drop(state);

        // Spawn tasks to read stdout/stderr and forward to log channel + server console
        let has_stdout = child.stdout.is_some();
        let has_stderr = child.stderr.is_some();
        let reader_count = usize::from(has_stdout) + usize::from(has_stderr);
        let (readers_done_tx, mut readers_done_rx) = watch::channel(reader_count);
        tracing::info!(
            profile = %profile.id,
            pid = pid,
            generation = generation,
            stdout = has_stdout,
            stderr = has_stderr,
            "spawned gateway, attaching log readers"
        );

        let reader_ctx = LogReaderContext {
            profile_id: profile.id.clone(),
            tx: log_tx,
            hist: Arc::clone(&log_history),
            ready: Arc::clone(&ready),
            live_config_error: Arc::clone(&live_config_error),
            readers_remaining: readers_done_tx,
        };
        if let Some(stdout) = child.stdout.take() {
            spawn_log_reader(stdout, false, reader_ctx.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_log_reader(stderr, true, reader_ctx);
        }

        // Spawn task to wait for process exit or stop signal.
        let profile_id = profile.id.clone();
        let state_for_monitor = Arc::clone(&self.state);
        let profile_store_for_restart = Arc::clone(&self.profile_store);
        let pm_weak = self
            .self_ref
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        #[cfg(feature = "api")]
        let alert_tx = self
            .alert_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let log_history_for_monitor = Arc::clone(&log_history);
        let live_config_error_for_monitor = Arc::clone(&live_config_error);
        let mut readers_done_for_monitor = readers_done_rx.clone();
        tokio::spawn(async move {
            let mut stop_rx = stop_rx;
            tokio::select! {
                status = child.wait() => {
                    {
                        let mut state = state_for_monitor.write().await;
                        if state
                            .processes
                            .get(&profile_id)
                            .is_some_and(|p| p.generation == generation)
                        {
                            state.processes.remove(&profile_id);
                        }
                    }
                    let _ = exited_tx.send(true);
                    let exit_code = match &status {
                        Ok(s) => {
                            tracing::info!(profile = %profile_id, exit = %s, "gateway exited");
                            s.code()
                        }
                        Err(e) => {
                            tracing::error!(profile = %profile_id, error = %e, "gateway error");
                            None
                        }
                    };
                    #[cfg(feature = "api")]
                    if let Some(ref tx) = alert_tx {
                        let _ = tx.try_send(crate::monitor::AdminAlert::GatewayExited {
                            profile_id: profile_id.clone(),
                            exit_code,
                            timestamp: Utc::now(),
                        });
                    }
                    let _ = exit_code; // suppress unused warning without admin-bot

                    // Drain log readers briefly so late fatal lines (including
                    // lines that rolled off the 500-line history ring) are
                    // captured before classifying or scheduling auto-restart.
                    let _ = tokio::time::timeout(
                        STARTUP_LOG_DRAIN_TIMEOUT,
                        readers_done_for_monitor.wait_for(|&remaining| remaining == 0),
                    )
                    .await;

                    if let Some(weak) = pm_weak.clone() {
                        if let Some(err) = classify_process_config_error(
                            &live_config_error_for_monitor,
                            &log_history_for_monitor,
                        )
                        .await
                        {
                            if let Some(pm) = weak.upgrade() {
                                pm.record_configuration_error_if_generation(
                                    &profile_id,
                                    generation,
                                    err,
                                )
                                .await;
                            }
                        } else {
                            // Auto-restart: if the gateway exited unexpectedly
                            // (not via stop signal) and without a non-retryable
                            // configuration error, restart it after a brief delay.
                            Self::spawn_auto_restart(
                                weak,
                                profile_id.clone(),
                                generation,
                                profile_store_for_restart.clone(),
                                live_config_error_for_monitor.clone(),
                                log_history_for_monitor.clone(),
                            );
                        }
                    }
                }
                _ = stop_rx.changed() => {
                    let _ = child.kill().await;
                    let _ = exited_tx.send(true);
                    tracing::info!(profile = %profile_id, "gateway stopped");
                }
            }
        });

        // Wait for the child to report `[gateway] ready`, exit early, or survive
        // the fallback startup window.
        let mut exited_rx = exited_rx;
        let mut failed_early = false;
        let saw_ready = tokio::select! {
            biased;
            _ = exited_rx.wait_for(|&exited| exited) => {
                failed_early = true;
                false
            }
            _ = ready.notified() => true,
            _ = tokio::time::sleep(STARTUP_WAIT_WINDOW) => false,
        };
        if !failed_early && saw_ready {
            // Observe a short bounded stability window after `[gateway] ready`
            // so a child that dies immediately after reporting readiness (or
            // exited while the readiness line was still buffered) fails start()
            // with full stderr attribution.
            tokio::select! {
                biased;
                _ = exited_rx.wait_for(|&exited| exited) => {
                    failed_early = true;
                }
                _ = tokio::time::sleep(READY_STABILITY_WINDOW) => {}
            }
        }
        if !failed_early && *exited_rx.borrow() {
            failed_early = true;
        }
        if failed_early {
            // Drain reader tasks to EOF (bounded) so the tail of stdout/stderr
            // is captured into `log_history` without broadcast Lagged drops.
            let _ = tokio::time::timeout(
                STARTUP_LOG_DRAIN_TIMEOUT,
                readers_done_rx.wait_for(|&remaining| remaining == 0),
            )
            .await;
            let detail = {
                let buf = log_history.lock().await;
                if buf.is_empty() {
                    "gateway exited immediately (no output captured)".to_string()
                } else {
                    buf.iter().cloned().collect::<Vec<_>>().join("\n")
                }
            };
            if let Some(message) =
                classify_process_config_error(&live_config_error, &log_history).await
            {
                self.record_configuration_error_if_generation(&profile.id, generation, message)
                    .await;
            }
            tracing::error!(profile = %profile.id, "gateway failed to start:\n{detail}");
            bail!("gateway failed to start:\n{detail}");
        }

        tracing::debug!(profile = %profile.id, pid = pid, generation = generation, "gateway started");
        Ok(())
    }

    fn spawn_auto_restart(
        weak: std::sync::Weak<ProcessManager>,
        pid2: String,
        generation: u64,
        ps2: Arc<ProfileStore>,
        live_config_error: Arc<std::sync::Mutex<LiveConfigError>>,
        history: Arc<Mutex<VecDeque<String>>>,
    ) {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let Some(pm) = weak.upgrade() else {
                return;
            };
            if !pm.is_current_generation(&pid2, generation).await {
                return;
            }
            if let Some(line) = classify_process_config_error(&live_config_error, &history).await {
                pm.record_configuration_error_if_generation(&pid2, generation, line)
                    .await;
                return;
            }
            if let Ok(Some(profile)) = ps2.get(&pid2) {
                if profile.config.primary_provider().is_none()
                    && profile.config.primary_model().is_none()
                {
                    tracing::warn!(
                        profile = %pid2,
                        "skipping auto-restart: no LLM provider configured"
                    );
                    return;
                }
                tracing::info!(profile = %pid2, generation, "auto-restarting crashed gateway");
                if let Err(e) = Box::pin(pm.start_inner(&profile, Some(generation))).await {
                    tracing::error!(profile = %pid2, error = %e, "auto-restart failed");
                }
            }
        });
    }

    /// Stop the gateway for a profile and wait for child termination.
    pub async fn stop(&self, profile_id: &str) -> Result<bool> {
        let process = {
            let mut state = self.state.write().await;
            let entry = state.generations.entry(profile_id.to_string()).or_insert(0);
            *entry += 1;
            state.processes.remove(profile_id)
        };

        match process {
            Some(mut proc) => {
                let _ = proc.stop_tx.send(true);
                let _ = tokio::time::timeout(
                    STOP_WAIT_TIMEOUT,
                    proc.exited_rx.wait_for(|&exited| exited),
                )
                .await;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Restart a gateway (stop then start).
    pub async fn restart(&self, profile: &UserProfile) -> Result<()> {
        // Refuse before the stop/drain: a solo serve has nothing to stop and
        // should not pay the restart delay just to reach the guard.
        self.ensure_gateway_start_allowed(profile)?;
        let _ = self.stop(&profile.id).await;
        self.start(profile).await
    }

    /// Get the status of a gateway process.
    pub async fn status(&self, profile_id: &str) -> ProcessStatus {
        let state = self.state.read().await;
        if let Some(proc) = state.processes.get(profile_id) {
            return ProcessStatus::running(proc.pid, proc.started_at);
        }

        state
            .configuration_errors
            .get(profile_id)
            .cloned()
            .map(ProcessStatus::configuration_error)
            .unwrap_or_else(ProcessStatus::stopped)
    }

    pub async fn has_configuration_error(&self, profile_id: &str) -> bool {
        self.state
            .read()
            .await
            .configuration_errors
            .contains_key(profile_id)
    }

    async fn is_current_generation(&self, profile_id: &str, expected_generation: u64) -> bool {
        self.state
            .read()
            .await
            .generations
            .get(profile_id)
            .copied()
            .unwrap_or(0)
            == expected_generation
    }

    async fn record_configuration_error_if_generation(
        &self,
        profile_id: &str,
        expected_generation: u64,
        message: String,
    ) {
        let mut state = self.state.write().await;
        let current_gen = state.generations.get(profile_id).copied().unwrap_or(0);
        if current_gen != expected_generation {
            tracing::debug!(
                profile = %profile_id,
                expected_generation,
                current_gen,
                "ignoring stale configuration error from superseded generation"
            );
            return;
        }
        let should_log = state
            .configuration_errors
            .get(profile_id)
            .is_none_or(|existing| existing.message != message);
        state.configuration_errors.insert(
            profile_id.to_string(),
            ProcessConfigurationError {
                message: message.clone(),
                since: Utc::now(),
            },
        );
        if should_log {
            tracing::error!(
                profile = %profile_id,
                error = %message,
                "gateway disabled until reload: configuration error"
            );
        }
    }

    /// Subscribe to log output for a profile. Returns None if not running.
    pub async fn subscribe_logs(&self, profile_id: &str) -> Option<broadcast::Receiver<String>> {
        let state = self.state.read().await;
        state
            .processes
            .get(profile_id)
            .map(|p| p.log_tx.subscribe())
    }

    /// Get buffered log history for a profile. Returns empty vec if not running.
    pub async fn log_history(&self, profile_id: &str) -> Vec<String> {
        let history = {
            let state = self.state.read().await;
            state
                .processes
                .get(profile_id)
                .map(|p| Arc::clone(&p.log_history))
        };
        match history {
            Some(h) => h.lock().await.iter().cloned().collect(),
            None => Vec::new(),
        }
    }

    /// Get the status of all profiles.
    pub async fn all_statuses(&self) -> HashMap<String, ProcessStatus> {
        let state = self.state.read().await;
        let mut statuses = HashMap::new();
        for (id, proc) in &state.processes {
            statuses.insert(
                id.clone(),
                ProcessStatus::running(proc.pid, proc.started_at),
            );
        }
        for (id, error) in &state.configuration_errors {
            statuses
                .entry(id.clone())
                .or_insert_with(|| ProcessStatus::configuration_error(error.clone()));
        }
        statuses
    }

    /// Stop all running gateways.
    ///
    /// Kills child processes directly by PID rather than relying on async
    /// monitor tasks, because the caller may call `std::process::exit()`
    /// immediately after this returns (which would abort tokio tasks before
    /// they can execute `child.kill()`).
    pub async fn stop_all(&self) -> usize {
        let processes: HashMap<String, GatewayProcess> = {
            let mut state = self.state.write().await;
            for generation in state.generations.values_mut() {
                *generation += 1;
            }
            std::mem::take(&mut state.processes)
        };
        let count = processes.len();
        for (id, proc) in processes {
            // Signal monitor task (best-effort, may not run before exit)
            let _ = proc.stop_tx.send(true);
            // Kill directly by PID so the child dies even if tokio exits
            // immediately after this method returns (e.g. std::process::exit).
            #[cfg(unix)]
            let _ = std::process::Command::new("kill")
                .arg(proc.pid.to_string())
                .status();
            #[cfg(windows)]
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/T", "/PID", &proc.pid.to_string()])
                .status();
            tracing::info!(profile = %id, pid = proc.pid, "gateway killed");
        }
        count
    }

    /// Get a reference to the underlying profile store.
    pub fn profile_store(&self) -> &Arc<ProfileStore> {
        &self.profile_store
    }

    /// Get the data directory path for a profile.
    pub fn resolve_data_dir(&self, profile: &UserProfile) -> PathBuf {
        self.profile_store.resolve_data_dir(profile)
    }

    /// Get the webhook port for a running gateway (if any).
    pub async fn webhook_port(&self, profile_id: &str) -> Option<u16> {
        let state = self.state.read().await;
        state.processes.get(profile_id).and_then(|p| p.webhook_port)
    }

    /// Get the API channel port for a profile.
    pub async fn api_port(&self, profile_id: &str) -> Option<u16> {
        let state = self.state.read().await;
        state.processes.get(profile_id).and_then(|p| p.api_port)
    }

    /// Resolve an exact profile's running API endpoint and matching credential.
    #[cfg(feature = "api")]
    pub(crate) async fn api_endpoint(&self, profile_id: &str) -> Option<GatewayApiEndpoint> {
        let state = self.state.read().await;
        let process = state.processes.get(profile_id)?;
        Some(GatewayApiEndpoint {
            port: process.api_port?,
            token: process.api_auth_token.clone(),
            data_dir: process.data_dir.clone(),
        })
    }

    #[cfg(all(any(test, feature = "test-util"), feature = "api"))]
    pub(crate) async fn register_api_port_for_test(
        &self,
        profile: &UserProfile,
        port: u16,
        command: &Command,
    ) {
        let (log_tx, _) = broadcast::channel(1);
        let (stop_tx, _) = watch::channel(false);
        let (_, exited_rx) = watch::channel(true);
        let mut state = self.state.write().await;
        let generation = {
            let entry = state.generations.entry(profile.id.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        state.processes.insert(
            profile.id.clone(),
            GatewayProcess {
                pid: 0,
                generation,
                started_at: Utc::now(),
                log_tx,
                stop_tx,
                exited_rx,
                webhook_port: None,
                api_port: Some(port),
                api_auth_token: gateway_api_auth_token(profile, command),
                data_dir: self.profile_store.resolve_data_dir(profile),
                log_history: Arc::new(Mutex::new(VecDeque::new())),
            },
        );
    }

    /// Find the first running profile that has an API channel port.
    pub async fn first_api_port(&self) -> Option<(String, u16)> {
        let state = self.state.read().await;
        for (id, proc) in &state.processes {
            if let Some(port) = proc.api_port {
                return Some((id.clone(), port));
            }
        }
        None
    }

    /// Read provider QoS metrics for a profile from its data_dir/model_catalog.json.
    /// Returns `None` if the file doesn't exist or can't be parsed.
    pub async fn read_metrics(&self, profile_id: &str) -> Option<serde_json::Value> {
        let profile = self.profile_store.get(profile_id).ok()??;
        let data_dir = self.profile_store.resolve_data_dir(&profile);
        let path = data_dir.join("model_catalog.json");
        let content = tokio::fs::read_to_string(&path).await.ok()?;
        serde_json::from_str(&content).ok()
    }

    /// Allocate the next free port at or above `base` that no running
    /// gateway holds in the slot `port_of` selects (webhook or API port).
    fn allocate_port(
        procs: &HashMap<String, GatewayProcess>,
        base: u16,
        port_of: fn(&GatewayProcess) -> Option<u16>,
    ) -> u16 {
        let used: std::collections::HashSet<u16> = procs.values().filter_map(port_of).collect();
        let mut port = base;
        while used.contains(&port) || !port_available(port) {
            port += 1;
        }
        port
    }
}

/// Check if a TCP port is available by attempting to bind it.
fn port_available(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}
