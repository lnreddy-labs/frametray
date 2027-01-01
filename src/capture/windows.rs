use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::models::{CaptureTarget, RegionRect};

use super::{
    capture_jpeg_with_ffmpeg, validate_region, video_file_input_args, CaptureBackend,
    DisplayInfo, PermissionStatus, TargetInventory, WindowInfo,
};

/// Operator note about per-monitor DPI scaling on Windows.
pub const DPI_AWARENESS_NOTE: &str = "Windows target discovery enables Per-Monitor DPI Awareness v2 \
(SetProcessDpiAwarenessContext(-4), fallback SetProcessDPIAware) so Screen.AllScreens and \
DwmGetWindowAttribute/GetWindowRect report true physical pixel coordinates alongside per-monitor DPI scale.";

/// PowerShell display probe enabling Per-Monitor DPI Awareness v2 before querying
/// `System.Windows.Forms.Screen.AllScreens` and per-monitor DPI via `GetDpiForMonitor`.
pub const WINDOWS_SCREEN_PROBE_SCRIPT: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class FrameTrayDpiScreen {
    [StructLayout(LayoutKind.Sequential)]
    public struct POINT { public int X; public int Y; }

    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool SetProcessDpiAwarenessContext(IntPtr dpiContext);

    [DllImport("user32.dll")]
    public static extern bool SetProcessDPIAware();

    [DllImport("user32.dll")]
    public static extern IntPtr MonitorFromPoint(POINT pt, uint dwFlags);

    [DllImport("shcore.dll")]
    public static extern int GetDpiForMonitor(IntPtr hmonitor, int dpiType, out uint dpiX, out uint dpiY);

    public static void EnableDpiAwareness() {
        try {
            if (!SetProcessDpiAwarenessContext((IntPtr)(-4))) {
                SetProcessDPIAware();
            }
        } catch {
            try { SetProcessDPIAware(); } catch { }
        }
    }

    public static uint[] GetMonitorDpi(int x, int y) {
        uint dx = 96, dy = 96;
        try {
            POINT pt = new POINT { X = x, Y = y };
            IntPtr hmon = MonitorFromPoint(pt, 2); // MONITOR_DEFAULTTONEAREST
            if (hmon != IntPtr.Zero) {
                uint ox, oy;
                if (GetDpiForMonitor(hmon, 0, out ox, out oy) == 0 && ox > 0 && oy > 0) {
                    dx = ox;
                    dy = oy;
                }
            }
        } catch { }
        return new uint[] { dx, dy };
    }
}
"@
[FrameTrayDpiScreen]::EnableDpiAwareness()
[System.Windows.Forms.Screen]::AllScreens | ForEach-Object {
    $cx = $_.Bounds.X + [int]($_.Bounds.Width / 2)
    $cy = $_.Bounds.Y + [int]($_.Bounds.Height / 2)
    $dpi = [FrameTrayDpiScreen]::GetMonitorDpi($cx, $cy)
    $scale = [Math]::Round($dpi[0] / 96.0, 4)
    [PSCustomObject]@{
        DeviceName = $_.DeviceName
        Primary    = $_.Primary
        X          = $_.Bounds.X
        Y          = $_.Bounds.Y
        Width      = $_.Bounds.Width
        Height     = $_.Bounds.Height
        DpiX       = $dpi[0]
        DpiY       = $dpi[1]
        DpiScale   = $scale
    }
} | ConvertTo-Json -Compress
"#;

