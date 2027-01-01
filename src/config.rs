use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::models::{ExtractionMode, FrameFormat, FramePreset};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    pub cache: CacheConfig,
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
    #[serde(default = "default_max_concurrent_captures")]
    pub max_concurrent_captures: usize,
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
    #[serde(default = "default_dedup_block_diff_threshold")]
    pub dedup_block_diff_threshold: u8,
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
    #[serde(default = "default_max_captures_count")]
    pub max_captures_count: usize,
    #[serde(default = "default_capture_retention_hours")]
    pub capture_retention_hours: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    #[serde(default = "default_raw_cache_max_mb")]
    pub raw_cache_max_mb: usize,
    #[serde(default = "default_variant_cache_max_mb")]
    pub variant_cache_max_mb: usize,
    #[serde(default = "default_raw_cache_ttl_sec")]
    pub raw_cache_ttl_sec: u64,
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
fn default_max_concurrent_captures() -> usize {
    4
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
fn default_dedup_block_diff_threshold() -> u8 {
    18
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
fn default_max_captures_count() -> usize {
    200
}
fn default_capture_retention_hours() -> u32 {
    72
}
fn default_raw_cache_max_mb() -> usize {
    32
}
fn default_variant_cache_max_mb() -> usize {
    16
}
fn default_raw_cache_ttl_sec() -> u64 {
    10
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
            max_concurrent_captures: default_max_concurrent_captures(),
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
            dedup_block_diff_threshold: default_dedup_block_diff_threshold(),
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
            max_captures_count: default_max_captures_count(),
            capture_retention_hours: default_capture_retention_hours(),
        }
    }
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            raw_cache_max_mb: default_raw_cache_max_mb(),
            variant_cache_max_mb: default_variant_cache_max_mb(),
            raw_cache_ttl_sec: default_raw_cache_ttl_sec(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_reliability_and_cache_defaults() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.capture.max_concurrent_captures, 4);
        assert_eq!(cfg.extraction.dedup_block_diff_threshold, 18);
        assert_eq!(cfg.storage.max_captures_count, 200);
        assert_eq!(cfg.storage.capture_retention_hours, 72);
        assert_eq!(cfg.cache.raw_cache_max_mb, 32);
        assert_eq!(cfg.cache.variant_cache_max_mb, 16);
        assert_eq!(cfg.cache.raw_cache_ttl_sec, 10);
    }

    #[test]
    fn legacy_toml_without_new_fields_deserializes_with_defaults() {
        let legacy_toml = r#"
[server]
host = "127.0.0.1"
port = 4830

[capture]
default_fps = 10

[extraction]
dedup_max_hamming = 5

[storage]
prune_videos_after_days = 7
max_disk_mb = 2048
"#;
        let cfg: AppConfig = toml::from_str(legacy_toml).expect("legacy TOML must parse");
        assert_eq!(cfg.capture.default_fps, 10);
        assert_eq!(cfg.capture.max_concurrent_captures, 4);
        assert_eq!(cfg.extraction.dedup_max_hamming, 5);
        assert_eq!(cfg.extraction.dedup_block_diff_threshold, 18);
        assert_eq!(cfg.storage.prune_videos_after_days, 7);
        assert_eq!(cfg.storage.max_disk_mb, 2048);
        assert_eq!(cfg.storage.max_captures_count, 200);
        assert_eq!(cfg.storage.capture_retention_hours, 72);
        assert_eq!(cfg.cache.raw_cache_max_mb, 32);
        assert_eq!(cfg.cache.variant_cache_max_mb, 16);
        assert_eq!(cfg.cache.raw_cache_ttl_sec, 10);
    }

    #[test]
    fn roundtrip_toml_serialization_preserves_custom_values() {
        let mut cfg = AppConfig::default();
        cfg.capture.max_concurrent_captures = 8;
        cfg.extraction.dedup_block_diff_threshold = 24;
        cfg.storage.max_captures_count = 50;
        cfg.storage.capture_retention_hours = 12;
        cfg.cache.raw_cache_max_mb = 64;
        cfg.cache.variant_cache_max_mb = 32;
        cfg.cache.raw_cache_ttl_sec = 5;

        let encoded = toml::to_string_pretty(&cfg).unwrap();
        let decoded: AppConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.capture.max_concurrent_captures, 8);
        assert_eq!(decoded.extraction.dedup_block_diff_threshold, 24);
        assert_eq!(decoded.storage.max_captures_count, 50);
        assert_eq!(decoded.storage.capture_retention_hours, 12);
        assert_eq!(decoded.cache.raw_cache_max_mb, 64);
        assert_eq!(decoded.cache.variant_cache_max_mb, 32);
        assert_eq!(decoded.cache.raw_cache_ttl_sec, 5);
    }
}

