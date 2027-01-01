use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::models::{CaptureTarget, RegionRect};

use super::{
    capture_jpeg_with_ffmpeg, validate_region, video_file_input_args, CaptureBackend,
    DisplayInfo, PermissionStatus, TargetInventory, WindowInfo,
};

/// Detected Linux display server environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayServer {
    X11,
    Wayland,
    Headless,
}

/// Guidance surfaced when Wayland prevents direct X11 screen grabbing.
pub const WAYLAND_GUIDANCE: &str = "Wayland restricts direct X11 screen grabbing. \
Use `wf-recorder` (wlroots compositors such as Sway/Hyprland) or xdg-desktop-portal + PipeWire \
(GNOME/KDE/wlroots). Use `slurp` for interactive Wayland region selection.";

/// Guidance surfaced on headless Linux without `DISPLAY` or `WAYLAND_DISPLAY`.
pub const HEADLESS_GUIDANCE: &str = "No X11 (`DISPLAY`) or Wayland (`WAYLAND_DISPLAY`) display server detected. \
Use `SyntheticCaptureBackend` (set `FRAMETRAY_BACKEND=synthetic`) for headless testing and CI.";

/// Linux screen-capture backend with X11 (`x11grab`) support and Wayland guidance (`wf-recorder`/`pipewire`/`slurp`).
#[derive(Debug, Clone)]
pub struct LinuxCaptureBackend {
    server: DisplayServer,
    display: String,
}

