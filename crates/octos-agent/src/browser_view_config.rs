//! Settings of the browser view a session can show, and the checks on them.
//! Always built, so a configuration that names them is read the same way in
//! a build without the `browser` feature.
use std::path::{Path, PathBuf};

use eyre::{Result, bail};
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct BrowserViewConfig {
    pub enabled: bool,
    pub handoff_enabled: bool,
    pub effects_enabled: bool,
    pub agent_input_enabled: bool,
    pub max_agent_actions_per_turn: u32,
    pub profile_storage_dir: Option<PathBuf>,
    pub control_lease_seconds: u64,
    pub remembered_login_ttl_days: u64,
    pub effect_approval_timeout_secs: u64,
    pub allowed_origins: Vec<String>,
    #[serde(flatten)]
    pub limits: BrowserViewLimits,
}

impl Default for BrowserViewConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            handoff_enabled: false,
            effects_enabled: false,
            agent_input_enabled: false,
            max_agent_actions_per_turn: 20,
            profile_storage_dir: None,
            control_lease_seconds: 60,
            remembered_login_ttl_days: 7,
            effect_approval_timeout_secs: 60,
            allowed_origins: Vec::new(),
            limits: BrowserViewLimits::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct BrowserViewLimits {
    pub max_live_browsers: usize,
    pub max_viewers_per_session: usize,
    pub max_frame_width: u32,
    pub max_frame_height: u32,
    pub max_frames_per_second: u32,
    pub max_frame_bytes: usize,
    pub idle_stop_seconds: u64,
    pub max_memory_bytes: u64,
    pub max_profile_bytes: u64,
    pub max_total_profile_bytes: u64,
    pub max_download_bytes: u64,
    pub max_concurrent_downloads: usize,
}

impl Default for BrowserViewLimits {
    fn default() -> Self {
        Self {
            max_live_browsers: 2,
            max_viewers_per_session: 2,
            max_frame_width: 1280,
            max_frame_height: 720,
            max_frames_per_second: 2,
            max_frame_bytes: 192 * 1024,
            idle_stop_seconds: 300,
            max_memory_bytes: 768 * 1024 * 1024,
            max_profile_bytes: 256 * 1024 * 1024,
            max_total_profile_bytes: 1024 * 1024 * 1024,
            max_download_bytes: 25 * 1024 * 1024,
            max_concurrent_downloads: 1,
        }
    }
}

impl BrowserViewConfig {
    pub fn validate(&self) -> Result<()> {
        if self.handoff_enabled && !self.enabled {
            bail!("browser_view.handoff_enabled requires browser_view.enabled");
        }
        if self.effects_enabled && !(self.enabled && self.handoff_enabled) {
            bail!(
                "browser_view.effects_enabled requires browser_view.enabled and browser_view.handoff_enabled"
            );
        }
        if self.agent_input_enabled && !(self.enabled && self.handoff_enabled) {
            bail!(
                "browser_view.agent_input_enabled requires browser_view.enabled and browser_view.handoff_enabled"
            );
        }
        if !self.enabled {
            return Ok(());
        }
        if self.max_agent_actions_per_turn == 0 || self.max_agent_actions_per_turn > 50 {
            bail!("browser_view.max_agent_actions_per_turn must be between 1 and 50");
        }
        if self.control_lease_seconds == 0 || self.control_lease_seconds > 60 {
            bail!("browser_view.control_lease_seconds must be between 1 and 60");
        }
        if self.remembered_login_ttl_days == 0 || self.remembered_login_ttl_days > 7 {
            bail!("browser_view.remembered_login_ttl_days must be between 1 and 7");
        }
        if self.effect_approval_timeout_secs == 0 || self.effect_approval_timeout_secs > 300 {
            bail!("browser_view.effect_approval_timeout_secs must be between 1 and 300");
        }
        if self.allowed_origins.is_empty()
            || self
                .allowed_origins
                .iter()
                .any(|origin| display_origin(origin).as_deref() != Some(origin.as_str()))
        {
            bail!("browser_view.allowed_origins must contain canonical http(s) origins");
        }
        let limits = &self.limits;
        let maxima = BrowserViewLimits::default();
        let pairs = [
            (
                limits.max_live_browsers as u64,
                maxima.max_live_browsers as u64,
            ),
            (
                limits.max_viewers_per_session as u64,
                maxima.max_viewers_per_session as u64,
            ),
            (limits.max_frame_width.into(), maxima.max_frame_width.into()),
            (
                limits.max_frame_height.into(),
                maxima.max_frame_height.into(),
            ),
            (
                limits.max_frames_per_second.into(),
                maxima.max_frames_per_second.into(),
            ),
            (limits.max_frame_bytes as u64, maxima.max_frame_bytes as u64),
            (limits.idle_stop_seconds, maxima.idle_stop_seconds),
            (limits.max_memory_bytes, maxima.max_memory_bytes),
            (limits.max_profile_bytes, maxima.max_profile_bytes),
            (
                limits.max_total_profile_bytes,
                maxima.max_total_profile_bytes,
            ),
            (limits.max_download_bytes, maxima.max_download_bytes),
            (
                limits.max_concurrent_downloads as u64,
                maxima.max_concurrent_downloads as u64,
            ),
        ];
        if pairs
            .iter()
            .any(|&(configured, maximum)| configured == 0 || configured > maximum)
        {
            bail!("browser_view limits must be positive and within the published maxima");
        }
        Ok(())
    }

    #[cfg_attr(not(feature = "browser"), allow(dead_code))]
    pub(crate) fn allows(&self, url: &str) -> bool {
        display_origin(url).is_some_and(|origin| self.allowed_origins.contains(&origin))
    }

    #[cfg_attr(not(feature = "browser"), allow(dead_code))]
    pub(crate) fn allows_explicit_loopback(&self, url: &str) -> bool {
        self.allows(url)
            && Url::parse(url).ok().is_some_and(|u| {
                matches!(
                    u.host(),
                    Some(url::Host::Ipv4(ip)) if ip.is_loopback()
                ) || matches!(
                    u.host(),
                    Some(url::Host::Ipv6(ip)) if ip.is_loopback()
                ) || matches!(
                    u.host(),
                    Some(url::Host::Domain(d)) if d.eq_ignore_ascii_case("localhost")
                )
            })
    }

    pub fn isolated_profile_root(&self) -> Option<PathBuf> {
        let dir = self.profile_storage_dir.as_ref()?;
        if !self.handoff_enabled || !dir.is_absolute() {
            return None;
        }
        let tmp =
            dunce::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let resolved = dunce::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        if resolved == tmp || resolved.starts_with(&tmp) || tmp.starts_with(&resolved) {
            return None;
        }
        Some(resolved)
    }
}

pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    let ca = dunce::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = dunce::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca == cb || ca.starts_with(&cb) || cb.starts_with(&ca)
}

pub fn display_origin(address: &str) -> Option<String> {
    let url = Url::parse(address).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.origin().is_tuple())
        .then(|| url.origin().ascii_serialization())
}
