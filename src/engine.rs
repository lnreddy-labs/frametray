use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use image::{DynamicImage, GenericImageView};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock, Semaphore};
use uuid::Uuid;

use crate::cache::{
    self, CacheStats, CachedRawFrame, RawFrameCache, VariantCache, VariantCacheKey,
};
use crate::capture::{CaptureBackend, SingleFrameCaptureRequest, SingleFrameCodec, TargetInventory};
use crate::config::{AppConfig, ExtractionConfig};
use crate::events::EventBus;
use crate::ffmpeg::{self, change_detect, dedup, parser, pipeline, FfmpegInfo};
use crate::models::{
    CaptureTarget, ContactSheetRecord, DaemonEvent, ExtractionMode, ExtractionOptions,
    ExtractionResult, FrameFormat, FramePreset, FrameRecord, ImageProfile, RegionCropOutput,
    RegionCropRequest, RegionRect, ResolvedEncoding, Session, SessionEventRecord, SessionStatus,
    TransformMetadata,
};
use crate::storage::Storage;
use crate::voxtray::{VoxTrayClient, VoxTrayStatus};

/// Bounded channel capacity decoupling live FFmpeg stdout draining from CPU frame processing.
const LIVE_FRAME_CHANNEL_CAPACITY: usize = 4;

/// Maximum number of recent screenshot fingerprints retained for hybrid `only_if_changed` checks.
const RECENT_FINGERPRINT_HISTORY: usize = 16;

/// Interval between periodic background storage retention sweeps.
const RETENTION_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// Latest captured or live-streamed frame held in memory for MJPEG, MCP `get_live_frame`, and previews.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveFrame {
    #[serde(default)]
    pub capture_id: Uuid,
    pub session_id: Option<Uuid>,
    pub index: usize,
    pub timestamp_sec: f64,
    pub width: u32,
    pub height: u32,
    pub dhash: String,
    pub diff_score: f32,
    pub reason: String,
    pub mime_type: String,
    #[serde(skip)]
    pub bytes: Arc<[u8]>,
    /// Pre-encoded JPEG bytes shared across `/api/v1/stream/mjpeg` subscribers with zero transcoding.
    #[serde(skip)]
    pub jpeg_bytes: Option<Arc<[u8]>>,
    pub file_path: Option<String>,
    pub captured_at: DateTime<Utc>,
    #[serde(default)]
    pub transform: Option<TransformMetadata>,
}

/// Combined health and runtime status returned by `/api/v1/status` and `frametray_status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatus {
    pub state: String,
    pub active_session: Option<Session>,
    pub ffmpeg: Option<FfmpegInfo>,
    pub backend: String,
    pub live_clients: usize,
    pub disk_bytes: u64,
    pub session_count: usize,
    pub voxtray: VoxTrayStatus,
}

/// Parameters to start a dual-branch live recording (`.mkv` + live `image2pipe`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StartRecordingRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub target: CaptureTarget,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub extraction: Option<ExtractionOptions>,
    #[serde(default)]
    pub link_voxtray: Option<bool>,
}

/// Parameters to capture a single instant screenshot (or derive crops/variants from a cached capture).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CaptureScreenshotRequest {
    #[serde(default)]
    pub target: CaptureTarget,
    #[serde(default)]
    pub preset: Option<FramePreset>,
    #[serde(default)]
    pub format: Option<FrameFormat>,
    #[serde(default)]
    pub save_to_session: Option<Uuid>,
    #[serde(default)]
    pub profile: Option<ImageProfile>,
    #[serde(default)]
    pub quality: Option<u8>,
    #[serde(default)]
    pub crop: Option<RegionRect>,
    #[serde(default)]
    pub regions: Vec<RegionCropRequest>,
    #[serde(default)]
    pub source_capture_id: Option<Uuid>,
    #[serde(default)]
    pub max_age_ms: Option<u64>,
    #[serde(default)]
    pub only_if_changed: bool,
    #[serde(default)]
    pub last_hash: Option<String>,
    #[serde(default)]
    pub max_hamming: Option<u32>,
    #[serde(default)]
    pub include_image: Option<bool>,
}

/// Metadata and shared encoded bytes for a captured screenshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedScreenshot {
    pub capture_id: Uuid,
    pub session_id: Option<Uuid>,
    pub timestamp_sec: f64,
    pub width: u32,
    pub height: u32,
    pub dhash: String,
    pub mime_type: String,
    pub file_path: String,
    pub captured_at: DateTime<Utc>,
    #[serde(default)]
    pub from_cache: bool,
    #[serde(default)]
    pub unchanged: bool,
    #[serde(default)]
    pub transform: Option<TransformMetadata>,
    #[serde(default)]
    pub regions: Vec<RegionCropOutput>,
    #[serde(skip)]
    pub bytes: Arc<[u8]>,
}

/// Encoded image variant derived lazily from a cached raw frame or fallback encoded bytes.
#[derive(Debug, Clone)]
pub struct DerivedVariant {
    pub bytes: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
    pub dhash: String,
    pub from_cache: bool,
    pub transform: TransformMetadata,
}

/// Summary of files deleted during a storage retention sweep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionReport {
    pub pruned_videos: usize,
    pub pruned_captures: usize,
    pub disk_cap_deleted: usize,
}

/// Combined visual + timeline + VoxTray transcript payload for AI summarization.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingBundle {
    pub session: Session,
    pub frames: Vec<FrameRecord>,
    pub sheets: Vec<ContactSheetRecord>,
    pub events: Vec<SessionEventRecord>,
    pub voxtray_transcript: Option<serde_json::Value>,
}

/// Partial runtime patch for default extraction settings (`PATCH /api/v1/config/extraction` & MCP).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExtractionConfigPatch {
    pub mode: Option<ExtractionMode>,
    pub preset: Option<FramePreset>,
    pub format: Option<FrameFormat>,
    pub scene_threshold: Option<f32>,
    pub heartbeat_sec: Option<f32>,
    pub dedup_enabled: Option<bool>,
    pub dedup_max_hamming: Option<u32>,
    pub default_fps: Option<f32>,
    pub max_frames: Option<usize>,
}

/// Read-only snapshot of frames and events captured over the last N minutes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentContext {
    pub minutes: u32,
    pub since: DateTime<Utc>,
    pub frames: Vec<FrameRecord>,
    pub events: Vec<SessionEventRecord>,
    pub session_ids: Vec<Uuid>,
}

struct ActiveRecording {
    session: Session,
    video_path: PathBuf,
    sheets_dir: PathBuf,
    child: Child,
    paused: Arc<AtomicBool>,
    drain_task: Option<tokio::task::JoinHandle<()>>,
    frame_task: Option<tokio::task::JoinHandle<()>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    kept_frames: Arc<StdMutex<Vec<FrameRecord>>>,
    voxtray_sse_task: Option<tokio::task::JoinHandle<()>>,
    voxtray_linked: bool,
    started_at: DateTime<Utc>,
}

impl Drop for ActiveRecording {
    fn drop(&mut self) {
        if let Some(handle) = self.voxtray_sse_task.take() {
            handle.abort();
        }
        if let Some(handle) = self.drain_task.take() {
            handle.abort();
        }
        if let Some(handle) = self.frame_task.take() {
            handle.abort();
        }
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
    }
}

struct ProcessedLiveFrame {
    image: Arc<DynamicImage>,
    fingerprint: change_detect::FrameFingerprint,
    hamming: Option<u32>,
    width: u32,
    height: u32,
    encoded: Arc<[u8]>,
    jpeg_bytes: Option<Arc<[u8]>>,
}

struct EngineInner {
    config: AppConfig,
    ffmpeg_bin: String,
    storage: Storage,
    bus: EventBus,
    backend: Arc<dyn CaptureBackend>,
    voxtray: VoxTrayClient,
    voxtray_auto_link: AtomicBool,
    extraction_config: RwLock<ExtractionConfig>,
    active: Mutex<Option<ActiveRecording>>,
    latest_frame: RwLock<Option<LiveFrame>>,
    last_recording_video: RwLock<Option<PathBuf>>,
    ffmpeg_info_cache: Mutex<Option<FfmpegInfo>>,
    raw_cache: RawFrameCache,
    variant_cache: VariantCache,
    capture_semaphore: Arc<Semaphore>,
    recent_fingerprints: StdMutex<VecDeque<(String, change_detect::FrameFingerprint)>>,
    /// Bounded history of `(capture_id, capped_max_edge)` for single-hop captures that were
    /// downscaled by FFmpeg, preventing `max_age_ms` from serving a lower-res capture to a
    /// higher-resolution profile request.
    capture_max_edge_caps: StdMutex<VecDeque<(Uuid, u32)>>,
    retention_task: StdMutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.retention_task.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
    }
}

/// Central orchestrator coordinating screen capture, FFmpeg dual-branch live recording,
/// frame extraction, rolling DVR clip buffer, storage, EventBus, bounded caches, and VoxTray pairing.
#[derive(Clone)]
pub struct FrameTrayEngine {
    inner: Arc<EngineInner>,
}

impl FrameTrayEngine {
    pub fn new(
        config: AppConfig,
        storage: Storage,
        bus: EventBus,
        backend: Arc<dyn CaptureBackend>,
    ) -> Self {
        let ffmpeg_bin = ffmpeg::resolve_ffmpeg_bin(config.capture.ffmpeg_path.as_deref());
        let voxtray = VoxTrayClient::new(config.voxtray.clone());
        let auto_link = config.voxtray.auto_link_meetings;
        let extraction_config = config.extraction.clone();

        let raw_cache_bytes = config
            .cache
            .raw_cache_max_mb
            .saturating_mul(1024 * 1024);
        let raw_cache_ttl = Duration::from_secs(config.cache.raw_cache_ttl_sec);
        let variant_cache_bytes = config
            .cache
            .variant_cache_max_mb
            .saturating_mul(1024 * 1024);
        let max_concurrent = config.capture.max_concurrent_captures.max(1);

        let engine = Self {
            inner: Arc::new(EngineInner {
                config,
                ffmpeg_bin,
                storage,
                bus,
                backend,
                voxtray,
                voxtray_auto_link: AtomicBool::new(auto_link),
                extraction_config: RwLock::new(extraction_config),
                active: Mutex::new(None),
                latest_frame: RwLock::new(None),
                last_recording_video: RwLock::new(None),
                ffmpeg_info_cache: Mutex::new(None),
                raw_cache: RawFrameCache::new(raw_cache_bytes, raw_cache_ttl),
                variant_cache: VariantCache::new(variant_cache_bytes),
                capture_semaphore: Arc::new(Semaphore::new(max_concurrent)),
                recent_fingerprints: StdMutex::new(VecDeque::with_capacity(
                    RECENT_FINGERPRINT_HISTORY,
                )),
                capture_max_edge_caps: StdMutex::new(VecDeque::with_capacity(64)),
                retention_task: StdMutex::new(None),
            }),
        };

        // If already running inside a Tokio runtime, arm the lightweight bounded retention task.
        // When constructed outside a runtime (e.g. CLI startup before `Runtime::new()`), callers
        // invoke `engine.spawn_retention_task()` once the runtime is initialized.
        if tokio::runtime::Handle::try_current().is_ok() {
            engine.spawn_retention_task();
        }

        engine
    }