/// PowerShell window probe enabling Per-Monitor DPI Awareness v2 and querying true window bounds
/// via `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)` with `GetWindowRect` fallback.
pub const WINDOWS_WINDOW_PROBE_SCRIPT: &str = r#"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class FrameTrayWinBounds {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }

    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool SetProcessDpiAwarenessContext(IntPtr dpiContext);

    [DllImport("user32.dll")]
    public static extern bool SetProcessDPIAware();

    [DllImport("dwmapi.dll")]
    public static extern int DwmGetWindowAttribute(IntPtr hwnd, int dwAttribute, out RECT pvAttribute, int cbAttribute);

    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);

    public static void EnableDpiAwareness() {
        try {
            if (!SetProcessDpiAwarenessContext((IntPtr)(-4))) {
                SetProcessDPIAware();
            }
        } catch {
            try { SetProcessDPIAware(); } catch { }
        }
    }

    public static int[] GetBounds(IntPtr hwnd) {
        RECT r = new RECT();
        if (hwnd == IntPtr.Zero) return new int[] { 0, 0, 0, 0 };
        bool ok = false;
        try {
            // DWMWA_EXTENDED_FRAME_BOUNDS = 9
            if (DwmGetWindowAttribute(hwnd, 9, out r, Marshal.SizeOf(typeof(RECT))) == 0) {
                ok = (r.Right > r.Left && r.Bottom > r.Top);
            }
        } catch { }
        if (!ok) {
            try { ok = GetWindowRect(hwnd, out r); } catch { }
        }
        if (!ok) return new int[] { 0, 0, 0, 0 };
        int w = Math.Max(0, r.Right - r.Left);
        int h = Math.Max(0, r.Bottom - r.Top);
        return new int[] { r.Left, r.Top, w, h };
    }
}
"@
[FrameTrayWinBounds]::EnableDpiAwareness()
Get-Process | Where-Object { $_.MainWindowTitle -ne '' -and $_.MainWindowHandle -ne 0 } | ForEach-Object {
    $b = [FrameTrayWinBounds]::GetBounds($_.MainWindowHandle)
    [PSCustomObject]@{
        Id               = $_.Id
        MainWindowHandle = $_.MainWindowHandle.ToInt64()
        ProcessName      = $_.ProcessName
        MainWindowTitle  = $_.MainWindowTitle
        X                = $b[0]
        Y                = $b[1]
        Width            = $b[2]
        Height           = $b[3]
    }
} | ConvertTo-Json -Compress
"#;

/// Enriched Windows display metadata preserving [`DisplayInfo`] compatibility while
/// exposing per-monitor physical DPI scale factors (`1.0`, `1.25`, `1.5`, `2.0`, etc.).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowsDisplayInfo {
    pub display: DisplayInfo,
    pub dpi_x: u32,
    pub dpi_y: u32,
    pub dpi_scale: f32,
}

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

/// Map a virtual-desktop [`RegionRect`] onto the owning DXGI monitor (`output_idx`) and
/// output-local non-negative [`RegionRect`] suitable for FFmpeg `ddagrab`.
///
/// Secondary monitors positioned left of or above the primary display have negative
/// virtual-desktop coordinates (`x < 0` or `y < 0`). Rather than corrupting them with
/// `rect.x.max(0)` on `output_idx=0`, this helper locates the display with the greatest
/// overlap (breaking ties by whether the region's center lies inside the monitor) and
/// translates the region into that monitor's local `[0..width, 0..height]` pixel space.
pub fn map_region_to_ddagrab_output(
    rect: &RegionRect,
    displays: &[DisplayInfo],
) -> (u32, RegionRect) {
    let rx1 = i64::from(rect.x);
    let ry1 = i64::from(rect.y);
    let rx2 = rx1 + i64::from(rect.width);
    let ry2 = ry1 + i64::from(rect.height);
    let cx = rx1 + i64::from(rect.width) / 2;
    let cy = ry1 + i64::from(rect.height) / 2;

    let mut best: Option<(usize, i64, bool, i64, i64, i64, i64)> = None;

    for (idx, d) in displays.iter().enumerate() {
        if d.width == 0 || d.height == 0 {
            continue;
        }
        let dx1 = i64::from(d.x);
        let dy1 = i64::from(d.y);
        let dx2 = dx1 + i64::from(d.width);
        let dy2 = dy1 + i64::from(d.height);

        let ix1 = rx1.max(dx1);
        let iy1 = ry1.max(dy1);
        let ix2 = rx2.min(dx2);
        let iy2 = ry2.min(dy2);
        if ix2 <= ix1 || iy2 <= iy1 {
            continue;
        }

        let area = (ix2 - ix1) * (iy2 - iy1);
        let contains_center = cx >= dx1 && cx < dx2 && cy >= dy1 && cy < dy2;

        let replace = match best {
            None => true,
            Some((_, best_area, best_center, _, _, _, _)) => {
                (area > best_area) || (area == best_area && contains_center && !best_center)
            }
        };
        if replace {
            best = Some((idx, area, contains_center, ix1, iy1, ix2, iy2));
        }
    }

    if let Some((idx, _, _, ix1, iy1, ix2, iy2)) = best {
        let disp = &displays[idx];
        let local_x = (ix1 - i64::from(disp.x)).max(0) as i32;
        let local_y = (iy1 - i64::from(disp.y)).max(0) as i32;
        let local_w = (ix2 - ix1).max(1) as u32;
        let local_h = (iy2 - iy1).max(1) as u32;
        (
            idx as u32,
            RegionRect {
                x: local_x,
                y: local_y,
                width: local_w,
                height: local_h,
            },
        )
    } else {
        (
            0,
            RegionRect {
                x: rect.x.max(0),
                y: rect.y.max(0),
                width: rect.width,
                height: rect.height,
            },
        )
    }
}

