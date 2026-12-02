//! Read-only capture from a page already owned by the session browser tool.
use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams, GetFrameTreeParams, Viewport,
};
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
    pub max_viewers_per_session: usize,
    pub max_frame_width: u32,
    pub max_frame_height: u32,
    pub max_frames_per_second: u32,
    pub max_frame_bytes: usize,
    pub idle_stop_seconds: u64,
    pub max_memory_bytes: u64,
    pub max_profile_bytes: u64,
    pub max_total_profile_bytes: u64,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FrameViewport {
    pub width: u32,
    pub height: u32,
}

// The browser-reported loader id distinguishes new documents even at the same URL.
#[derive(PartialEq, Eq)]
pub(super) struct Document {
    pub loader: String,
    pub address: String,
}

impl Document {
    pub(super) fn origin(&self) -> Option<String> {
        display_origin(&self.address)
    }
}

pub(super) async fn document(page: &Page) -> Result<Document> {
    let response = page.execute(GetFrameTreeParams::default()).await?;
    let frame = response.result.frame_tree.frame;
    Ok(Document {
        loader: frame.loader_id.as_ref().to_owned(),
        address: frame.url,
    })
}

pub(super) async fn capture(
    page: &Page,
    config: &BrowserViewConfig,
    expected: &Document,
) -> Result<Option<(FrameViewport, String)>> {
    if expected.address != "about:blank" && !config.allows(&expected.address) {
        return Ok(None);
    }
    let limits = &config.limits;
    // Page::screenshot activates the target; a passive viewer must issue the
    // CDP capture command directly. Scaling the clip does not resize the page.
    for (quality, scale) in [(75, 1.0), (40, 1.0), (40, 0.5)] {
        let rect = Viewport {
            x: 0.0,
            y: 0.0,
            width: f64::from(limits.max_frame_width),
            height: f64::from(limits.max_frame_height),
            scale,
        };
        let params = CaptureScreenshotParams::builder()
            .format(CaptureScreenshotFormat::Jpeg)
            .quality(quality)
            .clip(rect)
            .from_surface(true)
            .capture_beyond_viewport(false)
            .build();
        let data = String::from(page.execute(params).await?.result.data);
        let padding = data.bytes().rev().take_while(|byte| *byte == b'=').count();
        let bytes = data.len() / 4 * 3 - padding;
        if bytes <= limits.max_frame_bytes {
            if &document(page).await? != expected {
                return Ok(None);
            }
            let viewport = FrameViewport {
                width: (f64::from(limits.max_frame_width) * scale).round() as u32,
                height: (f64::from(limits.max_frame_height) * scale).round() as u32,
            };
            return Ok(Some((viewport, data)));
        }
    }
    Ok(None)
}
