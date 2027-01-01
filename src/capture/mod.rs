pub mod linux;
pub mod macos;
pub mod windows;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::process::Command;

use crate::ffmpeg::pipeline::build_single_frame_args;
pub use crate::ffmpeg::pipeline::SingleFrameCodec;
use crate::models::{CaptureTarget, RegionRect};

/// Request parameters for single-hop FFmpeg single-frame capture with optional filtergraph crop,
/// SIMD downscale, and direct codec output.
#[derive(Debug, Clone)]
pub struct SingleFrameCaptureRequest {
    pub target: CaptureTarget,
    pub crop: Option<RegionRect>,
    pub max_edge: u32,
    pub codec: SingleFrameCodec,
}

/// Metadata describing an attached display/monitor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub is_primary: bool,
}

/// Metadata describing a capturable top-level window.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: String,
    pub title: String,
    pub app: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// OS screen-recording permission state and operator guidance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionStatus {
    pub screen_recording_granted: bool,
    pub notes: String,
}

/// Snapshot of displays, windows, and permissions exposed by a capture backend.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetInventory {
    pub os: String,
    pub backend: String,
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
    pub permissions: PermissionStatus,
}

/// Cross-platform abstraction over screen/window target discovery and FFmpeg capture inputs.
#[async_trait]
pub trait CaptureBackend: Send + Sync {
    /// Short identifier for this backend (e.g. `"synthetic"`, `"linux-x11grab"`).
    fn name(&self) -> &'static str;

    /// Enumerate available displays, windows, and screen-recording permissions.
    async fn list_targets(&self) -> Result<TargetInventory>;

    /// Build FFmpeg **input** arguments (no global flags, no output flags) for `target` at `fps`.
    fn ffmpeg_input_args(&self, target: &CaptureTarget, fps: u32) -> Result<Vec<String>>;

    /// Build FFmpeg input arguments along with an optional backend-mandated filtergraph crop.
    ///
    /// Backends that natively handle `CaptureTarget::Region` via input options return
    /// `(input_args, None)`. Backends whose capture input cannot crop natively (such as macOS
    /// `avfoundation`) can override this to return display input arguments paired with `Some(rect)`
    /// so single-frame capture applies `-vf crop=w:h:x:y` cleanly in the FFmpeg filtergraph.
    fn ffmpeg_input_args_with_crop(
        &self,
        target: &CaptureTarget,
        fps: u32,
    ) -> Result<(Vec<String>, Option<RegionRect>)> {
        Ok((self.ffmpeg_input_args(target, fps)?, None))
    }

    /// Capture a single JPEG-encoded frame for `target` using `ffmpeg_bin`.
    async fn capture_single_frame_jpeg(
        &self,
        ffmpeg_bin: &str,
        target: &CaptureTarget,
    ) -> Result<Vec<u8>>;

    /// Capture a single frame using FFmpeg with optional filtergraph crop, SIMD downscale, and
    /// clean single-hop codec encoding (`png`, `libwebp`, or `mjpeg`).
    async fn capture_single_frame(
        &self,
        ffmpeg_bin: &str,
        req: &SingleFrameCaptureRequest,
    ) -> Result<Vec<u8>> {
        let (input_args, backend_crop) = self.ffmpeg_input_args_with_crop(&req.target, 1)?;
        let effective_crop = merge_crop_rects(backend_crop, req.crop)?;
        capture_single_frame_with_ffmpeg(
            ffmpeg_bin,
            &input_args,
            effective_crop,
            req.max_edge,
            req.codec,
        )
        .await
    }

    /// Launch an interactive region picker when supported by the OS.
    /// Returns `Ok(None)` if the user cancelled or no picker is available for headless mode.
    async fn pick_region_interactive(&self) -> Result<Option<RegionRect>>;
}