/// Build FFmpeg `ddagrab` (DXGI Desktop Duplication via `lavfi`) input arguments using
/// known [`DisplayInfo`] monitor bounds so regions on secondary / negative-origin monitors
/// map to their true DXGI `output_idx` and output-local non-negative offsets.
///
/// Falls back to `gdigrab` for per-window captures (since `ddagrab` operates on DXGI outputs)
/// and for negative virtual-desktop region coordinates when no matching display bounds are known.
pub fn build_ddagrab_args_with_displays(
    target: &CaptureTarget,
    fps: u32,
    displays: &[DisplayInfo],
) -> Result<Vec<String>> {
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
            let trimmed = id.trim();
            let output_idx = trimmed
                .parse::<u32>()
                .ok()
                .or_else(|| {
                    displays
                        .iter()
                        .position(|d| d.id == trimmed || d.name.eq_ignore_ascii_case(trimmed))
                        .map(|i| i as u32)
                })
                .unwrap_or(0);
            Ok(vec![
                "-f".to_string(),
                "lavfi".to_string(),
                "-i".to_string(),
                format!("ddagrab=output_idx={output_idx}:framerate={fps}:draw_mouse=1"),
            ])
        }
        CaptureTarget::Region { rect } => {
            validate_region(rect)?;
            let has_overlap = displays.iter().any(|d| {
                if d.width == 0 || d.height == 0 {
                    return false;
                }
                let rx1 = i64::from(rect.x);
                let ry1 = i64::from(rect.y);
                let rx2 = rx1 + i64::from(rect.width);
                let ry2 = ry1 + i64::from(rect.height);
                let dx1 = i64::from(d.x);
                let dy1 = i64::from(d.y);
                let dx2 = dx1 + i64::from(d.width);
                let dy2 = dy1 + i64::from(d.height);
                rx1.max(dx1) < rx2.min(dx2) && ry1.max(dy1) < ry2.min(dy2)
            });

            if has_overlap {
                let (output_idx, local) = map_region_to_ddagrab_output(rect, displays);
                Ok(vec![
                    "-f".to_string(),
                    "lavfi".to_string(),
                    "-i".to_string(),
                    format!(
                        "ddagrab=output_idx={output_idx}:framerate={fps}:draw_mouse=1:offset_x={}:offset_y={}:video_size={}x{}",
                        local.x, local.y, local.width, local.height
                    ),
                ])
            } else if rect.x < 0 || rect.y < 0 {
                // Without display topology to resolve a negative-origin monitor to a DXGI
                // output_idx, fall back to `gdigrab` which natively honors signed virtual-desktop
                // `-offset_x`/`-offset_y` instead of corrupting them with `.max(0)`.
                build_gdigrab_args(target, fps)
            } else {
                Ok(vec![
                    "-f".to_string(),
                    "lavfi".to_string(),
                    "-i".to_string(),
                    format!(
                        "ddagrab=output_idx=0:framerate={fps}:draw_mouse=1:offset_x={}:offset_y={}:video_size={}x{}",
                        rect.x, rect.y, rect.width, rect.height
                    ),
                ])
            }
        }
        CaptureTarget::Window { .. } => build_gdigrab_args(target, fps),
    }
}

/// Build FFmpeg `ddagrab` (DXGI Desktop Duplication via `lavfi`) input arguments.
///
/// Falls back to `gdigrab` for per-window captures and for negative virtual-desktop
/// region offsets when display topology is not provided (use [`build_ddagrab_args_with_displays`]
/// or [`map_region_to_ddagrab_output`] when monitor metadata is available).
pub fn build_ddagrab_args(target: &CaptureTarget, fps: u32) -> Result<Vec<String>> {
    build_ddagrab_args_with_displays(target, fps, &[])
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
    #[serde(alias = "DpiX", default)]
    dpi_x: Option<u32>,
    #[serde(alias = "DpiY", default)]
    dpi_y: Option<u32>,
    #[serde(alias = "DpiScale", default)]
    dpi_scale: Option<f32>,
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
    #[serde(alias = "X", default)]
    x: i32,
    #[serde(alias = "Y", default)]
    y: i32,
    #[serde(alias = "Width", default)]
    width: i32,
    #[serde(alias = "Height", default)]
    height: i32,
}

