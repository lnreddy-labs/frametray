use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

use crate::capture::{CaptureBackend, TargetInventory};
use crate::config::{AppConfig, ExtractionConfig};
use crate::events::EventBus;
use crate::ffmpeg::{self, dedup, parser, pipeline, FfmpegInfo};
use crate::models::{
    CaptureTarget, ContactSheetRecord, DaemonEvent, ExtractionMode, ExtractionOptions,
    ExtractionResult, FrameFormat, FramePreset, FrameRecord, Session, SessionEventRecord,
    SessionStatus,
};
use crate::storage::Storage;
use crate::voxtray::{VoxTrayClient, VoxTrayStatus};

/// Latest captured or live-streamed frame held in memory for MJPEG, MCP `get_live_frame`, and previews.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveFrame {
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
    pub bytes: Vec<u8>,
    pub file_path: Option<String>,
    pub captured_at: DateTime<Utc>,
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

/// Parameters to capture a single instant screenshot.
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
}

/// Metadata and raw encoded bytes for a captured screenshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedScreenshot {
    pub session_id: Option<Uuid>,
    pub timestamp_sec: f64,
    pub width: u32,
    pub height: u32,
    pub dhash: String,
    pub mime_type: String,
    pub file_path: String,
    #[serde(skip)]
    pub bytes: Vec<u8>,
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
        if let Some(handle) = self.frame_task.take() {
            handle.abort();
        }
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
    }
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
}