/// Select the default capture backend for the current host and environment.
///
/// Respects `FRAMETRAY_BACKEND` overrides (`synthetic`, `linux`, `macos`, `windows`).
/// On headless Linux (neither `DISPLAY` nor `WAYLAND_DISPLAY` set), falls back to
/// [`SyntheticCaptureBackend`] so daemon APIs and MCP flows remain usable without an X server.
pub fn default_backend() -> Arc<dyn CaptureBackend> {
    if let Ok(override_name) = std::env::var("FRAMETRAY_BACKEND") {
        match override_name.trim().to_ascii_lowercase().as_str() {
            "synthetic" | "test" | "lavfi" => {
                return Arc::new(SyntheticCaptureBackend::default());
            }
            "linux" | "x11" | "wayland" => {
                return Arc::new(linux::LinuxCaptureBackend::new());
            }
            "macos" | "avfoundation" => {
                return Arc::new(macos::MacOsCaptureBackend::new());
            }
            "windows" | "gdigrab" => {
                return Arc::new(windows::WindowsCaptureBackend::new());
            }
            "windows-ddagrab" | "ddagrab" => {
                return Arc::new(windows::WindowsCaptureBackend::with_ddagrab(true));
            }
            other => {
                tracing::warn!(
                    backend = other,
                    "unknown FRAMETRAY_BACKEND override; falling back to platform default"
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        Arc::new(windows::WindowsCaptureBackend::new())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::MacOsCaptureBackend::new())
    }
    #[cfg(target_os = "linux")]
    {
        let backend = linux::LinuxCaptureBackend::new();
        if backend.display_server() == linux::DisplayServer::Headless {
            tracing::info!(
                "no DISPLAY or WAYLAND_DISPLAY detected; using SyntheticCaptureBackend (lavfi testsrc)"
            );
            Arc::new(SyntheticCaptureBackend::default())
        } else {
            Arc::new(backend)
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Arc::new(SyntheticCaptureBackend::default())
    }
}

/// Validate that `bytes` starts with the expected container magic bytes for `codec`:
/// - PNG: `89 50 4E 47`
/// - WebP (lossy or lossless): `RIFF....WEBP`
/// - JPEG: `FF D8`
pub fn validate_single_frame_magic(bytes: &[u8], codec: SingleFrameCodec) -> Result<()> {
    if bytes.is_empty() {
        anyhow::bail!("ffmpeg single-frame capture produced empty output");
    }
    match codec {
        SingleFrameCodec::Png => {
            if bytes.len() < 4 || bytes[0..4] != [0x89, 0x50, 0x4E, 0x47] {
                anyhow::bail!(
                    "ffmpeg single-frame capture did not emit valid PNG data ({} bytes)",
                    bytes.len()
                );
            }
        }
        SingleFrameCodec::WebpLossy { .. } | SingleFrameCodec::WebpLossless => {
            if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
                anyhow::bail!(
                    "ffmpeg single-frame capture did not emit valid WebP data ({} bytes)",
                    bytes.len()
                );
            }
        }
        SingleFrameCodec::Jpeg { .. } => {
            if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
                anyhow::bail!(
                    "ffmpeg single-frame capture did not emit valid JPEG data ({} bytes)",
                    bytes.len()
                );
            }
        }
    }
    Ok(())
}

/// Compose an optional backend-mandated crop (e.g. macOS display region fallback) with an
/// optional caller-supplied sub-crop relative to the target frame.
pub fn merge_crop_rects(
    base: Option<RegionRect>,
    inner: Option<RegionRect>,
) -> Result<Option<RegionRect>> {
    match (base, inner) {
        (None, None) => Ok(None),
        (Some(b), None) => {
            validate_region(&b)?;
            Ok(Some(b))
        }
        (None, Some(i)) => {
            validate_region(&i)?;
            Ok(Some(i))
        }
        (Some(b), Some(i)) => {
            validate_region(&b)?;
            validate_region(&i)?;
            if i.x < 0 || i.y < 0 || (i.x as u32) >= b.width || (i.y as u32) >= b.height {
                anyhow::bail!(
                    "crop origin ({}, {}) lies outside base region {}x{}",
                    i.x,
                    i.y,
                    b.width,
                    b.height
                );
            }
            let max_w = b.width.saturating_sub(i.x as u32);
            let max_h = b.height.saturating_sub(i.y as u32);
            let merged = RegionRect {
                x: b.x.saturating_add(i.x),
                y: b.y.saturating_add(i.y),
                width: i.width.min(max_w),
                height: i.height.min(max_h),
            };
            validate_region(&merged)?;
            Ok(Some(merged))
        }
    }
}

/// Execute FFmpeg with `input_args`, optional FFmpeg-side filtergraph crop and SIMD downscaling,
/// and direct single-hop codec encoding (`png`, `libwebp`, or `mjpeg`) via `image2pipe`.
pub async fn capture_single_frame_with_ffmpeg(
    ffmpeg_bin: &str,
    input_args: &[String],
    crop: Option<RegionRect>,
    max_edge: u32,
    codec: SingleFrameCodec,
) -> Result<Vec<u8>> {
    if let Some(rect) = crop.as_ref() {
        validate_region(rect)?;
    }

    let args = build_single_frame_args(input_args, crop, max_edge, codec);
    let output = Command::new(ffmpeg_bin)
        .args(&args)
        .output()
        .await
        .with_context(|| format!("failed to spawn `{ffmpeg_bin}` for single-frame capture"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "ffmpeg single-frame capture failed ({}): {}",
            output.status,
            stderr.trim()
        );
    }

    validate_single_frame_magic(&output.stdout, codec)?;
    Ok(output.stdout)
}

/// Execute FFmpeg with `input_args` and extract a single JPEG frame via `image2pipe`.
pub async fn capture_jpeg_with_ffmpeg(ffmpeg_bin: &str, input_args: &[String]) -> Result<Vec<u8>> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
    ];
    args.extend_from_slice(input_args);
    args.extend([
        "-frames:v".to_string(),
        "1".to_string(),
        "-f".to_string(),
        "image2pipe".to_string(),
        "-c:v".to_string(),
        "mjpeg".to_string(),
        "-q:v".to_string(),
        "4".to_string(),
        "pipe:1".to_string(),
    ]);

    let output = Command::new(ffmpeg_bin)
        .args(&args)
        .output()
        .await
        .with_context(|| format!("failed to spawn `{ffmpeg_bin}` for single-frame capture"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "ffmpeg single-frame capture failed ({}): {}",
            output.status,
            stderr.trim()
        );
    }

    if output.stdout.is_empty() {
        anyhow::bail!("ffmpeg single-frame capture produced empty output");
    }
    if output.stdout.len() < 2 || output.stdout[0] != 0xFF || output.stdout[1] != 0xD8 {
        anyhow::bail!(
            "ffmpeg single-frame capture did not emit valid JPEG data ({} bytes)",
            output.stdout.len()
        );
    }

    Ok(output.stdout)
}

