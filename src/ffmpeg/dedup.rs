use anyhow::{Context, Result};
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat};
use std::io::Cursor;

use crate::models::FrameFormat;

/// Recommended fast downscale filter for UI screenshots: avoids `Lanczos3` ringing/overshoot
/// halos on 1px UI lines while running faster than `Lanczos3` / `CatmullRom`.
pub const DEFAULT_FAST_RESIZE_FILTER: FilterType = FilterType::Triangle;

/// Fine-grained image encoding options for pure-Rust encoding in [`encode_image_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeOptions {
    pub format: FrameFormat,
    /// Lossy encoder quality (`1..=100`). Applied to JPEG; ignored by lossless PNG and the
    /// pure-Rust `image-webp` lossless WebP fallback.
    pub quality: u8,
    /// Hint that lossless output is preferred (informational for callers; PNG and pure-Rust WebP
    /// are always lossless, while true lossy WebP is handled via FFmpeg `libwebp`).
    pub lossless: bool,
    /// When `true` and `format == FrameFormat::Png`, uses `CompressionType::Fast` + `PngFilter::Sub`
    /// (typically 2–10 ms on UI screenshots) instead of `CompressionType::Default` + `PngFilter::Adaptive`.
    pub fast_png: bool,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            format: FrameFormat::Webp,
            quality: 80,
            lossless: false,
            fast_png: true,
        }
    }
}

/// Convert RGB bytes to BT.601 luma (`0..=255`).
#[inline]
fn rgb_to_luma(r: u8, g: u8, b: u8) -> u32 {
    (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b) + 500) / 1000
}

