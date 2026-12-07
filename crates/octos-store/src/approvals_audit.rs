//! Append-only JSON-Lines audit log for approval decisions.
//!
//! Compliance / forensic record. One line per decision (manual or
//! auto-resolved). Carries identifiers + decision metadata only — never
//! command bodies or diff content (see PII rule in M9-FIX-07 spec).
//!
//! Rotation: by size (10 MiB default), matching the rolling-file pattern
//! used by `tracing-appender` elsewhere in the cli. Retention: 90 days
//! default (configurable). Sweeps older `approvals-*.log` files in the
//! audit directory on every rotation.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use octos_ui_protocol::ui_protocol::{ApprovalDecidedEvent, ApprovalDecision};
use serde::{Deserialize, Serialize};

/// Default rotation threshold: 10 MiB.
pub(crate) const DEFAULT_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

/// Default retention window: 90 days.
pub(crate) const DEFAULT_RETENTION_DAYS: i64 = 90;

const ENV_ENABLED: &str = "OCTOS_APPROVALS_AUDIT_ENABLED";
const ENV_DIR: &str = "OCTOS_APPROVALS_AUDIT_DIR";
const ENV_ROTATE_BYTES: &str = "OCTOS_APPROVALS_AUDIT_ROTATE_BYTES";
const ENV_RETENTION_DAYS: &str = "OCTOS_APPROVALS_AUDIT_RETENTION_DAYS";

const AUDIT_RECORD_SCHEMA_VERSION: u32 = 1;

/// Configuration for the approvals audit log. When the cli grows a profile
/// config wiring, this is the struct to plumb through; until then,
/// [`ApprovalsAuditConfig::from_env`] reads from env vars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalsAuditConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub directory: Option<PathBuf>,
    #[serde(default = "default_rotate_bytes")]
    pub rotate_bytes: u64,
    #[serde(default = "default_retention_days")]
    pub retention_days: i64,
}

fn default_enabled() -> bool {
    true
}
fn default_rotate_bytes() -> u64 {
    DEFAULT_ROTATE_BYTES
}
fn default_retention_days() -> i64 {
    DEFAULT_RETENTION_DAYS
}

impl Default for ApprovalsAuditConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            directory: None,
            rotate_bytes: DEFAULT_ROTATE_BYTES,
            retention_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

impl ApprovalsAuditConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var(ENV_ENABLED)
            && let Some(parsed) = parse_bool(&v)
        {
            cfg.enabled = parsed;
        }
        if let Ok(v) = std::env::var(ENV_DIR)
            && !v.is_empty()
        {
            cfg.directory = Some(PathBuf::from(v));
        }
        if let Ok(v) = std::env::var(ENV_ROTATE_BYTES)
            && let Ok(parsed) = v.parse::<u64>()
        {
            cfg.rotate_bytes = parsed;
        }
        if let Ok(v) = std::env::var(ENV_RETENTION_DAYS)
            && let Ok(parsed) = v.parse::<i64>()
        {
            cfg.retention_days = parsed;
        }
        cfg
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Pluggable clock so size-rotation tests can pin the file epoch suffix.
pub trait AuditClock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

#[derive(Debug, Default)]
pub(crate) struct SystemAuditClock;

impl AuditClock for SystemAuditClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Append-only JSON-Lines audit log writer with size-based rotation.
pub struct ApprovalsAuditLog {
    config: ApprovalsAuditConfig,
    base_dir: PathBuf,
    clock: Box<dyn AuditClock>,
    active: Mutex<Option<LogFile>>,
}

struct LogFile {
    path: PathBuf,
    writer: BufWriter<File>,
    bytes_written: u64,
}

impl ApprovalsAuditLog {
    /// Construct a writer rooted at `<data_dir>/audit/` unless
    /// `config.directory` overrides.
    pub fn new(data_dir: impl AsRef<Path>, config: ApprovalsAuditConfig) -> Self {
        Self::with_clock(data_dir, config, Box::new(SystemAuditClock))
    }

    pub(crate) fn with_clock(
        data_dir: impl AsRef<Path>,
        config: ApprovalsAuditConfig,
        clock: Box<dyn AuditClock>,
    ) -> Self {
        let base_dir = config
            .directory
            .clone()
            .unwrap_or_else(|| data_dir.as_ref().join("audit"));
        Self {
            config,
            base_dir,
            clock,
            active: Mutex::new(None),
        }
    }

