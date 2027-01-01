use anyhow::Result;
use async_trait::async_trait;
use std::path::Path;

use crate::models::{CaptureTarget, RegionRect};

use super::{
    capture_jpeg_with_ffmpeg, validate_region, video_file_input_args, CaptureBackend,
    DisplayInfo, PermissionStatus, TargetInventory,
};

/// Architectural note recommending ScreenCaptureKit for higher-efficiency macOS capture.
pub const SCREENCAPTUREKIT_NOTE: &str = "FFmpeg uses avfoundation for baseline capture. \
For lower CPU overhead, crisp Retina scaling, and native per-window capture on macOS 12.3+, \
consider a ScreenCaptureKit (SCStream) helper binary.";

/// Operator guidance for macOS TCC Screen Recording permissions.
pub const PERMISSION_NOTE: &str = "macOS requires Screen Recording permission \
(System Settings -> Privacy & Security -> Screen Recording). Grant access to the terminal \
or daemon host process, then restart FrameTray.";

/// macOS screen-capture backend backed by FFmpeg `avfoundation` and `screencapture` helpers.
#[derive(Debug, Clone)]
pub struct MacOsCaptureBackend {
    default_screen_index: String,
}

impl Default for MacOsCaptureBackend {
    fn default() -> Self {
        Self {
            default_screen_index: "1".to_string(),
        }
    }
}

impl MacOsCaptureBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_default_screen_index(index: impl Into<String>) -> Self {
        Self {
            default_screen_index: index.into(),
        }
    }
}

/// Build an FFmpeg `crop=w:h:x:y` filter expression for a macOS [`RegionRect`].
///
/// `avfoundation` captures a single screen whose local pixel origin is `(0, 0)`,
/// so negative offsets are safely clamped to `0` after validating positive dimensions.
pub fn macos_region_crop_filter(rect: &RegionRect) -> Result<String> {
    validate_region(rect)?;
    Ok(format!(
        "crop={}:{}:{}:{}",
        rect.width,
        rect.height,
        rect.x.max(0),
        rect.y.max(0)
    ))
}

/// Build `(input_args, crop_filter)` for capturing a [`RegionRect`] on macOS via
/// `avfoundation` display capture paired with an FFmpeg `-vf crop=w:h:x:y` filter.
pub fn macos_region_crop_args(
    default_screen_index: &str,
    rect: &RegionRect,
    fps: u32,
) -> Result<(Vec<String>, String)> {
    let crop_vf = macos_region_crop_filter(rect)?;
    let input_args = build_avfoundation_args(default_screen_index, &CaptureTarget::PrimaryDisplay, fps)?;
    Ok((input_args, crop_vf))
}

/// Build FFmpeg `avfoundation` input arguments for macOS targets.
///
/// Note: `avfoundation` does not support input-side region cropping or direct CGWindowID
/// selection. For [`CaptureTarget::Region`], this validates the region and returns primary
/// display `avfoundation` input arguments; callers pair this with [`macos_region_crop_filter`]
/// (or [`macos_region_crop_args`]) to crop cleanly via `-vf crop=w:h:x:y`.
pub fn build_avfoundation_args(
    default_screen_index: &str,
    target: &CaptureTarget,
    fps: u32,
) -> Result<Vec<String>> {
    let fps = fps.max(1);
    match target {
        CaptureTarget::VideoFile { path } => video_file_input_args(path),
        CaptureTarget::PrimaryDisplay => Ok(vec![
            "-f".to_string(),
            "avfoundation".to_string(),
            "-framerate".to_string(),
            fps.to_string(),
            "-capture_cursor".to_string(),
            "1".to_string(),
            "-pixel_format".to_string(),
            "uyvy422".to_string(),
            "-i".to_string(),
            format!("{default_screen_index}:none"),
        ]),
        CaptureTarget::Display { id, .. } => {
            let trimmed = id.trim();
            let input_spec = if trimmed.is_empty() {
                format!("{default_screen_index}:none")
            } else if trimmed.contains(':') {
                trimmed.to_string()
            } else {
                format!("{trimmed}:none")
            };
            Ok(vec![
                "-f".to_string(),
                "avfoundation".to_string(),
                "-framerate".to_string(),
                fps.to_string(),
                "-capture_cursor".to_string(),
                "1".to_string(),
                "-pixel_format".to_string(),
                "uyvy422".to_string(),
                "-i".to_string(),
                input_spec,
            ])
        }
        CaptureTarget::Window { .. } => {
            anyhow::bail!(
                "avfoundation does not support direct window-id capture; {SCREENCAPTUREKIT_NOTE}"
            )
        }
        CaptureTarget::Region { rect } => {
            validate_region(rect)?;
            Ok(vec![
                "-f".to_string(),
                "avfoundation".to_string(),
                "-framerate".to_string(),
                fps.to_string(),
                "-capture_cursor".to_string(),
                "1".to_string(),
                "-pixel_format".to_string(),
                "uyvy422".to_string(),
                "-i".to_string(),
                format!("{default_screen_index}:none"),
            ])
        }
    }
}