/// Sample a 9×8 luma grid using fast strided box-averaging directly over raw pixel buffers.
/// Avoids allocating and resizing the full image when dimensions are >= 9×8.
fn sample_dhash_grid_9x8(img: &DynamicImage) -> [u8; 72] {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return [0u8; 72];
    }
    if w < 9 || h < 8 {
        let gray = img.resize_exact(9, 8, FilterType::Triangle).to_luma8();
        let mut grid = [0u8; 72];
        for y in 0..8u32 {
            for x in 0..9u32 {
                grid[(y * 9 + x) as usize] = gray.get_pixel(x, y)[0];
            }
        }
        return grid;
    }

    let w_usize = w as usize;
    let h_usize = h as usize;
    let mut grid = [0u8; 72];

    // Precompute cell bounds for 9 columns and 8 rows.
    let mut xs = [0usize; 10];
    for (i, slot) in xs.iter_mut().enumerate() {
        *slot = (i * w_usize) / 9;
    }
    let mut ys = [0usize; 9];
    for (i, slot) in ys.iter_mut().enumerate() {
        *slot = (i * h_usize) / 8;
    }

    match img {
        DynamicImage::ImageRgb8(buf) => {
            let raw = buf.as_raw();
            for gy in 0..8 {
                let (y0, y1) = (ys[gy], ys[gy + 1]);
                let step_y = ((y1 - y0) / 8).max(1);
                for gx in 0..9 {
                    let (x0, x1) = (xs[gx], xs[gx + 1]);
                    let step_x = ((x1 - x0) / 8).max(1);
                    let mut sum = 0u64;
                    let mut cnt = 0u64;
                    let mut y = y0;
                    while y < y1 {
                        let row_off = y * w_usize * 3;
                        let mut x = x0;
                        while x < x1 {
                            let idx = row_off + x * 3;
                            sum += u64::from(rgb_to_luma(raw[idx], raw[idx + 1], raw[idx + 2]));
                            cnt += 1;
                            x += step_x;
                        }
                        y += step_y;
                    }
                    grid[gy * 9 + gx] = ((sum + cnt / 2) / cnt.max(1)) as u8;
                }
            }
        }
        DynamicImage::ImageRgba8(buf) => {
            let raw = buf.as_raw();
            for gy in 0..8 {
                let (y0, y1) = (ys[gy], ys[gy + 1]);
                let step_y = ((y1 - y0) / 8).max(1);
                for gx in 0..9 {
                    let (x0, x1) = (xs[gx], xs[gx + 1]);
                    let step_x = ((x1 - x0) / 8).max(1);
                    let mut sum = 0u64;
                    let mut cnt = 0u64;
                    let mut y = y0;
                    while y < y1 {
                        let row_off = y * w_usize * 4;
                        let mut x = x0;
                        while x < x1 {
                            let idx = row_off + x * 4;
                            sum += u64::from(rgb_to_luma(raw[idx], raw[idx + 1], raw[idx + 2]));
                            cnt += 1;
                            x += step_x;
                        }
                        y += step_y;
                    }
                    grid[gy * 9 + gx] = ((sum + cnt / 2) / cnt.max(1)) as u8;
                }
            }
        }
        DynamicImage::ImageLuma8(buf) => {
            let raw = buf.as_raw();
            for gy in 0..8 {
                let (y0, y1) = (ys[gy], ys[gy + 1]);
                let step_y = ((y1 - y0) / 8).max(1);
                for gx in 0..9 {
                    let (x0, x1) = (xs[gx], xs[gx + 1]);
                    let step_x = ((x1 - x0) / 8).max(1);
                    let mut sum = 0u64;
                    let mut cnt = 0u64;
                    let mut y = y0;
                    while y < y1 {
                        let row_off = y * w_usize;
                        let mut x = x0;
                        while x < x1 {
                            sum += u64::from(raw[row_off + x]);
                            cnt += 1;
                            x += step_x;
                        }
                        y += step_y;
                    }
                    grid[gy * 9 + gx] = ((sum + cnt / 2) / cnt.max(1)) as u8;
                }
            }
        }
        DynamicImage::ImageLumaA8(buf) => {
            let raw = buf.as_raw();
            for gy in 0..8 {
                let (y0, y1) = (ys[gy], ys[gy + 1]);
                let step_y = ((y1 - y0) / 8).max(1);
                for gx in 0..9 {
                    let (x0, x1) = (xs[gx], xs[gx + 1]);
                    let step_x = ((x1 - x0) / 8).max(1);
                    let mut sum = 0u64;
                    let mut cnt = 0u64;
                    let mut y = y0;
                    while y < y1 {
                        let row_off = y * w_usize * 2;
                        let mut x = x0;
                        while x < x1 {
                            sum += u64::from(raw[row_off + x * 2]);
                            cnt += 1;
                            x += step_x;
                        }
                        y += step_y;
                    }
                    grid[gy * 9 + gx] = ((sum + cnt / 2) / cnt.max(1)) as u8;
                }
            }
        }
        _ => {
            // Rare 16-bit / float variants: fall back to strided GenericImageView sampling.
            for gy in 0..8 {
                let (y0, y1) = (ys[gy], ys[gy + 1]);
                let step_y = ((y1 - y0) / 8).max(1);
                for gx in 0..9 {
                    let (x0, x1) = (xs[gx], xs[gx + 1]);
                    let step_x = ((x1 - x0) / 8).max(1);
                    let mut sum = 0u64;
                    let mut cnt = 0u64;
                    let mut y = y0;
                    while y < y1 {
                        let mut x = x0;
                        while x < x1 {
                            let p = img.get_pixel(x as u32, y as u32).0;
                            sum += u64::from(rgb_to_luma(p[0], p[1], p[2]));
                            cnt += 1;
                            x += step_x;
                        }
                        y += step_y;
                    }
                    grid[gy * 9 + gx] = ((sum + cnt / 2) / cnt.max(1)) as u8;
                }
            }
        }
    }

    grid
}

