//! Pure-Rust image dimension normalization for multimodal LLM turns.
//!
//! Vision providers enforce hard per-side pixel ceilings (e.g. OASP 8192px,
//! Anthropic 8000px). Sending a tall scrolling screenshot such as `1260x12342`
//! raw triggers provider HTTP 502 / RPC -32000 errors, while naively downscaling
//! a 10:1 tall screenshot to fit a single frame destroys text legibility.
//!
//! Strategy:
//! - Fast path: images with `max(w, h) <= TARGET_MAX_SIDE` (4096px) pass through
//!   untouched with zero decode/re-encode overhead.
//! - Extreme long/wide images (`max > 4096px` and aspect ratio `> 3:1`): split
//!   along the long axis into overlapping crisp tiles (`~3200px` with `120px`
//!   overlap) so native text width stays razor-sharp.
//! - Oversized standard-aspect photos (`max > 4096px`, aspect ratio `<= 3:1`):
//!   proportionally downscale to fit within `4096px`.

use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader};
use octos_llm::Block;

/// Provider hard ceiling across OASP (8192px) and Anthropic (8000px).
pub const PROVIDER_MAX_IMAGE_SIDE: u32 = 8000;
/// Crisp maximum pixel dimension for any single emitted image or tile.
pub const TARGET_MAX_IMAGE_SIDE: u32 = 4096;
/// Aspect ratio threshold above which an oversized image is tiled instead of squished.
const LONG_ASPECT_RATIO: f64 = 3.0;
/// Target length along the tiled axis for each slice of a long screenshot.
const TILE_TARGET_LEN: u32 = 3200;
/// Pixel overlap between adjacent slices so text lines are never cut in half.
const TILE_OVERLAP_PX: u32 = 120;
/// Default cap on tiles emitted for a single long image.
pub const DEFAULT_MAX_IMAGE_TILES: usize = 6;
/// JPEG quality for re-encoded oversized photos/tiles (sharp text, compact wire payload).
const REENCODE_JPEG_QUALITY: u8 = 90;

/// Prepare raw image bytes into one or more LLM-safe [`Block`]s (never exceeding
/// `TARGET_MAX_IMAGE_SIDE` on either edge).
pub fn prepare_image_blocks(
    bytes: &[u8],
    declared_mime: &str,
    label: Option<&str>,
    max_tiles: usize,
) -> Vec<Block> {
    let max_tiles = max_tiles.clamp(1, DEFAULT_MAX_IMAGE_TILES);

    // 1. Header-only fast path: zero full decode for normal images <= 4096px.
    let header_dims = read_image_dimensions(bytes);
    if let Some((w, h)) = header_dims
        && w <= TARGET_MAX_IMAGE_SIDE
        && h <= TARGET_MAX_IMAGE_SIDE
    {
        return vec![Block::Image {
            media_type: declared_mime.to_string(),
            data: STANDARD.encode(bytes),
        }];
    }

    // 2. Decode oversized (or header-unrecognized) image.
    let img = match decode_image(bytes) {
        Ok(img) => img,
        Err(err) => {
            if let Some((w, h)) = header_dims
                && (w > PROVIDER_MAX_IMAGE_SIDE || h > PROVIDER_MAX_IMAGE_SIDE)
            {
                let name = label.unwrap_or("image");
                return vec![Block::Text {
                    text: format!(
                        "[Image `{name}` ({w}x{h}) exceeds provider max dimension {PROVIDER_MAX_IMAGE_SIDE}px and could not be decoded for resizing: {err}]"
                    ),
                }];
            }
            return vec![Block::Image {
                media_type: declared_mime.to_string(),
                data: STANDARD.encode(bytes),
            }];
        }
    };

    let orig_w = img.width();
    let orig_h = img.height();
    if orig_w <= TARGET_MAX_IMAGE_SIDE && orig_h <= TARGET_MAX_IMAGE_SIDE {
        return vec![Block::Image {
            media_type: declared_mime.to_string(),
            data: STANDARD.encode(bytes),
        }];
    }

    let long_side = orig_w.max(orig_h);
    let short_side = orig_w.min(orig_h).max(1);
    let aspect = f64::from(long_side) / f64::from(short_side);

    if aspect > LONG_ASPECT_RATIO && max_tiles > 1 {
        slice_long_image(&img, orig_w, orig_h, label, max_tiles)
    } else {
        downscale_single_image(&img, orig_w, orig_h, label)
    }
}