impl Default for LinuxCaptureBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxCaptureBackend {
    pub fn new() -> Self {
        let server = detect_display_server();
        let display = std::env::var("DISPLAY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| ":0".to_string());
        Self { server, display }
    }

    pub fn with_server(server: DisplayServer, display: impl Into<String>) -> Self {
        Self {
            server,
            display: display.into(),
        }
    }

    pub fn display_server(&self) -> DisplayServer {
        self.server
    }

    pub fn display(&self) -> &str {
        &self.display
    }
}

/// Detect whether the current Linux session runs X11, Wayland, or headless.
pub fn detect_display_server() -> DisplayServer {
    detect_display_server_from_env(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        std::env::var("DISPLAY").ok().as_deref(),
    )
}

/// Pure env-based display server detection (separated for deterministic unit tests).
pub fn detect_display_server_from_env(
    xdg_session_type: Option<&str>,
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
) -> DisplayServer {
    let wayland_env = wayland_display.is_some_and(|s| !s.trim().is_empty());
    let x11_env = x11_display.is_some_and(|s| !s.trim().is_empty());
    let session_kind = xdg_session_type
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if wayland_env || session_kind == "wayland" {
        DisplayServer::Wayland
    } else if x11_env || session_kind == "x11" {
        DisplayServer::X11
    } else {
        DisplayServer::Headless
    }
}

/// Format an FFmpeg `x11grab` display+offset input string (`<display>+<x>,<y>`).
///
/// X11's root window places `(0, 0)` at the top-left of the combined RandR screen canvas,
/// while FFmpeg's `x11grab`/`xcbgrab` demuxer parses signed coordinates via `+%d,%d`.
/// We preserve signed coordinates verbatim instead of silently clamping negative offsets
/// to `0` (which would mis-capture secondary monitors placed left of or above origin).
pub fn format_x11grab_input(display: &str, x: i32, y: i32) -> String {
    format!("{display}+{x},{y}")
}

/// Normalize a virtual-desktop [`RegionRect`] into X11 root-window non-negative coordinates
/// when a display topology contains negative monitor origins (shifting by `(-min_x, -min_y)`).
///
/// Standard XRandR layouts already start at `(0, 0)` and are returned unchanged.
pub fn normalize_x11_virtual_rect(rect: &RegionRect, displays: &[DisplayInfo]) -> RegionRect {
    let min_x = displays.iter().map(|d| d.x).min().unwrap_or(0).min(0);
    let min_y = displays.iter().map(|d| d.y).min().unwrap_or(0).min(0);
    RegionRect {
        x: rect.x.saturating_sub(min_x),
        y: rect.y.saturating_sub(min_y),
        width: rect.width,
        height: rect.height,
    }
}

/// Build FFmpeg `x11grab` input arguments for an X11 display, window, or region.
pub fn build_x11grab_args(display: &str, target: &CaptureTarget, fps: u32) -> Result<Vec<String>> {
    let fps = fps.max(1);
    let display = if display.trim().is_empty() {
        ":0"
    } else {
        display.trim()
    };

    match target {
        CaptureTarget::VideoFile { path } => video_file_input_args(path),
        CaptureTarget::PrimaryDisplay => Ok(vec![
            "-f".to_string(),
            "x11grab".to_string(),
            "-framerate".to_string(),
            fps.to_string(),
            "-draw_mouse".to_string(),
            "1".to_string(),
            "-i".to_string(),
            format_x11grab_input(display, 0, 0),
        ]),
        CaptureTarget::Display { id, .. } => {
            let trimmed = id.trim();
            if let Some(rect) = parse_x11_geometry(trimmed) {
                Ok(vec![
                    "-f".to_string(),
                    "x11grab".to_string(),
                    "-framerate".to_string(),
                    fps.to_string(),
                    "-draw_mouse".to_string(),
                    "1".to_string(),
                    "-video_size".to_string(),
                    format!("{}x{}", rect.width, rect.height),
                    "-i".to_string(),
                    format_x11grab_input(display, rect.x, rect.y),
                ])
            } else if trimmed.starts_with(':') {
                Ok(vec![
                    "-f".to_string(),
                    "x11grab".to_string(),
                    "-framerate".to_string(),
                    fps.to_string(),
                    "-draw_mouse".to_string(),
                    "1".to_string(),
                    "-i".to_string(),
                    trimmed.to_string(),
                ])
            } else {
                Ok(vec![
                    "-f".to_string(),
                    "x11grab".to_string(),
                    "-framerate".to_string(),
                    fps.to_string(),
                    "-draw_mouse".to_string(),
                    "1".to_string(),
                    "-i".to_string(),
                    format_x11grab_input(display, 0, 0),
                ])
            }
        }
        CaptureTarget::Window { id, .. } => {
            let win_id = id.trim();
            if win_id.is_empty() {
                anyhow::bail!("x11 window capture requires a non-empty X11 window id");
            }
            Ok(vec![
                "-f".to_string(),
                "x11grab".to_string(),
                "-framerate".to_string(),
                fps.to_string(),
                "-draw_mouse".to_string(),
                "1".to_string(),
                "-window_id".to_string(),
                win_id.to_string(),
                "-i".to_string(),
                display.to_string(),
            ])
        }
        CaptureTarget::Region { rect } => {
            validate_region(rect)?;
            Ok(vec![
                "-f".to_string(),
                "x11grab".to_string(),
                "-framerate".to_string(),
                fps.to_string(),
                "-draw_mouse".to_string(),
                "1".to_string(),
                "-video_size".to_string(),
                format!("{}x{}", rect.width, rect.height),
                "-i".to_string(),
                format_x11grab_input(display, rect.x, rect.y),
            ])
        }
    }
}

/// Build a suggested `wf-recorder` CLI invocation for Wayland wlroots sessions.
pub fn wf_recorder_command_hint(target: &CaptureTarget, output_path: &str) -> Vec<String> {
    let mut cmd = vec!["wf-recorder".to_string()];
    match target {
        CaptureTarget::Display { id, .. } if !id.trim().is_empty() => {
            cmd.push("-o".to_string());
            cmd.push(id.trim().to_string());
        }
        CaptureTarget::Region { rect } => {
            cmd.push("-g".to_string());
            cmd.push(format!("{},{} {}x{}", rect.x, rect.y, rect.width, rect.height));
        }
        _ => {}
    }
    cmd.push("-f".to_string());
    cmd.push(output_path.to_string());
    cmd
}

/// Parse an X11 geometry string of the form `WxH+X+Y` or `WxH±X±Y`
/// (supporting both `+-100+0` and `-100+0` negative offset conventions).
pub fn parse_x11_geometry(token: &str) -> Option<RegionRect> {
    let (w_str, rest) = token.split_once('x')?;
    let width = w_str.parse::<u32>().ok()?;
    let sep1 = rest.find(['+', '-'])?;
    let h_str = &rest[..sep1];
    let height = h_str.parse::<u32>().ok()?;
    if width == 0 || height == 0 {
        return None;
    }

    let offsets = &rest[sep1..];
    // Handle `+-X` (xrandr-style signed after `+`), `+X`, or `-X`.
    let x_start = usize::from(offsets.starts_with('+'));
    let after_x_sign = if offsets[x_start..].starts_with('-') {
        x_start + 1
    } else {
        x_start
    };
    let rel_sep2 = offsets[after_x_sign..].find(['+', '-'])?;
    let sep2 = after_x_sign + rel_sep2;
    let x_str = &offsets[x_start..sep2];
    let y_raw = &offsets[sep2..];
    let y_str = if y_raw.starts_with("+-") {
        &y_raw[1..]
    } else if let Some(stripped) = y_raw.strip_prefix('+') {
        stripped
    } else {
        y_raw
    };

    let x = x_str.parse::<i32>().ok()?;
    let y = y_str.parse::<i32>().ok()?;
    Some(RegionRect {
        x,
        y,
        width,
        height,
    })
}

/// Parse connected displays from `xrandr --query` stdout.
pub fn parse_xrandr_output(stdout: &str) -> Vec<DisplayInfo> {
    let mut displays = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        if parts.next() != Some("connected") {
            continue;
        }
        let mut is_primary = false;
        let mut geom: Option<RegionRect> = None;
        for token in parts {
            if token == "primary" {
                is_primary = true;
                continue;
            }
            if let Some(rect) = parse_x11_geometry(token) {
                geom = Some(rect);
                break;
            }
        }
        if let Some(rect) = geom {
            displays.push(DisplayInfo {
                id: format!("{}x{}+{}+{}", rect.width, rect.height, rect.x, rect.y),
                name: name.to_string(),
                width: rect.width,
                height: rect.height,
                x: rect.x,
                y: rect.y,
                is_primary,
            });
        }
    }

