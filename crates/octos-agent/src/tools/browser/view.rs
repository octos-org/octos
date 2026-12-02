//! Operator settings for the session browser.
use eyre::{Result, bail};
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct BrowserViewConfig {
    pub enabled: bool,
    pub allowed_origins: Vec<String>,
    #[serde(flatten)]
    pub limits: BrowserViewLimits,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct BrowserViewLimits {
    pub max_live_browsers: usize,
    pub max_frame_width: u32,
    pub max_frame_height: u32,
    pub idle_stop_seconds: u64,
    pub max_memory_bytes: u64,
    pub max_profile_bytes: u64,
    pub max_total_profile_bytes: u64,
}

impl Default for BrowserViewLimits {
    fn default() -> Self {
        Self {
            max_live_browsers: 2,
            max_frame_width: 1280,
            max_frame_height: 720,
            idle_stop_seconds: 300,
            max_memory_bytes: 768 * 1024 * 1024,
            max_profile_bytes: 256 * 1024 * 1024,
            max_total_profile_bytes: 1024 * 1024 * 1024,
        }
    }
}

impl BrowserViewConfig {
    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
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
            (limits.max_frame_width.into(), maxima.max_frame_width.into()),
            (
                limits.max_frame_height.into(),
                maxima.max_frame_height.into(),
            ),
            (limits.idle_stop_seconds, maxima.idle_stop_seconds),
            (limits.max_memory_bytes, maxima.max_memory_bytes),
            (limits.max_profile_bytes, maxima.max_profile_bytes),
            (
                limits.max_total_profile_bytes,
                maxima.max_total_profile_bytes,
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

    pub(super) fn allows(&self, url: &str) -> bool {
        display_origin(url).is_some_and(|origin| self.allowed_origins.contains(&origin))
    }
}

fn display_origin(address: &str) -> Option<String> {
    let url = Url::parse(address).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}