/// Parse `Capture screen` entries from `ffmpeg -f avfoundation -list_devices true -i ""` stderr.
pub fn parse_avfoundation_devices(stderr: &str) -> Vec<DisplayInfo> {
    let mut in_video_section = false;
    let mut displays = Vec::new();

    for line in stderr.lines() {
        if line.contains("AVFoundation video devices:") {
            in_video_section = true;
            continue;
        }
        if line.contains("AVFoundation audio devices:") {
            break;
        }
        if !in_video_section {
            continue;
        }
        // Typical line: "[AVFoundation indev @ 0x7f...] [1] Capture screen 0"
        if !line.to_ascii_lowercase().contains("capture screen") {
            continue;
        }
        if let Some((_, rest)) = line.rsplit_once(']') {
            let name = rest.trim().to_string();
            let prefix = &line[..line.len() - rest.len() - 1];
            if let Some(open) = prefix.rfind('[') {
                let id = prefix[open + 1..].trim().to_string();
                if !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) {
                    let is_primary = displays.is_empty();
                    displays.push(DisplayInfo {
                        id,
                        name,
                        width: 0,
                        height: 0,
                        x: 0,
                        y: 0,
                        is_primary,
                    });
                }
            }
        }
    }

    displays
}

/// Parse a `x,y,w,h` region string suitable for `screencapture -R x,y,w,h`.
pub fn parse_screencapture_rect(raw: &str) -> Option<RegionRect> {
    let parts: Vec<&str> = raw.trim().split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return None;
    }
    let x = parts[0].parse::<i32>().ok()?;
    let y = parts[1].parse::<i32>().ok()?;
    let width = parts[2].parse::<u32>().ok()?;
    let height = parts[3].parse::<u32>().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(RegionRect {
        x,
        y,
        width,
        height,
    })
}

/// Run macOS `screencapture -i -x <output_path>` for an interactive screenshot selection.
/// Returns `Ok(true)` if the user captured an image, or `Ok(false)` if cancelled.
pub async fn run_screencapture_interactive(output_path: &Path) -> Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use tokio::process::Command;
        let out = Command::new("screencapture")
            .arg("-i")
            .arg("-x")
            .arg(output_path)
            .output()
            .await?;
        if !out.status.success() {
            return Ok(false);
        }
        Ok(output_path
            .metadata()
            .map(|m| m.len() > 0)
            .unwrap_or(false))
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = output_path;
        anyhow::bail!("`screencapture -i` is only available on macOS")
    }
}