/// Parse PowerShell JSON output describing `System.Windows.Forms.Screen.AllScreens`
/// together with optional per-monitor DPI scale factors (`DpiScale`, `DpiX`, `DpiY`).
/// Accepts either a JSON array or a single JSON object (PowerShell collapses 1-element arrays).
pub fn parse_powershell_screens_detailed_json(json: &str) -> Vec<WindowsDisplayInfo> {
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

    let mut displays: Vec<WindowsDisplayInfo> = items
        .into_iter()
        .enumerate()
        .filter(|(_, s)| s.width > 0 && s.height > 0)
        .map(|(idx, s)| {
            let name = s
                .device_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| format!("DISPLAY{}", idx + 1));
            let dpi_scale = s
                .dpi_scale
                .filter(|v| v.is_finite() && *v > 0.0)
                .or_else(|| s.dpi_x.filter(|&dx| dx > 0).map(|dx| dx as f32 / 96.0))
                .unwrap_or(1.0);
            let dpi_x = s
                .dpi_x
                .filter(|&v| v > 0)
                .unwrap_or_else(|| (dpi_scale * 96.0).round() as u32);
            let dpi_y = s.dpi_y.filter(|&v| v > 0).unwrap_or(dpi_x);
            WindowsDisplayInfo {
                display: DisplayInfo {
                    id: format!("{},{},{},{}", s.x, s.y, s.width, s.height),
                    name,
                    width: s.width,
                    height: s.height,
                    x: s.x,
                    y: s.y,
                    is_primary: s.primary,
                },
                dpi_x,
                dpi_y,
                dpi_scale,
            }
        })
        .collect();

    if !displays.is_empty() && !displays.iter().any(|d| d.display.is_primary) {
        displays[0].display.is_primary = true;
    }
    displays
}

/// Parse PowerShell JSON output describing `System.Windows.Forms.Screen.AllScreens`.
/// Accepts either a JSON array or a single JSON object (PowerShell collapses 1-element arrays).
pub fn parse_powershell_screens_json(json: &str) -> Vec<DisplayInfo> {
    parse_powershell_screens_detailed_json(json)
        .into_iter()
        .map(|d| d.display)
        .collect()
}

