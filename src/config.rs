use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::models::{ExtractionMode, FrameFormat, FramePreset};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub capture: CaptureConfig,
    #[serde(default)]
    pub extraction: ExtractionConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub voxtray: VoxTrayConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub auth_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureConfig {
    #[serde(default)]
    pub ffmpeg_path: Option<String>,
    #[serde(default = "default_capture_fps")]
    pub default_fps: u32,
    #[serde(default = "default_rolling_buffer_sec")]
    pub rolling_buffer_sec: u32,
    #[serde(default = "default_true")]
    pub prefer_hardware_encoder: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionConfig {
    #[serde(default)]
    pub mode: ExtractionMode,
    #[serde(default)]
    pub preset: FramePreset,
    #[serde(default)]
    pub format: FrameFormat,
    #[serde(default = "default_scene_threshold")]
    pub scene_threshold: f32,
    #[serde(default = "default_heartbeat_sec")]
    pub heartbeat_sec: f32,
    #[serde(default = "default_true")]
    pub dedup_enabled: bool,
    #[serde(default = "default_dedup_hamming")]
    pub dedup_max_hamming: u32,
    #[serde(default = "default_extract_fps")]
    pub default_fps: f32,
    #[serde(default = "default_max_frames")]
    pub max_frames: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    #[serde(default = "default_prune_days")]
    pub prune_videos_after_days: u32,
    #[serde(default = "default_max_disk_mb")]
    pub max_disk_mb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoxTrayConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_voxtray_url")]
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_true")]
    pub auto_link_meetings: bool,
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}
fn default_port() -> u16 {
    4830
}
fn default_capture_fps() -> u32 {
    15
}
fn default_rolling_buffer_sec() -> u32 {
    60
}
fn default_scene_threshold() -> f32 {
    0.06
}
fn default_heartbeat_sec() -> f32 {
    20.0
}
fn default_dedup_hamming() -> u32 {
    6
}
fn default_extract_fps() -> f32 {
    0.5
}
fn default_max_frames() -> usize {
    240
}
fn default_prune_days() -> u32 {
    14
}
fn default_max_disk_mb() -> u64 {
    5120
}
fn default_voxtray_url() -> String {
    "http://127.0.0.1:4829".to_string()
}
fn default_true() -> bool {
    true
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            auth_token: None,
        }
    }
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            ffmpeg_path: None,
            default_fps: default_capture_fps(),
            rolling_buffer_sec: default_rolling_buffer_sec(),
            prefer_hardware_encoder: true,
        }
    }
}

impl Default for ExtractionConfig {
    fn default() -> Self {
        Self {
            mode: ExtractionMode::default(),
            preset: FramePreset::default(),
            format: FrameFormat::default(),
            scene_threshold: default_scene_threshold(),
            heartbeat_sec: default_heartbeat_sec(),
            dedup_enabled: true,
            dedup_max_hamming: default_dedup_hamming(),
            default_fps: default_extract_fps(),
            max_frames: default_max_frames(),
        }
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: None,
            prune_videos_after_days: default_prune_days(),
            max_disk_mb: default_max_disk_mb(),
        }
    }
}

impl Default for VoxTrayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: default_voxtray_url(),
            api_key: None,
            auto_link_meetings: true,
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            capture: CaptureConfig::default(),
            extraction: ExtractionConfig::default(),
            storage: StorageConfig::default(),
            voxtray: VoxTrayConfig::default(),
        }
    }
}

impl AppConfig {
    /// OS-standard config file path matching VoxTray conventions.
    pub fn default_config_path() -> Option<PathBuf> {
        ProjectDirs::from("io", "frametray", "frametray")
            .map(|dirs| dirs.config_dir().join("config.toml"))
    }

    /// OS-standard data directory path matching VoxTray conventions.
    pub fn default_data_dir() -> PathBuf {
        ProjectDirs::from("io", "frametray", "frametray")
            .map(|dirs| dirs.data_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from(".frametray"))
    }

    /// Resolved data directory after applying config and env overrides.
    pub fn resolved_data_dir(&self) -> PathBuf {
        self.storage
            .data_dir
            .clone()
            .unwrap_or_else(Self::default_data_dir)
    }

    /// Load configuration from an optional path (or default OS path), then apply `FRAMETRAY_*` env overrides.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut cfg = if let Some(explicit) = path {
            let text = std::fs::read_to_string(explicit)
                .with_context(|| format!("failed to read config at {}", explicit.display()))?;
            toml::from_str::<AppConfig>(&text)
                .with_context(|| format!("failed to parse TOML at {}", explicit.display()))?
        } else if let Some(default_path) = Self::default_config_path().filter(|p| p.exists()) {
            let text = std::fs::read_to_string(&default_path)
                .with_context(|| format!("failed to read config at {}", default_path.display()))?;
            toml::from_str::<AppConfig>(&text)
                .with_context(|| format!("failed to parse TOML at {}", default_path.display()))?
        } else {
            AppConfig::default()
        };

        cfg.apply_env_overrides();
        Ok(cfg)
    }

    pub fn apply_env_overrides(&mut self) {
        if let Ok(v) = std::env::var("FRAMETRAY_HOST") {
            if !v.trim().is_empty() {
                self.server.host = v;
            }
        }
        if let Ok(v) = std::env::var("FRAMETRAY_PORT") {
            if let Ok(port) = v.parse::<u16>() {
                self.server.port = port;
            }
        }
        if let Ok(v) = std::env::var("FRAMETRAY_API_KEY") {
            if !v.trim().is_empty() {
                self.server.auth_token = Some(v);
            }
        }
        if let Ok(v) = std::env::var("FRAMETRAY_DATA_DIR") {
            if !v.trim().is_empty() {
                self.storage.data_dir = Some(PathBuf::from(v));
            }
        }
        if let Ok(v) = std::env::var("FRAMETRAY_FFMPEG_PATH") {
            if !v.trim().is_empty() {
                self.capture.ffmpeg_path = Some(v);
            }
        }
        if let Ok(v) = std::env::var("FRAMETRAY_VOXTRAY_URL") {
            if !v.trim().is_empty() {
                self.voxtray.base_url = v;
            }
        }
        if let Ok(v) = std::env::var("FRAMETRAY_VOXTRAY_API_KEY") {
            if !v.trim().is_empty() {
                self.voxtray.api_key = Some(v);
            }
        }
    }

    /// Write a default `config.toml` file (refusing to overwrite unless `force` is true).
    pub fn write_default(path: &Path, force: bool) -> Result<()> {
        if path.exists() && !force {
            anyhow::bail!("config already exists at {} (use --force to overwrite)", path.display());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(&AppConfig::default())?;
        std::fs::write(path, body)?;
        Ok(())
    }
}