/// Probe macOS Screen Recording permission status (conservative without CoreGraphics FFI).
pub fn probe_screen_recording_permission() -> PermissionStatus {
    #[cfg(target_os = "macos")]
    {
        PermissionStatus {
            screen_recording_granted: false,
            notes: format!(
                "Cannot call CGPreflightScreenCaptureAccess without native bindings; verify capture manually. {PERMISSION_NOTE} {SCREENCAPTUREKIT_NOTE}"
            ),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        PermissionStatus {
            screen_recording_granted: false,
            notes: format!(
                "macOS Screen Recording permission probe is only available on macOS. {PERMISSION_NOTE} {SCREENCAPTUREKIT_NOTE}"
            ),
        }
    }
}

#[async_trait]
impl CaptureBackend for MacOsCaptureBackend {
    fn name(&self) -> &'static str {
        "macos-avfoundation"
    }

    async fn list_targets(&self) -> Result<TargetInventory> {
        #[cfg(target_os = "macos")]
        {
            use tokio::process::Command;
            let mut displays = Vec::new();
            let mut permissions = probe_screen_recording_permission();
            match Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-f",
                    "avfoundation",
                    "-list_devices",
                    "true",
                    "-i",
                    "",
                ])
                .output()
                .await
            {
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    displays = parse_avfoundation_devices(&stderr);
                }
                Err(e) => {
                    permissions.notes =
                        format!("{} (ffmpeg device probe failed: {e})", permissions.notes);
                }
            }

            Ok(TargetInventory {
                os: "macos".to_string(),
                backend: self.name().to_string(),
                displays,
                windows: Vec::new(),
                permissions,
            })
        }

        #[cfg(not(target_os = "macos"))]
        {
            Ok(TargetInventory {
                os: std::env::consts::OS.to_string(),
                backend: self.name().to_string(),
                displays: Vec::new(),
                windows: Vec::new(),
                permissions: probe_screen_recording_permission(),
            })
        }
    }

    fn ffmpeg_input_args(&self, target: &CaptureTarget, fps: u32) -> Result<Vec<String>> {
        build_avfoundation_args(&self.default_screen_index, target, fps)
    }

    fn ffmpeg_input_args_with_crop(
        &self,
        target: &CaptureTarget,
        fps: u32,
    ) -> Result<(Vec<String>, Option<RegionRect>)> {
        if let CaptureTarget::Region { rect } = target {
            validate_region(rect)?;
            let input_args = build_avfoundation_args(
                &self.default_screen_index,
                &CaptureTarget::PrimaryDisplay,
                fps,
            )?;
            return Ok((input_args, Some(*rect)));
        }
        Ok((self.ffmpeg_input_args(target, fps)?, None))
    }

    async fn capture_single_frame_jpeg(
        &self,
        ffmpeg_bin: &str,
        target: &CaptureTarget,
    ) -> Result<Vec<u8>> {
        if let CaptureTarget::Region { rect } = target {
            let (mut args, crop_vf) = macos_region_crop_args(&self.default_screen_index, rect, 1)?;
            args.push("-vf".to_string());
            args.push(crop_vf);
            return capture_jpeg_with_ffmpeg(ffmpeg_bin, &args).await;
        }
        let input_args = self.ffmpeg_input_args(target, 1)?;
        capture_jpeg_with_ffmpeg(ffmpeg_bin, &input_args).await
    }

    async fn pick_region_interactive(&self) -> Result<Option<RegionRect>> {
        #[cfg(target_os = "macos")]
        {
            anyhow::bail!(
                "`screencapture -i` writes an image directly rather than returning coordinates; use run_screencapture_interactive(path) for interactive macOS captures"
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            anyhow::bail!("macOS interactive picker (`screencapture -i`) is only available on macOS")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avfoundation_primary_and_display_args() {
        let primary = build_avfoundation_args("1", &CaptureTarget::PrimaryDisplay, 30).unwrap();
        assert_eq!(
            primary,
            vec![
                "-f",
                "avfoundation",
                "-framerate",
                "30",
                "-capture_cursor",
                "1",
                "-pixel_format",
                "uyvy422",
                "-i",
                "1:none",
            ]
        );

        let disp = build_avfoundation_args(
            "1",
            &CaptureTarget::Display {
                id: "2".to_string(),
                name: Some("External".to_string()),
            },
            15,
        )
        .unwrap();
        assert_eq!(disp.last().unwrap(), "2:none");
    }

    #[test]
    fn avfoundation_rejects_window_with_sck_note() {
        let err = build_avfoundation_args(
            "1",
            &CaptureTarget::Window {
                id: "99".to_string(),
                title: Some("Safari".to_string()),
                app: None,
            },
            30,
        )
        .unwrap_err();
        assert!(err.to_string().contains("ScreenCaptureKit"));
    }

    #[test]
    fn avfoundation_region_uses_display_input_and_crop_filter() {
        let rect = RegionRect {
            x: 120,
            y: 80,
            width: 640,
            height: 360,
        };
        let args = build_avfoundation_args("1", &CaptureTarget::Region { rect }, 30).unwrap();
        assert_eq!(args.last().unwrap(), "1:none");

        let (crop_input_args, crop_vf) = macos_region_crop_args("2", &rect, 15).unwrap();
        assert_eq!(crop_input_args.last().unwrap(), "2:none");
        assert_eq!(crop_vf, "crop=640:360:120:80");

        let backend = MacOsCaptureBackend::with_default_screen_index("3");
        let (backend_args, backend_crop) = backend
            .ffmpeg_input_args_with_crop(&CaptureTarget::Region { rect }, 20)
            .unwrap();
        assert_eq!(backend_args.last().unwrap(), "3:none");
        assert_eq!(backend_crop, Some(rect));

        let (_, primary_crop) = backend
            .ffmpeg_input_args_with_crop(&CaptureTarget::PrimaryDisplay, 20)
            .unwrap();
        assert_eq!(primary_crop, None);

        let clamped_vf = macos_region_crop_filter(&RegionRect {
            x: -40,
            y: -10,
            width: 320,
            height: 200,
        })
        .unwrap();
        assert_eq!(clamped_vf, "crop=320:200:0:0");

        let zero_err = build_avfoundation_args(
            "1",
            &CaptureTarget::Region {
                rect: RegionRect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 200,
                },
            },
            15,
        )
        .unwrap_err();
        assert!(zero_err.to_string().contains("positive dimensions"));
    }

    #[test]
    fn parse_avfoundation_devices_extracts_screens_only() {
        let stderr = r#"
[AVFoundation indev @ 0x1234] AVFoundation video devices:
[AVFoundation indev @ 0x1234] [0] FaceTime HD Camera
[AVFoundation indev @ 0x1234] [1] Capture screen 0
[AVFoundation indev @ 0x1234] [2] Capture screen 1
[AVFoundation indev @ 0x1234] AVFoundation audio devices:
[AVFoundation indev @ 0x1234] [0] MacBook Pro Microphone
"#;
        let screens = parse_avfoundation_devices(stderr);
        assert_eq!(screens.len(), 2);
        assert_eq!(screens[0].id, "1");
        assert_eq!(screens[0].name, "Capture screen 0");
        assert!(screens[0].is_primary);
        assert_eq!(screens[1].id, "2");
        assert!(!screens[1].is_primary);
    }

    #[test]
    fn parse_screencapture_rect_validates_bounds() {
        assert_eq!(
            parse_screencapture_rect("10,20,800,600"),
            Some(RegionRect {
                x: 10,
                y: 20,
                width: 800,
                height: 600,
            })
        );
        assert_eq!(parse_screencapture_rect("10,20,0,600"), None);
        assert_eq!(parse_screencapture_rect("bad"), None);
    }
}