/// Parse PowerShell JSON output listing top-level processes with non-empty window titles
/// and optional physical window bounds (`X`, `Y`, `Width`, `Height`, defaulting to `0`).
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
                x: w.x,
                y: w.y,
                width: w.width.max(0) as u32,
                height: w.height.max(0) as u32,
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

            match Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    WINDOWS_SCREEN_PROBE_SCRIPT,
                ])
                .output()
                .await
            {
                Ok(out) if out.status.success() => {
                    let detailed = parse_powershell_screens_detailed_json(&String::from_utf8_lossy(
                        &out.stdout,
                    ));
                    if !detailed.is_empty() {
                        let summary: Vec<String> = detailed
                            .iter()
                            .map(|d| format!("{} ({:.2}x)", d.display.name, d.dpi_scale))
                            .collect();
                        notes.push(format!("Detected display DPI scales: {}.", summary.join(", ")));
                    }
                    displays = detailed.into_iter().map(|d| d.display).collect();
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

            match Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    WINDOWS_WINDOW_PROBE_SCRIPT,
                ])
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
    fn ddagrab_maps_negative_multi_monitor_regions_to_owning_output() {
        let displays = vec![
            DisplayInfo {
                id: "0,0,2560,1440".to_string(),
                name: r"\\.\DISPLAY1".to_string(),
                width: 2560,
                height: 1440,
                x: 0,
                y: 0,
                is_primary: true,
            },
            DisplayInfo {
                id: "-1920,0,1920,1080".to_string(),
                name: r"\\.\DISPLAY2".to_string(),
                width: 1920,
                height: 1080,
                x: -1920,
                y: 0,
                is_primary: false,
            },
            DisplayInfo {
                id: "0,-1080,1920,1080".to_string(),
                name: r"\\.\DISPLAY3".to_string(),
                width: 1920,
                height: 1080,
                x: 0,
                y: -1080,
                is_primary: false,
            },
        ];

        // Region on left secondary monitor (negative X)
        let left_rect = RegionRect {
            x: -1820,
            y: 120,
            width: 800,
            height: 600,
        };
        let (out_idx, local) = map_region_to_ddagrab_output(&left_rect, &displays);
        assert_eq!(out_idx, 1);
        assert_eq!(
            local,
            RegionRect {
                x: 100,
                y: 120,
                width: 800,
                height: 600,
            }
        );

        let args = build_ddagrab_args_with_displays(
            &CaptureTarget::Region { rect: left_rect },
            30,
            &displays,
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "-f",
                "lavfi",
                "-i",
                "ddagrab=output_idx=1:framerate=30:draw_mouse=1:offset_x=100:offset_y=120:video_size=800x600"
            ]
        );

        // Region on top secondary monitor (negative Y)
        let top_rect = RegionRect {
            x: 200,
            y: -900,
            width: 640,
            height: 480,
        };
        let (out_idx_top, local_top) = map_region_to_ddagrab_output(&top_rect, &displays);
        assert_eq!(out_idx_top, 2);
        assert_eq!(
            local_top,
            RegionRect {
                x: 200,
                y: 180,
                width: 640,
                height: 480,
            }
        );

        // Region straddling left monitor and primary monitor (majority on primary)
        let straddle = RegionRect {
            x: -100,
            y: 100,
            width: 500,
            height: 400,
        };
        let (out_idx_s, local_s) = map_region_to_ddagrab_output(&straddle, &displays);
        assert_eq!(out_idx_s, 0);
        assert_eq!(
            local_s,
            RegionRect {
                x: 0,
                y: 100,
                width: 400,
                height: 400,
            }
        );
    }

    #[test]
    fn ddagrab_without_displays_falls_back_to_gdigrab_for_negative_region() {
        let neg_rect = RegionRect {
            x: -1200,
            y: 80,
            width: 640,
            height: 360,
        };
        let args = build_ddagrab_args(&CaptureTarget::Region { rect: neg_rect }, 15).unwrap();
        assert_eq!(args[1], "gdigrab");
        assert!(args.windows(2).any(|w| w == ["-offset_x", "-1200"]));
        assert!(args.windows(2).any(|w| w == ["-offset_y", "80"]));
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
    fn parse_ps_screens_detailed_extracts_per_monitor_dpi_scale() {
        let json = r#"[
            {"DeviceName":"\\\\.\\DISPLAY1","Primary":true,"X":0,"Y":0,"Width":3840,"Height":2160,"DpiX":144,"DpiY":144,"DpiScale":1.5},
            {"DeviceName":"\\\\.\\DISPLAY2","Primary":false,"X":-1920,"Y":0,"Width":1920,"Height":1080,"DpiX":120,"DpiY":120},
            {"DeviceName":"\\\\.\\DISPLAY3","Primary":false,"X":3840,"Y":0,"Width":1920,"Height":1080}
        ]"#;
        let parsed = parse_powershell_screens_detailed_json(json);
        assert_eq!(parsed.len(), 3);
        assert!((parsed[0].dpi_scale - 1.5).abs() < 1e-4);
        assert_eq!(parsed[0].dpi_x, 144);
        assert!((parsed[1].dpi_scale - 1.25).abs() < 1e-4);
        assert_eq!(parsed[1].display.x, -1920);
        assert!((parsed[2].dpi_scale - 1.0).abs() < 1e-4);
        assert_eq!(parsed[2].dpi_x, 96);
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
        assert_eq!(wins[0].x, 0);
        assert_eq!(wins[0].width, 0);
    }

    #[test]
    fn parse_ps_windows_parses_dwm_bounds_and_handles_negative_origins() {
        let json = r#"[
            {"Id":101,"MainWindowHandle":131072,"ProcessName":"chrome","MainWindowTitle":"Docs - Chrome","X":-1600,"Y":40,"Width":1280,"Height":900},
            {"Id":102,"MainWindowHandle":196608,"ProcessName":"notepad","MainWindowTitle":"notes.txt","X":120,"Y":80,"Width":-5,"Height":400}
        ]"#;
        let wins = parse_powershell_windows_json(json);
        assert_eq!(wins.len(), 2);
        assert_eq!(wins[0].x, -1600);
        assert_eq!(wins[0].y, 40);
        assert_eq!(wins[0].width, 1280);
        assert_eq!(wins[0].height, 900);
        assert_eq!(wins[1].width, 0);
        assert_eq!(wins[1].height, 400);
    }

    #[test]
    fn powershell_probes_include_dpi_awareness_and_dwm_bounds() {
        assert!(WINDOWS_SCREEN_PROBE_SCRIPT.contains("SetProcessDpiAwarenessContext"));
        assert!(WINDOWS_SCREEN_PROBE_SCRIPT.contains("SetProcessDPIAware"));
        assert!(WINDOWS_SCREEN_PROBE_SCRIPT.contains("GetDpiForMonitor"));
        assert!(WINDOWS_WINDOW_PROBE_SCRIPT.contains("SetProcessDpiAwarenessContext"));
        assert!(WINDOWS_WINDOW_PROBE_SCRIPT.contains("DwmGetWindowAttribute"));
        assert!(WINDOWS_WINDOW_PROBE_SCRIPT.contains("GetWindowRect"));
    }
}
