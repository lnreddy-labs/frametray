use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;

use crate::models::{CaptureTarget, RegionRect};

use super::{
    capture_jpeg_with_ffmpeg, validate_region, video_file_input_args, CaptureBackend,
    DisplayInfo, PermissionStatus, TargetInventory, WindowInfo,
};

/// Operator note about per-monitor DPI scaling on Windows.
pub const DPI_AWARENESS_NOTE: &str = "On high-DPI Windows displays, physical pixel coordinates \
may differ from logical coordinates unless the process enables Per-Monitor DPI Awareness v2 \
(SetProcessDpiAwarenessContext). PowerShell Screen bounds reflect logical pixels unless DPI-aware.";

/// Windows screen-capture backend using FFmpeg `gdigrab` (default) or `ddagrab` (Desktop Duplication).
#[derive(Debug, Clone, Default)]
pub struct WindowsCaptureBackend {
    prefer_ddagrab: bool,
}

impl WindowsCaptureBackend {
    pub fn new() -> Self {
        Self {
            prefer_ddagrab: false,
        }
    }

    pub fn with_ddagrab(prefer_ddagrab: bool) -> Self {
        Self { prefer_ddagrab }
    }

    pub fn prefers_ddagrab(&self) -> bool {
        self.prefer_ddagrab
    }
}

/// Build FFmpeg `gdigrab` input arguments for Windows capture targets.
pub fn build_gdigrab_args(target: &CaptureTarget, fps: u32) -> Result<Vec<String>> {
    let fps = fps.max(1);
    match target {
        CaptureTarget::VideoFile { path } => video_file_input_args(path),
        CaptureTarget::PrimaryDisplay => Ok(vec![
            "-f".to_string(),
            "gdigrab".to_string(),
            "-framerate".to_string(),
            fps.to_string(),
            "-draw_mouse".to_string(),
            "1".to_string(),
            "-i".to_string(),
            "desktop".to_string(),
        ]),
        CaptureTarget::Display { id, .. } => {
            let mut args = vec![
                "-f".to_string(),
                "gdigrab".to_string(),
                "-framerate".to_string(),
                fps.to_string(),
                "-draw_mouse".to_string(),
                "1".to_string(),
            ];
            if let Some(rect) = parse_bounds_hint(id) {
                args.extend([
                    "-offset_x".to_string(),
                    rect.x.to_string(),
                    "-offset_y".to_string(),
                    rect.y.to_string(),
                    "-video_size".to_string(),
                    format!("{}x{}", rect.width, rect.height),
                ]);
            }
            args.extend(["-i".to_string(), "desktop".to_string()]);
            Ok(args)
        }
        CaptureTarget::Window { id, title, .. } => {
            let input_spec = if let Some(t) = title.as_deref().filter(|s| !s.trim().is_empty()) {
                format!("title={}", t.trim())
            } else if id.trim().starts_with("0x")
                || (!id.trim().is_empty() && id.trim().chars().all(|c| c.is_ascii_digit()))
            {
                format!("hwnd={}", id.trim())
            } else if !id.trim().is_empty() {
                format!("title={}", id.trim())
            } else {
                anyhow::bail!("windows window capture requires a window title or hwnd id");
            };
            Ok(vec![
                "-f".to_string(),
                "gdigrab".to_string(),
                "-framerate".to_string(),
                fps.to_string(),
                "-draw_mouse".to_string(),
                "1".to_string(),
                "-i".to_string(),
                input_spec,
            ])
        }
        CaptureTarget::Region { rect } => {
            validate_region(rect)?;
            Ok(vec![
                "-f".to_string(),
                "gdigrab".to_string(),
                "-framerate".to_string(),
                fps.to_string(),
                "-draw_mouse".to_string(),
                "1".to_string(),
                "-offset_x".to_string(),
                rect.x.to_string(),
                "-offset_y".to_string(),
                rect.y.to_string(),
                "-video_size".to_string(),
                format!("{}x{}", rect.width, rect.height),
                "-i".to_string(),
                "desktop".to_string(),
            ])
        }
    }
}

