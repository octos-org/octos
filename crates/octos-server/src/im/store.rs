//! Persistent JSON configuration store and runtime status for native IM channels.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use eyre::{Context, Result};
use octos_store::Store;
use octos_ui_protocol::PermissionProfile;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_DEDUP_EVENTS: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImProvider {
    Feishu,
    Wecom,
    Slack,
    Telegram,
}

impl ImProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Feishu => "feishu",
            Self::Wecom => "wecom",
            Self::Slack => "slack",
            Self::Telegram => "telegram",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Feishu => "Feishu",
            Self::Wecom => "WeCom",
            Self::Slack => "Slack",
            Self::Telegram => "Telegram",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImCredentials {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypt_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,
}

/// Redacted view of credentials returned to UI clients (secrets are never echoed back).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImCredentialsSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,
    pub has_app_secret: bool,
    pub has_bot_token: bool,
    pub has_signing_secret: bool,
    pub has_verification_token: bool,
    pub has_encrypt_key: bool,
}

impl ImCredentials {
    pub fn summary(&self) -> ImCredentialsSummary {
        ImCredentialsSummary {
            app_id: self.app_id.clone(),
            agent_id: self.agent_id.clone(),
            api_base_url: self.api_base_url.clone(),
            has_app_secret: self.app_secret.as_deref().is_some_and(|s| !s.is_empty()),
            has_bot_token: self.bot_token.as_deref().is_some_and(|s| !s.is_empty()),
            has_signing_secret: self
                .signing_secret
                .as_deref()
                .is_some_and(|s| !s.is_empty()),
            has_verification_token: self
                .verification_token
                .as_deref()
                .is_some_and(|s| !s.is_empty()),
            has_encrypt_key: self.encrypt_key.as_deref().is_some_and(|s| !s.is_empty()),
        }
    }