/// Compute a 64-bit difference hash (dHash) over a 9x8 grayscale grid.
/// Two visually identical (or cursor-blink-adjacent) frames produce a tiny Hamming distance.
///
/// Uses fast strided box-averaged luma sampling directly over the pixel buffer to avoid
/// expensive full-image resizing (~50×–500× faster than `FilterType::Triangle` on 1080p/4K).
pub fn compute_dhash(img: &DynamicImage) -> u64 {
    let grid = sample_dhash_grid_9x8(img);

    let mut hash: u64 = 0;
    let mut bit: u32 = 0;
    for y in 0..8 {
        let row = y * 9;
        for x in 0..8 {
            if grid[row + x] > grid[row + x + 1] {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    hash
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

pub fn format_dhash(hash: u64) -> String {
    format!("{hash:016x}")
}

/// Parse a 16-character hex dHash string (case-insensitive, optional `0x` prefix) into `u64`.
pub fn parse_dhash(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() || hex.len() > 16 {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

/// Resize an image so its longest edge fits within `max_edge`, preserving aspect ratio,
/// using the caller-specified resampling filter (e.g., `FilterType::Triangle` or
/// `FilterType::CatmullRom` for fast UI downscaling without `Lanczos3` overshoot halos).
pub fn resize_max_edge_fast(img: DynamicImage, max_edge: u32, filter: FilterType) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    let longest = w.max(h);
    if longest <= max_edge || max_edge == 0 {
        return img;
    }
    let scale = max_edge as f32 / longest as f32;
    let nw = ((w as f32 * scale).round() as u32).max(1);
    let nh = ((h as f32 * scale).round() as u32).max(1);
    img.resize_exact(nw, nh, filter)
}

/// Resize an image so its longest edge fits within `max_edge`, preserving aspect ratio.
pub fn resize_max_edge(img: DynamicImage, max_edge: u32) -> DynamicImage {
    resize_max_edge_fast(img, max_edge, FilterType::Lanczos3)
}

/// Encode an image with explicit codec, quality, and PNG speed options.
///
/// Notes on codecs (zero new C dependencies):
/// - `FrameFormat::Png`: uses `PngEncoder::new_with_quality` with `CompressionType::Fast` +
///   `PngFilter::Sub` when `opts.fast_png` is enabled (~2–10 ms on desktop screenshots), or
///   `CompressionType::Default` + `PngFilter::Adaptive` otherwise.
/// - `FrameFormat::Jpeg`: uses `JpegEncoder::new_with_quality` (clamped to `1..=100`).
///   Note that pure-Rust `image` JPEG uses 4:2:0 subsampling; 4:4:4 JPEG (`-pix_fmt yuvj444p`)
///   is produced directly in single-hop FFmpeg capture when requested.
/// - `FrameFormat::Webp`: pure-Rust `image-webp` fallback always encodes **lossless** WebP
///   regardless of `opts.quality`/`opts.lossless`. True lossy WebP (`-c:v libwebp -quality Q`)
///   is handled via FFmpeg single-hop encoding when `libwebp` is available.
pub fn encode_image_with_options(img: &DynamicImage, opts: EncodeOptions) -> Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    match opts.format {
        FrameFormat::Jpeg => {
            let rgb = img.to_rgb8();
            let quality = opts.quality.clamp(1, 100);
            let mut encoder =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
            encoder
                .encode_image(&rgb)
                .context("failed to encode JPEG frame")?;
        }
        FrameFormat::Png => {
            let (compression, filter) = if opts.fast_png {
                (CompressionType::Fast, PngFilter::Sub)
            } else {
                (CompressionType::Default, PngFilter::Adaptive)
            };
            let encoder = PngEncoder::new_with_quality(&mut buf, compression, filter);
            img.write_with_encoder(encoder)
                .context("failed to encode PNG frame")?;
        }
        FrameFormat::Webp => {
            // `image` 0.25 (`image-webp`) only supports lossless WebP encoding in pure Rust.
            // True lossy WebP is produced by FFmpeg `libwebp` during single-hop capture.
            img.write_to(&mut buf, ImageFormat::WebP)
                .context("failed to encode WebP frame")?;
        }
    }
    Ok(buf.into_inner())
}

/// Encode an image into the configured frame format (`jpeg`, `webp`, or `png`).
pub fn encode_image(img: &DynamicImage, format: FrameFormat, jpeg_quality: u8) -> Result<Vec<u8>> {
    encode_image_with_options(
        img,
        EncodeOptions {
            format,
            quality: jpeg_quality,
            lossless: matches!(format, FrameFormat::Png | FrameFormat::Webp),
            fast_png: false,
        },
    )
}

/// Convenience helper for mapping a token preset quality to JPEG `1..=100`.
pub fn preset_jpeg_quality(max_edge: u32) -> u8 {
    if max_edge <= 768 {
        70
    } else if max_edge <= 1280 {
        80
    } else {
        90
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Luma, Rgb, Rgba};
    use std::time::Instant;

    fn make_horizontal_gradient(width: u32, height: u32, flip: bool) -> DynamicImage {
        let mut buf = ImageBuffer::new(width, height);
        let denom = width.saturating_sub(1).max(1);
        for (x, _, p) in buf.enumerate_pixels_mut() {
            let norm = if flip { denom - x } else { x };
            let v = ((norm * 255) / denom) as u8;
            *p = Rgb([v, v, v]);
        }
        DynamicImage::ImageRgb8(buf)
    }

    #[test]
    fn dhash_fast_sampling_matches_gradient_ordering_and_tiny_images() {
        let left_to_right = make_horizontal_gradient(64, 64, false);
        let right_to_left = make_horizontal_gradient(64, 64, true);

        let h_lr = compute_dhash(&left_to_right);
        let h_lr2 = compute_dhash(&left_to_right);
        let h_rl = compute_dhash(&right_to_left);

        assert_eq!(hamming_distance(h_lr, h_lr2), 0);
        assert_eq!(h_lr, 0, "strictly increasing gradient should yield 0 bits");
        assert_eq!(
            h_rl,
            u64::MAX,
            "strictly decreasing gradient should yield all 64 bits"
        );
        assert_eq!(hamming_distance(h_lr, h_rl), 64);

        // Large 1920x1080 gradient should also produce identical gradient ordering and run fast.
        let large_lr = make_horizontal_gradient(1920, 1080, false);
        let large_rl = make_horizontal_gradient(1920, 1080, true);
        assert_eq!(compute_dhash(&large_lr), 0);
        assert_eq!(compute_dhash(&large_rl), u64::MAX);

        // RGBA8 and Luma8 variants agree with RGB8.
        let rgba = DynamicImage::ImageRgba8(ImageBuffer::from_fn(64, 64, |x, _| {
            let v = (x * 4) as u8;
            Rgba([v, v, v, 255])
        }));
        let luma = DynamicImage::ImageLuma8(ImageBuffer::from_fn(64, 64, |x, _| {
            Luma([(x * 4) as u8])
        }));
        assert_eq!(compute_dhash(&rgba), 0);
        assert_eq!(compute_dhash(&luma), 0);

        // Tiny image (< 9x8) fallback works cleanly without panicking.
        let tiny = make_horizontal_gradient(4, 4, true);
        assert_ne!(compute_dhash(&tiny), 0);
    }

    #[test]
    fn parse_dhash_roundtrip_and_invalid() {
        let h = 0x0123_4567_89ab_cdef_u64;
        let s = format_dhash(h);
        assert_eq!(parse_dhash(&s), Some(h));
        assert_eq!(parse_dhash(&format!("0x{s}")), Some(h));
        assert_eq!(parse_dhash(&s.to_uppercase()), Some(h));
        assert_eq!(parse_dhash(""), None);
        assert_eq!(parse_dhash("not-hex"), None);
        assert_eq!(parse_dhash("0123456789abcdef0"), None);
    }

    #[test]
    fn resize_max_edge_fast_preserves_aspect_and_skips_upscale() {
        let img = make_horizontal_gradient(1920, 1080, false);

        // Downscale with Triangle filter
        let resized = resize_max_edge_fast(img.clone(), 1280, DEFAULT_FAST_RESIZE_FILTER);
        assert_eq!(resized.width(), 1280);
        assert_eq!(resized.height(), 720);

        // Downscale with CatmullRom filter
        let resized_cr = resize_max_edge_fast(img.clone(), 768, FilterType::CatmullRom);
        assert_eq!(resized_cr.width(), 768);
        assert_eq!(resized_cr.height(), 432);

        // max_edge == 0 or >= longest skips resize
        let unchanged_zero = resize_max_edge_fast(img.clone(), 0, FilterType::Triangle);
        assert_eq!((unchanged_zero.width(), unchanged_zero.height()), (1920, 1080));

        let unchanged_large = resize_max_edge_fast(img, 2560, FilterType::Triangle);
        assert_eq!(
            (unchanged_large.width(), unchanged_large.height()),
            (1920, 1080)
        );
    }

    #[test]
    fn encode_image_with_options_produces_valid_png_jpeg_and_webp() {
        let img = make_horizontal_gradient(320, 180, false);

        // Fast PNG (CompressionType::Fast + PngFilter::Sub)
        let t0 = Instant::now();
        let fast_png = encode_image_with_options(
            &img,
            EncodeOptions {
                format: FrameFormat::Png,
                quality: 100,
                lossless: true,
                fast_png: true,
            },
        )
        .expect("fast png encode");
        let _elapsed = t0.elapsed();
        assert!(fast_png.starts_with(&[0x89, 0x50, 0x4E, 0x47]));
        let dec_png = image::load_from_memory_with_format(&fast_png, ImageFormat::Png)
            .expect("fast png decode");
        assert_eq!((dec_png.width(), dec_png.height()), (320, 180));

        // Default PNG (CompressionType::Default + PngFilter::Adaptive)
        let default_png = encode_image_with_options(
            &img,
            EncodeOptions {
                format: FrameFormat::Png,
                quality: 100,
                lossless: true,
                fast_png: false,
            },
        )
        .expect("default png encode");
        assert!(default_png.starts_with(&[0x89, 0x50, 0x4E, 0x47]));

        // JPEG quality clamping & size ordering (Q30 < Q95)
        let jpg_low = encode_image_with_options(
            &img,
            EncodeOptions {
                format: FrameFormat::Jpeg,
                quality: 30,
                lossless: false,
                fast_png: false,
            },
        )
        .expect("jpeg low");
        let jpg_high = encode_image_with_options(
            &img,
            EncodeOptions {
                format: FrameFormat::Jpeg,
                quality: 95,
                lossless: false,
                fast_png: false,
            },
        )
        .expect("jpeg high");
        assert!(jpg_low.starts_with(&[0xFF, 0xD8]));
        assert!(jpg_high.starts_with(&[0xFF, 0xD8]));
        assert!(jpg_low.len() < jpg_high.len());

        // Clamping quality 0 and 255 does not panic.
        let jpg_clamped_lo = encode_image_with_options(
            &img,
            EncodeOptions {
                format: FrameFormat::Jpeg,
                quality: 0,
                lossless: false,
                fast_png: false,
            },
        )
        .expect("jpeg q0 clamped");
        let jpg_clamped_hi = encode_image_with_options(
            &img,
            EncodeOptions {
                format: FrameFormat::Jpeg,
                quality: 255,
                lossless: false,
                fast_png: false,
            },
        )
        .expect("jpeg q255 clamped");
        assert!(jpg_clamped_lo.starts_with(&[0xFF, 0xD8]));
        assert!(jpg_clamped_hi.starts_with(&[0xFF, 0xD8]));

        // WebP pure-Rust lossless fallback
        let webp = encode_image_with_options(
            &img,
            EncodeOptions {
                format: FrameFormat::Webp,
                quality: 80,
                lossless: false,
                fast_png: false,
            },
        )
        .expect("webp encode");
        assert!(webp.len() >= 12 && &webp[..4] == b"RIFF" && &webp[8..12] == b"WEBP");
        let dec_webp = image::load_from_memory_with_format(&webp, ImageFormat::WebP)
            .expect("webp decode");
        assert_eq!((dec_webp.width(), dec_webp.height()), (320, 180));
    }
}