    if !displays.is_empty() && !displays.iter().any(|d| d.is_primary) {
        displays[0].is_primary = true;
    }
    displays
}

/// Parse window entries from `wmctrl -l -G -x` stdout.
///
/// Format: `<id> <desktop> <x> <y> <width> <height> <wm_class> <host> <title...>`
pub fn parse_wmctrl_output(stdout: &str) -> Vec<WindowInfo> {
    let mut windows = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 8 {
            continue;
        }
        let id = parts[0];
        if !id.starts_with("0x") {
            continue;
        }
        let desktop = parts[1];
        if desktop == "-1" {
            continue;
        }
        let Ok(x) = parts[2].parse::<i32>() else {
            continue;
        };
        let Ok(y) = parts[3].parse::<i32>() else {
            continue;
        };
        let Ok(width) = parts[4].parse::<u32>() else {
            continue;
        };
        let Ok(height) = parts[5].parse::<u32>() else {
            continue;
        };
        if width == 0 || height == 0 {
            continue;
        }
        let wm_class = parts[6];
        let app = wm_class
            .split_once('.')
            .map(|(_, cls)| cls)
            .unwrap_or(wm_class)
            .to_string();
        let title = if parts.len() > 8 {
            parts[8..].join(" ")
        } else {
            String::new()
        };

        windows.push(WindowInfo {
            id: id.to_string(),
            title,
            app,
            x,
            y,
            width,
            height,
        });
    }
    windows
}