    pub fn merge_patch(&mut self, patch: ImCredentials) {
        fn apply(slot: &mut Option<String>, next: Option<String>) {
            if let Some(val) = next {
                let trimmed = val.trim().to_string();
                *slot = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                };
            }
        }
        apply(&mut self.app_id, patch.app_id);
        apply(&mut self.app_secret, patch.app_secret);
        apply(&mut self.bot_token, patch.bot_token);
        apply(&mut self.signing_secret, patch.signing_secret);
        apply(&mut self.verification_token, patch.verification_token);
        apply(&mut self.encrypt_key, patch.encrypt_key);
        apply(&mut self.agent_id, patch.agent_id);
        apply(&mut self.api_base_url, patch.api_base_url);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImChannelConfig {
    pub id: String,
    pub owner_user_id: String,
    pub profile_id: String,
    pub provider: ImProvider,
    pub name: String,
    pub enabled: bool,
    pub workspace_root: String,
    pub permission_profile: PermissionProfile,
    #[serde(default = "default_true")]
    pub require_mention_in_groups: bool,
    #[serde(default)]
    pub polling_enabled: bool,
    #[serde(default)]
    pub allowed_senders: Vec<String>,
    #[serde(default)]
    pub credentials: ImCredentials,
    pub webhook_secret_path: String,
    pub created_at: u64,
    pub updated_at: u64,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImChannelStats {
    pub messages_received: u64,
    pub replies_sent: u64,
    pub last_event_at: Option<u64>,
    pub last_error: Option<String>,
    pub polling_active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImChannelView {
    pub id: String,
    pub owner_user_id: String,
    pub profile_id: String,
    pub provider: ImProvider,
    pub name: String,
    pub enabled: bool,
    pub workspace_root: String,
    pub permission_profile: PermissionProfile,
    pub require_mention_in_groups: bool,
    pub polling_enabled: bool,
    pub allowed_senders: Vec<String>,
    pub credentials: ImCredentialsSummary,
    pub webhook_path: String,
    pub stats: ImChannelStats,
    pub created_at: u64,
    pub updated_at: u64,
}

impl ImChannelConfig {
    pub fn to_view(&self, stats: ImChannelStats) -> ImChannelView {
        ImChannelView {
            id: self.id.clone(),
            owner_user_id: self.owner_user_id.clone(),
            profile_id: self.profile_id.clone(),
            provider: self.provider,
            name: self.name.clone(),
            enabled: self.enabled,
            workspace_root: self.workspace_root.clone(),
            permission_profile: self.permission_profile,
            require_mention_in_groups: self.require_mention_in_groups,
            polling_enabled: self.polling_enabled,
            allowed_senders: self.allowed_senders.clone(),
            credentials: self.credentials.summary(),
            webhook_path: format!("/api/im/webhook/{}/{}", self.id, self.webhook_secret_path),
            stats,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn new_channel_id() -> String {
    let short = Uuid::now_v7().simple().to_string();
    format!("im_{}", &short[..12])
}

pub fn new_webhook_secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())[..32].to_string()
}

#[derive(Default)]
struct DedupRing {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl DedupRing {
    /// Returns `true` if `key` is new and was recorded; `false` if already seen.
    fn insert_if_new(&mut self, key: String) -> bool {
        if !self.set.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > MAX_DEDUP_EVENTS {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

pub struct ImChannelStore {
    store: Arc<Store>,
    path: PathBuf,
    file_lock: Mutex<()>,
    stats: Mutex<HashMap<String, ImChannelStats>>,
    dedup: Mutex<DedupRing>,
}

impl ImChannelStore {
    pub fn new(store: Arc<Store>) -> Self {
        let path = store.data_dir().join("im_channels.json");
        Self {
            store,
            path,
            file_lock: Mutex::new(()),
            stats: Mutex::new(HashMap::new()),
            dedup: Mutex::new(DedupRing::default()),
        }
    }

    fn encrypt_opt(&self, slot: &Option<String>) -> Result<Option<String>> {
        match slot {
            Some(v) if !v.is_empty() => Ok(Some(self.store.encrypt_secret(v)?)),
            other => Ok(other.clone()),
        }
    }

    fn decrypt_opt(&self, slot: &Option<String>) -> Result<Option<String>> {
        match slot {
            Some(v) if !v.is_empty() => Ok(Some(self.store.decrypt_secret(v)?)),
            other => Ok(other.clone()),
        }
    }

    fn encrypt_config(&self, cfg: &ImChannelConfig) -> Result<ImChannelConfig> {
        let mut out = cfg.clone();
        out.credentials.app_secret = self.encrypt_opt(&cfg.credentials.app_secret)?;
        out.credentials.bot_token = self.encrypt_opt(&cfg.credentials.bot_token)?;
        out.credentials.signing_secret = self.encrypt_opt(&cfg.credentials.signing_secret)?;
        out.credentials.verification_token =
            self.encrypt_opt(&cfg.credentials.verification_token)?;
        out.credentials.encrypt_key = self.encrypt_opt(&cfg.credentials.encrypt_key)?;
        if !cfg.webhook_secret_path.is_empty() {
            out.webhook_secret_path = self.store.encrypt_secret(&cfg.webhook_secret_path)?;
        }
        Ok(out)
    }

    fn decrypt_config(&self, mut cfg: ImChannelConfig) -> Result<ImChannelConfig> {
        cfg.credentials.app_secret = self.decrypt_opt(&cfg.credentials.app_secret)?;
        cfg.credentials.bot_token = self.decrypt_opt(&cfg.credentials.bot_token)?;
        cfg.credentials.signing_secret = self.decrypt_opt(&cfg.credentials.signing_secret)?;
        cfg.credentials.verification_token =
            self.decrypt_opt(&cfg.credentials.verification_token)?;
        cfg.credentials.encrypt_key = self.decrypt_opt(&cfg.credentials.encrypt_key)?;
        if !cfg.webhook_secret_path.is_empty() {
            cfg.webhook_secret_path = self.store.decrypt_secret(&cfg.webhook_secret_path)?;
        }
        Ok(cfg)
    }

    fn read_locked(&self) -> Result<Vec<ImChannelConfig>> {
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err).wrap_err("read im_channels.json"),
        };
        let records = serde_json::from_str::<Vec<ImChannelConfig>>(&raw)
            .wrap_err("parse im_channels.json")?;
        records
            .into_iter()
            .map(|cfg| self.decrypt_config(cfg))
            .collect()
    }

    fn write_locked(&self, records: &[ImChannelConfig]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).wrap_err("create im_channels dir")?;
        }
        let encrypted: Vec<ImChannelConfig> = records
            .iter()
            .map(|cfg| self.encrypt_config(cfg))
            .collect::<Result<Vec<_>>>()?;
        let body = serde_json::to_string_pretty(&encrypted)?;
        let tmp = self.path.with_file_name(format!(
            ".im_channels.{}.{}.tmp",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp).wrap_err("create im_channels temp file")?;
        if let Err(err) = file
            .write_all(body.as_bytes())
            .and_then(|()| file.sync_all())
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(err).wrap_err("write im_channels temp file");
        }
        drop(file);
        if let Err(err) = std::fs::rename(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err).wrap_err("commit im_channels.json");
        }
        Ok(())
    }

    pub fn list_all(&self) -> Vec<ImChannelConfig> {
        let _g = self.file_lock.lock().unwrap_or_else(|e| e.into_inner());
        match self.read_locked() {
            Ok(records) => records,
            Err(err) => {
                tracing::error!(error = %err, "failed to load IM channel store");
                Vec::new()
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<ImChannelConfig> {
        let _g = self.file_lock.lock().unwrap_or_else(|e| e.into_inner());
        match self.read_locked() {
            Ok(records) => records.into_iter().find(|c| c.id == id),
            Err(err) => {
                tracing::error!(error = %err, channel_id = %id, "failed to load IM channel store");
                None
            }
        }
    }

    pub fn insert(&self, cfg: ImChannelConfig) -> Result<ImChannelConfig> {
        let _g = self.file_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = self.read_locked()?;
        all.insert(0, cfg.clone());
        self.write_locked(&all)?;
        Ok(cfg)
    }

    pub fn update<F>(&self, id: &str, f: F) -> Result<Option<ImChannelConfig>>
    where
        F: FnOnce(&mut ImChannelConfig),
    {
        let _g = self.file_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = self.read_locked()?;
        let Some(rec) = all.iter_mut().find(|c| c.id == id) else {
            return Ok(None);
        };
        f(rec);
        rec.updated_at = now_unix_secs();
        let cloned = rec.clone();
        self.write_locked(&all)?;
        Ok(Some(cloned))
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        let _g = self.file_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = self.read_locked()?;
        let before = all.len();
        all.retain(|c| c.id != id);
        if all.len() == before {
            return Ok(false);
        }
        self.write_locked(&all)?;
        self.stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        Ok(true)
    }

    pub fn claim_event(&self, channel_id: &str, event_id: &str) -> bool {
        self.dedup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert_if_new(format!("{channel_id}:{event_id}"))
    }

    pub fn stats_for(&self, channel_id: &str) -> ImChannelStats {
        self.stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(channel_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn record_received(&self, channel_id: &str) {
        let mut map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let s = map.entry(channel_id.to_string()).or_default();
        s.messages_received += 1;
        s.last_event_at = Some(now_unix_secs());
    }

    pub fn record_replied(&self, channel_id: &str) {
        let mut map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let s = map.entry(channel_id.to_string()).or_default();
        s.replies_sent += 1;
        s.last_error = None;
    }

    pub fn record_error(&self, channel_id: &str, err: String) {
        let mut map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let s = map.entry(channel_id.to_string()).or_default();
        s.last_error = Some(err);
    }

    pub fn set_polling_active(&self, channel_id: &str, active: bool) {
        let mut map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let s = map.entry(channel_id.to_string()).or_default();
        s.polling_active = active;
    }
}
