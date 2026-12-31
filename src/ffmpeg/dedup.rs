use anyhow::{Context, Result};
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};
use std::io::Cursor;

use crate::models::FrameFormat;

/// Compute a 64-bit difference hash (dHash) over a 9x8 grayscale thumbnail.
/// Two visually identical (or cursor-blink-adjacent) frames produce a tiny Hamming distance.
pub fn compute_dhash(img: &DynamicImage) -> u64 {
    let gray = img
        .resize_exact(9, 8, FilterType::Triangle)
        .to_luma8();

    let mut hash: u64 = 0;
    let mut bit: u32 = 0;
    for y in 0..8 {
        for x in 0..8 {
            let left = gray.get_pixel(x, y)[0];
            let right = gray.get_pixel(x + 1, y)[0];
            if left > right {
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

/// Resize an image so its longest edge fits within `max_edge`, preserving aspect ratio.
pub fn resize_max_edge(img: DynamicImage, max_edge: u32) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    let longest = w.max(h);
    if longest <= max_edge || max_edge == 0 {
        return img;
    }
    let scale = max_edge as f32 / longest as f32;
    let nw = ((w as f32 * scale).round() as u32).max(1);
    let nh = ((h as f32 * scale).round() as u32).max(1);
    img.resize_exact(nw, nh, FilterType::Lanczos3)
}

/// Encode an image into the configured frame format (`jpeg`, `webp`, or `png`).
pub fn encode_image(img: &DynamicImage, format: FrameFormat, jpeg_quality: u8) -> Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    match format {
        FrameFormat::Jpeg => {
            let rgb = img.to_rgb8();
            let mut encoder =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, jpeg_quality);
            encoder
                .encode_image(&rgb)
                .context("failed to encode JPEG frame")?;
        }
        FrameFormat::Png => {
            img.write_to(&mut buf, ImageFormat::Png)
                .context("failed to encode PNG frame")?;
        }
        FrameFormat::Webp => {
            // `image` 0.25 ships lossless WebP encoding natively without libwebp C deps.
            img.write_to(&mut buf, ImageFormat::WebP)
                .context("failed to encode WebP frame")?;
        }
    }
    Ok(buf.into_inner())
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