/// Parse `slurp` output (`x,y WxH`) into a [`RegionRect`].
pub fn parse_slurp_output(stdout: &str) -> Option<RegionRect> {
    let line = stdout.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    let (origin, size) = line.split_once(' ')?;
    let (x_str, y_str) = origin.split_once(',')?;
    let (w_str, h_str) = size.split_once('x')?;
    let x = x_str.trim().parse::<i32>().ok()?;
    let y = y_str.trim().parse::<i32>().ok()?;
    let width = w_str.trim().parse::<u32>().ok()?;
    let height = h_str.trim().parse::<u32>().ok()?;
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

#[async_trait]
impl CaptureBackend for LinuxCaptureBackend {
    fn name(&self) -> &'static str {
        match self.server {
            DisplayServer::X11 => "linux-x11grab",
            DisplayServer::Wayland => "linux-wayland",
            DisplayServer::Headless => "linux-headless",
        }
    }

    async fn list_targets(&self) -> Result<TargetInventory> {
        match self.server {
            DisplayServer::X11 => {
                let mut notes = vec![format!(
                    "X11 session detected on DISPLAY={}; using x11grab with xrandr/wmctrl discovery.",
                    self.display
                )];
                let mut displays = Vec::new();
                let mut windows = Vec::new();

                match Command::new("xrandr").arg("--query").output().await {
                    Ok(out) if out.status.success() => {
                        displays = parse_xrandr_output(&String::from_utf8_lossy(&out.stdout));
                    }
                    Ok(out) => {
                        notes.push(format!(
                            "xrandr exited with {}: {}",
                            out.status,
                            String::from_utf8_lossy(&out.stderr).trim()
                        ));
                    }
                    Err(e) => {
                        notes.push(format!("xrandr not available ({e})"));
                    }
                }

                match Command::new("wmctrl")
                    .args(["-l", "-G", "-x"])
                    .output()
                    .await
                {
                    Ok(out) if out.status.success() => {
                        windows = parse_wmctrl_output(&String::from_utf8_lossy(&out.stdout));
                    }
                    Ok(out) => {
                        notes.push(format!(
                            "wmctrl exited with {}: {}",
                            out.status,
                            String::from_utf8_lossy(&out.stderr).trim()
                        ));
                    }
                    Err(e) => {
                        notes.push(format!("wmctrl not available ({e})"));
                    }
                }

                Ok(TargetInventory {
                    os: "linux".to_string(),
                    backend: self.name().to_string(),
                    displays,
                    windows,
                    permissions: PermissionStatus {
                        screen_recording_granted: true,
                        notes: notes.join(" "),
                    },
                })
            }
            DisplayServer::Wayland => Ok(TargetInventory {
                os: "linux".to_string(),
                backend: self.name().to_string(),
                displays: Vec::new(),
                windows: Vec::new(),
                permissions: PermissionStatus {
                    screen_recording_granted: false,
                    notes: WAYLAND_GUIDANCE.to_string(),
                },
            }),
            DisplayServer::Headless => Ok(TargetInventory {
                os: "linux".to_string(),
                backend: self.name().to_string(),
                displays: Vec::new(),
                windows: Vec::new(),
                permissions: PermissionStatus {
                    screen_recording_granted: false,
                    notes: HEADLESS_GUIDANCE.to_string(),
                },
            }),
        }
    }

    fn ffmpeg_input_args(&self, target: &CaptureTarget, fps: u32) -> Result<Vec<String>> {
        if let CaptureTarget::VideoFile { path } = target {
            return video_file_input_args(path);
        }
        match self.server {
            DisplayServer::X11 => build_x11grab_args(&self.display, target, fps),
            DisplayServer::Wayland => {
                let hint = wf_recorder_command_hint(target, "recording.mkv").join(" ");
                anyhow::bail!("{WAYLAND_GUIDANCE} Example: `{hint}`")
            }
            DisplayServer::Headless => {
                anyhow::bail!("{HEADLESS_GUIDANCE}")
            }
        }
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
        match self.server {
            DisplayServer::Wayland => {
                let output = Command::new("slurp")
                    .output()
                    .await
                    .context("failed to run `slurp` (install slurp for Wayland region selection)")?;
                if !output.status.success() {
                    return Ok(None);
                }
                Ok(parse_slurp_output(&String::from_utf8_lossy(&output.stdout)))
            }
            DisplayServer::X11 => {
                let output = Command::new("slop")
                    .args(["-f", "%x,%y %wx%h"])
                    .output()
                    .await
                    .context("failed to run `slop` (install slop for X11 region selection)")?;
                if !output.status.success() {
                    return Ok(None);
                }
                Ok(parse_slurp_output(&String::from_utf8_lossy(&output.stdout)))
            }
            DisplayServer::Headless => {
                anyhow::bail!("{HEADLESS_GUIDANCE}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_display_server_variants() {
        assert_eq!(
            detect_display_server_from_env(Some("wayland"), Some("wayland-0"), Some(":0")),
            DisplayServer::Wayland
        );
        assert_eq!(
            detect_display_server_from_env(Some("x11"), None, Some(":1")),
            DisplayServer::X11
        );
        assert_eq!(
            detect_display_server_from_env(None, None, Some(":0")),
            DisplayServer::X11
        );
        assert_eq!(
            detect_display_server_from_env(None, None, None),
            DisplayServer::Headless
        );
    }

    #[test]
    fn x11grab_args_cover_primary_window_region() {
        let primary = build_x11grab_args(":0", &CaptureTarget::PrimaryDisplay, 20).unwrap();
        assert_eq!(
            primary,
            vec!["-f", "x11grab", "-framerate", "20", "-draw_mouse", "1", "-i", ":0+0,0"]
        );

        let win = build_x11grab_args(
            ":1",
            &CaptureTarget::Window {
                id: "0x04000003".to_string(),
                title: None,
                app: None,
            },
            10,
        )
        .unwrap();
        assert_eq!(
            win,
            vec![
                "-f",
                "x11grab",
                "-framerate",
                "10",
                "-draw_mouse",
                "1",
                "-window_id",
                "0x04000003",
                "-i",
                ":1",
            ]
        );

        let region = build_x11grab_args(
            ":0.0",
            &CaptureTarget::Region {
                rect: RegionRect {
                    x: 100,
                    y: 200,
                    width: 800,
                    height: 600,
                },
            },
            15,
        )
        .unwrap();
        assert_eq!(
            region,
            vec![
                "-f",
                "x11grab",
                "-framerate",
                "15",
                "-draw_mouse",
                "1",
                "-video_size",
                "800x600",
                "-i",
                ":0.0+100,200",
            ]
        );
    }

    #[test]
    fn parse_xrandr_output_handles_primary_and_secondary() {
        let sample = r#"
Screen 0: minimum 320 x 200, current 4480 x 1440, maximum 16384 x 16384
DP-1 connected primary 2560x1440+0+0 (normal left inverted right x axis y axis) 597mm x 336mm
   2560x1440     59.95*+
HDMI-1 connected 1920x1080+2560+0 (normal left inverted right x axis y axis) 527mm x 296mm
DP-2 disconnected (normal left inverted right x axis y axis)
"#;
        let displays = parse_xrandr_output(sample);
        assert_eq!(displays.len(), 2);
        assert_eq!(displays[0].name, "DP-1");
        assert!(displays[0].is_primary);
        assert_eq!(displays[0].width, 2560);
        assert_eq!(displays[0].height, 1440);
        assert_eq!(displays[1].name, "HDMI-1");
        assert!(!displays[1].is_primary);
        assert_eq!(displays[1].x, 2560);
    }

    #[test]
    fn parse_wmctrl_output_parses_class_and_title() {
        let sample = "\
0x04000003  0 100  200  1280 720  Navigator.Firefox    devbox GitHub - Mozilla Firefox
0x02000001 -1 0    0    1920 1080 plasmashell.plasmashell devbox Desktop
0x0600001a  0 0    0    800  600  gnome-terminal-server.Gnome-terminal devbox user@host: ~/frametray
";
        let windows = parse_wmctrl_output(sample);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].id, "0x04000003");
        assert_eq!(windows[0].app, "Firefox");
        assert_eq!(windows[0].title, "GitHub - Mozilla Firefox");
        assert_eq!(windows[0].width, 1280);
        assert_eq!(windows[1].app, "Gnome-terminal");
    }

    #[test]
    fn parse_slurp_output_valid_and_invalid() {
        assert_eq!(
            parse_slurp_output("120,340 800x600\n"),
            Some(RegionRect {
                x: 120,
                y: 340,
                width: 800,
                height: 600,
            })
        );
        assert_eq!(parse_slurp_output(""), None);
        assert_eq!(parse_slurp_output("10,20 0x100"), None);
    }

    #[test]
    fn wayland_backend_returns_guidance_error() {
        let backend = LinuxCaptureBackend::with_server(DisplayServer::Wayland, ":0");
        let err = backend
            .ffmpeg_input_args(&CaptureTarget::PrimaryDisplay, 30)
            .unwrap_err();
        assert!(err.to_string().contains("wf-recorder"));
        assert!(err.to_string().contains("PipeWire"));
    }

    #[test]
    fn wf_recorder_hint_includes_region_geometry() {
        let hint = wf_recorder_command_hint(
            &CaptureTarget::Region {
                rect: RegionRect {
                    x: 10,
                    y: 20,
                    width: 640,
                    height: 360,
                },
            },
            "out.mkv",
        );
        assert_eq!(hint, vec!["wf-recorder", "-g", "10,20 640x360", "-f", "out.mkv"]);
    }

    #[test]
    fn x11grab_preserves_negative_multi_monitor_offsets() {
        let neg_region = build_x11grab_args(
            ":0",
            &CaptureTarget::Region {
                rect: RegionRect {
                    x: -1920,
                    y: -120,
                    width: 800,
                    height: 600,
                },
            },
            15,
        )
        .unwrap();
        assert_eq!(neg_region.last().unwrap(), ":0+-1920,-120");
        assert!(neg_region.windows(2).any(|w| w == ["-video_size", "800x600"]));

        let neg_disp = build_x11grab_args(
            ":0",
            &CaptureTarget::Display {
                id: "1920x1080+-1920+0".to_string(),
                name: Some("HDMI-2".to_string()),
            },
            30,
        )
        .unwrap();
        assert_eq!(neg_disp.last().unwrap(), ":0+-1920,0");
        assert!(neg_disp.windows(2).any(|w| w == ["-video_size", "1920x1080"]));

        let standard_neg_disp = build_x11grab_args(
            ":0",
            &CaptureTarget::Display {
                id: "1920x1080-1920-1080".to_string(),
                name: Some("DP-2".to_string()),
            },
            30,
        )
        .unwrap();
        assert_eq!(standard_neg_disp.last().unwrap(), ":0+-1920,-1080");
    }

    #[test]
    fn parse_x11_geometry_handles_signed_conventions() {
        assert_eq!(
            parse_x11_geometry("1920x1080+-1920+0"),
            Some(RegionRect {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
            })
        );
        assert_eq!(
            parse_x11_geometry("1920x1080-1920+0"),
            Some(RegionRect {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
            })
        );
        assert_eq!(
            parse_x11_geometry("1280x720+0-720"),
            Some(RegionRect {
                x: 0,
                y: -720,
                width: 1280,
                height: 720,
            })
        );
        assert_eq!(
            parse_x11_geometry("1280x720-1280-720"),
            Some(RegionRect {
                x: -1280,
                y: -720,
                width: 1280,
                height: 720,
            })
        );
        assert_eq!(parse_x11_geometry("0x720+0+0"), None);
    }

    #[test]
    fn normalize_x11_virtual_rect_shifts_negative_origins_into_root_space() {
        let displays = vec![
            DisplayInfo {
                id: "1920x1080+-1920+0".to_string(),
                name: "DP-2".to_string(),
                width: 1920,
                height: 1080,
                x: -1920,
                y: 0,
                is_primary: false,
            },
            DisplayInfo {
                id: "2560x1440+0+0".to_string(),
                name: "DP-1".to_string(),
                width: 2560,
                height: 1440,
                x: 0,
                y: 0,
                is_primary: true,
            },
        ];
        let rect = RegionRect {
            x: -1820,
            y: 100,
            width: 800,
            height: 600,
        };
        assert_eq!(
            normalize_x11_virtual_rect(&rect, &displays),
            RegionRect {
                x: 100,
                y: 100,
                width: 800,
                height: 600,
            }
        );
    }
}
