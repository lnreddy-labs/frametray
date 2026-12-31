use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Token-budget and resolution preset for extracted frames and screenshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FramePreset {
    /// Max edge 768px, lower quality — ideal for broad timeline scans & long meetings.
    Compact,
    /// Max edge 1280px, balanced quality — default for slides, UI, docs, and code.
    #[default]
    Balanced,
    /// Max edge 1920px, crisp quality — ideal for dense terminals and small text.
    Crisp,
}

impl FramePreset {
    pub fn max_edge(self) -> u32 {
        match self {
            Self::Compact => 768,
            Self::Balanced => 1280,
            Self::Crisp => 1920,
        }
    }

    /// FFmpeg `-q:v` value for MJPEG (2 is best, 31 is worst).
    pub fn ffmpeg_mjpeg_q(self) -> u32 {
        match self {
            Self::Compact => 9,
            Self::Balanced => 5,
            Self::Crisp => 2,
        }
    }

    /// WebP quality (0..100).
    pub fn webp_quality(self) -> u32 {
        match self {
            Self::Compact => 70,
            Self::Balanced => 80,
            Self::Crisp => 90,
        }
    }
}

/// Output image format for extracted frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FrameFormat {
    Jpeg,
    #[default]
    Webp,
    Png,
}

impl FrameFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Png => "png",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Png => "image/png",
        }
    }
}

/// FFmpeg frame extraction mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExtractionMode {
    /// Scene-change keyframes + heartbeat fallback + perceptual dHash dedup (best for meetings).
    #[default]
    Hybrid,
    /// Pure visual scene-change detection.
    Scene,
    /// Fixed interval FPS sampling.
    Fps,
    /// Bounded time slice extraction.
    Range,
}

/// Parameters controlling FFmpeg frame extraction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionOptions {
    #[serde(default)]
    pub mode: ExtractionMode,
    #[serde(default)]
    pub preset: FramePreset,
    #[serde(default)]
    pub format: FrameFormat,
    /// FFmpeg scene-change threshold (`0.01..=0.50`). Lower values catch subtler slide edits.
    #[serde(default = "default_scene_threshold")]
    pub scene_threshold: f32,
    /// For `hybrid` mode: force a frame if no scene change happens within this many seconds.
    #[serde(default = "default_heartbeat_sec")]
    pub heartbeat_sec: f32,
    /// For `fps` mode: frames per second to sample.
    #[serde(default = "default_extract_fps")]
    pub fps: f32,
    /// Optional start offset in seconds.
    pub start_sec: Option<f64>,
    /// Optional end offset in seconds.
    pub end_sec: Option<f64>,
    /// Hard upper bound on emitted frames after dedup.
    #[serde(default = "default_max_frames")]
    pub max_frames: usize,
    /// Enable 64-bit dHash perceptual deduplication.
    #[serde(default = "default_true")]
    pub dedup_enabled: bool,
    /// Max Hamming distance (0..=64) considered duplicate.
    #[serde(default = "default_dedup_hamming")]
    pub dedup_max_hamming: u32,
    /// Optional contact sheet grid (e.g., `(2, 2)` or `(3, 3)`).
    pub contact_sheet: Option<(u32, u32)>,
}

fn default_scene_threshold() -> f32 {
    0.06
}
fn default_heartbeat_sec() -> f32 {
    20.0
}
fn default_extract_fps() -> f32 {
    0.5
}
fn default_max_frames() -> usize {
    240
}
fn default_true() -> bool {
    true
}
fn default_dedup_hamming() -> u32 {
    6
}

impl Default for ExtractionOptions {
    fn default() -> Self {
        Self {
            mode: ExtractionMode::default(),
            preset: FramePreset::default(),
            format: FrameFormat::default(),
            scene_threshold: default_scene_threshold(),
            heartbeat_sec: default_heartbeat_sec(),
            fps: default_extract_fps(),
            start_sec: None,
            end_sec: None,
            max_frames: default_max_frames(),
            dedup_enabled: true,
            dedup_max_hamming: default_dedup_hamming(),
            contact_sheet: None,
        }
    }
}

