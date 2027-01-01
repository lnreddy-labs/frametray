use image::{DynamicImage, GenericImageView};

use crate::ffmpeg::dedup::hamming_distance;

/// Compact hybrid perceptual fingerprint combining a global 64-bit `dHash`
/// (L1 structural filter) with an 8×8 mean-luminance block grid (L2 localized
/// change detector) computed in a single allocation-free pass (<1 ms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFingerprint {
    /// 64-bit horizontal gradient difference hash (9×8 grid, matching `dedup::compute_dhash` bit order).
    pub dhash: u64,
    /// Row-major 8×8 mean-luminance grid (values `0..=255`).
    pub block_luma: [u8; 64],
}

/// Fast zero-allocation pixel luminance reader over common `DynamicImage` backing buffers.
enum FastLumaView<'a> {
    Rgb { raw: &'a [u8], width: usize },
    Rgba { raw: &'a [u8], width: usize },
    Luma { raw: &'a [u8], width: usize },
    LumaA { raw: &'a [u8], width: usize },
    Generic(&'a DynamicImage),
}

impl<'a> FastLumaView<'a> {
    fn from_image(img: &'a DynamicImage) -> Self {
        let width = img.width() as usize;
        if let Some(buf) = img.as_rgb8() {
            Self::Rgb {
                raw: buf.as_raw(),
                width,
            }
        } else if let Some(buf) = img.as_rgba8() {
            Self::Rgba {
                raw: buf.as_raw(),
                width,
            }
        } else if let Some(buf) = img.as_luma8() {
            Self::Luma {
                raw: buf.as_raw(),
                width,
            }
        } else if let Some(buf) = img.as_luma_alpha8() {
            Self::LumaA {
                raw: buf.as_raw(),
                width,
            }
        } else {
            Self::Generic(img)
        }
    }

    #[inline(always)]
    fn luma_at(&self, x: u32, y: u32) -> u8 {
        match self {
            Self::Rgb { raw, width } => {
                let idx = (y as usize * *width + x as usize) * 3;
                rgb_to_luma(raw[idx], raw[idx + 1], raw[idx + 2])
            }
            Self::Rgba { raw, width } => {
                let idx = (y as usize * *width + x as usize) * 4;
                rgb_to_luma(raw[idx], raw[idx + 1], raw[idx + 2])
            }
            Self::Luma { raw, width } => raw[y as usize * *width + x as usize],
            Self::LumaA { raw, width } => raw[(y as usize * *width + x as usize) * 2],
            Self::Generic(img) => {
                let p = img.get_pixel(x, y);
                rgb_to_luma(p[0], p[1], p[2])
            }
        }
    }
}

#[inline(always)]
fn rgb_to_luma(r: u8, g: u8, b: u8) -> u8 {
    // BT.601 integer approximation: 0.299*R + 0.587*G + 0.114*B
    ((77u32 * r as u32 + 150u32 * g as u32 + 29u32 * b as u32 + 128) >> 8) as u8
}

#[inline]
fn sample_coord(index: usize, total_samples: usize, dim: u32) -> u32 {
    let pos = ((index as u64 * 2 + 1) * dim as u64) / (total_samples as u64 * 2);
    pos.min(dim.saturating_sub(1) as u64) as u32
}

/// Compute a hybrid [`FrameFingerprint`] (`dhash` + 8×8 `block_luma`) in a single
/// fast subsampled pass with zero heap allocations.
///
/// Uses 8 horizontal × 12 vertical evenly spaced samples per cell (96 samples/block),
/// which samples every ~11 px vertically on 1080p so small ~20 px UI banners/toasts
/// are reliably captured in <1 ms.
pub fn compute_fingerprint(img: &DynamicImage) -> FrameFingerprint {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return FrameFingerprint {
            dhash: 0,
            block_luma: [0u8; 64],
        };
    }

    const SAMPLES_X: usize = 8;
    const SAMPLES_Y: usize = 12;
    const SAMPLES_PER_CELL: u32 = (SAMPLES_X * SAMPLES_Y) as u32;
    const HALF_CELL: u32 = SAMPLES_PER_CELL / 2;

    const DHASH_COLS: usize = 9;
    const BLOCK_COLS: usize = 8;
    const ROWS: usize = 8;

    let mut dhash_xs = [0u32; DHASH_COLS * SAMPLES_X];
    for (i, slot) in dhash_xs.iter_mut().enumerate() {
        *slot = sample_coord(i, DHASH_COLS * SAMPLES_X, w);
    }

    let mut block_xs = [0u32; BLOCK_COLS * SAMPLES_X];
    for (i, slot) in block_xs.iter_mut().enumerate() {
        *slot = sample_coord(i, BLOCK_COLS * SAMPLES_X, w);
    }

    let mut ys = [0u32; ROWS * SAMPLES_Y];
    for (i, slot) in ys.iter_mut().enumerate() {
        *slot = sample_coord(i, ROWS * SAMPLES_Y, h);
    }

    let view = FastLumaView::from_image(img);
    let mut dhash: u64 = 0;
    let mut block_luma = [0u8; 64];

    for row in 0..ROWS {
        let y_slice = &ys[row * SAMPLES_Y..(row + 1) * SAMPLES_Y];

        // 1. 9-column dHash row averages.
        let mut dhash_row = [0u32; DHASH_COLS];
        for &y in y_slice {
            for col in 0..DHASH_COLS {
                let x_slice = &dhash_xs[col * SAMPLES_X..(col + 1) * SAMPLES_X];
                let mut row_sum = 0u32;
                for &x in x_slice {
                    row_sum += view.luma_at(x, y) as u32;
                }
                dhash_row[col] += row_sum;
            }
        }
        let mut dhash_means = [0u8; DHASH_COLS];
        for col in 0..DHASH_COLS {
            dhash_means[col] = ((dhash_row[col] + HALF_CELL) / SAMPLES_PER_CELL) as u8;
        }
        for col in 0..8 {
            if dhash_means[col] > dhash_means[col + 1] {
                let bit = (row * 8 + col) as u32;
                dhash |= 1u64 << bit;
            }
        }

        // 2. 8-column block mean luminance row.
        let mut block_row = [0u32; BLOCK_COLS];
        for &y in y_slice {
            for col in 0..BLOCK_COLS {
                let x_slice = &block_xs[col * SAMPLES_X..(col + 1) * SAMPLES_X];
                let mut row_sum = 0u32;
                for &x in x_slice {
                    row_sum += view.luma_at(x, y) as u32;
                }
                block_row[col] += row_sum;
            }
        }
        for col in 0..BLOCK_COLS {
            block_luma[row * BLOCK_COLS + col] =
                ((block_row[col] + HALF_CELL) / SAMPLES_PER_CELL) as u8;
        }
    }

    FrameFingerprint { dhash, block_luma }
}

/// Compute the maximum per-cell absolute luminance delta (`0..=255`) between two 8×8 grids.
pub fn max_block_luma_delta(prev: &[u8; 64], curr: &[u8; 64]) -> u8 {
    let mut max_delta = 0u8;
    for (&a, &b) in prev.iter().zip(curr.iter()) {
        let d = a.abs_diff(b);
        if d > max_delta {
            max_delta = d;
        }
    }
    max_delta
}

/// Hybrid duplicate check combining global `dHash` Hamming distance (L1) and
/// localized 8×8 block mean-luminance delta (L2).
///
/// Returns `(is_duplicate, hamming_distance, max_block_delta)`:
/// A frame is ONLY considered a duplicate when **both**
/// `hamming <= max_hamming` **and** `max_block_delta <= max_block_delta_threshold`.
pub fn is_duplicate(
    prev: &FrameFingerprint,
    curr: &FrameFingerprint,
    max_hamming: u32,
    max_block_delta: u8,
) -> (bool, u32, u8) {
    let hamming = hamming_distance(prev.dhash, curr.dhash);
    let block_delta = max_block_luma_delta(&prev.block_luma, &curr.block_luma);
    let duplicate = hamming <= max_hamming && block_delta <= max_block_delta;
    (duplicate, hamming, block_delta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};

    /// Synthesize a realistic 1920×1080 Notepad-like UI frame:
    /// light chrome, white editor canvas with horizontal text lines, dark bottom taskbar + clock.
    fn make_notepad_1080p() -> ImageBuffer<Rgb<u8>, Vec<u8>> {
        let width = 1920u32;
        let height = 1080u32;
        let mut img = ImageBuffer::from_pixel(width, height, Rgb([252, 252, 252]));

        // Title bar (y: 0..32) and menu bar (y: 32..56)
        for y in 0..32 {
            for x in 0..width {
                img.put_pixel(x, y, Rgb([228, 232, 238]));
            }
        }
        for y in 32..56 {
            for x in 0..width {
                img.put_pixel(x, y, Rgb([242, 244, 247]));
            }
        }

        // Subtle horizontal text lines in the editor body (left side heavier than right for realistic dHash)
        for line_idx in 0..18u32 {
            let y_base = 160 + line_idx * 42;
            let line_len = 520 + ((line_idx * 97) % 680);
            for y in y_base..(y_base + 4).min(height - 44) {
                for x in 48..(48 + line_len).min(width) {
                    if (x / 6) % 5 != 0 {
                        img.put_pixel(x, y, Rgb([45, 48, 54]));
                    }
                }
            }
        }

        // Dark bottom taskbar (y: 1040..1080) with light clock text in bottom-right
        for y in 1040..height {
            for x in 0..width {
                img.put_pixel(x, y, Rgb([30, 32, 38]));
            }
        }
        // Taskbar clock digits (x: 1820..1895, y: 1054..1068)
        for y in 1054..1068 {
            for x in (1820..1895).step_by(3) {
                img.put_pixel(x, y, Rgb([235, 238, 242]));
            }
        }

        img
    }

    #[test]
    fn identical_frames_are_duplicates_with_zero_deltas() {
        let base = DynamicImage::ImageRgb8(make_notepad_1080p());
        let fp1 = compute_fingerprint(&base);
        let fp2 = compute_fingerprint(&base);

        let (dup, hamming, delta) = is_duplicate(&fp1, &fp2, 6, 18);
        assert!(dup);
        assert_eq!(hamming, 0);
        assert_eq!(delta, 0);
    }

    #[test]
    fn small_red_error_banner_overrides_low_dhash_hamming() {
        let base_buf = make_notepad_1080p();
        let mut banner_buf = base_buf.clone();

        // Draw a 320×22 bright-red error banner in the editor area.
        // On 1920×1080, dHash Hamming is tiny (typically 0..2, well below default max_hamming=6),
        // which pure dHash would falsely drop — block luma delta MUST catch it!
        for y in 80..(80 + 22) {
            for x in 240..(240 + 320) {
                banner_buf.put_pixel(x, y, Rgb([210, 28, 28]));
            }
        }

        let base_fp = compute_fingerprint(&DynamicImage::ImageRgb8(base_buf));
        let banner_fp = compute_fingerprint(&DynamicImage::ImageRgb8(banner_buf));

        let (dup, hamming, block_delta) = is_duplicate(&base_fp, &banner_fp, 6, 18);
        assert!(
            hamming <= 6,
            "expected small 320x22 banner to have low global dHash Hamming <= 6 (got {hamming})"
        );
        assert!(
            block_delta > 18,
            "expected 8x8 block luma delta > 18 for red error banner (got {block_delta})"
        );
        assert!(
            !dup,
            "320x22 red error banner must NOT be dropped as duplicate (hamming={hamming}, delta={block_delta})"
        );
    }

    #[test]
    fn cursor_blink_and_taskbar_clock_tick_remain_suppressed() {
        let base_buf = make_notepad_1080p();
        let mut minor_buf = base_buf.clone();

        // 1. Blinking 2×18 text caret in editor
        for y in 200..218 {
            for x in 320..322 {
                minor_buf.put_pixel(x, y, Rgb([10, 10, 10]));
            }
        }

        // 2. Taskbar clock minute digit tick (~12×14 px glyph change)
        for y in 1054..1068 {
            for x in 1882..1894 {
                let c = if (x + y) % 2 == 0 {
                    Rgb([240, 240, 240])
                } else {
                    Rgb([30, 32, 38])
                };
                minor_buf.put_pixel(x, y, c);
            }
        }

        let base_fp = compute_fingerprint(&DynamicImage::ImageRgb8(base_buf));
        let minor_fp = compute_fingerprint(&DynamicImage::ImageRgb8(minor_buf));

        let (dup, hamming, block_delta) = is_duplicate(&base_fp, &minor_fp, 6, 18);
        assert!(
            dup,
            "cursor blink + clock tick should remain suppressed (hamming={hamming}, block_delta={block_delta})"
        );
        assert!(hamming <= 6);
        assert!(block_delta <= 18);
    }

    #[test]
    fn handles_tiny_and_non_rgb_images_safely() {
        let tiny = DynamicImage::ImageLuma8(ImageBuffer::from_pixel(1, 1, image::Luma([128])));
        let fp = compute_fingerprint(&tiny);
        assert!(fp.block_luma.iter().all(|&v| v == 128));
        assert_eq!(fp.dhash, 0);

        let rgba = DynamicImage::ImageRgba8(ImageBuffer::from_fn(32, 32, |x, _y| {
            let v = if x < 16 { 220 } else { 20 };
            image::Rgba([v, v, v, 255])
        }));
        let fp_rgba = compute_fingerprint(&rgba);
        assert_ne!(fp_rgba.dhash, 0);
        assert!(fp_rgba.block_luma[0] > 200);
        assert!(fp_rgba.block_luma[7] < 40);
    }
}