/// Validate a video file path target and return `["-i", path]`.
pub(crate) fn video_file_input_args(path: &str) -> Result<Vec<String>> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        anyhow::bail!("video file target path must not be empty");
    }
    Ok(vec!["-i".to_string(), trimmed.to_string()])
}

/// Validate a region rectangle has positive width and height.
pub(crate) fn validate_region(rect: &RegionRect) -> Result<()> {
    if rect.width == 0 || rect.height == 0 {
        anyhow::bail!(
            "capture region must have positive dimensions (got {}x{})",
            rect.width,
            rect.height
        );
    }
    Ok(())
}

/// Synthetic FFmpeg `lavfi` test-pattern backend for headless Linux, CI, and MCP testing.
///
/// Emits `-f lavfi -i testsrc=size=640x360:rate={fps}` by default so recording, screenshots,
/// live streaming, and frame extraction work reliably without an X server or physical display.
#[derive(Debug, Clone)]
pub struct SyntheticCaptureBackend {
    pub width: u32,
    pub height: u32,
}

impl Default for SyntheticCaptureBackend {
    fn default() -> Self {
        Self {
            width: 640,
            height: 360,
        }
    }
}

impl SyntheticCaptureBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_size(width: u32, height: u32) -> Self {
        Self {
            width: width.max(2),
            height: height.max(2),
        }
    }
}