/// Lifecycle state of a capture/extraction session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Recording,
    Paused,
    Processing,
    Completed,
    Failed,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Paused => "paused",
            Self::Processing => "processing",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "recording" => Self::Recording,
            "paused" => Self::Paused,
            "processing" => Self::Processing,
            "failed" => Self::Failed,
            _ => Self::Completed,
        }
    }
}

/// Screen region rectangle in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Capture target for screenshots or recordings.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    #[default]
    PrimaryDisplay,
    Display {
        id: String,
        #[serde(default)]
        name: Option<String>,
    },
    Window {
        id: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        app: Option<String>,
    },
    Region {
        rect: RegionRect,
    },
    VideoFile {
        path: String,
    },
}

/// Metadata for a recorded or extracted session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: Uuid,
    pub title: String,
    pub status: SessionStatus,
    pub tags: Vec<String>,
    pub target: CaptureTarget,
    pub created_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub duration_sec: Option<f64>,
    pub video_path: Option<String>,
    pub frame_count: usize,
    pub sheet_count: usize,
    /// Optional linked VoxTray audio/transcript session ID (`127.0.0.1:4829`).
    pub voxtray_session_id: Option<String>,
    pub extraction: ExtractionOptions,
}

/// Metadata for a single extracted or captured frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub index: usize,
    /// Timestamp offset inside the video/session in seconds.
    pub timestamp_sec: f64,
    /// File path on disk (relative to session folder or absolute).
    pub file_path: String,
    pub width: u32,
    pub height: u32,
    /// 64-bit perceptual dHash encoded as 16-char lowercase hex.
    pub dhash: String,
    /// Scene-change score or normalized Hamming distance from previous kept frame.
    pub diff_score: f32,
    /// Reason this frame was kept (`scene`, `heartbeat`, `fps`, `manual`).
    pub reason: String,
    pub created_at: DateTime<Utc>,
}

/// Metadata for a generated contact-sheet storyboard image.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactSheetRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub index: usize,
    pub start_sec: f64,
    pub end_sec: f64,
    pub cols: u32,
    pub rows: u32,
    pub frame_count: usize,
    pub file_path: String,
}

/// Timestamped bookmark/annotation (or synced event) inside a session timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEventRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub timestamp_sec: f64,
    /// `bookmark` | `scene` | `voxtray.transcript` | `state`
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

/// Registered HMAC-SHA256 push webhook.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookRecord {
    pub id: Uuid,
    pub url: String,
    pub events: Vec<String>,
    pub secret: Option<String>,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
}

/// Events broadcast on the daemon's real-time pub/sub bus (`SSE`, `WS`, `MCP`, `tray`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonEvent {
    SessionStarted {
        session_id: Uuid,
        title: String,
        voxtray_session_id: Option<String>,
    },
    SessionStateChanged {
        session_id: Uuid,
        status: SessionStatus,
    },
    SessionEnded {
        session_id: Uuid,
        frame_count: usize,
        duration_sec: Option<f64>,
    },
    FrameCaptured {
        session_id: Option<Uuid>,
        index: usize,
        timestamp_sec: f64,
        file_path: String,
        dhash: String,
        diff_score: f32,
        reason: String,
    },
    ExtractionCompleted {
        session_id: Uuid,
        frame_count: usize,
        sheet_count: usize,
    },
    BookmarkAdded {
        session_id: Uuid,
        timestamp_sec: f64,
        text: String,
    },
    TranscriptCue {
        session_id: Uuid,
        speaker: String,
        timestamp_sec: f64,
        text: String,
    },
}

/// Result summary returned after running FFmpeg frame extraction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionResult {
    pub session_id: Uuid,
    pub source_video: String,
    pub output_dir: String,
    pub duration_sec: Option<f64>,
    pub candidate_frames: usize,
    pub dedup_dropped: usize,
    pub frames: Vec<FrameRecord>,
    pub sheets: Vec<ContactSheetRecord>,
}
