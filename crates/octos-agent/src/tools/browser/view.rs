//! Read-only capture from a page already owned by the session browser tool.
use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams, GetFrameTreeParams, Viewport,
};
use eyre::Result;
use serde::Serialize;

pub use crate::browser_view_config::{
    BrowserViewConfig, BrowserViewLimits, display_origin, paths_overlap,
};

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
