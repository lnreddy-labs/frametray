//! Cross-platform system tray companion for FrameTray.
//!
//! When compiled with `--features tray`, runs a tray-only event loop (`tray-icon` + `tao`)
//! backed by a dedicated Tokio runtime hosting the HTTP/MCP daemon and subscribing to
//! [`crate::events::EventBus`] updates. Programmatic 32×32 RGBA badge icons are generated
//! in memory so zero external PNG assets are required.
//!
//! When compiled without `--features tray` (the default headless build), [`run_tray`]
//! returns a clear error explaining how to enable tray support or run with `--headless`.

use crate::engine::FrameTrayEngine;

/// Width and height (in pixels) of the programmatically generated tray badge icon.
pub const ICON_SIZE: u32 = 32;

/// Visual state represented by the system tray badge icon and tooltip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    /// Daemon is running and idle.
    Idle,
    /// Active screen recording is in progress.
    Recording,
    /// Active screen recording is paused.
    Paused,
    /// Idle or capturing with active live stream clients (SSE / WebSocket / MJPEG).
    Streaming,
}

impl TrayState {
    /// Human-readable status label for menus and tooltips.
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Recording => "Recording",
            Self::Paused => "Paused",
            Self::Streaming => "Streaming",
        }
    }

    /// Primary badge color (R, G, B).
    pub fn color_rgb(self) -> (u8, u8, u8) {
        match self {
            // Slate (#475569)
            Self::Idle => (71, 85, 105),
            // Crimson (#dc2626)
            Self::Recording => (220, 38, 38),
            // Amber (#d97706)
            Self::Paused => (217, 119, 6),
            // Cyan (#0891b2)
            Self::Streaming => (8, 145, 178),
        }
    }

    /// Accent/highlight rim color (R, G, B).
    fn highlight_rgb(self) -> (u8, u8, u8) {
        match self {
            // Slate-400 (#94a3b8)
            Self::Idle => (148, 163, 184),
            // Red-400 (#f87171)
            Self::Recording => (248, 113, 113),
            // Amber-400 (#fbbf24)
            Self::Paused => (251, 191, 36),
            // Cyan-400 (#22d3ee)
            Self::Streaming => (34, 211, 238),
        }
    }

    /// Tooltip string shown on tray icon hover.
    pub fn tooltip(self, host: &str, port: u16) -> String {
        format!("FrameTray — {} ({host}:{port})", self.label())
    }
}

/// Signed distance to a rounded rectangle centered at `(cx, cy)` with half-size `(hw, hh)`
/// and corner radius `r`. Negative values lie inside the shape.
fn sdf_rounded_rect(x: f32, y: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let px = (x - cx).abs() - (hw - r);
    let py = (y - cy).abs() - (hh - r);
    let outside = (px.max(0.0).powi(2) + py.max(0.0).powi(2)).sqrt();
    let inside = px.max(py).min(0.0);
    outside + inside - r
}

/// Signed distance to a circle centered at `(cx, cy)` with radius `r`.
fn sdf_circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> f32 {
    ((x - cx).powi(2) + (y - cy).powi(2)).sqrt() - r
}

/// Signed distance to an axis-aligned rectangle centered at `(cx, cy)` with half-size `(hw, hh)`.
fn sdf_rect(x: f32, y: f32, cx: f32, cy: f32, hw: f32, hh: f32) -> f32 {
    let dx = (x - cx).abs() - hw;
    let dy = (y - cy).abs() - hh;
    (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0)
}

/// Convert a signed distance into anti-aliased alpha coverage in `[0.0, 1.0]`.
fn cov(dist: f32) -> f32 {
    (0.5 - dist).clamp(0.0, 1.0)
}

/// Alpha-blend a foreground RGB color with coverage `a` over an RGB buffer.
fn blend(base: &mut [f32; 3], fg: [f32; 3], a: f32) {
    let inv = 1.0 - a;
    base[0] = base[0] * inv + fg[0] * a;
    base[1] = base[1] * inv + fg[1] * a;
    base[2] = base[2] * inv + fg[2] * a;
}