/// Build FFmpeg `ddagrab` (DXGI Desktop Duplication via `lavfi`) input arguments.
///
/// Falls back to `gdigrab` for per-window captures because `ddagrab` operates on DXGI outputs.
pub fn build_ddagrab_args(target: &CaptureTarget, fps: u32) -> Result<Vec<String>> {
    let fps = fps.max(1);
    match target {
        CaptureTarget::VideoFile { path } => video_file_input_args(path),
        CaptureTarget::PrimaryDisplay => Ok(vec![
            "-f".to_string(),
            "lavfi".to_string(),
            "-i".to_string(),
            format!("ddagrab=output_idx=0:framerate={fps}:draw_mouse=1"),
        ]),
        CaptureTarget::Display { id, .. } => {
            let output_idx = id.trim().parse::<u32>().unwrap_or(0);
            Ok(vec![
                "-f".to_string(),
                "lavfi".to_string(),
                "-i".to_string(),
                format!("ddagrab=output_idx={output_idx}:framerate={fps}:draw_mouse=1"),
            ])
        }
        CaptureTarget::Region { rect } => {
            validate_region(rect)?;
            Ok(vec![
                "-f".to_string(),
                "lavfi".to_string(),
                "-i".to_string(),
                format!(
                    "ddagrab=output_idx=0:framerate={fps}:draw_mouse=1:offset_x={}:offset_y={}:video_size={}x{}",
                    rect.x.max(0),
                    rect.y.max(0),
                    rect.width,
                    rect.height
                ),
            ])
        }
        CaptureTarget::Window { .. } => build_gdigrab_args(target, fps),
    }
}

/// Parse an optional `x,y,w,h` display bounds hint encoded in a display id string.
fn parse_bounds_hint(id: &str) -> Option<RegionRect> {
    let parts: Vec<&str> = id.split(',').map(str::trim).collect();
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

#[derive(Debug, Deserialize)]
struct PsScreen {
    #[serde(alias = "DeviceName")]
    device_name: Option<String>,
    #[serde(alias = "Primary", default)]
    primary: bool,
    #[serde(alias = "X", default)]
    x: i32,
    #[serde(alias = "Y", default)]
    y: i32,
    #[serde(alias = "Width", default)]
    width: u32,
    #[serde(alias = "Height", default)]
    height: u32,
}

#[derive(Debug, Deserialize)]
struct PsWindow {
    #[serde(alias = "Id")]
    id: Option<serde_json::Value>,
    #[serde(alias = "MainWindowHandle")]
    handle: Option<serde_json::Value>,
    #[serde(alias = "ProcessName", default)]
    process_name: String,
    #[serde(alias = "MainWindowTitle", default)]
    title: String,
}

/// Parse PowerShell JSON output describing `System.Windows.Forms.Screen.AllScreens`.
/// Accepts either a JSON array or a single JSON object (PowerShell collapses 1-element arrays).
pub fn parse_powershell_screens_json(json: &str) -> Vec<DisplayInfo> {
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let items: Vec<PsScreen> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed).unwrap_or_default()
    } else {
        serde_json::from_str::<PsScreen>(trimmed)
            .map(|s| vec![s])
            .unwrap_or_default()
    };

    let mut displays: Vec<DisplayInfo> = items
        .into_iter()
        .enumerate()
        .filter(|(_, s)| s.width > 0 && s.height > 0)
        .map(|(idx, s)| {
            let name = s
                .device_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| format!("DISPLAY{}", idx + 1));
            DisplayInfo {
                id: format!("{},{},{},{}", s.x, s.y, s.width, s.height),
                name,
                width: s.width,
                height: s.height,
                x: s.x,
                y: s.y,
                is_primary: s.primary,
            }
        })
        .collect();

    if !displays.is_empty() && !displays.iter().any(|d| d.is_primary) {
        displays[0].is_primary = true;
    }
    displays
}