/// Central orchestrator coordinating screen capture, FFmpeg dual-branch live recording,
/// frame extraction, rolling DVR clip buffer, storage, EventBus, and VoxTray pairing.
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

        Self {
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
            }),
        }
    }

    pub fn config(&self) -> &AppConfig {
        &self.inner.config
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

    pub async fn capture_screenshot(
        &self,
        req: CaptureScreenshotRequest,
    ) -> Result<CapturedScreenshot> {
        let defaults = self.extraction_config().await;
        let preset = req.preset.unwrap_or(defaults.preset);
        let format = req.format.unwrap_or(defaults.format);

        let raw_jpeg = self
            .inner
            .backend
            .capture_single_frame_jpeg(&self.inner.ffmpeg_bin, &req.target)
            .await
            .context("capture backend failed to grab screenshot")?;

        let decoded = image::load_from_memory_with_format(&raw_jpeg, image::ImageFormat::Jpeg)
            .context("failed to decode captured JPEG screenshot")?;
        let resized = dedup::resize_max_edge(decoded, preset.max_edge());
        let (width, height) = (resized.width(), resized.height());
        let hash = dedup::compute_dhash(&resized);
        let dhash = dedup::format_dhash(hash);
        let bytes = dedup::encode_image(
            &resized,
            format,
            dedup::preset_jpeg_quality(preset.max_edge()),
        )?;

        let now = Utc::now();
        let ts_ms = now.timestamp_millis();
        let file_name = format!("shot_{ts_ms}.{}", format.extension());

        let (file_path, timestamp_sec, frame_index) = if let Some(session_id) = req.save_to_session
        {
            let mut sess = self
                .inner
                .storage
                .get_session(session_id)?
                .ok_or_else(|| anyhow!("session {session_id} not found"))?;
            let (_, frames_dir, _) = self.inner.storage.ensure_session_dirs(session_id)?;
            let path = frames_dir.join(&file_name);
            std::fs::write(&path, &bytes)
                .with_context(|| format!("failed to write screenshot to {}", path.display()))?;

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
                    ((now - rec.started_at).num_milliseconds() as f64 / 1000.0).max(0.0)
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
                width,
                height,
                dhash: dhash.clone(),
                diff_score: 1.0,
                reason: "manual".to_string(),
                created_at: now,
            };
            self.inner.storage.insert_frames(&[record])?;
            sess.frame_count = idx;
            self.inner.storage.upsert_session(&sess)?;
            (path, ts_sec, idx)
        } else {
            let captures_dir = self.inner.storage.data_dir().join("captures");
            std::fs::create_dir_all(&captures_dir)?;
            let path = captures_dir.join(&file_name);
            std::fs::write(&path, &bytes)
                .with_context(|| format!("failed to write screenshot to {}", path.display()))?;
            (path, 0.0, 0)
        };

        let file_path_str = file_path.to_string_lossy().to_string();
        let mime_type = format.mime_type().to_string();

        {
            let mut live = self.inner.latest_frame.write().await;
            *live = Some(LiveFrame {
                session_id: req.save_to_session,
                index: frame_index,
                timestamp_sec,
                width,
                height,
                dhash: dhash.clone(),
                diff_score: 1.0,
                reason: "manual".to_string(),
                mime_type: mime_type.clone(),
                bytes: bytes.clone(),
                file_path: Some(file_path_str.clone()),
                captured_at: now,
            });
        }

        self.inner.bus.publish(DaemonEvent::FrameCaptured {
            session_id: req.save_to_session,
            index: frame_index,
            timestamp_sec,
            file_path: file_path_str.clone(),
            dhash: dhash.clone(),
            diff_score: 1.0,
            reason: "manual".to_string(),
        });

        Ok(CapturedScreenshot {
            session_id: req.save_to_session,
            timestamp_sec,
            width,
            height,
            dhash,
            mime_type,
            file_path: file_path_str,
            bytes,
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
        let opts = req.extraction.unwrap_or_else(|| ExtractionOptions {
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

        let inner_for_task = self.inner.clone();
        let paused_for_task = paused.clone();
        let kept_for_task = kept_frames.clone();
        let frames_dir_task = frames_dir.clone();
        let opts_task = opts.clone();
        let pts_queue_out = pts_queue;
        let frame_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut chunk = vec![0u8; 64 * 1024];
            let mut splitter = parser::JpegPipeSplitter::new();
            let mut prev_hash: Option<u64> = None;
            let mut saved_count: usize = 0;

            let reason_label = match opts_task.mode {
                ExtractionMode::Hybrid => "hybrid",
                ExtractionMode::Scene => "scene",
                ExtractionMode::Fps => "fps",
                ExtractionMode::Range => "range",
            };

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
                    if paused_for_task.load(Ordering::Relaxed) {
                        continue;
                    }

                    let img = match image::load_from_memory_with_format(
                        &jpeg_bytes,
                        image::ImageFormat::Jpeg,
                    ) {
                        Ok(i) => i,
                        Err(err) => {
                            tracing::debug!("skipping undecodable live JPEG frame: {err}");
                            continue;
                        }
                    };

                    let hash = dedup::compute_dhash(&img);
                    let hamming = prev_hash.map(|p| dedup::hamming_distance(p, hash));
                    if opts_task.dedup_enabled {
                        if let Some(dist) = hamming {
                            if dist <= opts_task.dedup_max_hamming {
                                continue;
                            }
                        }
                    }
                    prev_hash = Some(hash);

                    let resized = dedup::resize_max_edge(img, opts_task.preset.max_edge());
                    let (width, height) = (resized.width(), resized.height());
                    let encoded = match dedup::encode_image(
                        &resized,
                        opts_task.format,
                        dedup::preset_jpeg_quality(opts_task.preset.max_edge()),
                    ) {
                        Ok(b) => b,
                        Err(err) => {
                            tracing::warn!("failed to encode live frame: {err}");
                            continue;
                        }
                    };

                    let now = Utc::now();
                    let ts_sec = popped_pts
                        .unwrap_or_else(|| {
                            ((now - started_at).num_milliseconds() as f64 / 1000.0).max(0.0)
                        })
                        .max(0.0);
                    let dhash = dedup::format_dhash(hash);
                    let diff_score = hamming.map(|d| d as f32 / 64.0).unwrap_or(1.0);
                    let mime_type = opts_task.format.mime_type().to_string();

                    let mut file_path_opt = None;
                    let mut frame_idx = saved_count;

                    if saved_count < opts_task.max_frames {
                        frame_idx = saved_count + 1;
                        let ts_slug = format_ts_slug(ts_sec);
                        let fname =
                            format!("{frame_idx:05}_{ts_slug}.{}", opts_task.format.extension());
                        let fpath = frames_dir_task.join(&fname);
                        if let Err(err) = std::fs::write(&fpath, &encoded) {
                            tracing::warn!("failed to write live frame {}: {err}", fpath.display());
                        } else {
                            let fpath_str = fpath.to_string_lossy().to_string();
                            let record = FrameRecord {
                                id: Uuid::new_v4(),
                                session_id,
                                index: frame_idx,
                                timestamp_sec: ts_sec,
                                file_path: fpath_str.clone(),
                                width,
                                height,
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
                            session_id: Some(session_id),
                            index: frame_idx,
                            timestamp_sec: ts_sec,
                            width,
                            height,
                            dhash: dhash.clone(),
                            diff_score,
                            reason: reason_label.to_string(),
                            mime_type,
                            bytes: encoded,
                            file_path: file_path_opt.clone(),
                            captured_at: now,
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

        // Drain stdout/stderr reader tasks.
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
    use tempfile::TempDir;

    struct TestLavfiBackend;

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
                    "-vcodec",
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

        async fn pick_region_interactive(&self) -> Result<Option<RegionRect>> {
            Ok(None)
        }
    }

    fn make_engine() -> (TempDir, FrameTrayEngine) {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = AppConfig::default();
        cfg.storage.data_dir = Some(dir.path().to_path_buf());
        cfg.voxtray.enabled = true;
        cfg.voxtray.base_url = "http://127.0.0.1:1".to_string();
        cfg.voxtray.auto_link_meetings = false;

        let storage = Storage::open(dir.path()).expect("storage");
        let bus = EventBus::default();
        let backend: Arc<dyn CaptureBackend> = Arc::new(TestLavfiBackend);
        (dir, FrameTrayEngine::new(cfg, storage, bus, backend))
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

        // Screenshot works and updates live frame.
        let shot = engine
            .capture_screenshot(CaptureScreenshotRequest {
                target: CaptureTarget::PrimaryDisplay,
                preset: Some(FramePreset::Compact),
                format: Some(FrameFormat::Jpeg),
                save_to_session: None,
            })
            .await
            .expect("screenshot");
        assert_eq!(shot.mime_type, "image/jpeg");
        assert!(!shot.bytes.is_empty());
        assert!(Path::new(&shot.file_path).exists());
        assert!(engine.get_live_frame().await.is_some());

        // Start -> pause -> resume -> bookmark -> stop.
        let started = engine
            .start_recording(StartRecordingRequest {
                title: Some("Engine Lifecycle Test".to_string()),
                fps: Some(5),
                extraction: Some(ExtractionOptions {
                    mode: ExtractionMode::Fps,
                    fps: 2.0,
                    preset: FramePreset::Compact,
                    format: FrameFormat::Jpeg,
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
}