    /// Spawn (at most once) a lightweight background task that runs startup storage retention
    /// immediately and periodically prunes old videos, ad-hoc captures, and enforces `max_disk_mb`.
    /// Holds only a `Weak` reference so dropping the engine cleanly terminates the task.
    pub fn spawn_retention_task(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Ok(mut slot) = self.inner.retention_task.lock() else {
            return;
        };
        if slot.is_some() {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let task = handle.spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let eng = FrameTrayEngine { inner };
                match eng.run_storage_retention().await {
                    Ok(report)
                        if report.pruned_videos > 0
                            || report.pruned_captures > 0
                            || report.disk_cap_deleted > 0 =>
                    {
                        tracing::info!(
                            pruned_videos = report.pruned_videos,
                            pruned_captures = report.pruned_captures,
                            disk_cap_deleted = report.disk_cap_deleted,
                            "storage retention sweep completed"
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!("storage retention sweep failed: {err}");
                    }
                }
                drop(eng);
                tokio::time::sleep(RETENTION_SWEEP_INTERVAL).await;
            }
        });
        *slot = Some(task);
    }

    /// Run a single off-thread storage retention pass using `config.storage` policies.
    pub async fn run_storage_retention(&self) -> Result<RetentionReport> {
        let storage = self.inner.storage.clone();
        let cfg = self.inner.config.storage.clone();
        tokio::task::spawn_blocking(move || -> Result<RetentionReport> {
            let pruned_videos = if cfg.prune_videos_after_days > 0 {
                storage.prune_old_videos(cfg.prune_videos_after_days)?
            } else {
                0
            };
            let pruned_captures =
                storage.prune_captures(cfg.capture_retention_hours, cfg.max_captures_count)?;
            let disk_cap_deleted = if cfg.max_disk_mb > 0 {
                storage.enforce_max_disk_mb(cfg.max_disk_mb)?
            } else {
                0
            };
            Ok(RetentionReport {
                pruned_videos,
                pruned_captures,
                disk_cap_deleted,
            })
        })
        .await
        .context("storage retention task panicked")?
    }

    pub fn config(&self) -> &AppConfig {
        &self.inner.config
    }

    pub fn raw_cache(&self) -> &RawFrameCache {
        &self.inner.raw_cache
    }

    pub fn variant_cache(&self) -> &VariantCache {
        &self.inner.variant_cache
    }

    pub fn raw_cache_stats(&self) -> CacheStats {
        self.inner.raw_cache.stats()
    }

    pub fn variant_cache_stats(&self) -> CacheStats {
        self.inner.variant_cache.stats()
    }

    /// Return the current live default extraction config (reflecting runtime updates).
    pub async fn extraction_config(&self) -> ExtractionConfig {
        self.inner.extraction_config.read().await.clone()
    }

    /// Hot-update default extraction settings without restarting the daemon.
    pub async fn update_extraction_config(
        &self,
        patch: ExtractionConfigPatch,
    ) -> ExtractionConfig {
        let mut cfg = self.inner.extraction_config.write().await;
        if let Some(v) = patch.mode {
            cfg.mode = v;
        }
        if let Some(v) = patch.preset {
            cfg.preset = v;
        }
        if let Some(v) = patch.format {
            cfg.format = v;
        }
        if let Some(v) = patch.scene_threshold {
            cfg.scene_threshold = v.clamp(0.01, 0.90);
        }
        if let Some(v) = patch.heartbeat_sec {
            cfg.heartbeat_sec = v.max(1.0);
        }
        if let Some(v) = patch.dedup_enabled {
            cfg.dedup_enabled = v;
        }
        if let Some(v) = patch.dedup_max_hamming {
            cfg.dedup_max_hamming = v.min(64);
        }
        if let Some(v) = patch.default_fps {
            cfg.default_fps = v.clamp(0.05, 30.0);
        }
        if let Some(v) = patch.max_frames {
            cfg.max_frames = v.clamp(1, 2000);
        }
        cfg.clone()
    }

    /// Collect frames and events recorded in the last `minutes` minutes.
    pub async fn recent_context(&self, minutes: u32, max_frames: usize) -> Result<RecentContext> {
        let minutes = minutes.clamp(1, 24 * 60);
        let since = Utc::now() - chrono::Duration::minutes(i64::from(minutes));
        let frame_limit = max_frames.clamp(1, 200);
        let frames = self.inner.storage.list_recent_frames(since, frame_limit)?;
        let events = self.inner.storage.list_recent_events(since, 200)?;

        let mut session_ids: Vec<Uuid> = Vec::new();
        for sid in frames
            .iter()
            .map(|f| f.session_id)
            .chain(events.iter().map(|e| e.session_id))
        {
            if !session_ids.contains(&sid) {
                session_ids.push(sid);
            }
        }

        Ok(RecentContext {
            minutes,
            since,
            frames,
            events,
            session_ids,
        })
    }

    pub fn storage(&self) -> &Storage {
        &self.inner.storage
    }

    pub fn bus(&self) -> &EventBus {
        &self.inner.bus
    }

    pub fn ffmpeg_bin(&self) -> String {
        self.inner.ffmpeg_bin.clone()
    }

    pub fn voxtray(&self) -> &VoxTrayClient {
        &self.inner.voxtray
    }

    pub fn backend(&self) -> &Arc<dyn CaptureBackend> {
        &self.inner.backend
    }

    pub async fn set_voxtray_auto_link(&self, enabled: bool) {
        self.inner
            .voxtray_auto_link
            .store(enabled, Ordering::SeqCst);
    }

    pub async fn voxtray_auto_link(&self) -> bool {
        self.inner.voxtray_auto_link.load(Ordering::SeqCst)
    }

    pub async fn active_session(&self) -> Option<Session> {
        let guard = self.inner.active.lock().await;
        guard.as_ref().map(|rec| {
            let mut sess = rec.session.clone();
            if let Ok(list) = rec.kept_frames.lock() {
                sess.frame_count = list.len();
            }
            sess
        })
    }

    pub async fn get_live_frame(&self) -> Option<LiveFrame> {
        self.inner.latest_frame.read().await.clone()
    }

    /// Return pre-encoded JPEG bytes for the latest live frame (or transcode once in
    /// `spawn_blocking` and cache on `latest_frame.jpeg_bytes` for all MJPEG subscribers).
    pub async fn get_live_frame_jpeg(&self) -> Option<Arc<[u8]>> {
        let frame = self.get_live_frame().await?;
        if let Some(jpeg) = frame.jpeg_bytes {
            return Some(jpeg);
        }
        if frame.bytes.is_empty() {
            return None;
        }
        let is_jpeg = frame.mime_type.eq_ignore_ascii_case("image/jpeg")
            || (frame.bytes.len() >= 2 && frame.bytes[0] == 0xFF && frame.bytes[1] == 0xD8);
        if is_jpeg {
            return Some(frame.bytes);
        }

        let src_bytes = Arc::clone(&frame.bytes);
        let capture_id = frame.capture_id;
        let encoded: Option<Arc<[u8]>> = tokio::task::spawn_blocking(move || {
            let img = image::load_from_memory(&src_bytes).ok()?;
            dedup::encode_image_with_options(
                &img,
                dedup::EncodeOptions {
                    format: FrameFormat::Jpeg,
                    quality: 80,
                    lossless: false,
                    fast_png: false,
                },
            )
            .ok()
            .map(Arc::from)
        })
        .await
        .ok()
        .flatten();

        if let Some(ref jpeg) = encoded {
            let mut guard = self.inner.latest_frame.write().await;
            if let Some(ref mut live) = *guard {
                if live.capture_id == capture_id && live.jpeg_bytes.is_none() {
                    live.jpeg_bytes = Some(Arc::clone(jpeg));
                }
            }
        }
        encoded
    }

    pub async fn list_targets(&self) -> Result<TargetInventory> {
        self.inner.backend.list_targets().await
    }

    async fn probe_ffmpeg_cached(&self) -> Option<FfmpegInfo> {
        let mut cache = self.inner.ffmpeg_info_cache.lock().await;
        if let Some(ref info) = *cache {
            return Some(info.clone());
        }
        let mut info = ffmpeg::probe_ffmpeg(
            self.inner.config.capture.ffmpeg_path.as_deref(),
            self.inner.config.capture.prefer_hardware_encoder,
        )
        .await
        .ok()?;

        // Verify hardware encoder actually initializes on this host (headless VMs often list
        // nvenc/qsv/vaapi in `ffmpeg -encoders` without GPU/DRI devices).
        if pipeline::HARDWARE_ENCODER_PRIORITY.contains(&info.selected_encoder.as_str())
            && !verify_encoder_usable(&info.binary, &info.selected_encoder).await
        {
            tracing::info!(
                "hardware encoder `{}` unavailable at runtime; falling back to `libx264`",
                info.selected_encoder
            );
            info.selected_encoder = "libx264".to_string();
        }

        *cache = Some(info.clone());
        Some(info)
    }

    pub async fn has_libwebp(&self) -> bool {
        self.probe_ffmpeg_cached()
            .await
            .map(|i| i.has_libwebp)
            .unwrap_or(false)
    }

    pub async fn status(&self) -> Result<EngineStatus> {
        let (state, active_session) = {
            let guard = self.inner.active.lock().await;
            match guard.as_ref() {
                None => ("idle".to_string(), None),
                Some(rec) => {
                    let s = match rec.session.status {
                        SessionStatus::Paused => "paused",
                        _ => "recording",
                    };
                    let mut sess = rec.session.clone();
                    if let Ok(list) = rec.kept_frames.lock() {
                        sess.frame_count = list.len();
                    }
                    (s.to_string(), Some(sess))
                }
            }
        };

        let ffmpeg = self.probe_ffmpeg_cached().await;
        let voxtray = self.inner.voxtray.status().await;
        let disk_bytes = self.inner.storage.total_disk_bytes().unwrap_or(0);
        let session_count = self
            .inner
            .storage
            .list_sessions(100_000)
            .map(|v| v.len())
            .unwrap_or(0);

        Ok(EngineStatus {
            state,
            active_session,
            ffmpeg,
            backend: self.inner.backend.name().to_string(),
            live_clients: self.inner.bus.subscriber_count(),
            disk_bytes,
            session_count,
            voxtray,
        })
    }

    fn record_fingerprint(&self, dhash: String, fp: change_detect::FrameFingerprint) {
        if let Ok(mut hist) = self.inner.recent_fingerprints.lock() {
            if let Some(pos) = hist.iter().position(|(h, _)| h.eq_ignore_ascii_case(&dhash)) {
                hist.remove(pos);
            }
            if hist.len() >= RECENT_FINGERPRINT_HISTORY {
                hist.pop_front();
            }
            hist.push_back((dhash, fp));
        }
    }

    fn lookup_fingerprint(&self, dhash_hex: &str) -> Option<change_detect::FrameFingerprint> {
        let hist = self.inner.recent_fingerprints.lock().ok()?;
        hist.iter()
            .rev()
            .find(|(h, _)| h.eq_ignore_ascii_case(dhash_hex))
            .map(|(_, fp)| *fp)
    }

    fn record_capture_max_edge_cap(&self, capture_id: Uuid, capped_max_edge: u32) {
        if capped_max_edge == 0 {
            return;
        }
        if let Ok(mut caps) = self.inner.capture_max_edge_caps.lock() {
            if let Some(pos) = caps.iter().position(|(id, _)| *id == capture_id) {
                caps.remove(pos);
            }
            if caps.len() >= 64 {
                caps.pop_front();
            }
            caps.push_back((capture_id, capped_max_edge));
        }
    }

    /// Returns `true` if `cached` can satisfy a `max_age_ms` request without silently downgrading
    /// resolution below `requested_max_edge` (or cropping a previously downscaled single-hop frame).
    fn can_reuse_for_max_age(
        &self,
        cached: &CachedRawFrame,
        requested_max_edge: u32,
        wants_crop: bool,
    ) -> bool {
        let cap_opt = self
            .inner
            .capture_max_edge_caps
            .lock()
            .ok()
            .and_then(|caps| {
                caps.iter()
                    .rev()
                    .find(|(id, _)| *id == cached.capture_id)
                    .map(|(_, cap)| *cap)
            });

        let Some(capped_edge) = cap_opt else {
            // Native/unscaled capture (or source was smaller than single-hop max_edge).
            return true;
        };
        if wants_crop || requested_max_edge == 0 {
            return false;
        }
        requested_max_edge <= capped_edge
    }

    fn is_unchanged_against_last_hash(
        &self,
        last_hash: Option<&str>,
        curr_fp: change_detect::FrameFingerprint,
        max_hamming: Option<u32>,
        block_diff_threshold: u8,
    ) -> bool {
        let Some(raw_last) = last_hash.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let Some(prev_hash) = dedup::parse_dhash(raw_last) else {
            return false;
        };
        let threshold = max_hamming.unwrap_or(0).min(64);
        if let Some(prev_fp) = self.lookup_fingerprint(raw_last) {
            let (is_dup, _dist, _delta) =
                change_detect::is_duplicate(&prev_fp, &curr_fp, threshold, block_diff_threshold);
            is_dup
        } else {
            dedup::hamming_distance(prev_hash, curr_fp.dhash) <= threshold
        }
    }

    /// Derive an encoded image variant or sub-region crop lazily from a cached raw frame
    /// (keyed by `source_id`, such as a `capture_id` or `FrameRecord.id`) or optional fallback
    /// encoded bytes (e.g. a session frame read from disk).
    ///
    /// Uses [`VariantCache`] to avoid redundant re-encoding and offloads all decode/crop/resize/encode
    /// work to `tokio::task::spawn_blocking`.
    pub async fn derive_variant_from_cache(
        &self,
        source_id: Uuid,
        fallback_bytes: Option<&[u8]>,
        profile: Option<ImageProfile>,
        format: Option<FrameFormat>,
        quality: Option<u8>,
        crop: Option<RegionRect>,
    ) -> Result<DerivedVariant> {
        let defaults = self.extraction_config().await;
        let eff_profile = profile.unwrap_or_else(|| {
            if crop.is_some() {
                ImageProfile::RegionCrop
            } else {
                ImageProfile::from_preset(defaults.preset)
            }
        });

        let (raw_frame, raw_was_cached) =
            if let Some(cached) = self.inner.raw_cache.get_by_id(source_id, None) {
                (cached, true)
            } else if let Some(bytes) = fallback_bytes.filter(|b| !b.is_empty()) {
                let owned = bytes.to_vec();
                let decoded = tokio::task::spawn_blocking(move || -> Result<(DynamicImage, u64)> {
                    let img = image::load_from_memory(&owned)
                        .context("failed to decode fallback frame bytes")?;
                    let hash = dedup::compute_dhash(&img);
                    Ok((img, hash))
                })
                .await
                .context("fallback decode task panicked")??;
                let (img, hash) = decoded;
                let (sw, sh) = (img.width(), img.height());
                let approx_bytes = CachedRawFrame::estimate_image_bytes(&img);
                let frame = CachedRawFrame {
                    capture_id: source_id,
                    captured_at: Utc::now(),
                    target_key: format!("source:{source_id}"),
                    dhash: dedup::format_dhash(hash),
                    source_width: sw,
                    source_height: sh,
                    dpi_scale: 1.0,
                    source_display_id: None,
                    source_space: "physical_px".to_string(),
                    image: Arc::new(img),
                    approx_bytes,
                };
                self.inner.raw_cache.insert(frame.clone());
                (frame, false)
            } else {
                return Err(anyhow!(
                    "source capture {source_id} not found or expired in raw frame cache"
                ));
            };

        let clamped_crop = match crop {
            Some(rect) => Some(cache::clamp_crop_rect(
                rect,
                raw_frame.source_width,
                raw_frame.source_height,
            )?),
            None => None,
        };
        let is_small_crop = clamped_crop
            .map(|r| ImageProfile::is_small_crop_dimensions(r.width, r.height))
            .unwrap_or(false);

        // Encoding from in-memory DynamicImage uses pure-Rust codecs (no FFmpeg subprocess),
        // so pass `has_libwebp: false` to let `resolve_encoding` avoid accidental lossless-WebP bloat
        // on large crops unless caller explicitly requested `FrameFormat::Webp`.
        let resolved = eff_profile.resolve_encoding(
            format,
            defaults.format,
            quality,
            false,
            is_small_crop,
        );

        self.render_variant_from_raw(&raw_frame, clamped_crop, resolved, raw_was_cached)
            .await
    }

    async fn render_variant_from_raw(
        &self,
        raw: &CachedRawFrame,
        clamped_crop: Option<RegionRect>,
        resolved: ResolvedEncoding,
        raw_was_cached: bool,
    ) -> Result<DerivedVariant> {
        let key = VariantCacheKey::from_encoding(raw.capture_id, resolved, clamped_crop);
        let (ref_w, ref_h) = clamped_crop
            .map(|r| (r.width, r.height))
            .unwrap_or((raw.source_width, raw.source_height));

        if let Some(cached_bytes) = self.inner.variant_cache.get(&key) {
            let (out_w, out_h) = scaled_dimensions(ref_w, ref_h, resolved.max_edge);
            let dhash = match clamped_crop {
                Some(rect) => {
                    let img_arc = Arc::clone(&raw.image);
                    tokio::task::spawn_blocking(move || {
                        dedup::format_dhash(compute_dhash_in_rect(&img_arc, rect))
                    })
                    .await
                    .unwrap_or_else(|_| raw.dhash.clone())
                }
                None => raw.dhash.clone(),
            };
            let transform =
                cache::compute_transform_for_cached_frame(raw, clamped_crop, out_w, out_h);
            return Ok(DerivedVariant {
                bytes: cached_bytes,
                width: out_w,
                height: out_h,
                mime_type: resolved.format.mime_type().to_string(),
                dhash,
                from_cache: true,
                transform,
            });
        }

        let img_arc = Arc::clone(&raw.image);
        let (encoded, out_w, out_h, dhash) = tokio::task::spawn_blocking(move || -> Result<_> {
            let working = if let Some(rect) = clamped_crop {
                let (cropped, _) = cache::crop_image(&img_arc, rect)?;
                cropped
            } else {
                (*img_arc).clone()
            };
            let resized = dedup::resize_max_edge_fast(
                working,
                resolved.max_edge,
                dedup::DEFAULT_FAST_RESIZE_FILTER,
            );
            let (w, h) = (resized.width(), resized.height());
            let hash = dedup::compute_dhash(&resized);
            let bytes = dedup::encode_image_with_options(
                &resized,
                dedup::EncodeOptions {
                    format: resolved.format,
                    quality: resolved.quality,
                    lossless: resolved.lossless,
                    fast_png: true,
                },
            )?;
            Ok((Arc::<[u8]>::from(bytes), w, h, dedup::format_dhash(hash)))
        })
        .await
        .context("variant render task panicked")??;

        self.inner.variant_cache.insert(key, Arc::clone(&encoded));
        let transform = cache::compute_transform_for_cached_frame(raw, clamped_crop, out_w, out_h);

        Ok(DerivedVariant {
            bytes: encoded,
            width: out_w,
            height: out_h,
            mime_type: resolved.format.mime_type().to_string(),
            dhash,
            from_cache: raw_was_cached,
            transform,
        })
    }

    pub async fn capture_screenshot(
        &self,
        req: CaptureScreenshotRequest,
    ) -> Result<CapturedScreenshot> {
        let defaults = self.extraction_config().await;
        let profile = req.profile.unwrap_or_else(|| {
            if let Some(preset) = req.preset {
                ImageProfile::from_preset(preset)
            } else if req.crop.is_some() || !req.regions.is_empty() {
                ImageProfile::RegionCrop
            } else {
                ImageProfile::from_preset(defaults.preset)
            }
        });
        let include_image = req.include_image.unwrap_or(true);
        let has_regions = !req.regions.is_empty();
        let target_key = capture_target_key(&req.target);

        // Freshness enforcement: NEVER reuse a cached frame unless caller explicitly specifies
        // `source_capture_id` OR `max_age_ms > 0`.
        let cached_source: Option<CachedRawFrame> = if let Some(src_id) = req.source_capture_id {
            let max_age = req
                .max_age_ms
                .filter(|&ms| ms > 0)
                .map(Duration::from_millis);
            let found = self.inner.raw_cache.get_by_id(src_id, max_age).ok_or_else(|| {
                anyhow!("source_capture_id {src_id} not found or expired in raw frame cache")
            })?;
            Some(found)
        } else if let Some(max_age_ms) = req.max_age_ms.filter(|&ms| ms > 0) {
            let wants_crop = req.crop.is_some() || has_regions;
            self.inner
                .raw_cache
                .latest_for_target(&target_key, Duration::from_millis(max_age_ms))
                .filter(|cached| self.can_reuse_for_max_age(cached, profile.max_edge(), wants_crop))
        } else {
            None
        };

        let from_cache = cached_source.is_some();
        let has_libwebp = self.has_libwebp().await;

        // Fast single-hop path: fresh capture, no crop, no multi-region, and caller wants image bytes.
        // FFmpeg performs SIMD downscale + direct single-hop encoding (libwebp / JPEG 4:4:4 / clean PNG).
        let can_single_hop = !from_cache && req.crop.is_none() && !has_regions && include_image;

        let (
            capture_id,
            captured_at,
            raw_frame,
            primary_bytes,
            primary_jpeg_bytes,
            primary_width,
            primary_height,
            primary_dhash,
            primary_fp,
            primary_format,
            primary_transform,
            region_outputs,
        ) = if can_single_hop {
            let resolved = profile.resolve_encoding(
                req.format,
                defaults.format,
                req.quality,
                has_libwebp,
                false,
            );
            let codec = SingleFrameCodec::from_resolved(resolved, has_libwebp);

            let _permit = self
                .inner
                .capture_semaphore
                .clone()
                .acquire_owned()
                .await
                .context("capture concurrency semaphore closed")?;

            let ff_bytes = self
                .inner
                .backend
                .capture_single_frame(
                    &self.inner.ffmpeg_bin,
                    &SingleFrameCaptureRequest {
                        target: req.target.clone(),
                        crop: None,
                        max_edge: resolved.max_edge,
                        codec,
                    },
                )
                .await
                .context("capture backend failed to grab screenshot")?;
            drop(_permit);

            let captured_at = Utc::now();
            let capture_id = Uuid::new_v4();
            let need_shared_jpeg =
                self.inner.bus.subscriber_count() > 0 && resolved.format != FrameFormat::Jpeg;
            let codec_matches_target = codec.format() == resolved.format;

            let processed = tokio::task::spawn_blocking(move || -> Result<_> {
                let img_fmt = match codec {
                    SingleFrameCodec::Png => image::ImageFormat::Png,
                    SingleFrameCodec::WebpLossy { .. } | SingleFrameCodec::WebpLossless => {
                        image::ImageFormat::WebP
                    }
                    SingleFrameCodec::Jpeg { .. } => image::ImageFormat::Jpeg,
                };
                let decoded = image::load_from_memory_with_format(&ff_bytes, img_fmt)
                    .context("failed to decode single-hop captured frame")?;
                let (w, h) = (decoded.width(), decoded.height());
                let fp = change_detect::compute_fingerprint(&decoded);

                let final_bytes: Arc<[u8]> = if codec_matches_target {
                    Arc::from(ff_bytes)
                } else {
                    // Only reachable when caller explicitly requested WebP on a host without libwebp:
                    // `codec` was clean PNG, now encode pure-Rust lossless WebP.
                    let encoded = dedup::encode_image_with_options(
                        &decoded,
                        dedup::EncodeOptions {
                            format: resolved.format,
                            quality: resolved.quality,
                            lossless: resolved.lossless,
                            fast_png: true,
                        },
                    )?;
                    Arc::from(encoded)
                };

                let jpeg_bytes: Option<Arc<[u8]>> = if resolved.format == FrameFormat::Jpeg {
                    Some(Arc::clone(&final_bytes))
                } else if need_shared_jpeg {
                    dedup::encode_image_with_options(
                        &decoded,
                        dedup::EncodeOptions {
                            format: FrameFormat::Jpeg,
                            quality: 80,
                            lossless: false,
                            fast_png: false,
                        },
                    )
                    .ok()
                    .map(Arc::from)
                } else {
                    None
                };

                Ok((decoded, w, h, fp, final_bytes, jpeg_bytes))
            })
            .await
            .context("single-hop screenshot processing task panicked")??;

            let (decoded, w, h, fp, final_bytes, jpeg_bytes) = processed;
            let dhash = dedup::format_dhash(fp.dhash);
            let approx_bytes = CachedRawFrame::estimate_image_bytes(&decoded);
            let raw = CachedRawFrame {
                capture_id,
                captured_at,
                target_key: target_key.clone(),
                dhash: dhash.clone(),
                source_width: w,
                source_height: h,
                dpi_scale: 1.0,
                source_display_id: target_display_id(&req.target),
                source_space: "physical_px".to_string(),
                image: Arc::new(decoded),
                approx_bytes,
            };
            self.inner.raw_cache.insert(raw.clone());
            // Record the downscale cap only when FFmpeg actually hit `resolved.max_edge`
            // (small displays whose native longest edge is below `max_edge` remain unscaled).
            if resolved.max_edge > 0 && w.max(h) >= resolved.max_edge.saturating_sub(1) {
                self.record_capture_max_edge_cap(capture_id, resolved.max_edge);
            }
            self.inner.variant_cache.insert(
                VariantCacheKey::from_encoding(capture_id, resolved, None),
                Arc::clone(&final_bytes),
            );
            let transform = cache::compute_transform_for_cached_frame(&raw, None, w, h);

            (
                capture_id,
                captured_at,
                raw,
                final_bytes,
                jpeg_bytes,
                w,
                h,
                dhash,
                fp,
                resolved.format,
                transform,
                Vec::new(),
            )
        } else {
            // Raw-source path: either reusing a cached raw frame, cropping, extracting multiple
            // regions from one capture, or capturing lazy metadata (`include_image: false`).
            let (raw, base_fp) = if let Some(cached) = cached_source {
                let fp = if let Some(existing) = self.lookup_fingerprint(&cached.dhash) {
                    existing
                } else {
                    let img_arc = Arc::clone(&cached.image);
                    tokio::task::spawn_blocking(move || change_detect::compute_fingerprint(&img_arc))
                        .await
                        .context("cached fingerprint task panicked")?
                };
                (cached, fp)
            } else {
                let _permit = self
                    .inner
                    .capture_semaphore
                    .clone()
                    .acquire_owned()
                    .await
                    .context("capture concurrency semaphore closed")?;

                // Capture clean lossless PNG at native resolution (zero MJPEG hop noise!)
                // so crops, multi-region extraction, and follow-up zoom calls get 1:1 native pixels.
                let png_bytes = self
                    .inner
                    .backend
                    .capture_single_frame(
                        &self.inner.ffmpeg_bin,
                        &SingleFrameCaptureRequest {
                            target: req.target.clone(),
                            crop: None,
                            max_edge: 0,
                            codec: SingleFrameCodec::Png,
                        },
                    )
                    .await
                    .context("capture backend failed to grab clean PNG screenshot")?;
                drop(_permit);

                let captured_at = Utc::now();
                let capture_id = Uuid::new_v4();
                let (decoded, fp) =
                    tokio::task::spawn_blocking(move || -> Result<(DynamicImage, change_detect::FrameFingerprint)> {
                        let img = image::load_from_memory_with_format(
                            &png_bytes,
                            image::ImageFormat::Png,
                        )
                        .context("failed to decode clean PNG capture")?;
                        let fp = change_detect::compute_fingerprint(&img);
                        Ok((img, fp))
                    })
                    .await
                    .context("clean PNG decode task panicked")??;

                let (sw, sh) = (decoded.width(), decoded.height());
                let approx_bytes = CachedRawFrame::estimate_image_bytes(&decoded);
                let dhash = dedup::format_dhash(fp.dhash);
                let raw = CachedRawFrame {
                    capture_id,
                    captured_at,
                    target_key: target_key.clone(),
                    dhash,
                    source_width: sw,
                    source_height: sh,
                    dpi_scale: 1.0,
                    source_display_id: target_display_id(&req.target),
                    source_space: "physical_px".to_string(),
                    image: Arc::new(decoded),
                    approx_bytes,
                };
                self.inner.raw_cache.insert(raw.clone());
                (raw, fp)
            };

            let capture_id = raw.capture_id;
            let captured_at = raw.captured_at;

            // Check `only_if_changed` early on the full source when not doing a single crop.
            if req.only_if_changed
                && req.crop.is_none()
                && self.is_unchanged_against_last_hash(
                    req.last_hash.as_deref(),
                    base_fp,
                    req.max_hamming,
                    defaults.dedup_block_diff_threshold,
                )
            {
                self.record_fingerprint(raw.dhash.clone(), base_fp);
                let default_enc = profile.resolve_encoding(
                    req.format,
                    defaults.format,
                    req.quality,
                    false,
                    false,
                );
                let transform = cache::compute_transform_for_cached_frame(
                    &raw,
                    None,
                    raw.source_width,
                    raw.source_height,
                );
                return Ok(CapturedScreenshot {
                    capture_id,
                    session_id: req.save_to_session,
                    timestamp_sec: 0.0,
                    width: raw.source_width,
                    height: raw.source_height,
                    dhash: raw.dhash,
                    mime_type: default_enc.format.mime_type().to_string(),
                    file_path: String::new(),
                    captured_at,
                    from_cache,
                    unchanged: true,
                    transform: Some(transform),
                    regions: Vec::new(),
                    bytes: Arc::from([]),
                });
            }

            if has_regions {
                // Multi-region extraction from ONE captured/cached raw frame.
                let mut region_outputs = Vec::with_capacity(req.regions.len());
                for region_req in &req.regions {
                    let clamped = cache::clamp_crop_rect(
                        region_req.rect,
                        raw.source_width,
                        raw.source_height,
                    )?;
                    let is_small =
                        ImageProfile::is_small_crop_dimensions(clamped.width, clamped.height);
                    let reg_enc = profile.resolve_encoding(
                        req.format,
                        defaults.format,
                        req.quality,
                        false,
                        is_small,
                    );
                    if include_image {
                        let variant = self
                            .render_variant_from_raw(&raw, Some(clamped), reg_enc, from_cache)
                            .await?;
                        region_outputs.push(RegionCropOutput {
                            label: region_req.label.clone(),
                            rect: clamped,
                            width: variant.width,
                            height: variant.height,
                            mime_type: variant.mime_type,
                            dhash: variant.dhash,
                            transform: variant.transform,
                            bytes: variant.bytes,
                        });
                    } else {
                        let (out_w, out_h) =
                            scaled_dimensions(clamped.width, clamped.height, reg_enc.max_edge);
                        let img_arc = Arc::clone(&raw.image);
                        let r_dhash = tokio::task::spawn_blocking(move || {
                            dedup::format_dhash(compute_dhash_in_rect(&img_arc, clamped))
                        })
                        .await
                        .unwrap_or_else(|_| raw.dhash.clone());
                        let transform = cache::compute_transform_for_cached_frame(
                            &raw,
                            Some(clamped),
                            out_w,
                            out_h,
                        );
                        region_outputs.push(RegionCropOutput {
                            label: region_req.label.clone(),
                            rect: clamped,
                            width: out_w,
                            height: out_h,
                            mime_type: reg_enc.format.mime_type().to_string(),
                            dhash: r_dhash,
                            transform,
                            bytes: Arc::from([]),
                        });
                    }
                }

                // When `regions` is supplied, omit full-screen `bytes` unless caller explicitly
                // passed `include_image: Some(true)` alongside a primary `crop`.
                let (prim_bytes, prim_w, prim_h, prim_fmt, prim_transform) =
                    if let Some(crop_rect) = req.crop {
                        let clamped = cache::clamp_crop_rect(
                            crop_rect,
                            raw.source_width,
                            raw.source_height,
                        )?;
                        let is_small =
                            ImageProfile::is_small_crop_dimensions(clamped.width, clamped.height);
                        let enc = profile.resolve_encoding(
                            req.format,
                            defaults.format,
                            req.quality,
                            false,
                            is_small,
                        );
                        if include_image {
                            let v = self
                                .render_variant_from_raw(&raw, Some(clamped), enc, from_cache)
                                .await?;
                            (v.bytes, v.width, v.height, enc.format, v.transform)
                        } else {
                            let (ow, oh) =
                                scaled_dimensions(clamped.width, clamped.height, enc.max_edge);
                            let t = cache::compute_transform_for_cached_frame(
                                &raw,
                                Some(clamped),
                                ow,
                                oh,
                            );
                            (Arc::from([]), ow, oh, enc.format, t)
                        }
                    } else if req.include_image == Some(true) {
                        let enc = profile.resolve_encoding(
                            req.format,
                            defaults.format,
                            req.quality,
                            false,
                            false,
                        );
                        let v = self
                            .render_variant_from_raw(&raw, None, enc, from_cache)
                            .await?;
                        (v.bytes, v.width, v.height, enc.format, v.transform)
                    } else {
                        let enc = profile.resolve_encoding(
                            req.format,
                            defaults.format,
                            req.quality,
                            false,
                            false,
                        );
                        let t = cache::compute_transform_for_cached_frame(
                            &raw,
                            None,
                            raw.source_width,
                            raw.source_height,
                        );
                        (
                            Arc::from([]),
                            raw.source_width,
                            raw.source_height,
                            enc.format,
                            t,
                        )
                    };

                (
                    capture_id,
                    captured_at,
                    raw.clone(),
                    prim_bytes,
                    None,
                    prim_w,
                    prim_h,
                    raw.dhash,
                    base_fp,
                    prim_fmt,
                    prim_transform,
                    region_outputs,
                )
            } else {
                // Single frame (full or single crop) from raw source.
                let clamped_crop = match req.crop {
                    Some(rect) => Some(cache::clamp_crop_rect(
                        rect,
                        raw.source_width,
                        raw.source_height,
                    )?),
                    None => None,
                };
                let is_small = clamped_crop
                    .map(|r| ImageProfile::is_small_crop_dimensions(r.width, r.height))
                    .unwrap_or(false);
                let resolved = profile.resolve_encoding(
                    req.format,
                    defaults.format,
                    req.quality,
                    false,
                    is_small,
                );

                // Compute fingerprint for the effective output (crop if cropped, else full source).
                let eff_fp = if let Some(rect) = clamped_crop {
                    let img_arc = Arc::clone(&raw.image);
                    tokio::task::spawn_blocking(move || {
                        let cropped = img_arc.crop_imm(
                            rect.x as u32,
                            rect.y as u32,
                            rect.width,
                            rect.height,
                        );
                        change_detect::compute_fingerprint(&cropped)
                    })
                    .await
                    .context("crop fingerprint task panicked")?
                } else {
                    base_fp
                };
                let eff_dhash = dedup::format_dhash(eff_fp.dhash);

                if req.only_if_changed
                    && self.is_unchanged_against_last_hash(
                        req.last_hash.as_deref(),
                        eff_fp,
                        req.max_hamming,
                        defaults.dedup_block_diff_threshold,
                    )
                {
                    self.record_fingerprint(eff_dhash.clone(), eff_fp);
                    let (ref_w, ref_h) = clamped_crop
                        .map(|r| (r.width, r.height))
                        .unwrap_or((raw.source_width, raw.source_height));
                    let (ow, oh) = scaled_dimensions(ref_w, ref_h, resolved.max_edge);
                    let transform =
                        cache::compute_transform_for_cached_frame(&raw, clamped_crop, ow, oh);
                    return Ok(CapturedScreenshot {
                        capture_id,
                        session_id: req.save_to_session,
                        timestamp_sec: 0.0,
                        width: ow,
                        height: oh,
                        dhash: eff_dhash,
                        mime_type: resolved.format.mime_type().to_string(),
                        file_path: String::new(),
                        captured_at,
                        from_cache,
                        unchanged: true,
                        transform: Some(transform),
                        regions: Vec::new(),
                        bytes: Arc::from([]),
                    });
                }

                if include_image {
                    let variant = self
                        .render_variant_from_raw(&raw, clamped_crop, resolved, from_cache)
                        .await?;
                    let jpeg_bytes = if resolved.format == FrameFormat::Jpeg {
                        Some(Arc::clone(&variant.bytes))
                    } else if self.inner.bus.subscriber_count() > 0 && clamped_crop.is_none() {
                        let img_arc = Arc::clone(&raw.image);
                        let max_edge = resolved.max_edge;
                        tokio::task::spawn_blocking(move || {
                            let resized = dedup::resize_max_edge_fast(
                                (*img_arc).clone(),
                                max_edge,
                                dedup::DEFAULT_FAST_RESIZE_FILTER,
                            );
                            dedup::encode_image_with_options(
                                &resized,
                                dedup::EncodeOptions {
                                    format: FrameFormat::Jpeg,
                                    quality: 80,
                                    lossless: false,
                                    fast_png: false,
                                },
                            )
                            .ok()
                            .map(Arc::from)
                        })
                        .await
                        .ok()
                        .flatten()
                    } else {
                        None
                    };

                    (
                        capture_id,
                        captured_at,
                        raw,
                        variant.bytes,
                        jpeg_bytes,
                        variant.width,
                        variant.height,
                        variant.dhash,
                        eff_fp,
                        resolved.format,
                        variant.transform,
                        Vec::new(),
                    )
                } else {
                    let (ref_w, ref_h) = clamped_crop
                        .map(|r| (r.width, r.height))
                        .unwrap_or((raw.source_width, raw.source_height));
                    let (ow, oh) = scaled_dimensions(ref_w, ref_h, resolved.max_edge);
                    let transform =
                        cache::compute_transform_for_cached_frame(&raw, clamped_crop, ow, oh);
                    (
                        capture_id,
                        captured_at,
                        raw,
                        Arc::from([]),
                        None,
                        ow,
                        oh,
                        eff_dhash,
                        eff_fp,
                        resolved.format,
                        transform,
                        Vec::new(),
                    )
                }
            }
        };

        // Check `only_if_changed` for the single-hop fresh capture path.
        if can_single_hop && req.only_if_changed {
            let is_unchanged = self.is_unchanged_against_last_hash(
                req.last_hash.as_deref(),
                primary_fp,
                req.max_hamming,
                defaults.dedup_block_diff_threshold,
            );
            self.record_fingerprint(primary_dhash.clone(), primary_fp);
            if is_unchanged {
                return Ok(CapturedScreenshot {
                    capture_id,
                    session_id: req.save_to_session,
                    timestamp_sec: 0.0,
                    width: primary_width,
                    height: primary_height,
                    dhash: primary_dhash,
                    mime_type: primary_format.mime_type().to_string(),
                    file_path: String::new(),
                    captured_at,
                    from_cache,
                    unchanged: true,
                    transform: Some(primary_transform),
                    regions: Vec::new(),
                    bytes: Arc::from([]),
                });
            }
        } else {
            self.record_fingerprint(primary_dhash.clone(), primary_fp);
        }

        let _ = &raw_frame; // retained in RawFrameCache for follow-up crops/variants
        let ts_ms = captured_at.timestamp_millis();
        let short_id = &capture_id.simple().to_string()[..8];
        let file_name = format!("shot_{ts_ms}_{short_id}.{}", primary_format.extension());

        let (file_path_str, timestamp_sec, frame_index) = if let Some(session_id) =
            req.save_to_session
        {
            if primary_bytes.is_empty() {
                (String::new(), 0.0, 0)
            } else {
                let mut sess = self
                    .inner
                    .storage
                    .get_session(session_id)?
                    .ok_or_else(|| anyhow!("session {session_id} not found"))?;
                let (_, frames_dir, _) = self.inner.storage.ensure_session_dirs(session_id)?;
                let path = frames_dir.join(&file_name);
                tokio::fs::write(&path, primary_bytes.as_ref())
                    .await
                    .with_context(|| {
                        format!("failed to write screenshot to {}", path.display())
                    })?;

                let existing_count = self
                    .inner
                    .storage
                    .list_frames(session_id)
                    .map(|v| v.len())
                    .unwrap_or(0);
                let idx = existing_count + 1;

                let ts_sec = {
                    let guard = self.inner.active.lock().await;
                    if let Some(rec) = guard.as_ref().filter(|r| r.session.id == session_id) {
                        ((captured_at - rec.started_at).num_milliseconds() as f64 / 1000.0)
                            .max(0.0)
                    } else {
                        0.0
                    }
                };

                let record = FrameRecord {
                    id: Uuid::new_v4(),
                    session_id,
                    index: idx,
                    timestamp_sec: ts_sec,
                    file_path: path.to_string_lossy().to_string(),
                    width: primary_width,
                    height: primary_height,
                    dhash: primary_dhash.clone(),
                    diff_score: 1.0,
                    reason: "manual".to_string(),
                    created_at: captured_at,
                };
                self.inner.storage.insert_frames(&[record])?;
                sess.frame_count = idx;
                self.inner.storage.upsert_session(&sess)?;
                (path.to_string_lossy().to_string(), ts_sec, idx)
            }
        } else if !from_cache && !primary_bytes.is_empty() {
            let captures_dir = self.inner.storage.data_dir().join("captures");
            tokio::fs::create_dir_all(&captures_dir).await?;
            let path = captures_dir.join(&file_name);
            tokio::fs::write(&path, primary_bytes.as_ref())
                .await
                .with_context(|| format!("failed to write screenshot to {}", path.display()))?;
            (path.to_string_lossy().to_string(), 0.0, 0)
        } else {
            (String::new(), 0.0, 0)
        };

        let mime_type = primary_format.mime_type().to_string();

        if !primary_bytes.is_empty() && (!from_cache || req.save_to_session.is_some()) {
            {
                let mut live = self.inner.latest_frame.write().await;
                *live = Some(LiveFrame {
                    capture_id,
                    session_id: req.save_to_session,
                    index: frame_index,
                    timestamp_sec,
                    width: primary_width,
                    height: primary_height,
                    dhash: primary_dhash.clone(),
                    diff_score: 1.0,
                    reason: "manual".to_string(),
                    mime_type: mime_type.clone(),
                    bytes: Arc::clone(&primary_bytes),
                    jpeg_bytes: primary_jpeg_bytes,
                    file_path: if file_path_str.is_empty() {
                        None
                    } else {
                        Some(file_path_str.clone())
                    },
                    captured_at,
                    transform: Some(primary_transform.clone()),
                });
            }

            self.inner.bus.publish(DaemonEvent::FrameCaptured {
                session_id: req.save_to_session,
                index: frame_index,
                timestamp_sec,
                file_path: file_path_str.clone(),
                dhash: primary_dhash.clone(),
                diff_score: 1.0,
                reason: "manual".to_string(),
            });
        }

        Ok(CapturedScreenshot {
            capture_id,
            session_id: req.save_to_session,
            timestamp_sec,
            width: primary_width,
            height: primary_height,
            dhash: primary_dhash,
            mime_type,
            file_path: file_path_str,
            captured_at,
            from_cache,
            unchanged: false,
            transform: Some(primary_transform),
            regions: region_outputs,
            bytes: primary_bytes,
        })
    }

    pub async fn start_recording(&self, req: StartRecordingRequest) -> Result<Session> {
        // Hold the active lock only briefly to ensure no recording is already running.
        {
            let guard = self.inner.active.lock().await;
            if let Some(ref rec) = *guard {
                return Err(anyhow!(
                    "recording already active (session {})",
                    rec.session.id
                ));
            }
        }

        let fps = req
            .fps
            .unwrap_or(self.inner.config.capture.default_fps)
            .clamp(1, 60);
        let input_args = self
            .inner
            .backend
            .ffmpeg_input_args(&req.target, fps)
            .context("failed to build capture backend FFmpeg input args")?;

        let encoder = self
            .probe_ffmpeg_cached()
            .await
            .map(|i| i.selected_encoder)
            .unwrap_or_else(|| "libx264".to_string());

        let defaults = self.extraction_config().await;
        let block_diff_threshold = defaults.dedup_block_diff_threshold;
        let opts = req.extraction.unwrap_or(ExtractionOptions {
            mode: defaults.mode,
            preset: defaults.preset,
            format: defaults.format,
            scene_threshold: defaults.scene_threshold,
            heartbeat_sec: defaults.heartbeat_sec,
            fps: defaults.default_fps,
            start_sec: None,
            end_sec: None,
            max_frames: defaults.max_frames,
            dedup_enabled: defaults.dedup_enabled,
            dedup_max_hamming: defaults.dedup_max_hamming,
            contact_sheet: None,
        });

        let session_id = Uuid::new_v4();
        let (session_dir, frames_dir, sheets_dir) =
            self.inner.storage.ensure_session_dirs(session_id)?;
        let video_path = session_dir.join("recording.mkv");
        let video_path_str = video_path.to_string_lossy().to_string();
        let started_at = Utc::now();
        let title = req
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| format!("Recording {}", started_at.format("%Y-%m-%d %H:%M UTC")));

        // Optionally mirror recording start to VoxTray before launching.
        let want_voxtray = req
            .link_voxtray
            .unwrap_or_else(|| self.inner.voxtray_auto_link.load(Ordering::SeqCst))
            && self.inner.voxtray.is_enabled();

        let (voxtray_linked, voxtray_session_id) = if want_voxtray {
            match self.inner.voxtray.start_recording(&title, &req.tags).await {
                Ok(vt_id) => (true, vt_id),
                Err(err) => {
                    tracing::warn!("VoxTray auto-link unavailable during start_recording: {err}");
                    (false, None)
                }
            }
        } else {
            (false, None)
        };

        let ff_args =
            pipeline::build_dual_branch_live_args(&input_args, &video_path_str, &encoder, &opts);
        let mut child = Command::new(&self.inner.ffmpeg_bin)
            .args(&ff_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| {
                format!(
                    "failed to spawn `{}` with args {ff_args:?}",
                    self.inner.ffmpeg_bin
                )
            })?;

        let stdout = child.stdout.take().context("missing ffmpeg stdout pipe")?;
        let stderr = child.stderr.take().context("missing ffmpeg stderr pipe")?;

        let target_key = capture_target_key(&req.target);
        let source_display_id = target_display_id(&req.target);

        let session = Session {
            id: session_id,
            title: title.clone(),
            status: SessionStatus::Recording,
            tags: req.tags,
            target: req.target,
            created_at: started_at,
            ended_at: None,
            duration_sec: None,
            video_path: Some(video_path_str),
            frame_count: 0,
            sheet_count: 0,
            voxtray_session_id: voxtray_session_id.clone(),
            extraction: opts.clone(),
        };
        self.inner.storage.upsert_session(&session)?;

        let pts_queue: Arc<StdMutex<VecDeque<f64>>> = Arc::new(StdMutex::new(VecDeque::new()));
        let pts_queue_err = pts_queue.clone();
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if let Some(info) = parser::parse_showinfo_line(&line) {
                    if let Ok(mut q) = pts_queue_err.lock() {
                        q.push_back(info.pts_time);
                        if q.len() > 2048 {
                            q.pop_front();
                        }
                    }
                }
            }
        });

        let paused = Arc::new(AtomicBool::new(false));
        let kept_frames: Arc<StdMutex<Vec<FrameRecord>>> = Arc::new(StdMutex::new(Vec::new()));

        // Decouple FFmpeg stdout draining from CPU decode/dedup/encode via a bounded channel
        // with `try_send`, dropping preview frames under backpressure so Branch 1 `.mkv` never stalls.
        let (frame_tx, mut frame_rx) =
            tokio::sync::mpsc::channel::<(Vec<u8>, Option<f64>)>(LIVE_FRAME_CHANNEL_CAPACITY);

        let paused_for_drain = paused.clone();
        let pts_queue_out = pts_queue;
        let drain_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut chunk = vec![0u8; 64 * 1024];
            let mut splitter = parser::JpegPipeSplitter::new();

            loop {
                let n = match reader.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(err) => {
                        tracing::debug!("live ffmpeg stdout read ended: {err}");
                        break;
                    }
                };

                for jpeg_bytes in splitter.push(&chunk[..n]) {
                    let popped_pts = pts_queue_out.lock().ok().and_then(|mut q| q.pop_front());
                    // Always drain stdout even when paused so FFmpeg never blocks the MKV branch.
                    if paused_for_drain.load(Ordering::Acquire) {
                        continue;
                    }
                    match frame_tx.try_send((jpeg_bytes, popped_pts)) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            tracing::debug!(
                                "live preview channel full; dropping preview frame to keep MKV branch unblocked"
                            );
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            return;
                        }
                    }
                }
            }
        });

        let inner_for_task = self.inner.clone();
        let paused_for_task = paused.clone();
        let kept_for_task = kept_frames.clone();
        let frames_dir_task = frames_dir.clone();
        let opts_task = opts.clone();
        let frame_task = tokio::spawn(async move {
            let mut prev_fp: Option<change_detect::FrameFingerprint> = None;
            let mut saved_count: usize = 0;

            let reason_label = match opts_task.mode {
                ExtractionMode::Hybrid => "hybrid",
                ExtractionMode::Scene => "scene",
                ExtractionMode::Fps => "fps",
                ExtractionMode::Range => "range",
            };

            while let Some((jpeg_bytes, popped_pts)) = frame_rx.recv().await {
                if paused_for_task.load(Ordering::Acquire) {
                    continue;
                }
                let opts_bg = opts_task.clone();
                let prev_fp_bg = prev_fp;
                let processed =
                    tokio::task::spawn_blocking(move || -> Option<ProcessedLiveFrame> {
                        let img = match image::load_from_memory_with_format(
                            &jpeg_bytes,
                            image::ImageFormat::Jpeg,
                        ) {
                            Ok(i) => i,
                            Err(err) => {
                                tracing::debug!("skipping undecodable live JPEG frame: {err}");
                                return None;
                            }
                        };

                        let fp = change_detect::compute_fingerprint(&img);
                        let (is_dup, hamming_opt) = match prev_fp_bg {
                            Some(prev) => {
                                let (dup, dist, _delta) = change_detect::is_duplicate(
                                    &prev,
                                    &fp,
                                    opts_bg.dedup_max_hamming,
                                    block_diff_threshold,
                                );
                                (dup, Some(dist))
                            }
                            None => (false, None),
                        };
                        if opts_bg.dedup_enabled && is_dup {
                            return None;
                        }

                        let max_edge = opts_bg.preset.max_edge();
                        let needs_resize =
                            max_edge > 0 && img.width().max(img.height()) > max_edge;

                        let (final_img, encoded, pre_jpeg) = if !needs_resize {
                            let raw_jpeg_arc: Arc<[u8]> = Arc::from(jpeg_bytes);
                            if opts_bg.format == FrameFormat::Jpeg {
                                // Pass through FFmpeg's already-scaled JPEG with zero re-encode.
                                (img, Arc::clone(&raw_jpeg_arc), Some(raw_jpeg_arc))
                            } else {
                                let quality = dedup::preset_jpeg_quality(max_edge);
                                let enc_bytes = match dedup::encode_image_with_options(
                                    &img,
                                    dedup::EncodeOptions {
                                        format: opts_bg.format,
                                        quality,
                                        lossless: matches!(
                                            opts_bg.format,
                                            FrameFormat::Png | FrameFormat::Webp
                                        ),
                                        fast_png: true,
                                    },
                                ) {
                                    Ok(b) => Arc::from(b),
                                    Err(err) => {
                                        tracing::warn!("failed to encode live frame: {err}");
                                        return None;
                                    }
                                };
                                // Preserve FFmpeg's MJPEG bytes so MJPEG subscribers never transcode.
                                (img, enc_bytes, Some(raw_jpeg_arc))
                            }
                        } else {
                            let resized = dedup::resize_max_edge_fast(
                                img,
                                max_edge,
                                dedup::DEFAULT_FAST_RESIZE_FILTER,
                            );
                            let quality = dedup::preset_jpeg_quality(max_edge);
                            let enc_bytes = match dedup::encode_image_with_options(
                                &resized,
                                dedup::EncodeOptions {
                                    format: opts_bg.format,
                                    quality,
                                    lossless: matches!(
                                        opts_bg.format,
                                        FrameFormat::Png | FrameFormat::Webp
                                    ),
                                    fast_png: true,
                                },
                            ) {
                                Ok(b) => Arc::from(b),
                                Err(err) => {
                                    tracing::warn!("failed to encode live frame: {err}");
                                    return None;
                                }
                            };
                            let pre_jpeg = if opts_bg.format == FrameFormat::Jpeg {
                                Some(Arc::clone(&enc_bytes))
                            } else {
                                dedup::encode_image_with_options(
                                    &resized,
                                    dedup::EncodeOptions {
                                        format: FrameFormat::Jpeg,
                                        quality: 80,
                                        lossless: false,
                                        fast_png: false,
                                    },
                                )
                                .ok()
                                .map(Arc::from)
                            };
                            (resized, enc_bytes, pre_jpeg)
                        };

                        let (width, height) = (final_img.width(), final_img.height());
                        Some(ProcessedLiveFrame {
                            image: Arc::new(final_img),
                            fingerprint: fp,
                            hamming: hamming_opt,
                            width,
                            height,
                            encoded,
                            jpeg_bytes: pre_jpeg,
                        })
                    })
                    .await;

                let frame = match processed {
                    Ok(Some(f)) => f,
                    Ok(None) => continue,
                    Err(err) => {
                        tracing::warn!("live frame processing task failed: {err}");
                        continue;
                    }
                };

                // Re-check paused after off-thread decode/encode so a frame that was in-flight
                // when `pause_recording()` ran never writes to disk, updates `latest_frame`, or
                // emits `FrameCaptured`.
                if paused_for_task.load(Ordering::Acquire) {
                    continue;
                }

                prev_fp = Some(frame.fingerprint);

                let now = Utc::now();
                let capture_id = Uuid::new_v4();
                let ts_sec = popped_pts
                    .unwrap_or_else(|| {
                        ((now - started_at).num_milliseconds() as f64 / 1000.0).max(0.0)
                    })
                    .max(0.0);
                let dhash = dedup::format_dhash(frame.fingerprint.dhash);
                let diff_score = frame.hamming.map(|d| d as f32 / 64.0).unwrap_or(1.0);
                let mime_type = opts_task.format.mime_type().to_string();

                let approx_bytes = CachedRawFrame::estimate_image_bytes(&frame.image);
                let cached_raw = CachedRawFrame {
                    capture_id,
                    captured_at: now,
                    target_key: target_key.clone(),
                    dhash: dhash.clone(),
                    source_width: frame.width,
                    source_height: frame.height,
                    dpi_scale: 1.0,
                    source_display_id: source_display_id.clone(),
                    source_space: "physical_px".to_string(),
                    image: Arc::clone(&frame.image),
                    approx_bytes,
                };
                inner_for_task.raw_cache.insert(cached_raw.clone());
                let transform = cache::compute_transform_for_cached_frame(
                    &cached_raw,
                    None,
                    frame.width,
                    frame.height,
                );

                let mut file_path_opt = None;
                let mut frame_idx = saved_count;

                if saved_count < opts_task.max_frames {
                    frame_idx = saved_count + 1;
                    let ts_slug = format_ts_slug(ts_sec);
                    let fname =
                        format!("{frame_idx:05}_{ts_slug}.{}", opts_task.format.extension());
                    let fpath = frames_dir_task.join(&fname);
                    if let Err(err) = tokio::fs::write(&fpath, frame.encoded.as_ref()).await {
                        tracing::warn!("failed to write live frame {}: {err}", fpath.display());
                    } else {
                        let fpath_str = fpath.to_string_lossy().to_string();
                        let record = FrameRecord {
                            id: Uuid::new_v4(),
                            session_id,
                            index: frame_idx,
                            timestamp_sec: ts_sec,
                            file_path: fpath_str.clone(),
                            width: frame.width,
                            height: frame.height,
                            dhash: dhash.clone(),
                            diff_score,
                            reason: reason_label.to_string(),
                            created_at: now,
                        };
                        if let Err(err) = inner_for_task
                            .storage
                            .insert_frames(std::slice::from_ref(&record))
                        {
                            tracing::warn!("failed to insert live frame record: {err}");
                        }
                        if let Ok(mut list) = kept_for_task.lock() {
                            list.push(record);
                        }
                        saved_count = frame_idx;
                        file_path_opt = Some(fpath_str);
                    }
                }

                {
                    let mut live = inner_for_task.latest_frame.write().await;
                    *live = Some(LiveFrame {
                        capture_id,
                        session_id: Some(session_id),
                        index: frame_idx,
                        timestamp_sec: ts_sec,
                        width: frame.width,
                        height: frame.height,
                        dhash: dhash.clone(),
                        diff_score,
                        reason: reason_label.to_string(),
                        mime_type,
                        bytes: frame.encoded,
                        jpeg_bytes: frame.jpeg_bytes,
                        file_path: file_path_opt.clone(),
                        captured_at: now,
                        transform: Some(transform),
                    });
                }

                inner_for_task.bus.publish(DaemonEvent::FrameCaptured {
                    session_id: Some(session_id),
                    index: frame_idx,
                    timestamp_sec: ts_sec,
                    file_path: file_path_opt.unwrap_or_default(),
                    dhash,
                    diff_score,
                    reason: reason_label.to_string(),
                });
            }
        });

        let voxtray_sse_task = if voxtray_linked {
            Some(self.inner.voxtray.spawn_sse_listener(
                session_id,
                started_at,
                self.inner.storage.clone(),
                self.inner.bus.clone(),
            ))
        } else {
            None
        };

        {
            let mut guard = self.inner.active.lock().await;
            *guard = Some(ActiveRecording {
                session: session.clone(),
                video_path: video_path.clone(),
                sheets_dir,
                child,
                paused,
                drain_task: Some(drain_task),
                frame_task: Some(frame_task),
                stderr_task: Some(stderr_task),
                kept_frames,
                voxtray_sse_task,
                voxtray_linked,
                started_at,
            });
        }
        {
            let mut last = self.inner.last_recording_video.write().await;
            *last = Some(video_path);
        }

        self.inner.bus.publish(DaemonEvent::SessionStarted {
            session_id,
            title,
            voxtray_session_id,
        });
        self.inner.bus.publish(DaemonEvent::SessionStateChanged {
            session_id,
            status: SessionStatus::Recording,
        });

        Ok(session)
    }

    pub async fn pause_recording(&self) -> Result<Session> {
        let (session, voxtray_linked) = {
            let mut guard = self.inner.active.lock().await;
            let rec = guard
                .as_mut()
                .ok_or_else(|| anyhow!("no active recording to pause"))?;
            rec.paused.store(true, Ordering::SeqCst);
            rec.session.status = SessionStatus::Paused;
            self.inner.storage.upsert_session(&rec.session)?;
            let ts = ((Utc::now() - rec.started_at).num_milliseconds() as f64 / 1000.0).max(0.0);
            let _ = self.inner.storage.append_event(&SessionEventRecord {
                id: Uuid::new_v4(),
                session_id: rec.session.id,
                timestamp_sec: ts,
                kind: "state".to_string(),
                text: "Recording paused".to_string(),
                metadata: serde_json::json!({ "status": "paused" }),
                created_at: Utc::now(),
            });
            (rec.session.clone(), rec.voxtray_linked)
        };

        self.inner.bus.publish(DaemonEvent::SessionStateChanged {
            session_id: session.id,
            status: SessionStatus::Paused,
        });

        if voxtray_linked {
            if let Err(err) = self.inner.voxtray.pause_recording().await {
                tracing::warn!("failed to mirror pause to VoxTray: {err}");
            }
        }
        Ok(session)
    }

    pub async fn resume_recording(&self) -> Result<Session> {
        let (session, voxtray_linked) = {
            let mut guard = self.inner.active.lock().await;
            let rec = guard
                .as_mut()
                .ok_or_else(|| anyhow!("no active recording to resume"))?;
            rec.paused.store(false, Ordering::SeqCst);
            rec.session.status = SessionStatus::Recording;
            self.inner.storage.upsert_session(&rec.session)?;
            let ts = ((Utc::now() - rec.started_at).num_milliseconds() as f64 / 1000.0).max(0.0);
            let _ = self.inner.storage.append_event(&SessionEventRecord {
                id: Uuid::new_v4(),
                session_id: rec.session.id,
                timestamp_sec: ts,
                kind: "state".to_string(),
                text: "Recording resumed".to_string(),
                metadata: serde_json::json!({ "status": "recording" }),
                created_at: Utc::now(),
            });
            (rec.session.clone(), rec.voxtray_linked)
        };

        self.inner.bus.publish(DaemonEvent::SessionStateChanged {
            session_id: session.id,
            status: SessionStatus::Recording,
        });

        if voxtray_linked {
            if let Err(err) = self.inner.voxtray.resume_recording().await {
                tracing::warn!("failed to mirror resume to VoxTray: {err}");
            }
        }
        Ok(session)
    }

    pub async fn stop_recording(&self, build_contact_sheet: bool) -> Result<Session> {
        let mut rec = {
            let mut guard = self.inner.active.lock().await;
            guard
                .take()
                .ok_or_else(|| anyhow!("no active recording to stop"))?
        };

        if let Some(handle) = rec.voxtray_sse_task.take() {
            handle.abort();
        }

        // Graceful `q\n` stop finalizes the MKV container cleanly before falling back to kill.
        if let Err(err) = ffmpeg::graceful_stop(&mut rec.child, Duration::from_secs(5)).await {
            tracing::warn!("error while stopping ffmpeg recording: {err}");
        }

        // Drain stdout reader, frame worker, and stderr reader tasks cleanly.
        if let Some(handle) = rec.drain_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
        if let Some(handle) = rec.frame_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
        if let Some(handle) = rec.stderr_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }

        let ended_at = Utc::now();
        let session_id = rec.session.id;

        let frames = self
            .inner
            .storage
            .list_frames(session_id)
            .unwrap_or_else(|_| rec.kept_frames.lock().map(|g| g.clone()).unwrap_or_default());

        let mut sheets: Vec<ContactSheetRecord> = Vec::new();
        let grid = if build_contact_sheet {
            Some(rec.session.extraction.contact_sheet.unwrap_or((2, 2)))
        } else {
            rec.session.extraction.contact_sheet
        };

        if let Some((cols, rows)) = grid {
            if !frames.is_empty() {
                let per_sheet = (cols.max(1) * rows.max(1)) as usize;
                for (sheet_i, chunk_frames) in frames.chunks(per_sheet).enumerate() {
                    let sheet_idx = sheet_i + 1;
                    let sheet_path = rec.sheets_dir.join(format!("sheet_{sheet_idx:03}.jpg"));
                    let input_strs: Vec<String> = chunk_frames
                        .iter()
                        .map(|f| f.file_path.clone())
                        .collect();
                    let cs_args = pipeline::build_contact_sheet_args(
                        &input_strs,
                        &sheet_path.to_string_lossy(),
                        cols,
                        rows,
                        480,
                    );
                    match Command::new(&self.inner.ffmpeg_bin)
                        .args(&cs_args)
                        .output()
                        .await
                    {
                        Ok(out) if out.status.success() && sheet_path.exists() => {
                            sheets.push(ContactSheetRecord {
                                id: Uuid::new_v4(),
                                session_id,
                                index: sheet_idx,
                                start_sec: chunk_frames
                                    .first()
                                    .map(|f| f.timestamp_sec)
                                    .unwrap_or(0.0),
                                end_sec: chunk_frames
                                    .last()
                                    .map(|f| f.timestamp_sec)
                                    .unwrap_or(0.0),
                                cols,
                                rows,
                                frame_count: chunk_frames.len(),
                                file_path: sheet_path.to_string_lossy().to_string(),
                            });
                        }
                        Ok(out) => {
                            tracing::warn!(
                                "contact sheet {sheet_idx} failed: {}",
                                String::from_utf8_lossy(&out.stderr)
                            );
                        }
                        Err(err) => {
                            tracing::warn!("failed to run ffmpeg for contact sheet: {err}");
                        }
                    }
                }
                if !sheets.is_empty() {
                    self.inner.storage.insert_sheets(&sheets)?;
                }
            }
        }

        let probed_dur = ffmpeg::probe_duration_sec(
            &self.inner.ffmpeg_bin,
            &rec.video_path.to_string_lossy(),
        )
        .await;
        let wall_dur = ((ended_at - rec.started_at).num_milliseconds() as f64 / 1000.0).max(0.0);

        rec.session.status = SessionStatus::Completed;
        rec.session.ended_at = Some(ended_at);
        rec.session.duration_sec = probed_dur.or(Some(wall_dur));
        rec.session.frame_count = frames.len();
        rec.session.sheet_count = sheets.len();

        self.inner.storage.upsert_session(&rec.session)?;
        self.inner
            .storage
            .write_manifest(&rec.session, &frames, &sheets)?;

        if rec.voxtray_linked {
            if let Err(err) = self.inner.voxtray.stop_recording().await {
                tracing::warn!("failed to mirror stop to VoxTray: {err}");
            }
        }

        self.inner.bus.publish(DaemonEvent::SessionStateChanged {
            session_id,
            status: SessionStatus::Completed,
        });
        self.inner.bus.publish(DaemonEvent::SessionEnded {
            session_id,
            frame_count: rec.session.frame_count,
            duration_sec: rec.session.duration_sec,
        });

        Ok(rec.session.clone())
    }

    pub async fn toggle_recording(&self) -> Result<Session> {
        let is_active = self.inner.active.lock().await.is_some();
        if is_active {
            self.stop_recording(false).await
        } else {
            self.start_recording(StartRecordingRequest::default()).await
        }
    }

    pub async fn save_clip_buffer(&self, last_seconds: u32) -> Result<ExtractionResult> {
        let secs = if last_seconds == 0 {
            self.inner.config.capture.rolling_buffer_sec.max(1)
        } else {
            last_seconds
        };

        let (source_video, live_started_at) = {
            let guard = self.inner.active.lock().await;
            if let Some(ref rec) = *guard {
                (Some(rec.video_path.clone()), Some(rec.started_at))
            } else {
                (None, None)
            }
        };

        let video_path = match source_video {
            Some(p) if p.exists() => p,
            _ => {
                let last = self.inner.last_recording_video.read().await.clone();
                if let Some(p) = last.filter(|p| p.exists()) {
                    p
                } else {
                    let sessions = self.inner.storage.list_sessions(25)?;
                    sessions
                        .into_iter()
                        .filter_map(|s| s.video_path.map(PathBuf::from))
                        .find(|p| p.exists())
                        .ok_or_else(|| {
                            anyhow!("no active recording or recent session video available for clip buffer")
                        })?
                }
            }
        };

        let probed_duration = ffmpeg::probe_duration_sec(
            &self.inner.ffmpeg_bin,
            &video_path.to_string_lossy(),
        )
        .await;
        let total_duration = probed_duration.or_else(|| {
            live_started_at
                .map(|t| ((Utc::now() - t).num_milliseconds() as f64 / 1000.0).max(0.0))
        });

        let start_sec = total_duration.map(|d| (d - secs as f64).max(0.0));
        let defaults = self.extraction_config().await;
        let fps = if secs <= 2 {
            1.0
        } else {
            defaults.default_fps.max(0.5)
        };

        let opts = ExtractionOptions {
            mode: ExtractionMode::Range,
            preset: defaults.preset,
            format: defaults.format,
            scene_threshold: defaults.scene_threshold,
            heartbeat_sec: defaults.heartbeat_sec,
            fps,
            start_sec,
            end_sec: total_duration,
            max_frames: defaults.max_frames,
            dedup_enabled: defaults.dedup_enabled,
            dedup_max_hamming: defaults.dedup_max_hamming,
            contact_sheet: None,
        };

        self.extract_video(
            &video_path,
            Some(format!("Clip buffer (last {secs}s)")),
            vec!["clip-buffer".to_string()],
            opts,
        )
        .await
    }

    pub async fn extract_video(
        &self,
        video_path: &Path,
        title: Option<String>,
        tags: Vec<String>,
        opts: ExtractionOptions,
    ) -> Result<ExtractionResult> {
        ffmpeg::extract_frames_to_session(
            &self.inner.ffmpeg_bin,
            &self.inner.storage,
            &self.inner.bus,
            video_path,
            title,
            tags,
            opts,
            None,
        )
        .await
    }

    pub async fn annotate_session(
        &self,
        session_id: Uuid,
        timestamp_sec: Option<f64>,
        text: String,
    ) -> Result<SessionEventRecord> {
        let session = self
            .inner
            .storage
            .get_session(session_id)?
            .ok_or_else(|| anyhow!("session {session_id} not found"))?;

        let ts = if let Some(explicit) = timestamp_sec {
            explicit.max(0.0)
        } else {
            let guard = self.inner.active.lock().await;
            if let Some(rec) = guard.as_ref().filter(|r| r.session.id == session_id) {
                ((Utc::now() - rec.started_at).num_milliseconds() as f64 / 1000.0).max(0.0)
            } else {
                session.duration_sec.unwrap_or(0.0).max(0.0)
            }
        };

        let record = SessionEventRecord {
            id: Uuid::new_v4(),
            session_id,
            timestamp_sec: ts,
            kind: "bookmark".to_string(),
            text: text.clone(),
            metadata: serde_json::json!({}),
            created_at: Utc::now(),
        };
        self.inner.storage.append_event(&record)?;
        self.inner.bus.publish(DaemonEvent::BookmarkAdded {
            session_id,
            timestamp_sec: ts,
            text,
        });
        Ok(record)
    }

    pub async fn get_meeting_bundle(&self, session_id: Uuid) -> Result<MeetingBundle> {
        let session = self
            .inner
            .storage
            .get_session(session_id)?
            .ok_or_else(|| anyhow!("session {session_id} not found"))?;
        let frames = self.inner.storage.list_frames(session_id)?;
        let sheets = self.inner.storage.list_sheets(session_id)?;
        let events = self.inner.storage.list_events(session_id)?;

        let voxtray_transcript = if let Some(vt_id) = session.voxtray_session_id.as_deref() {
            match self.inner.voxtray.get_transcript(vt_id).await {
                Ok(t) => Some(t),
                Err(err) => {
                    tracing::debug!("VoxTray transcript unavailable for {vt_id}: {err}");
                    None
                }
            }
        } else {
            None
        };

        Ok(MeetingBundle {
            session,
            frames,
            sheets,
            events,
            voxtray_transcript,
        })
    }
}

