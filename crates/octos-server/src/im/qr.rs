//! Local pure-Rust QR code vector generator (zero external network calls).

use eyre::{Result, eyre};
use qrcodegen::{QrCode, QrCodeEcc};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

const QUIET_ZONE: i32 = 4;

/// Compact SVG path payload for rendering a QR code on the client without any
/// third-party QR image service or raw HTML injection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QrSvgPayload {
    /// Total viewBox dimension including quiet zone (`modules + 2 * quiet_zone`).
    pub view_box_size: usize,
    /// Single SVG `<path d="...">` drawing all dark modules on a `1x1` grid.
    pub path_d: String,
}

/// Encode `text` into a scannable QR code SVG path with medium error correction.
pub fn encode_qr_svg(text: &str) -> Result<QrSvgPayload> {
    let qr = QrCode::encode_text(text, QrCodeEcc::Medium)
        .map_err(|e| eyre!("failed to encode QR code: {e}"))?;
    let size = qr.size();
    let total = (size + QUIET_ZONE * 2) as usize;
    let mut path_d = String::with_capacity((size as usize) * (size as usize) * 6);
    for y in 0..size {
        let mut x = 0;
        while x < size {
            if qr.get_module(x, y) {
                let start_x = x;
                while x < size && qr.get_module(x, y) {
                    x += 1;
                }
                let run_len = x - start_x;
                let _ = write!(
                    path_d,
                    "M{} {}h{}v1h-{}z",
                    start_x + QUIET_ZONE,
                    y + QUIET_ZONE,
                    run_len,
                    run_len
                );
            } else {
                x += 1;
            }
        }
    }
    Ok(QrSvgPayload {
        view_box_size: total,
        path_d,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_wechat_ilink_url_into_valid_qr_svg_path() {
        let payload =
            encode_qr_svg("https://liteapp.weixin.qq.com/q/7GiQu1?qrcode=abc123&bot_type=3")
                .expect("QR generation should succeed");
        assert!(payload.view_box_size >= 29 + 8);
        assert!(payload.path_d.starts_with('M'));
        // Finder pattern top-left row (7 consecutive dark modules at quiet zone offset)
        assert!(payload.path_d.contains("M4 4h7v1h-7z"));
    }
}