/// Parse PowerShell JSON output listing top-level processes with non-empty window titles.
/// Accepts either a JSON array or a single JSON object.
pub fn parse_powershell_windows_json(json: &str) -> Vec<WindowInfo> {
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let items: Vec<PsWindow> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed).unwrap_or_default()
    } else {
        serde_json::from_str::<PsWindow>(trimmed)
            .map(|w| vec![w])
            .unwrap_or_default()
    };

    items
        .into_iter()
        .filter(|w| !w.title.trim().is_empty())
        .map(|w| {
            let raw_id = w
                .handle
                .or(w.id)
                .map(|v| match v {
                    serde_json::Value::Number(n) => n.to_string(),
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                })
                .unwrap_or_default();
            WindowInfo {
                id: raw_id,
                title: w.title.trim().to_string(),
                app: w.process_name.trim().to_string(),
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }
        })
        .collect()
}

#[async_trait]
impl CaptureBackend for WindowsCaptureBackend {
    fn name(&self) -> &'static str {
        if self.prefer_ddagrab {
            "windows-ddagrab"
        } else {
            "windows-gdigrab"
        }
    }

    async fn list_targets(&self) -> Result<TargetInventory> {
        #[cfg(target_os = "windows")]
        {
            use tokio::process::Command;

            let mut notes = vec![DPI_AWARENESS_NOTE.to_string()];
            let mut displays = Vec::new();
            let mut windows = Vec::new();

            let screen_script = "Add-Type -AssemblyName System.Windows.Forms; \
                [System.Windows.Forms.Screen]::AllScreens | ForEach-Object { \
                  [PSCustomObject]@{ DeviceName=$_.DeviceName; Primary=$_.Primary; \
                    X=$_.Bounds.X; Y=$_.Bounds.Y; Width=$_.Bounds.Width; Height=$_.Bounds.Height } \
                } | ConvertTo-Json -Compress";
            match Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", screen_script])
                .output()
                .await
            {
                Ok(out) if out.status.success() => {
                    displays = parse_powershell_screens_json(&String::from_utf8_lossy(&out.stdout));
                }
                Ok(out) => {
                    notes.push(format!(
                        "PowerShell display probe failed ({}): {}",
                        out.status,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                Err(e) => {
                    notes.push(format!("PowerShell display probe unavailable: {e}"));
                }
            }

            let win_script = "Get-Process | Where-Object { $_.MainWindowTitle -ne '' } | \
                Select-Object Id,MainWindowHandle,ProcessName,MainWindowTitle | \
                ConvertTo-Json -Compress";
            match Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", win_script])
                .output()
                .await
            {
                Ok(out) if out.status.success() => {
                    windows = parse_powershell_windows_json(&String::from_utf8_lossy(&out.stdout));
                }
                Ok(out) => {
                    notes.push(format!(
                        "PowerShell window probe failed ({}): {}",
                        out.status,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                Err(e) => {
                    notes.push(format!("PowerShell window probe unavailable: {e}"));
                }
            }

            Ok(TargetInventory {
                os: "windows".to_string(),
                backend: self.name().to_string(),
                displays,
                windows,
                permissions: PermissionStatus {
                    screen_recording_granted: true,
                    notes: notes.join(" "),
                },
            })
        }

        #[cfg(not(target_os = "windows"))]
        {
            Ok(TargetInventory {
                os: std::env::consts::OS.to_string(),
                backend: self.name().to_string(),
                displays: Vec::new(),
                windows: Vec::new(),
                permissions: PermissionStatus {
                    screen_recording_granted: false,
                    notes: format!(
                        "Windows target probing (PowerShell/Win32) is only available on Windows hosts. {DPI_AWARENESS_NOTE}"
                    ),
                },
            })
        }
    }

    fn ffmpeg_input_args(&self, target: &CaptureTarget, fps: u32) -> Result<Vec<String>> {
        if self.prefer_ddagrab {
            build_ddagrab_args(target, fps)
        } else {
            build_gdigrab_args(target, fps)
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
        anyhow::bail!(
            "interactive region selection is not implemented on Windows without a native overlay helper; pass explicit region coordinates"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdigrab_primary_display_args() {
        let args = build_gdigrab_args(&CaptureTarget::PrimaryDisplay, 30).unwrap();
        assert_eq!(
            args,
            vec!["-f", "gdigrab", "-framerate", "30", "-draw_mouse", "1", "-i", "desktop"]
        );
    }

    #[test]
    fn gdigrab_region_args() {
        let args = build_gdigrab_args(
            &CaptureTarget::Region {
                rect: RegionRect {
                    x: 100,
                    y: 50,
                    width: 1280,
                    height: 720,
                },
            },
            15,
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "-f",
                "gdigrab",
                "-framerate",
                "15",
                "-draw_mouse",
                "1",
                "-offset_x",
                "100",
                "-offset_y",
                "50",
                "-video_size",
                "1280x720",
                "-i",
                "desktop",
            ]
        );
    }

    #[test]
    fn gdigrab_window_prefers_title_then_hwnd() {
        let by_title = build_gdigrab_args(
            &CaptureTarget::Window {
                id: "1234".to_string(),
                title: Some("Visual Studio Code".to_string()),
                app: None,
            },
            10,
        )
        .unwrap();
        assert_eq!(by_title.last().unwrap(), "title=Visual Studio Code");

        let by_hwnd = build_gdigrab_args(
            &CaptureTarget::Window {
                id: "0x000A1234".to_string(),
                title: None,
                app: None,
            },
            10,
        )
        .unwrap();
        assert_eq!(by_hwnd.last().unwrap(), "hwnd=0x000A1234");
    }

    #[test]
    fn ddagrab_args_and_window_fallback() {
        let primary = build_ddagrab_args(&CaptureTarget::PrimaryDisplay, 60).unwrap();
        assert_eq!(
            primary,
            vec!["-f", "lavfi", "-i", "ddagrab=output_idx=0:framerate=60:draw_mouse=1"]
        );

        let disp = build_ddagrab_args(
            &CaptureTarget::Display {
                id: "1".to_string(),
                name: None,
            },
            24,
        )
        .unwrap();
        assert_eq!(
            disp[3],
            "ddagrab=output_idx=1:framerate=24:draw_mouse=1"
        );

        let win = build_ddagrab_args(
            &CaptureTarget::Window {
                id: "42".to_string(),
                title: Some("Terminal".to_string()),
                app: None,
            },
            15,
        )
        .unwrap();
        assert_eq!(win[1], "gdigrab");
    }

    #[test]
    fn parse_ps_screens_single_and_array() {
        let single = r#"{"DeviceName":"\\\\.\\DISPLAY1","Primary":true,"X":0,"Y":0,"Width":2560,"Height":1440}"#;
        let parsed = parse_powershell_screens_json(single);
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].is_primary);
        assert_eq!(parsed[0].width, 2560);
        assert_eq!(parsed[0].id, "0,0,2560,1440");

        let array = r#"[
            {"DeviceName":"DISPLAY1","Primary":true,"X":0,"Y":0,"Width":1920,"Height":1080},
            {"DeviceName":"DISPLAY2","Primary":false,"X":1920,"Y":0,"Width":1280,"Height":720}
        ]"#;
        let parsed = parse_powershell_screens_json(array);
        assert_eq!(parsed.len(), 2);
        assert!(!parsed[1].is_primary);
        assert_eq!(parsed[1].x, 1920);
    }

    #[test]
    fn parse_ps_windows_filters_empty_titles() {
        let json = r#"[
            {"Id":100,"MainWindowHandle":65536,"ProcessName":"code","MainWindowTitle":"frametray - VS Code"},
            {"Id":200,"MainWindowHandle":0,"ProcessName":"svchost","MainWindowTitle":""}
        ]"#;
        let wins = parse_powershell_windows_json(json);
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].id, "65536");
        assert_eq!(wins[0].app, "code");
        assert_eq!(wins[0].title, "frametray - VS Code");
    }
}
