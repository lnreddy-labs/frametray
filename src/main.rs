use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use std::sync::Arc;

use frametray::capture::{default_backend, CaptureBackend, SyntheticCaptureBackend};
use frametray::config::AppConfig;
use frametray::engine::{CaptureScreenshotRequest, FrameTrayEngine};
use frametray::events::EventBus;
use frametray::ffmpeg::{extract_frames_to_session, probe_ffmpeg, resolve_ffmpeg_bin};
use frametray::models::{
    CaptureTarget, ExtractionMode, ExtractionOptions, FrameFormat, FramePreset, RegionRect,
};
use frametray::storage::Storage;
use frametray::voxtray::VoxTrayClient;

#[derive(Debug, Parser)]
#[command(
    name = "frametray",
    version,
    about = "100% local, cross-platform tray-only screen capture, recording, FFmpeg frame-extraction, and MCP daemon — visual companion to VoxTray."
)]
struct Cli {
    /// Optional explicit path to config.toml
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the FrameTray daemon (tray UI when built with `--features tray`, otherwise headless HTTP/MCP server).
    Run {
        /// Force headless server mode even when built with `--features tray`.
        #[arg(long, default_value_t = false)]
        headless: bool,

        /// Override bind host (e.g., 127.0.0.1).
        #[arg(long)]
        host: Option<String>,

        /// Override bind port (default: 4830).
        #[arg(long)]
        port: Option<u16>,

        /// Use FFmpeg lavfi synthetic test source instead of OS screen capture.
        #[arg(long, default_value_t = false)]
        synthetic: bool,

        /// Immediately start recording on startup.
        #[arg(long, default_value_t = false)]
        auto_record: bool,
    },

    /// Run an MCP JSON-RPC 2.0 server over stdio (either bridging to a running daemon or standalone).
    Mcp {
        /// Run MCP standalone in-process over stdio instead of bridging to the HTTP daemon.
        #[arg(long, default_value_t = false)]
        standalone: bool,

        /// Daemon MCP endpoint URL when running in bridge mode (defaults to http://<host>:<port>/mcp).
        #[arg(long, env = "FRAMETRAY_URL")]
        url: Option<String>,

        /// Optional Bearer token when bridging (defaults to config/FRAMETRAY_API_KEY).
        #[arg(long, env = "FRAMETRAY_API_KEY")]
        api_key: Option<String>,

        /// Use FFmpeg lavfi synthetic test source in standalone mode.
        #[arg(long, default_value_t = false)]
        synthetic: bool,
    },

    /// Capture a single screenshot and save it to disk.
    Capture {
        /// Optional output file path; if omitted, saves under FrameTray's data directory.
        #[arg(long, short)]
        output: Option<PathBuf>,

        /// Token-budget resolution preset.
        #[arg(long, value_enum, default_value = "balanced")]
        preset: CliPreset,

        /// Output image format.
        #[arg(long, value_enum, default_value = "webp")]
        format: CliFormat,

        /// Capture region formatted as `x,y,w,h`.
        #[arg(long)]
        region: Option<String>,

        /// Use FFmpeg lavfi synthetic test source instead of OS screen capture.
        #[arg(long, default_value_t = false)]
        synthetic: bool,
    },

    /// Probe FFmpeg, capture targets/permissions, VoxTray reachability, and data directories.
    Devices,