fn capture_target_key(target: &CaptureTarget) -> String {
    match target {
        CaptureTarget::PrimaryDisplay => "primary".to_string(),
        CaptureTarget::Display { id, .. } => format!("display:{id}"),
        CaptureTarget::Window { id, .. } => format!("window:{id}"),
        CaptureTarget::Region { rect } => {
            format!("region:{},{},{}x{}", rect.x, rect.y, rect.width, rect.height)
        }
        CaptureTarget::VideoFile { path } => format!("video:{path}"),
    }
}

fn target_display_id(target: &CaptureTarget) -> Option<String> {
    match target {
        CaptureTarget::Display { id, .. } => Some(id.clone()),
        _ => None,
    }
}

fn scaled_dimensions(w: u32, h: u32, max_edge: u32) -> (u32, u32) {
    let longest = w.max(h);
    if longest <= max_edge || max_edge == 0 {
        return (w, h);
    }
    let scale = max_edge as f32 / longest as f32;
    let nw = ((w as f32 * scale).round() as u32).max(1);
    let nh = ((h as f32 * scale).round() as u32).max(1);
    (nw, nh)
}

/// Zero-copy 64-bit dHash over a clamped sub-rectangle of `img` (used on `VariantCache` hits
/// without allocating a cropped buffer).
fn compute_dhash_in_rect(img: &DynamicImage, rect: RegionRect) -> u64 {
    let x0_base = rect.x.max(0) as u32;
    let y0_base = rect.y.max(0) as u32;
    let w = rect.width.min(img.width().saturating_sub(x0_base));
    let h = rect.height.min(img.height().saturating_sub(y0_base));
    if w == 0 || h == 0 {
        return 0;
    }
    if w < 9 || h < 8 {
        let sub = img.crop_imm(x0_base, y0_base, w, h);
        return dedup::compute_dhash(&sub);
    }

    let mut xs = [0u32; 10];
    for (i, slot) in xs.iter_mut().enumerate() {
        *slot = x0_base + ((i as u32 * w) / 9);
    }
    let mut ys = [0u32; 9];
    for (i, slot) in ys.iter_mut().enumerate() {
        *slot = y0_base + ((i as u32 * h) / 8);
    }

    let mut grid = [0u8; 72];
    for gy in 0..8 {
        let (y0, y1) = (ys[gy], ys[gy + 1]);
        let step_y = ((y1 - y0) / 8).max(1);
        for gx in 0..9 {
            let (x0, x1) = (xs[gx], xs[gx + 1]);
            let step_x = ((x1 - x0) / 8).max(1);
            let mut sum = 0u64;
            let mut cnt = 0u64;
            let mut y = y0;
            while y < y1 {
                let mut x = x0;
                while x < x1 {
                    let p = img.get_pixel(x, y).0;
                    let luma = (299 * u32::from(p[0])
                        + 587 * u32::from(p[1])
                        + 114 * u32::from(p[2])
                        + 500)
                        / 1000;
                    sum += u64::from(luma);
                    cnt += 1;
                    x += step_x;
                }
                y += step_y;
            }
            grid[gy * 9 + gx] = ((sum + cnt / 2) / cnt.max(1)) as u8;
        }
    }

    let mut hash: u64 = 0;
    let mut bit: u32 = 0;
    for y in 0..8 {
        let row = y * 9;
        for x in 0..8 {
            if grid[row + x] > grid[row + x + 1] {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    hash
}

async fn verify_encoder_usable(ffmpeg_bin: &str, encoder: &str) -> bool {
    let out = Command::new(ffmpeg_bin)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=size=128x128:d=0.1",
            "-c:v",
            encoder,
            "-frames:v",
            "1",
            "-f",
            "null",
            "-",
        ])
        .output()
        .await;
    matches!(out, Ok(o) if o.status.success())
}

fn format_ts_slug(sec: f64) -> String {
    let total = sec.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{h:02}-{m:02}-{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{DisplayInfo, PermissionStatus};
    use crate::models::RegionRect;
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;

    struct TestLavfiBackend {
        captures: Arc<AtomicUsize>,
    }

    impl TestLavfiBackend {
        fn new() -> Self {
            Self {
                captures: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait::async_trait]
    impl CaptureBackend for TestLavfiBackend {
        fn name(&self) -> &'static str {
            "test-lavfi"
        }

        async fn list_targets(&self) -> Result<TargetInventory> {
            Ok(TargetInventory {
                os: std::env::consts::OS.to_string(),
                backend: "test-lavfi".to_string(),
                displays: vec![DisplayInfo {
                    id: "0".to_string(),
                    name: "Synthetic Test Display".to_string(),
                    width: 640,
                    height: 360,
                    x: 0,
                    y: 0,
                    is_primary: true,
                }],
                windows: vec![],
                permissions: PermissionStatus {
                    screen_recording_granted: true,
                    notes: "synthetic test source".to_string(),
                },
            })
        }

        fn ffmpeg_input_args(&self, _target: &CaptureTarget, fps: u32) -> Result<Vec<String>> {
            Ok(vec![
                "-f".to_string(),
                "lavfi".to_string(),
                "-i".to_string(),
                format!("testsrc=size=320x180:rate={fps}"),
            ])
        }

        async fn capture_single_frame_jpeg(
            &self,
            ffmpeg_bin: &str,
            _target: &CaptureTarget,
        ) -> Result<Vec<u8>> {
            self.captures.fetch_add(1, Ordering::SeqCst);
            let out = Command::new(ffmpeg_bin)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=320x180:rate=1",
                    "-frames:v",
                    "1",
                    "-f",
                    "image2pipe",
                    "-c:v",
                    "mjpeg",
                    "pipe:1",
                ])
                .output()
                .await?;
            if !out.status.success() {
                anyhow::bail!("synthetic screenshot failed");
            }
            Ok(out.stdout)
        }

        async fn capture_single_frame(
            &self,
            ffmpeg_bin: &str,
            req: &SingleFrameCaptureRequest,
        ) -> Result<Vec<u8>> {
            self.captures.fetch_add(1, Ordering::SeqCst);
            let (input_args, backend_crop) = self.ffmpeg_input_args_with_crop(&req.target, 1)?;
            let effective_crop = crate::capture::merge_crop_rects(backend_crop, req.crop)?;
            crate::capture::capture_single_frame_with_ffmpeg(
                ffmpeg_bin,
                &input_args,
                effective_crop,
                req.max_edge,
                req.codec,
            )
            .await
        }

        async fn pick_region_interactive(&self) -> Result<Option<RegionRect>> {
            Ok(None)
        }
    }

    fn make_engine_with_counter() -> (TempDir, FrameTrayEngine, Arc<AtomicUsize>) {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = AppConfig::default();
        cfg.storage.data_dir = Some(dir.path().to_path_buf());
        cfg.voxtray.enabled = true;
        cfg.voxtray.base_url = "http://127.0.0.1:1".to_string();
        cfg.voxtray.auto_link_meetings = false;

        let storage = Storage::open(dir.path()).expect("storage");
        let bus = EventBus::default();
        let backend_impl = TestLavfiBackend::new();
        let counter = backend_impl.captures.clone();
        let backend: Arc<dyn CaptureBackend> = Arc::new(backend_impl);
        (dir, FrameTrayEngine::new(cfg, storage, bus, backend), counter)
    }

    fn make_engine() -> (TempDir, FrameTrayEngine) {
        let (dir, engine, _) = make_engine_with_counter();
        (dir, engine)
    }

    #[tokio::test]
    async fn status_and_voxtray_auto_link_toggle() {
        let (_dir, engine) = make_engine();
        assert!(!engine.voxtray_auto_link().await);
        engine.set_voxtray_auto_link(true).await;
        assert!(engine.voxtray_auto_link().await);

        let st = engine.status().await.expect("status");
        assert_eq!(st.state, "idle");
        assert_eq!(st.backend, "test-lavfi");
        assert!(!st.voxtray.reachable);
        assert!(st.active_session.is_none());
    }

    #[tokio::test]
    async fn pause_resume_stop_without_active_errors() {
        let (_dir, engine) = make_engine();
        assert!(engine.pause_recording().await.is_err());
        assert!(engine.resume_recording().await.is_err());
        assert!(engine.stop_recording(false).await.is_err());
    }

    #[tokio::test]
    async fn screenshot_and_recording_lifecycle() {
        let (_dir, engine) = make_engine();

        // Screenshot works and updates live frame (including pre-encoded JPEG bytes).
        let shot = engine
            .capture_screenshot(CaptureScreenshotRequest {
                target: CaptureTarget::PrimaryDisplay,
                preset: Some(FramePreset::Compact),
                format: Some(FrameFormat::Jpeg),
                save_to_session: None,
                ..Default::default()
            })
            .await
            .expect("screenshot");
        assert_eq!(shot.mime_type, "image/jpeg");
        assert!(!shot.bytes.is_empty());
        assert!(!shot.from_cache);
        assert!(!shot.unchanged);
        assert!(shot.transform.is_some());
        assert!(Path::new(&shot.file_path).exists());

        let live = engine.get_live_frame().await.expect("live frame");
        assert_eq!(live.capture_id, shot.capture_id);
        assert!(live.jpeg_bytes.is_some());

        // Start -> pause -> resume -> bookmark -> stop.
        let started = engine
            .start_recording(StartRecordingRequest {
                title: Some("Engine Lifecycle Test".to_string()),
                fps: Some(5),
                extraction: Some(ExtractionOptions {
                    mode: ExtractionMode::Fps,
                    fps: 2.0,
                    preset: FramePreset::Compact,
                    format: FrameFormat::Webp,
                    dedup_enabled: false,
                    ..ExtractionOptions::default()
                }),
                link_voxtray: Some(true), // unreachable, must fall back cleanly
                ..StartRecordingRequest::default()
            })
            .await
            .expect("start");
        assert_eq!(started.status, SessionStatus::Recording);
        assert!(engine.active_session().await.is_some());

        tokio::time::sleep(Duration::from_millis(800)).await;

        // Even during WebP recording, pre-encoded JPEG bytes are preserved for zero-transcode MJPEG.
        if let Some(rec_live) = engine.get_live_frame().await {
            if rec_live.session_id == Some(started.id) {
                assert!(
                    rec_live.jpeg_bytes.is_some(),
                    "live WebP recording must preserve FFmpeg JPEG bytes for zero-transcode MJPEG"
                );
            }
        }

        let paused = engine.pause_recording().await.expect("pause");
        assert_eq!(paused.status, SessionStatus::Paused);

        let resumed = engine.resume_recording().await.expect("resume");
        assert_eq!(resumed.status, SessionStatus::Recording);

        let bm = engine
            .annotate_session(started.id, None, "Key slide shown".to_string())
            .await
            .expect("bookmark");
        assert_eq!(bm.kind, "bookmark");

        let ended = engine.stop_recording(false).await.expect("stop");
        assert_eq!(ended.status, SessionStatus::Completed);
        assert!(engine.active_session().await.is_none());

        let bundle = engine.get_meeting_bundle(started.id).await.expect("bundle");
        assert_eq!(bundle.session.id, started.id);
        assert!(!bundle.events.is_empty());
        assert!(bundle.voxtray_transcript.is_none());
    }

    #[tokio::test]
    async fn capture_screenshot_enforces_freshness_and_explicit_cache_reuse() {
        let (_dir, engine, counter) = make_engine_with_counter();

        // Two fresh captures without source_capture_id or max_age_ms MUST invoke backend twice.
        let s1 = engine
            .capture_screenshot(CaptureScreenshotRequest {
                format: Some(FrameFormat::Png),
                ..Default::default()
            })
            .await
            .expect("shot 1");
        let s2 = engine
            .capture_screenshot(CaptureScreenshotRequest {
                format: Some(FrameFormat::Png),
                ..Default::default()
            })
            .await
            .expect("shot 2");
        assert!(!s1.from_cache);
        assert!(!s2.from_cache);
        assert_ne!(s1.capture_id, s2.capture_id);
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        // Explicit `max_age_ms > 0` reuses cached raw frame without invoking FFmpeg again.
        let s3 = engine
            .capture_screenshot(CaptureScreenshotRequest {
                format: Some(FrameFormat::Jpeg),
                max_age_ms: Some(5_000),
                ..Default::default()
            })
            .await
            .expect("shot 3 from max_age_ms cache");
        assert!(s3.from_cache);
        assert_eq!(s3.capture_id, s2.capture_id);
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        // Explicit `source_capture_id` crops from cached frame in-memory (0 FFmpeg calls).
        let crop_rect = RegionRect {
            x: 20,
            y: 10,
            width: 120,
            height: 80,
        };
        let cropped = engine
            .capture_screenshot(CaptureScreenshotRequest {
                source_capture_id: Some(s1.capture_id),
                crop: Some(crop_rect),
                format: Some(FrameFormat::Png),
                ..Default::default()
            })
            .await
            .expect("crop from source_capture_id");
        assert!(cropped.from_cache);
        assert_eq!(cropped.capture_id, s1.capture_id);
        assert_eq!((cropped.width, cropped.height), (120, 80));
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        let tf = cropped.transform.expect("transform metadata");
        assert_eq!(tf.crop_rect, Some(crop_rect));
        assert_eq!(tf.map_output_to_source(10.0, 5.0), (30.0, 15.0));

        // Second identical crop hits VariantCache!
        let hits_before = engine.variant_cache_stats().hits;
        let cropped2 = engine
            .capture_screenshot(CaptureScreenshotRequest {
                source_capture_id: Some(s1.capture_id),
                crop: Some(crop_rect),
                format: Some(FrameFormat::Png),
                ..Default::default()
            })
            .await
            .expect("variant cache hit");
        assert_eq!(cropped2.bytes.as_ref(), cropped.bytes.as_ref());
        assert_eq!(engine.variant_cache_stats().hits, hits_before + 1);

        // Unknown source_capture_id must error explicitly (never silently capture fresh).
        let err = engine
            .capture_screenshot(CaptureScreenshotRequest {
                source_capture_id: Some(Uuid::new_v4()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"));
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn capture_screenshot_multi_region_lazy_metadata_and_only_if_changed() {
        let (_dir, engine, counter) = make_engine_with_counter();

        // 1. Multi-region extraction from ONE single capture.
        let multi = engine
            .capture_screenshot(CaptureScreenshotRequest {
                regions: vec![
                    RegionCropRequest {
                        label: Some("top_left".to_string()),
                        rect: RegionRect {
                            x: 0,
                            y: 0,
                            width: 100,
                            height: 60,
                        },
                    },
                    RegionCropRequest {
                        label: Some("bottom_right".to_string()),
                        rect: RegionRect {
                            x: 160,
                            y: 90,
                            width: 160,
                            height: 90,
                        },
                    },
                ],
                ..Default::default()
            })
            .await
            .expect("multi-region capture");
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(multi.regions.len(), 2);
        assert_eq!(multi.regions[0].label.as_deref(), Some("top_left"));
        assert_eq!((multi.regions[0].width, multi.regions[0].height), (100, 60));
        assert!(!multi.regions[0].bytes.is_empty());
        assert_eq!(multi.regions[1].label.as_deref(), Some("bottom_right"));
        assert_eq!((multi.regions[1].width, multi.regions[1].height), (160, 90));
        assert!(!multi.regions[1].bytes.is_empty());
        assert!(
            multi.bytes.is_empty(),
            "multi-region capture should omit full-screen bytes unless explicitly requested"
        );

        // 2. Lazy capture (`include_image: false`) returns metadata + capture_id, then crop lazily.
        let lazy = engine
            .capture_screenshot(CaptureScreenshotRequest {
                include_image: Some(false),
                ..Default::default()
            })
            .await
            .expect("lazy capture");
        assert!(lazy.bytes.is_empty());
        assert!(lazy.file_path.is_empty());
        assert_eq!((lazy.width, lazy.height), (320, 180));
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        let derived = engine
            .derive_variant_from_cache(
                lazy.capture_id,
                None,
                Some(ImageProfile::RegionCrop),
                Some(FrameFormat::Png),
                None,
                Some(RegionRect {
                    x: 10,
                    y: 20,
                    width: 80,
                    height: 40,
                }),
            )
            .await
            .expect("lazy derive");
        assert_eq!((derived.width, derived.height), (80, 40));
        assert!(derived.bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]));
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        // 3. `only_if_changed` with matching `last_hash` returns unchanged=true and empty bytes.
        let unchanged = engine
            .capture_screenshot(CaptureScreenshotRequest {
                only_if_changed: true,
                last_hash: Some(lazy.dhash.clone()),
                max_hamming: Some(2),
                ..Default::default()
            })
            .await
            .expect("only_if_changed capture");
        assert!(unchanged.unchanged);
        assert!(unchanged.bytes.is_empty());
    }

    #[tokio::test]
    async fn storage_retention_prunes_excess_captures() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = AppConfig::default();
        cfg.storage.data_dir = Some(dir.path().to_path_buf());
        cfg.storage.max_captures_count = 2;
        cfg.storage.capture_retention_hours = 72;
        cfg.voxtray.enabled = false;

        let storage = Storage::open(dir.path()).expect("storage");
        let captures_dir = dir.path().join("captures");
        std::fs::create_dir_all(&captures_dir).unwrap();
        for i in 0..4 {
            std::fs::write(captures_dir.join(format!("shot_{i}.png")), b"dummy").unwrap();
        }

        let engine = FrameTrayEngine::new(
            cfg,
            storage,
            EventBus::default(),
            Arc::new(TestLavfiBackend::new()),
        );
        let report = engine.run_storage_retention().await.expect("retention");
        assert!(report.pruned_captures <= 2);
        let remaining = std::fs::read_dir(&captures_dir).unwrap().count();
        assert_eq!(remaining, 2);
    }

    #[tokio::test]
    async fn max_age_ms_does_not_downgrade_resolution_for_higher_profile() {
        struct CountingSyntheticBackend {
            inner: crate::capture::SyntheticCaptureBackend,
            captures: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl CaptureBackend for CountingSyntheticBackend {
            fn name(&self) -> &'static str {
                "counting-synthetic"
            }

            async fn list_targets(&self) -> Result<TargetInventory> {
                self.inner.list_targets().await
            }

            fn ffmpeg_input_args(&self, target: &CaptureTarget, fps: u32) -> Result<Vec<String>> {
                self.inner.ffmpeg_input_args(target, fps)
            }

            async fn capture_single_frame_jpeg(
                &self,
                ffmpeg_bin: &str,
                target: &CaptureTarget,
            ) -> Result<Vec<u8>> {
                self.captures.fetch_add(1, Ordering::SeqCst);
                self.inner.capture_single_frame_jpeg(ffmpeg_bin, target).await
            }

            async fn capture_single_frame(
                &self,
                ffmpeg_bin: &str,
                req: &SingleFrameCaptureRequest,
            ) -> Result<Vec<u8>> {
                self.captures.fetch_add(1, Ordering::SeqCst);
                self.inner.capture_single_frame(ffmpeg_bin, req).await
            }

            async fn pick_region_interactive(&self) -> Result<Option<RegionRect>> {
                Ok(None)
            }
        }

        let dir = TempDir::new().expect("tempdir");
        let mut cfg = AppConfig::default();
        cfg.storage.data_dir = Some(dir.path().to_path_buf());
        cfg.voxtray.enabled = false;
        let storage = Storage::open(dir.path()).expect("storage");
        let counter = Arc::new(AtomicUsize::new(0));
        let backend: Arc<dyn CaptureBackend> = Arc::new(CountingSyntheticBackend {
            inner: crate::capture::SyntheticCaptureBackend::with_size(1280, 720),
            captures: counter.clone(),
        });
        let engine = FrameTrayEngine::new(cfg, storage, EventBus::default(), backend);

        // 1. Fresh Overview capture downscales 1280x720 -> 768x432.
        let overview = engine
            .capture_screenshot(CaptureScreenshotRequest {
                profile: Some(ImageProfile::Overview),
                format: Some(FrameFormat::Jpeg),
                ..Default::default()
            })
            .await
            .expect("overview");
        assert_eq!((overview.width, overview.height), (768, 432));
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        // 2. max_age_ms with same/lower Overview profile hits cache (0 new captures).
        let overview_cached = engine
            .capture_screenshot(CaptureScreenshotRequest {
                profile: Some(ImageProfile::Overview),
                format: Some(FrameFormat::Jpeg),
                max_age_ms: Some(5_000),
                ..Default::default()
            })
            .await
            .expect("overview cached");
        assert!(overview_cached.from_cache);
        assert_eq!(overview_cached.capture_id, overview.capture_id);
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        // 3. max_age_ms with higher Standard (1280px) MUST NOT downgrade to the 768px capture.
        let standard = engine
            .capture_screenshot(CaptureScreenshotRequest {
                profile: Some(ImageProfile::Standard),
                format: Some(FrameFormat::Jpeg),
                max_age_ms: Some(5_000),
                ..Default::default()
            })
            .await
            .expect("standard fresh");
        assert!(!standard.from_cache);
        assert_eq!((standard.width, standard.height), (1280, 720));
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        // 4. Subsequent max_age_ms Overview CAN reuse the 1280px cached capture (downscale ok).
        let overview_from_standard = engine
            .capture_screenshot(CaptureScreenshotRequest {
                profile: Some(ImageProfile::Overview),
                format: Some(FrameFormat::Jpeg),
                max_age_ms: Some(5_000),
                ..Default::default()
            })
            .await
            .expect("overview from standard cache");
        assert!(overview_from_standard.from_cache);
        assert_eq!(overview_from_standard.capture_id, standard.capture_id);
        assert_eq!((overview_from_standard.width, overview_from_standard.height), (768, 432));
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        // 5. Explicit `source_capture_id` still reuses exact requested capture even for higher profile.
        let explicit = engine
            .capture_screenshot(CaptureScreenshotRequest {
                source_capture_id: Some(overview.capture_id),
                profile: Some(ImageProfile::Standard),
                format: Some(FrameFormat::Jpeg),
                ..Default::default()
            })
            .await
            .expect("explicit source_capture_id");
        assert!(explicit.from_cache);
        assert_eq!(explicit.capture_id, overview.capture_id);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }
}