/// Render a crisp, anti-aliased 32×32 RGBA badge icon for the given [`TrayState`].
///
/// The returned buffer always has length `ICON_SIZE * ICON_SIZE * 4` (4096 bytes)
/// in straight (non-premultiplied) RGBA order, suitable for `tray_icon::Icon::from_rgba`.
pub fn render_badge_rgba(state: TrayState) -> Vec<u8> {
    let size = ICON_SIZE as usize;
    let mut rgba = vec![0u8; size * size * 4];
    let (br, bg, bb) = state.color_rgb();
    let (hr, hg, hb) = state.highlight_rgb();
    let base_col = [br as f32, bg as f32, bb as f32];
    let hi_col = [hr as f32, hg as f32, hb as f32];
    let white = [255.0f32, 255.0, 255.0];
    let cx = 16.0f32;
    let cy = 16.0f32;

    for y in 0..size {
        for x in 0..size {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            // Outer rounded-square badge (half-size 14px, corner radius 7px).
            let badge_d = sdf_rounded_rect(px, py, cx, cy, 14.0, 14.0, 7.0);
            let badge_a = cov(badge_d);
            if badge_a <= 0.001 {
                continue;
            }

            // Subtle top-to-bottom shading for visual depth.
            let grad = 1.08 - 0.16 * (py / ICON_SIZE as f32);
            let mut rgb = [
                (base_col[0] * grad).clamp(0.0, 255.0),
                (base_col[1] * grad).clamp(0.0, 255.0),
                (base_col[2] * grad).clamp(0.0, 255.0),
            ];

            // Crisp 1.25px inner highlight ring along badge perimeter.
            let rim_d = (badge_d + 1.0).abs() - 0.65;
            let rim_a = cov(rim_d) * 0.42;
            if rim_a > 0.0 {
                blend(&mut rgb, hi_col, rim_a);
            }

            // State-specific white inner glyph.
            let glyph_a = match state {
                TrayState::Idle => {
                    // Viewfinder frame with center dot.
                    let outer_ring = sdf_rounded_rect(px, py, cx, cy, 8.2, 6.8, 2.0);
                    let inner_cut = sdf_rounded_rect(px, py, cx, cy, 6.1, 4.7, 1.0);
                    let frame = outer_ring.max(-inner_cut);
                    // Carve crosshair gaps in middle of each edge to look like focus brackets.
                    let h_gap = sdf_rect(px, py, cx, cy, 3.0, 12.0);
                    let v_gap = sdf_rect(px, py, cx, cy, 12.0, 2.2);
                    let brackets = frame.max(-h_gap.min(v_gap));
                    let dot = sdf_circle(px, py, cx, cy, 2.1);
                    cov(brackets.min(dot))
                }
                TrayState::Recording => {
                    // Solid recording circle with subtle dark halo ring.
                    let dot = sdf_circle(px, py, cx, cy, 6.2);
                    cov(dot)
                }
                TrayState::Paused => {
                    // Crisp dual vertical pause bars.
                    let left = sdf_rounded_rect(px, py, cx - 4.0, cy, 2.3, 6.8, 1.2);
                    let right = sdf_rounded_rect(px, py, cx + 4.0, cy, 2.3, 6.8, 1.2);
                    cov(left.min(right))
                }
                TrayState::Streaming => {
                    // Broadcast center dot + two concentric arcs (left & right).
                    let center = sdf_circle(px, py, cx, cy, 2.6);
                    let ring1 = (sdf_circle(px, py, cx, cy, 6.0)).abs() - 1.05;
                    let ring2 = (sdf_circle(px, py, cx, cy, 9.6)).abs() - 1.05;
                    // Mask arcs to left/right broadcast wedges (|dy| < |dx| * 1.15).
                    let dx = (px - cx).abs();
                    let dy = (py - cy).abs();
                    let wedge = if dx * 1.15 >= dy { -1.0 } else { 1.0 };
                    let arcs = ring1.min(ring2).max(wedge);
                    cov(center.min(arcs))
                }
            };

            if glyph_a > 0.0 {
                blend(&mut rgb, white, glyph_a * 0.96);
            }

            let idx = (y * size + x) * 4;
            rgba[idx] = rgb[0].round().clamp(0.0, 255.0) as u8;
            rgba[idx + 1] = rgb[1].round().clamp(0.0, 255.0) as u8;
            rgba[idx + 2] = rgb[2].round().clamp(0.0, 255.0) as u8;
            rgba[idx + 3] = (badge_a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    rgba
}

/// Stub implementation when compiled without `--features tray`.
#[cfg(not(feature = "tray"))]
pub fn run_tray(_engine: FrameTrayEngine) -> anyhow::Result<()> {
    run_tray_with_auto_record(_engine, false)
}

#[cfg(not(feature = "tray"))]
pub fn run_tray_with_auto_record(
    _engine: FrameTrayEngine,
    _auto_record: bool,
) -> anyhow::Result<()> {
    anyhow::bail!(
        "System tray support is not enabled in this build. \
         Rebuild with `--features tray` (on Linux, install `libgtk-3-dev` and \
         `libayatana-appindicator3-dev` first), or start the daemon with `--headless`."
    )
}

/// Run the native cross-platform system tray daemon (`tray-icon` 0.19 + `tao` 0.30).
///
/// Spawns the HTTP/MCP daemon and [`crate::events::EventBus`] subscriber on a dedicated
/// background Tokio runtime thread, forwarding state updates and menu actions cleanly
/// across the `tao` event loop proxy.
#[cfg(feature = "tray")]
pub fn run_tray(engine: FrameTrayEngine) -> anyhow::Result<()> {
    run_tray_with_auto_record(engine, false)
}

#[cfg(feature = "tray")]
pub fn run_tray_with_auto_record(
    engine: FrameTrayEngine,
    auto_record: bool,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use chrono::Utc;
    use std::path::Path;
    use tao::event::{Event, StartCause};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tokio::sync::mpsc;
    use tracing::{error, info, warn};
    use tray_icon::menu::{
        CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu,
    };
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

    use crate::engine::{CaptureScreenshotRequest, ExtractionConfigPatch};
    use crate::models::{
        CaptureTarget, DaemonEvent, ExtractionMode, FramePreset, SessionStatus,
    };

    const ID_STATUS: &str = "frametray.status";
    const ID_CAPTURE: &str = "frametray.capture";
    const ID_RECORD_TOGGLE: &str = "frametray.record_toggle";
    const ID_PAUSE_TOGGLE: &str = "frametray.pause_toggle";
    const ID_BOOKMARK: &str = "frametray.bookmark";
    const ID_SAVE_CLIP: &str = "frametray.save_clip";
    const ID_PRESET_COMPACT: &str = "frametray.preset.compact";
    const ID_PRESET_BALANCED: &str = "frametray.preset.balanced";
    const ID_PRESET_CRISP: &str = "frametray.preset.crisp";
    const ID_MODE_HYBRID: &str = "frametray.mode.hybrid";
    const ID_MODE_SCENE: &str = "frametray.mode.scene";
    const ID_MODE_FPS: &str = "frametray.mode.fps";
    const ID_VOXTRAY_LINK: &str = "frametray.voxtray_link";
    const ID_OPEN_FOLDER: &str = "frametray.open_folder";
    const ID_KILL_SWITCH: &str = "frametray.kill_switch";
    const ID_QUIT: &str = "frametray.quit";

    #[derive(Debug)]
    enum UserEvent {
        Menu(String),
        StatusUpdate {
            state: TrayState,
            status_line: String,
        },
        PresetChanged(FramePreset),
        ModeChanged(ExtractionMode),
        VoxTrayAutoLink(bool),
        Exit,
    }

    #[derive(Debug)]
    enum WorkerCmd {
        CaptureScreenshot,
        ToggleRecording,
        TogglePause,
        DropBookmark,
        SaveClipBuffer(u32),
        SetPreset(FramePreset),
        SetMode(ExtractionMode),
        ToggleVoxTrayAutoLink,
        KillSwitch,
        Quit,
    }

    struct TrayUi {
        tray: TrayIcon,
        status_item: MenuItem,
        record_item: MenuItem,
        pause_item: MenuItem,
        bookmark_item: MenuItem,
        preset_compact: CheckMenuItem,
        preset_balanced: CheckMenuItem,
        preset_crisp: CheckMenuItem,
        mode_hybrid: CheckMenuItem,
        mode_scene: CheckMenuItem,
        mode_fps: CheckMenuItem,
        voxtray_item: CheckMenuItem,
    }

    fn make_icon(state: TrayState) -> anyhow::Result<Icon> {
        Icon::from_rgba(render_badge_rgba(state), ICON_SIZE, ICON_SIZE)
            .context("failed to build RGBA tray icon")
    }

    fn open_folder(path: &Path) {
        if let Err(err) = std::fs::create_dir_all(path) {
            warn!(error = %err, path = %path.display(), "could not create sessions folder");
        }
        #[cfg(target_os = "windows")]
        let res = std::process::Command::new("explorer").arg(path).spawn();
        #[cfg(target_os = "macos")]
        let res = std::process::Command::new("open").arg(path).spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let res = std::process::Command::new("xdg-open").arg(path).spawn();

        if let Err(err) = res {
            warn!(error = %err, path = %path.display(), "failed to open sessions folder");
        }
    }

    fn format_status(state: TrayState, host: &str, port: u16, detail: Option<&str>) -> String {
        match detail {
            Some(d) if !d.is_empty() => format!("Status: {} — {d}", state.label()),
            _ => format!("Status: {} ({host}:{port})", state.label()),
        }
    }

    let host = engine.config().server.host.clone();
    let port = engine.config().server.port;
    let rolling_sec = engine.config().capture.rolling_buffer_sec.max(1);
    let data_dir = engine.config().resolved_data_dir();
    let initial_auto_link = engine.config().voxtray.auto_link_meetings;
    let initial_preset = engine.config().extraction.preset;
    let initial_mode = engine.config().extraction.mode;

    #[cfg(target_os = "macos")]
    use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();

    // True tray-only behavior on macOS: hide the app from the Dock and Cmd+Tab switcher.
    #[cfg(target_os = "macos")]
    event_loop.set_activation_policy(ActivationPolicy::Accessory);

    let proxy = event_loop.create_proxy();

    // Forward menu click events onto the tao event loop so the UI thread stays responsive.
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let id = event.id().as_ref().to_string();
        let _ = menu_proxy.send_event(UserEvent::Menu(id));
    }));

    // Dedicated background thread hosting its own Tokio runtime so run_tray works
    // safely whether called from a sync main() or from inside #[tokio::main].
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<WorkerCmd>();
    let bg_engine = engine.clone();
    let bg_proxy = proxy.clone();
    let bg_host = host.clone();

    std::thread::Builder::new()
        .name("frametray-daemon".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    error!(error = %err, "failed to create Tokio runtime for tray daemon");
                    let _ = bg_proxy.send_event(UserEvent::Exit);
                    return;
                }
            };

            rt.block_on(async move {
                // Spawn HTTP/MCP API server.
                let server_engine = bg_engine.clone();
                let server_proxy = bg_proxy.clone();
                let server_host = bg_host.clone();
                tokio::spawn(async move {
                    if let Err(err) = crate::api::serve(server_engine).await {
                        error!(error = %err, "FrameTray HTTP/MCP server exited with error");
                        let _ = server_proxy.send_event(UserEvent::StatusUpdate {
                            state: TrayState::Idle,
                            status_line: format_status(
                                TrayState::Idle,
                                &server_host,
                                port,
                                Some("server error"),
                            ),
                        });
                    }
                });

                if auto_record {
                    let rec_engine = bg_engine.clone();
                    tokio::spawn(async move {
                        if let Err(err) = rec_engine
                            .start_recording(crate::engine::StartRecordingRequest::default())
                            .await
                        {
                            error!(error = %err, "tray auto-record failed to start");
                        }
                    });
                }

                // Subscribe to the EventBus to keep tray badge, tooltip, and menu labels live.
                let mut rx = bg_engine.bus().subscribe();
                let bus_engine = bg_engine.clone();
                let bus_proxy = bg_proxy.clone();
                let bus_host = bg_host.clone();
                tokio::spawn(async move {
                    let mut last_state = TrayState::Idle;
                    loop {
                        match rx.recv().await {
                            Ok(event) => {
                                let (next_state, detail) = match event {
                                    DaemonEvent::SessionStarted { title, .. } => {
                                        (TrayState::Recording, Some(title))
                                    }
                                    DaemonEvent::SessionStateChanged { status, .. } => {
                                        match status {
                                            SessionStatus::Recording => {
                                                (TrayState::Recording, None)
                                            }
                                            SessionStatus::Paused => (TrayState::Paused, None),
                                            SessionStatus::Processing => {
                                                (TrayState::Recording, Some("processing".into()))
                                            }
                                            SessionStatus::Completed | SessionStatus::Failed => {
                                                let live = bus_engine
                                                    .status()
                                                    .await
                                                    .map(|s| s.live_clients)
                                                    .unwrap_or(0);
                                                if live > 0 {
                                                    (TrayState::Streaming, None)
                                                } else {
                                                    (TrayState::Idle, None)
                                                }
                                            }
                                        }
                                    }
                                    DaemonEvent::SessionEnded { frame_count, .. } => {
                                        let live = bus_engine
                                            .status()
                                            .await
                                            .map(|s| s.live_clients)
                                            .unwrap_or(0);
                                        let s = if live > 0 {
                                            TrayState::Streaming
                                        } else {
                                            TrayState::Idle
                                        };
                                        (s, Some(format!("{frame_count} frames saved")))
                                    }
                                    DaemonEvent::FrameCaptured { index, .. } => {
                                        let active = bus_engine.active_session().await;
                                        match active.map(|a| a.status) {
                                            Some(SessionStatus::Recording) => {
                                                (TrayState::Recording, Some(format!("frame #{index}")))
                                            }
                                            Some(SessionStatus::Paused) => {
                                                (TrayState::Paused, Some(format!("frame #{index}")))
                                            }
                                            _ => {
                                                let live = bus_engine
                                                    .status()
                                                    .await
                                                    .map(|s| s.live_clients)
                                                    .unwrap_or(0);
                                                let s = if live > 0 {
                                                    TrayState::Streaming
                                                } else {
                                                    TrayState::Idle
                                                };
                                                (s, Some(format!("captured #{index}")))
                                            }
                                        }
                                    }
                                    DaemonEvent::BookmarkAdded { text, .. } => {
                                        (last_state, Some(format!("bookmark: {text}")))
                                    }
                                    DaemonEvent::ExtractionCompleted { frame_count, .. } => {
                                        (last_state, Some(format!("extracted {frame_count} frames")))
                                    }
                                    DaemonEvent::TranscriptCue { .. } => continue,
                                };

                                last_state = next_state;
                                let _ = bus_proxy.send_event(UserEvent::StatusUpdate {
                                    state: next_state,
                                    status_line: format_status(
                                        next_state,
                                        &bus_host,
                                        port,
                                        detail.as_deref(),
                                    ),
                                });
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                warn!(skipped, "tray event listener lagged behind EventBus");
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });

                // Process menu actions asynchronously.
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        WorkerCmd::CaptureScreenshot => {
                            let active_id = bg_engine.active_session().await.map(|s| s.id);
                            let req = CaptureScreenshotRequest {
                                target: CaptureTarget::PrimaryDisplay,
                                preset: None,
                                format: None,
                                save_to_session: active_id,
                            };
                            if let Err(err) = bg_engine.capture_screenshot(req).await {
                                error!(error = %err, "tray screenshot capture failed");
                            } else {
                                info!("tray screenshot captured");
                            }
                        }
                        WorkerCmd::ToggleRecording => {
                            if let Err(err) = bg_engine.toggle_recording().await {
                                error!(error = %err, "tray toggle recording failed");
                                let _ = bg_proxy.send_event(UserEvent::StatusUpdate {
                                    state: TrayState::Idle,
                                    status_line: format_status(
                                        TrayState::Idle,
                                        &bg_host,
                                        port,
                                        Some("capture error"),
                                    ),
                                });
                            }
                        }
                        WorkerCmd::TogglePause => {
                            let active = bg_engine.active_session().await;
                            let res = match active.map(|s| s.status) {
                                Some(SessionStatus::Paused) => bg_engine.resume_recording().await,
                                Some(SessionStatus::Recording) => bg_engine.pause_recording().await,
                                _ => continue,
                            };
                            if let Err(err) = res {
                                error!(error = %err, "tray pause/resume failed");
                            }
                        }
                        WorkerCmd::DropBookmark => {
                            if let Some(session) = bg_engine.active_session().await {
                                let elapsed = (Utc::now() - session.created_at)
                                    .num_milliseconds()
                                    .max(0) as f64
                                    / 1000.0;
                                if let Err(err) = bg_engine
                                    .annotate_session(
                                        session.id,
                                        Some(elapsed),
                                        "Tray bookmark".to_string(),
                                    )
                                    .await
                                {
                                    error!(error = %err, "tray bookmark failed");
                                }
                            }
                        }
                        WorkerCmd::SaveClipBuffer(secs) => {
                            match bg_engine.save_clip_buffer(secs).await {
                                Ok(res) => {
                                    info!(
                                        session_id = %res.session_id,
                                        frames = res.frames.len(),
                                        "saved rolling clip buffer from tray"
                                    );
                                }
                                Err(err) => {
                                    error!(error = %err, "tray save clip buffer failed");
                                }
                            }
                        }
                        WorkerCmd::SetPreset(preset) => {
                            let patch = ExtractionConfigPatch {
                                preset: Some(preset),
                                ..Default::default()
                            };
                            let updated = bg_engine.update_extraction_config(patch).await;
                            let _ = bg_proxy.send_event(UserEvent::PresetChanged(updated.preset));
                        }
                        WorkerCmd::SetMode(mode) => {
                            let patch = ExtractionConfigPatch {
                                mode: Some(mode),
                                ..Default::default()
                            };
                            let updated = bg_engine.update_extraction_config(patch).await;
                            let _ = bg_proxy.send_event(UserEvent::ModeChanged(updated.mode));
                        }
                        WorkerCmd::ToggleVoxTrayAutoLink => {
                            let next = !bg_engine.voxtray_auto_link().await;
                            bg_engine.set_voxtray_auto_link(next).await;
                            let _ = bg_proxy.send_event(UserEvent::VoxTrayAutoLink(next));
                        }
                        WorkerCmd::KillSwitch => {
                            if bg_engine.active_session().await.is_some() {
                                if let Err(err) = bg_engine.stop_recording(false).await {
                                    error!(error = %err, "kill switch stop_recording failed");
                                }
                            }
                            let _ = bg_proxy.send_event(UserEvent::StatusUpdate {
                                state: TrayState::Idle,
                                status_line: format_status(
                                    TrayState::Idle,
                                    &bg_host,
                                    port,
                                    Some("stopped"),
                                ),
                            });
                        }
                        WorkerCmd::Quit => {
                            if bg_engine.active_session().await.is_some() {
                                if let Err(err) = bg_engine.stop_recording(false).await {
                                    warn!(error = %err, "error stopping recording on quit");
                                }
                            }
                            let _ = bg_proxy.send_event(UserEvent::Exit);
                            break;
                        }
                    }
                }
            });
        })
        .context("failed to spawn FrameTray background thread")?;

    let mut ui: Option<TrayUi> = None;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::NewEvents(StartCause::Init) => {
                // Build the tray icon once the event loop is active (required on macOS).
                let status_item = MenuItem::with_id(
                    ID_STATUS,
                    format_status(TrayState::Idle, &host, port, None),
                    false,
                    None,
                );
                let capture_item = MenuItem::with_id(ID_CAPTURE, "Capture Screenshot", true, None);
                let record_item =
                    MenuItem::with_id(ID_RECORD_TOGGLE, "Start Recording", true, None);
                let pause_item =
                    MenuItem::with_id(ID_PAUSE_TOGGLE, "Pause Recording", false, None);
                let bookmark_item = MenuItem::with_id(ID_BOOKMARK, "Drop Bookmark", false, None);
                let save_clip_item = MenuItem::with_id(
                    ID_SAVE_CLIP,
                    format!("Save Last {rolling_sec}s Clip"),
                    true,
                    None,
                );
                let preset_compact = CheckMenuItem::with_id(
                    ID_PRESET_COMPACT,
                    "Compact (768px)",
                    true,
                    initial_preset == FramePreset::Compact,
                    None,
                );
                let preset_balanced = CheckMenuItem::with_id(
                    ID_PRESET_BALANCED,
                    "Balanced (1280px)",
                    true,
                    initial_preset == FramePreset::Balanced,
                    None,
                );
                let preset_crisp = CheckMenuItem::with_id(
                    ID_PRESET_CRISP,
                    "Crisp (1920px)",
                    true,
                    initial_preset == FramePreset::Crisp,
                    None,
                );
                let preset_menu = Submenu::new("Frame Preset", true);
                let _ = preset_menu.append(&preset_compact);
                let _ = preset_menu.append(&preset_balanced);
                let _ = preset_menu.append(&preset_crisp);

                let mode_hybrid = CheckMenuItem::with_id(
                    ID_MODE_HYBRID,
                    "Hybrid (Scene + Heartbeat)",
                    true,
                    initial_mode == ExtractionMode::Hybrid,
                    None,
                );
                let mode_scene = CheckMenuItem::with_id(
                    ID_MODE_SCENE,
                    "Scene Change Only",
                    true,
                    initial_mode == ExtractionMode::Scene,
                    None,
                );
                let mode_fps = CheckMenuItem::with_id(
                    ID_MODE_FPS,
                    "Fixed FPS",
                    true,
                    matches!(initial_mode, ExtractionMode::Fps | ExtractionMode::Range),
                    None,
                );
                let mode_menu = Submenu::new("Extraction Mode", true);
                let _ = mode_menu.append(&mode_hybrid);
                let _ = mode_menu.append(&mode_scene);
                let _ = mode_menu.append(&mode_fps);

                let voxtray_item = CheckMenuItem::with_id(
                    ID_VOXTRAY_LINK,
                    "VoxTray Auto-Link",
                    true,
                    initial_auto_link,
                    None,
                );
                let open_folder_item =
                    MenuItem::with_id(ID_OPEN_FOLDER, "Open Sessions Folder", true, None);
                let kill_item =
                    MenuItem::with_id(ID_KILL_SWITCH, "Stop Capture & Stream", true, None);
                let quit_item = MenuItem::with_id(ID_QUIT, "Quit", true, None);

                let menu = Menu::new();
                let _ = menu.append(&status_item);
                let _ = menu.append(&PredefinedMenuItem::separator());
                let _ = menu.append(&capture_item);
                let _ = menu.append(&record_item);
                let _ = menu.append(&pause_item);
                let _ = menu.append(&bookmark_item);
                let _ = menu.append(&save_clip_item);
                let _ = menu.append(&PredefinedMenuItem::separator());
                let _ = menu.append(&preset_menu);
                let _ = menu.append(&mode_menu);
                let _ = menu.append(&voxtray_item);
                let _ = menu.append(&open_folder_item);
                let _ = menu.append(&PredefinedMenuItem::separator());
                let _ = menu.append(&kill_item);
                let _ = menu.append(&quit_item);

                match make_icon(TrayState::Idle).and_then(|icon| {
                    TrayIconBuilder::new()
                        .with_menu(Box::new(menu))
                        .with_tooltip(TrayState::Idle.tooltip(&host, port))
                        .with_icon(icon)
                        .build()
                        .context("failed to build system tray icon")
                }) {
                    Ok(tray) => {
                        info!(host = %host, port, "FrameTray system tray ready");
                        ui = Some(TrayUi {
                            tray,
                            status_item,
                            record_item,
                            pause_item,
                            bookmark_item,
                            preset_compact,
                            preset_balanced,
                            preset_crisp,
                            mode_hybrid,
                            mode_scene,
                            mode_fps,
                            voxtray_item,
                        });
                    }
                    Err(err) => {
                        error!(error = %err, "failed to initialize system tray icon");
                        *control_flow = ControlFlow::Exit;
                    }
                }
            }
            Event::UserEvent(user_event) => match user_event {
                UserEvent::Menu(id) => match id.as_str() {
                    ID_CAPTURE => {
                        let _ = cmd_tx.send(WorkerCmd::CaptureScreenshot);
                    }
                    ID_RECORD_TOGGLE => {
                        let _ = cmd_tx.send(WorkerCmd::ToggleRecording);
                    }
                    ID_PAUSE_TOGGLE => {
                        let _ = cmd_tx.send(WorkerCmd::TogglePause);
                    }
                    ID_BOOKMARK => {
                        let _ = cmd_tx.send(WorkerCmd::DropBookmark);
                    }
                    ID_SAVE_CLIP => {
                        let _ = cmd_tx.send(WorkerCmd::SaveClipBuffer(rolling_sec));
                    }
                    ID_PRESET_COMPACT => {
                        let _ = cmd_tx.send(WorkerCmd::SetPreset(FramePreset::Compact));
                    }
                    ID_PRESET_BALANCED => {
                        let _ = cmd_tx.send(WorkerCmd::SetPreset(FramePreset::Balanced));
                    }
                    ID_PRESET_CRISP => {
                        let _ = cmd_tx.send(WorkerCmd::SetPreset(FramePreset::Crisp));
                    }
                    ID_MODE_HYBRID => {
                        let _ = cmd_tx.send(WorkerCmd::SetMode(ExtractionMode::Hybrid));
                    }
                    ID_MODE_SCENE => {
                        let _ = cmd_tx.send(WorkerCmd::SetMode(ExtractionMode::Scene));
                    }
                    ID_MODE_FPS => {
                        let _ = cmd_tx.send(WorkerCmd::SetMode(ExtractionMode::Fps));
                    }
                    ID_VOXTRAY_LINK => {
                        let _ = cmd_tx.send(WorkerCmd::ToggleVoxTrayAutoLink);
                    }
                    ID_OPEN_FOLDER => {
                        open_folder(&data_dir);
                    }
                    ID_KILL_SWITCH => {
                        let _ = cmd_tx.send(WorkerCmd::KillSwitch);
                    }
                    ID_QUIT => {
                        let _ = cmd_tx.send(WorkerCmd::Quit);
                    }
                    _ => {}
                },
                UserEvent::StatusUpdate { state, status_line } => {
                    if let Some(ref handle) = ui {
                        if let Ok(icon) = make_icon(state) {
                            let _ = handle.tray.set_icon(Some(icon));
                        }
                        let _ = handle
                            .tray
                            .set_tooltip(Some(state.tooltip(&host, port)));
                        handle.status_item.set_text(status_line);

                        match state {
                            TrayState::Recording => {
                                handle.record_item.set_text("Stop Recording");
                                handle.pause_item.set_text("Pause Recording");
                                handle.pause_item.set_enabled(true);
                                handle.bookmark_item.set_enabled(true);
                            }
                            TrayState::Paused => {
                                handle.record_item.set_text("Stop Recording");
                                handle.pause_item.set_text("Resume Recording");
                                handle.pause_item.set_enabled(true);
                                handle.bookmark_item.set_enabled(true);
                            }
                            TrayState::Idle | TrayState::Streaming => {
                                handle.record_item.set_text("Start Recording");
                                handle.pause_item.set_text("Pause Recording");
                                handle.pause_item.set_enabled(false);
                                handle.bookmark_item.set_enabled(false);
                            }
                        }
                    }
                }
                UserEvent::PresetChanged(preset) => {
                    if let Some(ref handle) = ui {
                        handle.preset_compact.set_checked(preset == FramePreset::Compact);
                        handle.preset_balanced.set_checked(preset == FramePreset::Balanced);
                        handle.preset_crisp.set_checked(preset == FramePreset::Crisp);
                    }
                }
                UserEvent::ModeChanged(mode) => {
                    if let Some(ref handle) = ui {
                        handle.mode_hybrid.set_checked(mode == ExtractionMode::Hybrid);
                        handle.mode_scene.set_checked(mode == ExtractionMode::Scene);
                        handle
                            .mode_fps
                            .set_checked(matches!(mode, ExtractionMode::Fps | ExtractionMode::Range));
                    }
                }
                UserEvent::VoxTrayAutoLink(enabled) => {
                    if let Some(ref handle) = ui {
                        handle.voxtray_item.set_checked(enabled);
                    }
                }
                UserEvent::Exit => {
                    // Drop the tray icon cleanly before exiting the event loop.
                    ui.take();
                    *control_flow = ControlFlow::Exit;
                }
            },
            _ => {}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_icons_have_exact_rgba_dimensions_and_transparent_corners() {
        for state in [
            TrayState::Idle,
            TrayState::Recording,
            TrayState::Paused,
            TrayState::Streaming,
        ] {
            let rgba = render_badge_rgba(state);
            assert_eq!(rgba.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
            // Outer corners should be transparent (rounded badge).
            assert_eq!(rgba[3], 0, "top-left pixel should be transparent for {state:?}");
            // Center-ish badge pixels should be opaque.
            let mid = ((16 * ICON_SIZE + 16) * 4 + 3) as usize;
            assert_eq!(rgba[mid], 255, "center pixel should be opaque for {state:?}");
        }
    }

    #[test]
    fn badge_icons_differ_across_states() {
        let idle = render_badge_rgba(TrayState::Idle);
        let rec = render_badge_rgba(TrayState::Recording);
        let paused = render_badge_rgba(TrayState::Paused);
        let streaming = render_badge_rgba(TrayState::Streaming);

        assert_ne!(idle, rec);
        assert_ne!(rec, paused);
        assert_ne!(paused, streaming);
        assert_ne!(idle, streaming);
    }

    #[test]
    fn state_labels_and_tooltips_are_well_formed() {
        assert_eq!(TrayState::Idle.label(), "Idle");
        assert_eq!(TrayState::Recording.label(), "Recording");
        assert_eq!(TrayState::Paused.label(), "Paused");
        assert_eq!(TrayState::Streaming.label(), "Streaming");

        assert_eq!(
            TrayState::Recording.tooltip("127.0.0.1", 4830),
            "FrameTray — Recording (127.0.0.1:4830)"
        );
    }
}