    /// Convert a local video file into AI-ready deduplicated frames (+ optional contact sheet).
    Extract {
        /// Path to source video file (.mp4, .mkv, .mov, .webm, etc.)
        video: PathBuf,

        /// Optional session title
        #[arg(long)]
        title: Option<String>,

        /// Extraction mode
        #[arg(long, value_enum, default_value = "hybrid")]
        mode: CliMode,

        /// Token-budget resolution preset
        #[arg(long, value_enum, default_value = "balanced")]
        preset: CliPreset,

        /// Output image format
        #[arg(long, value_enum, default_value = "webp")]
        format: CliFormat,

        /// Scene-change threshold (0.01..0.90)
        #[arg(long, default_value_t = 0.06)]
        scene_threshold: f32,

        /// Heartbeat fallback interval in seconds for hybrid mode
        #[arg(long, default_value_t = 20.0)]
        heartbeat_sec: f32,

        /// Sampling FPS for `fps` / `range` mode
        #[arg(long, default_value_t = 0.5)]
        fps: f32,

        /// Start time offset in seconds
        #[arg(long)]
        start: Option<f64>,

        /// End time offset in seconds
        #[arg(long)]
        end: Option<f64>,

        /// Max frames to keep after deduplication
        #[arg(long, default_value_t = 240)]
        max_frames: usize,

        /// Disable 64-bit dHash perceptual deduplication
        #[arg(long, default_value_t = false)]
        no_dedup: bool,

        /// Optional contact sheet grid, e.g. `2x2` or `3x3`
        #[arg(long)]
        contact_sheet: Option<String>,

        /// Emit full JSON result manifest
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Manage FrameTray configuration.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// Generate a starter config.toml at the OS-standard path.
    Init {
        /// Overwrite existing config file.
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Print resolved config as TOML.
    Show,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliMode {
    Hybrid,
    Scene,
    Fps,
    Range,
}

impl From<CliMode> for ExtractionMode {
    fn from(m: CliMode) -> Self {
        match m {
            CliMode::Hybrid => Self::Hybrid,
            CliMode::Scene => Self::Scene,
            CliMode::Fps => Self::Fps,
            CliMode::Range => Self::Range,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliPreset {
    Compact,
    Balanced,
    Crisp,
}

impl From<CliPreset> for FramePreset {
    fn from(p: CliPreset) -> Self {
        match p {
            CliPreset::Compact => Self::Compact,
            CliPreset::Balanced => Self::Balanced,
            CliPreset::Crisp => Self::Crisp,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliFormat {
    Jpeg,
    Webp,
    Png,
}

impl From<CliFormat> for FrameFormat {
    fn from(f: CliFormat) -> Self {
        match f {
            CliFormat::Jpeg => Self::Jpeg,
            CliFormat::Webp => Self::Webp,
            CliFormat::Png => Self::Png,
        }
    }
}

fn parse_grid(raw: &str) -> Option<(u32, u32)> {
    let lower = raw.to_lowercase();
    let (c, r) = lower.split_once('x')?;
    Some((c.trim().parse().ok()?, r.trim().parse().ok()?))
}

fn parse_region(raw: &str) -> Result<RegionRect> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        bail!("invalid --region `{raw}`: expected `x,y,w,h`");
    }
    let x: i32 = parts[0].parse().context("invalid region x")?;
    let y: i32 = parts[1].parse().context("invalid region y")?;
    let width: u32 = parts[2].parse().context("invalid region width")?;
    let height: u32 = parts[3].parse().context("invalid region height")?;
    if width == 0 || height == 0 {
        bail!("invalid --region `{raw}`: width and height must be > 0");
    }
    Ok(RegionRect {
        x,
        y,
        width,
        height,
    })
}

fn select_backend(synthetic: bool) -> Arc<dyn CaptureBackend> {
    if synthetic {
        Arc::new(SyntheticCaptureBackend::new())
    } else {
        default_backend()
    }
}

fn build_engine(cfg: AppConfig, synthetic: bool) -> Result<FrameTrayEngine> {
    let storage = Storage::open(cfg.resolved_data_dir())?;
    let bus = EventBus::default();
    let backend = select_backend(synthetic);
    Ok(FrameTrayEngine::new(cfg, storage, bus, backend))
}

fn main() -> Result<()> {
    // Always send logs to stderr so stdout stays clean for MCP stdio and `--json` output.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "frametray=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let mut cfg = AppConfig::load(cli.config.as_deref())?;

    let command = cli.command.unwrap_or(Commands::Run {
        headless: !cfg!(feature = "tray"),
        host: None,
        port: None,
        synthetic: false,
        auto_record: false,
    });

    match command {
        Commands::Run {
            headless,
            host,
            port,
            synthetic,
            auto_record,
        } => {
            if let Some(h) = host {
                cfg.server.host = h;
            }
            if let Some(p) = port {
                cfg.server.port = p;
            }
            let engine = build_engine(cfg, synthetic)?;
            if cfg!(feature = "tray") && !headless {
                // Run the native tray loop directly on the main thread (required by tao on macOS/Linux).
                frametray::tray::run_tray_with_auto_record(engine, auto_record)?;
            } else {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(async move {
                    engine.spawn_retention_task();
                    if auto_record {
                        let _ = engine
                            .start_recording(frametray::engine::StartRecordingRequest::default())
                            .await?;
                    }
                    frametray::api::serve(engine).await
                })?;
            }
        }
        Commands::Mcp {
            standalone,
            url,
            api_key,
            synthetic,
        } => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async move {
                if standalone {
                    let engine = build_engine(cfg, synthetic)?;
                    frametray::mcp::run_stdio_standalone(engine).await
                } else {
                    let target_url = url.unwrap_or_else(|| {
                        format!("http://{}:{}/mcp", cfg.server.host, cfg.server.port)
                    });
                    let token = api_key.or(cfg.server.auth_token);
                    frametray::mcp::run_stdio_bridge(&target_url, token.as_deref()).await
                }
            })?;
        }
        Commands::Capture {
            output,
            preset,
            format,
            region,
            synthetic,
        } => {
            let target = match region {
                Some(raw) => CaptureTarget::Region {
                    rect: parse_region(&raw)?,
                },
                None => CaptureTarget::PrimaryDisplay,
            };
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async move {
                let engine = build_engine(cfg, synthetic)?;
                let shot = engine
                    .capture_screenshot(CaptureScreenshotRequest {
                        target,
                        preset: Some(preset.into()),
                        format: Some(format.into()),
                        save_to_session: None,
                        ..Default::default()
                    })
                    .await?;
                let saved_path = if let Some(out) = output {
                    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
                        std::fs::create_dir_all(parent)?;
                    }
                    tokio::fs::write(&out, shot.bytes.as_ref())
                        .await
                        .with_context(|| format!("failed to write screenshot to {}", out.display()))?;
                    out.display().to_string()
                } else {
                    shot.file_path.clone()
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "capture_id": shot.capture_id,
                        "captured_at": shot.captured_at,
                        "file_path": saved_path,
                        "width": shot.width,
                        "height": shot.height,
                        "mime_type": shot.mime_type,
                        "dhash": shot.dhash,
                        "bytes": shot.bytes.len(),
                    }))?
                );
                Ok::<(), anyhow::Error>(())
            })?;
        }
        Commands::Devices => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async move {
                let info = probe_ffmpeg(
                    cfg.capture.ffmpeg_path.as_deref(),
                    cfg.capture.prefer_hardware_encoder,
                )
                .await?;
                let backend = default_backend();
                let targets = backend.list_targets().await?;
                let voxtray = VoxTrayClient::new(cfg.voxtray.clone()).status().await;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ffmpeg": info,
                        "targets": targets,
                        "voxtray": voxtray,
                        "data_dir": cfg.resolved_data_dir(),
                        "server": format!("http://{}:{}", cfg.server.host, cfg.server.port),
                    }))?
                );
                Ok::<(), anyhow::Error>(())
            })?;
        }
        Commands::Extract {
            video,
            title,
            mode,
            preset,
            format,
            scene_threshold,
            heartbeat_sec,
            fps,
            start,
            end,
            max_frames,
            no_dedup,
            contact_sheet,
            json,
        } => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async move {
                let ffmpeg_bin = resolve_ffmpeg_bin(cfg.capture.ffmpeg_path.as_deref());
                let storage = Storage::open(cfg.resolved_data_dir())?;
                let bus = EventBus::default();
                let opts = ExtractionOptions {
                    mode: mode.into(),
                    preset: preset.into(),
                    format: format.into(),
                    scene_threshold,
                    heartbeat_sec,
                    fps,
                    start_sec: start,
                    end_sec: end,
                    max_frames,
                    dedup_enabled: !no_dedup,
                    dedup_max_hamming: cfg.extraction.dedup_max_hamming,
                    contact_sheet: contact_sheet.as_deref().and_then(parse_grid),
                };
                let result = extract_frames_to_session(
                    &ffmpeg_bin,
                    &storage,
                    &bus,
                    &video,
                    title,
                    vec![],
                    opts,
                    None,
                )
                .await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                } else {
                    println!(
                        "Extracted {} frames ({} candidates, {} deduped, {} contact sheets) -> {}",
                        result.frames.len(),
                        result.candidate_frames,
                        result.dedup_dropped,
                        result.sheets.len(),
                        result.output_dir
                    );
                }
                Ok::<(), anyhow::Error>(())
            })?;
        }
        Commands::Config { action } => match action {
            ConfigAction::Init { force } => {
                let target = cli
                    .config
                    .or_else(AppConfig::default_config_path)
                    .unwrap_or_else(|| PathBuf::from("config.toml"));
                AppConfig::write_default(&target, force)?;
                println!("Wrote default config to {}", target.display());
            }
            ConfigAction::Show => {
                println!("{}", toml::to_string_pretty(&cfg)?);
            }
        },
    }

    Ok(())
}