/// Normalize an already base64-encoded image (e.g. from an MCP tool result).
pub fn prepare_base64_image_blocks(
    b64_data: &str,
    declared_mime: &str,
    label: Option<&str>,
    max_tiles: usize,
) -> Vec<Block> {
    match STANDARD.decode(b64_data) {
        Ok(bytes) => prepare_image_blocks(&bytes, declared_mime, label, max_tiles),
        Err(_) => vec![Block::Image {
            media_type: declared_mime.to_string(),
            data: b64_data.to_string(),
        }],
    }
}

fn read_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

fn decode_image(bytes: &[u8]) -> image::ImageResult<DynamicImage> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .decode()
}

fn downscale_single_image(
    img: &DynamicImage,
    orig_w: u32,
    orig_h: u32,
    label: Option<&str>,
) -> Vec<Block> {
    let resized = img.resize(
        TARGET_MAX_IMAGE_SIDE,
        TARGET_MAX_IMAGE_SIDE,
        FilterType::Triangle,
    );
    let new_w = resized.width();
    let new_h = resized.height();
    let Some((mime, encoded)) = encode_normalized_image(&resized) else {
        return Vec::new();
    };
    let name = label.unwrap_or("image");
    vec![
        Block::Text {
            text: format!(
                "[Image `{name}` ({orig_w}x{orig_h}) was resized to {new_w}x{new_h} to fit model dimension limits.]"
            ),
        },
        Block::Image {
            media_type: mime.to_string(),
            data: STANDARD.encode(encoded),
        },
    ]
}

fn slice_long_image(
    img: &DynamicImage,
    orig_w: u32,
    orig_h: u32,
    label: Option<&str>,
    max_tiles: usize,
) -> Vec<Block> {
    let vertical = orig_h >= orig_w;
    let mut work = img.clone();

    // Ensure the short axis itself fits comfortably under TARGET_MAX_IMAGE_SIDE.
    let short_axis = if vertical {
        work.width()
    } else {
        work.height()
    };
    if short_axis > TARGET_MAX_IMAGE_SIDE {
        let scale = f64::from(TARGET_MAX_IMAGE_SIDE) / f64::from(short_axis);
        let new_w = ((f64::from(work.width()) * scale).round() as u32).max(1);
        let new_h = ((f64::from(work.height()) * scale).round() as u32).max(1);
        work = work.resize_exact(new_w, new_h, FilterType::Triangle);
    }

    // If the long axis still exceeds what `max_tiles` overlapping slices can cover,
    // scale proportionally so the entire image fits across `max_tiles` crisp slices.
    let step = TILE_TARGET_LEN - TILE_OVERLAP_PX;
    let max_covered = (max_tiles as u32 - 1) * step + TILE_TARGET_LEN;
    let long_axis = if vertical {
        work.height()
    } else {
        work.width()
    };
    if long_axis > max_covered {
        let scale = f64::from(max_covered) / f64::from(long_axis);
        let new_w = ((f64::from(work.width()) * scale).round() as u32).max(1);
        let new_h = ((f64::from(work.height()) * scale).round() as u32).max(1);
        work = work.resize_exact(new_w, new_h, FilterType::Triangle);
    }

    let w = work.width();
    let h = work.height();
    let total_len = if vertical { h } else { w };
    let ranges = compute_tile_ranges(total_len, TILE_TARGET_LEN, TILE_OVERLAP_PX, max_tiles);

    let mut tiles: Vec<Block> = Vec::with_capacity(ranges.len() + 1);
    for (start, len) in &ranges {
        let tile = if vertical {
            work.crop_imm(0, *start, w, *len)
        } else {
            work.crop_imm(*start, 0, *len, h)
        };
        if let Some((mime, encoded)) = encode_normalized_image(&tile) {
            tiles.push(Block::Image {
                media_type: mime.to_string(),
                data: STANDARD.encode(encoded),
            });
        }
    }

    if tiles.is_empty() {
        return Vec::new();
    }

    let count = tiles.len();
    let name = label.unwrap_or("image");
    let order = if vertical {
        "top-to-bottom"
    } else {
        "left-to-right"
    };
    let mut out = Vec::with_capacity(count + 1);
    out.push(Block::Text {
        text: format!(
            "[Long image `{name}` ({orig_w}x{orig_h}) was automatically split into {count} overlapping sections ({order}, 1/{count}..{count}/{count}) to preserve sharp text within model limits.]"
        ),
    });
    out.extend(tiles);
    out
}