#[async_trait]
impl CaptureBackend for SyntheticCaptureBackend {
    fn name(&self) -> &'static str {
        "synthetic"
    }

    async fn list_targets(&self) -> Result<TargetInventory> {
        Ok(TargetInventory {
            os: std::env::consts::OS.to_string(),
            backend: self.name().to_string(),
            displays: vec![DisplayInfo {
                id: "synthetic-0".to_string(),
                name: format!("Synthetic Test Pattern ({}x{})", self.width, self.height),
                width: self.width,
                height: self.height,
                x: 0,
                y: 0,
                is_primary: true,
            }],
            windows: vec![],
            permissions: PermissionStatus {
                screen_recording_granted: true,
                notes: "Synthetic lavfi testsrc backend requires no display server or OS screen-recording permission.".to_string(),
            },
        })
    }

    fn ffmpeg_input_args(&self, target: &CaptureTarget, fps: u32) -> Result<Vec<String>> {
        if let CaptureTarget::VideoFile { path } = target {
            return video_file_input_args(path);
        }
        let (width, height) = match target {
            CaptureTarget::Region { rect } => {
                validate_region(rect)?;
                (rect.width, rect.height)
            }
            _ => (self.width, self.height),
        };
        let fps = fps.max(1);
        Ok(vec![
            "-f".to_string(),
            "lavfi".to_string(),
            "-i".to_string(),
            format!("testsrc=size={width}x{height}:rate={fps}"),
        ])
    }

    async fn capture_single_frame_jpeg(
        &self,
        ffmpeg_bin: &str,
        target: &CaptureTarget,
    ) -> Result<Vec<u8>> {
        let input_args = self.ffmpeg_input_args(target, 1)?;
        capture_jpeg_with_ffmpeg(ffmpeg_bin, &input_args).await
    }

    async fn pick_region_interactive(&self) -> Result<Option<RegionRect>> {
        tracing::debug!("SyntheticCaptureBackend has no interactive region picker");
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_input_args_default_testsrc() {
        let backend = SyntheticCaptureBackend::new();
        let args = backend
            .ffmpeg_input_args(&CaptureTarget::PrimaryDisplay, 15)
            .unwrap();
        assert_eq!(
            args,
            vec!["-f", "lavfi", "-i", "testsrc=size=640x360:rate=15"]
        );
    }

    #[test]
    fn synthetic_input_args_clamps_zero_fps() {
        let backend = SyntheticCaptureBackend::new();
        let args = backend
            .ffmpeg_input_args(&CaptureTarget::PrimaryDisplay, 0)
            .unwrap();
        assert_eq!(args[3], "testsrc=size=640x360:rate=1");
    }

    #[test]
    fn synthetic_input_args_handles_video_file() {
        let backend = SyntheticCaptureBackend::new();
        let args = backend
            .ffmpeg_input_args(
                &CaptureTarget::VideoFile {
                    path: "/tmp/sample.mp4".to_string(),
                },
                30,
            )
            .unwrap();
        assert_eq!(args, vec!["-i", "/tmp/sample.mp4"]);
    }

    #[test]
    fn synthetic_rejects_empty_region() {
        let backend = SyntheticCaptureBackend::new();
        let err = backend
            .ffmpeg_input_args(
                &CaptureTarget::Region {
                    rect: RegionRect {
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 100,
                    },
                },
                10,
            )
            .unwrap_err();
        assert!(err.to_string().contains("positive dimensions"));
    }

    #[test]
    fn synthetic_region_respects_requested_dimensions() {
        let backend = SyntheticCaptureBackend::with_size(1920, 1080);
        let args = backend
            .ffmpeg_input_args(
                &CaptureTarget::Region {
                    rect: RegionRect {
                        x: 120,
                        y: 80,
                        width: 480,
                        height: 270,
                    },
                },
                12,
            )
            .unwrap();
        assert_eq!(
            args,
            vec!["-f", "lavfi", "-i", "testsrc=size=480x270:rate=12"]
        );
    }

    #[test]
    fn validate_magic_bytes_accepts_valid_and_rejects_mismatched_headers() {
        let png = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0];

        assert!(validate_single_frame_magic(&png, SingleFrameCodec::Png).is_ok());
        assert!(
            validate_single_frame_magic(webp, SingleFrameCodec::WebpLossy { quality: 80 }).is_ok()
        );
        assert!(validate_single_frame_magic(webp, SingleFrameCodec::WebpLossless).is_ok());
        assert!(validate_single_frame_magic(
            &jpeg,
            SingleFrameCodec::Jpeg {
                quality: 80,
                yuv444: false
            }
        )
        .is_ok());
        assert!(validate_single_frame_magic(
            &jpeg,
            SingleFrameCodec::Jpeg {
                quality: 85,
                yuv444: true
            }
        )
        .is_ok());

        // Empty and truncated buffers fail.
        assert!(validate_single_frame_magic(&[], SingleFrameCodec::Png).is_err());
        assert!(validate_single_frame_magic(&[0x89, 0x50], SingleFrameCodec::Png).is_err());
        assert!(validate_single_frame_magic(b"RIFF1234", SingleFrameCodec::WebpLossless).is_err());
        assert!(validate_single_frame_magic(
            &[0xFF],
            SingleFrameCodec::Jpeg {
                quality: 80,
                yuv444: false
            }
        )
        .is_err());

        // Cross-format mismatches fail.
        assert!(validate_single_frame_magic(&jpeg, SingleFrameCodec::Png).is_err());
        assert!(validate_single_frame_magic(&png, SingleFrameCodec::WebpLossless).is_err());
        assert!(validate_single_frame_magic(
            webp,
            SingleFrameCodec::Jpeg {
                quality: 80,
                yuv444: false
            }
        )
        .is_err());
        assert!(validate_single_frame_magic(b"RIFF\x00\x00\x00\x00WAVEfmt ", SingleFrameCodec::WebpLossless).is_err());
    }

    #[test]
    fn merge_crop_rects_composes_and_validates() {
        assert_eq!(merge_crop_rects(None, None).unwrap(), None);

        let base = RegionRect {
            x: 100,
            y: 200,
            width: 800,
            height: 600,
        };
        let inner = RegionRect {
            x: 50,
            y: 40,
            width: 300,
            height: 200,
        };
        assert_eq!(merge_crop_rects(Some(base), None).unwrap(), Some(base));
        assert_eq!(merge_crop_rects(None, Some(inner)).unwrap(), Some(inner));

        // Composed crop shifts origin by base and clamps width/height to base bounds.
        assert_eq!(
            merge_crop_rects(Some(base), Some(inner)).unwrap(),
            Some(RegionRect {
                x: 150,
                y: 240,
                width: 300,
                height: 200,
            })
        );

        let oversized = RegionRect {
            x: 700,
            y: 500,
            width: 500,
            height: 500,
        };
        assert_eq!(
            merge_crop_rects(Some(base), Some(oversized)).unwrap(),
            Some(RegionRect {
                x: 800,
                y: 700,
                width: 100,
                height: 100,
            })
        );

        // Out-of-bounds inner origin errors.
        let oob = RegionRect {
            x: 800,
            y: 0,
            width: 10,
            height: 10,
        };
        assert!(merge_crop_rects(Some(base), Some(oob)).is_err());
    }

    #[test]
    fn single_frame_arg_construction_from_backend_input() {
        let backend = SyntheticCaptureBackend::with_size(1920, 1080);
        let (input_args, backend_crop) = backend
            .ffmpeg_input_args_with_crop(&CaptureTarget::PrimaryDisplay, 1)
            .unwrap();
        assert_eq!(backend_crop, None);

        let crop = RegionRect {
            x: 100,
            y: 120,
            width: 640,
            height: 360,
        };
        let args = build_single_frame_args(
            &input_args,
            Some(crop),
            1280,
            SingleFrameCodec::WebpLossy { quality: 80 },
        );
        assert!(args.windows(2).any(|w| w == ["-i", "testsrc=size=1920x1080:rate=1"]));
        assert!(args.windows(2).any(|w| w == ["-c:v", "libwebp"]));
        assert!(args.windows(2).any(|w| w == ["-quality", "80"]));
        let vf_pos = args.iter().position(|a| a == "-vf").expect("expected -vf");
        assert!(args[vf_pos + 1].starts_with("crop=640:360:100:120,scale="));
    }

    #[tokio::test]
    async fn synthetic_list_targets_reports_primary_display() {
        let backend = SyntheticCaptureBackend::new();
        let inv = backend.list_targets().await.unwrap();
        assert_eq!(inv.backend, "synthetic");
        assert_eq!(inv.displays.len(), 1);
        assert!(inv.displays[0].is_primary);
        assert_eq!(inv.displays[0].width, 640);
        assert_eq!(inv.displays[0].height, 360);
        assert!(inv.permissions.screen_recording_granted);
    }

    #[tokio::test]
    async fn synthetic_capture_single_frame_real_ffmpeg_codecs_and_region() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }

        let backend = SyntheticCaptureBackend::with_size(640, 360);

        // 1. Clean PNG with crop + downscale.
        let png_bytes = backend
            .capture_single_frame(
                "ffmpeg",
                &SingleFrameCaptureRequest {
                    target: CaptureTarget::PrimaryDisplay,
                    crop: Some(RegionRect {
                        x: 40,
                        y: 20,
                        width: 400,
                        height: 200,
                    }),
                    max_edge: 200,
                    codec: SingleFrameCodec::Png,
                },
            )
            .await
            .expect("png single-frame capture should succeed");
        let png_img = image::load_from_memory_with_format(&png_bytes, image::ImageFormat::Png)
            .expect("should decode PNG");
        assert_eq!((png_img.width(), png_img.height()), (200, 100));

        // 2. Region target respects exact region dimensions when max_edge == 0.
        let region_bytes = backend
            .capture_single_frame(
                "ffmpeg",
                &SingleFrameCaptureRequest {
                    target: CaptureTarget::Region {
                        rect: RegionRect {
                            x: 10,
                            y: 10,
                            width: 320,
                            height: 180,
                        },
                    },
                    crop: None,
                    max_edge: 0,
                    codec: SingleFrameCodec::Jpeg {
                        quality: 85,
                        yuv444: true,
                    },
                },
            )
            .await
            .expect("jpeg 4:4:4 region capture should succeed");
        let jpg_img = image::load_from_memory_with_format(&region_bytes, image::ImageFormat::Jpeg)
            .expect("should decode JPEG 4:4:4");
        assert_eq!((jpg_img.width(), jpg_img.height()), (320, 180));

        // 3. Direct single-hop libwebp lossy & lossless (when libwebp is available in ffmpeg).
        if let Ok(enc_out) = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
        {
            if String::from_utf8_lossy(&enc_out.stdout).contains("libwebp") {
                let webp_lossy = backend
                    .capture_single_frame(
                        "ffmpeg",
                        &SingleFrameCaptureRequest {
                            target: CaptureTarget::PrimaryDisplay,
                            crop: None,
                            max_edge: 320,
                            codec: SingleFrameCodec::WebpLossy { quality: 80 },
                        },
                    )
                    .await
                    .expect("libwebp lossy capture should succeed");
                let img =
                    image::load_from_memory_with_format(&webp_lossy, image::ImageFormat::WebP)
                        .expect("should decode lossy WebP");
                assert_eq!((img.width(), img.height()), (320, 180));

                let webp_ll = backend
                    .capture_single_frame(
                        "ffmpeg",
                        &SingleFrameCaptureRequest {
                            target: CaptureTarget::PrimaryDisplay,
                            crop: None,
                            max_edge: 320,
                            codec: SingleFrameCodec::WebpLossless,
                        },
                    )
                    .await
                    .expect("libwebp lossless capture should succeed");
                assert!(validate_single_frame_magic(&webp_ll, SingleFrameCodec::WebpLossless).is_ok());
            }
        }
    }
}