    /// Append a line for `event`. Returns `Ok(None)` when the audit log is
    /// disabled, or `Ok(Some(path))` with the file the line landed in.
    pub fn record(
        &self,
        event: &ApprovalDecidedEvent,
        tool_name: Option<&str>,
    ) -> std::io::Result<Option<PathBuf>> {
        if !self.config.enabled {
            return Ok(None);
        }
        let line = serialize_record(event, tool_name)?;
        let mut active = self
            .active
            .lock()
            .map_err(|err| std::io::Error::other(format!("audit log poisoned: {err}")))?;
        let incoming = line.len() as u64;
        if active
            .as_ref()
            .is_some_and(|log| log.bytes_written + incoming > self.config.rotate_bytes)
        {
            *active = None;
            self.sweep_retained();
        }
        let log = match active.as_mut() {
            Some(log) => log,
            None => active.insert(self.open_file()?),
        };
        log.writer.write_all(&line)?;
        log.writer.flush()?;
        log.bytes_written += incoming;
        Ok(Some(log.path.clone()))
    }

    fn open_file(&self) -> std::io::Result<LogFile> {
        fs::create_dir_all(&self.base_dir)?;
        let path = self.next_file_path();
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(LogFile {
            path,
            bytes_written: file.metadata().map(|m| m.len()).unwrap_or(0),
            writer: BufWriter::new(file),
        })
    }

    fn next_file_path(&self) -> PathBuf {
        let epoch_ms = self.clock.now().timestamp_millis();
        let candidate = self.base_dir.join(format!("approvals-{epoch_ms}.log"));
        if !candidate.exists() {
            return candidate;
        }
        for n in 1u32..u32::MAX {
            let suffixed = self.base_dir.join(format!("approvals-{epoch_ms}-{n}.log"));
            if !suffixed.exists() {
                return suffixed;
            }
        }
        candidate
    }

    fn sweep_retained(&self) {
        if self.config.retention_days < 0 {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.base_dir) else {
            return;
        };
        let now_ms = self.clock.now().timestamp_millis();
        let retention_ms = self.config.retention_days.saturating_mul(86_400_000);
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(suffix) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|stem| stem.strip_prefix("approvals-"))
            else {
                continue;
            };
            let digits = suffix.bytes().take_while(u8::is_ascii_digit).count();
            let Ok(epoch_ms) = suffix[..digits].parse::<i64>() else {
                continue;
            };
            if now_ms.saturating_sub(epoch_ms) > retention_ms {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

/// Serialize the JSON-Lines record. Separated so the test path can hit it
/// without a writer; also keeps the PII surface review-able in one place.
fn serialize_record(
    event: &ApprovalDecidedEvent,
    tool_name: Option<&str>,
) -> std::io::Result<Vec<u8>> {
    // Note: this intentionally does not include any payload-shaped fields
    // (command body, diff text). Only identifiers + decision metadata.
    #[derive(Serialize)]
    struct AuditRecord<'a> {
        schema_version: u32,
        session_id: &'a octos_core::SessionKey,
        approval_id: &'a uuid::Uuid,
        turn_id: &'a uuid::Uuid,
        tool_name: Option<&'a str>,
        decision: &'a ApprovalDecision,
        scope: Option<&'a str>,
        decided_at: &'a DateTime<Utc>,
        decided_by: &'a str,
        auto_resolved: bool,
        policy_id: Option<&'a str>,
        client_note: Option<&'a str>,
    }
    let record = AuditRecord {
        schema_version: AUDIT_RECORD_SCHEMA_VERSION,
        session_id: &event.session_id,
        approval_id: &event.approval_id.0,
        turn_id: &event.turn_id.0,
        tool_name,
        decision: &event.decision,
        scope: event.scope.as_deref(),
        decided_at: &event.decided_at,
        decided_by: &event.decided_by,
        auto_resolved: event.auto_resolved,
        policy_id: event.policy_id.as_deref(),
        client_note: event.client_note.as_deref(),
    };
    let mut buf = Vec::with_capacity(256);
    serde_json::to_writer(&mut buf, &record).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("serialize audit record: {err}"),
        )
    })?;
    buf.push(b'\n');
    Ok(buf)
}

/// Read back the JSONL audit lines a test wrote. Available to this crate's own
/// tests and, via the `test-util` feature, to downstream crates' tests (octos-cli
/// exercises it through the `api::ui_protocol_audit` alias). Not compiled into
/// production builds unless a consumer opts into `test-util`.
#[cfg(any(test, feature = "test-util"))]
pub fn read_audit_lines(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).expect("audit line is JSON"))
        .collect()
}

/// Emit the `octos.approvals.decision` tracing span. Kept here so the
/// approvals handler imports a single audit-related symbol.
pub fn log_decision_tracing(event: &ApprovalDecidedEvent, tool_name: Option<&str>) {
    tracing::info!(
        target: "octos.approvals.decision",
        approval_id = %event.approval_id.0,
        decision = ?event.decision,
        scope = ?event.scope,
        auto_resolved = event.auto_resolved,
        policy_id = ?event.policy_id,
        decided_by = %event.decided_by,
        decided_at = %event.decided_at,
        turn_id = %event.turn_id.0,
        session_id = %event.session_id.0,
        tool_name = ?tool_name,
        "approval decision recorded"
    );
}