/// Partition `0..total_len` into `1..=max_tiles` overlapping windows, each of length `<= tile_len`.
fn compute_tile_ranges(
    total_len: u32,
    tile_len: u32,
    overlap: u32,
    max_tiles: usize,
) -> Vec<(u32, u32)> {
    if total_len <= tile_len || max_tiles <= 1 {
        return vec![(0, total_len.min(tile_len))];
    }
    let step = tile_len.saturating_sub(overlap).max(1);
    let mut ranges = Vec::new();
    let mut start = 0u32;
    while start < total_len && ranges.len() < max_tiles {
        let end = (start + tile_len).min(total_len);
        let len = end - start;
        ranges.push((start, len));
        if end >= total_len {
            break;
        }
        let next = start + step;
        // Avoid a tiny trailing sliver by pulling the last window back if it reaches the end.
        if total_len.saturating_sub(next) < tile_len / 3 && ranges.len() < max_tiles {
            let final_start = total_len.saturating_sub(tile_len);
            if final_start > start {
                ranges.push((final_start, total_len - final_start));
            }
            break;
        }
        start = next;
    }
    ranges
}

fn encode_normalized_image(img: &DynamicImage) -> Option<(&'static str, Vec<u8>)> {
    let mut buf = Vec::new();
    if img.color().has_alpha() {
        let rgba = img.to_rgba8();
        let has_transparency = rgba.pixels().any(|p| p[3] < 255);
        if has_transparency {
            img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
                .ok()?;
            return Some(("image/png", buf));
        }
    }
    let rgb = img.to_rgb8();
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, REENCODE_JPEG_QUALITY);
    encoder.encode_image(&rgb).ok()?;
    Some(("image/jpeg", buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let mut img = RgbImage::new(w, h);
        // Paint subtle vertical gradient so tiles encode realistic content.
        for y in 0..h {
            let v = ((y * 255) / h.max(1)) as u8;
            for x in 0..w {
                img.put_pixel(x, y, Rgb([v, 180, 255 - v]));
            }
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn normal_image_passes_through_without_reencode() {
        let raw = make_png(640, 480);
        let blocks = prepare_image_blocks(&raw, "image/png", Some("normal.png"), 6);
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            Block::Image { media_type, data } => {
                assert_eq!(media_type, "image/png");
                assert_eq!(STANDARD.decode(data).unwrap(), raw);
            }
            other => panic!("expected untouched Image block, got {other:?}"),
        }
    }

    #[test]
    fn tall_1260x12342_screenshot_splits_into_crisp_overlapping_tiles() {
        let raw = make_png(1260, 12342);
        let blocks = prepare_image_blocks(&raw, "image/png", Some("long_shot.png"), 6);

        // Expect 1 explanatory Text block + 4 overlapping image tiles.
        let images: Vec<_> = blocks
            .iter()
            .filter_map(|b| match b {
                Block::Image { media_type, data } => Some((media_type.as_str(), data.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(images.len(), 4, "expected 4 crisp tiles for 1260x12342");
        assert!(
            matches!(blocks.first(), Some(Block::Text { text }) if text.contains("1260x12342"))
        );

        for (mime, b64) in images {
            assert_eq!(mime, "image/jpeg");
            let tile_bytes = STANDARD.decode(b64).unwrap();
            let (tw, th) = read_image_dimensions(&tile_bytes).unwrap();
            assert_eq!(tw, 1260, "native 1260px text width must be preserved");
            assert!(
                th <= TARGET_MAX_IMAGE_SIDE,
                "tile height {th} must stay under limits"
            );
        }
    }

    #[test]
    fn standard_oversized_photo_downscales_to_fit_4096() {
        let raw = make_png(6000, 4500);
        let blocks = prepare_image_blocks(&raw, "image/png", Some("big.png"), 6);
        let images: Vec<_> = blocks
            .iter()
            .filter_map(|b| match b {
                Block::Image { data, .. } => Some(data.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(images.len(), 1);
        let bytes = STANDARD.decode(images[0]).unwrap();
        let (w, h) = read_image_dimensions(&bytes).unwrap();
        assert_eq!(w, 4096);
        assert_eq!(h, 3072);
    }

    #[test]
    fn ultra_tall_image_scales_to_fit_max_tiles_cap() {
        // 30,000px tall exceeds 6 * 3200 -> scales smoothly so all <= 6 tiles stay <= 4096px.
        let raw = make_png(600, 26000);
        let blocks = prepare_image_blocks(&raw, "image/png", Some("ultra.png"), 6);
        let images: Vec<_> = blocks
            .iter()
            .filter_map(|b| match b {
                Block::Image { data, .. } => Some(data.as_str()),
                _ => None,
            })
            .collect();
        assert!((1..=6).contains(&images.len()));
        for b64 in images {
            let bytes = STANDARD.decode(b64).unwrap();
            let (w, h) = read_image_dimensions(&bytes).unwrap();
            assert!(w <= TARGET_MAX_IMAGE_SIDE && h <= TARGET_MAX_IMAGE_SIDE);
        }
    }
}
