pub mod linux;
pub mod macos;
pub mod windows;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::process::Command;

use crate::models::{CaptureTarget, RegionRect};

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

    /// Capture a single JPEG-encoded frame for `target` using `ffmpeg_bin`.
    async fn capture_single_frame_jpeg(
        &self,
        ffmpeg_bin: &str,
        target: &CaptureTarget,
    ) -> Result<Vec<u8>>;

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
        "-vcodec".to_string(),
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
        if let CaptureTarget::Region { rect } = target {
            validate_region(rect)?;
        }
        let fps = fps.max(1);
        Ok(vec![
            "-f".to_string(),
            "lavfi".to_string(),
            "-i".to_string(),
            format!("testsrc=size={}x{}:rate={fps}", self.width, self.height),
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
}
