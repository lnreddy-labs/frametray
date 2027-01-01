use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Token-budget and resolution preset for extracted frames and screenshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

/// Chroma subsampling mode for lossy image encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ChromaSubsampling {
    /// Let the encoder/profile pick subsampling automatically (e.g. lossless RGB).
    #[default]
    Auto,
    /// Standard 4:2:0 subsampling for compact overview/general captures.
    Yuv420,
    /// Full 4:4:4 chroma resolution to preserve sharp colored text and 1px UI lines.
    Yuv444,
}

impl ChromaSubsampling {
    pub fn is_444(self) -> bool {
        matches!(self, Self::Yuv444)
    }
}

/// Concrete resolved encoding parameters produced from an [`ImageProfile`] and capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResolvedEncoding {
    /// Maximum output edge in pixels (`0` means native/no downscale).
    pub max_edge: u32,
    pub format: FrameFormat,
    /// Quality level (`1..=100`).
    pub quality: u8,
    pub lossless: bool,
    pub chroma: ChromaSubsampling,
}

/// Model-agnostic, task-oriented image preparation profile.
///
/// Backward-compatible with legacy [`FramePreset`] names via serde aliases
/// (`compact` -> `overview`, `balanced` -> `standard`, `crisp` -> `high_detail`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ImageProfile {
    /// Fast screen orientation & broad layout scans (768px max edge).
    #[serde(alias = "compact")]
    Overview,
    /// General desktop/browser/dialog inspection (1280px max edge).
    #[default]
    #[serde(alias = "balanced")]
    Standard,
    /// Dense code editors, terminals, diffs, and forms (1568px max edge, 4:4:4 preferred).
    TextDense,
    /// High-resolution lossless inspection for tiny icons/controls (1920px max edge).
    #[serde(alias = "crisp")]
    HighDetail,
    /// Focused sub-region crop (native 1:1 up to 1280px; lossless for small crops, 4:4:4 otherwise).
    RegionCrop,
    /// Full native source resolution without downscaling (`max_edge = 0`), lossless preferred.
    Original,
}

impl ImageProfile {
    /// Max edge threshold (in pixels) at or below which a [`Self::RegionCrop`] prefers lossless output.
    pub const SMALL_CROP_MAX_EDGE: u32 = 640;

    /// Convert a legacy [`FramePreset`] to its corresponding [`ImageProfile`].
    pub fn from_preset(preset: FramePreset) -> Self {
        match preset {
            FramePreset::Compact => Self::Overview,
            FramePreset::Balanced => Self::Standard,
            FramePreset::Crisp => Self::HighDetail,
        }
    }

    /// Map this profile to the nearest legacy [`FramePreset`].
    pub fn to_preset(self) -> FramePreset {
        match self {
            Self::Overview => FramePreset::Compact,
            Self::Standard | Self::RegionCrop => FramePreset::Balanced,
            Self::TextDense | Self::HighDetail | Self::Original => FramePreset::Crisp,
        }
    }

    /// Maximum output edge in pixels (`0` means native resolution, no downscaling).
    pub fn max_edge(self) -> u32 {
        match self {
            Self::Overview => 768,
            Self::Standard => 1280,
            Self::TextDense => 1568,
            Self::HighDetail => 1920,
            Self::RegionCrop => 1280,
            Self::Original => 0,
        }
    }

    /// Default encoding quality (`1..=100`) for this profile.
    pub fn default_quality(self) -> u8 {
        match self {
            Self::Overview => 75,
            Self::Standard => 80,
            Self::TextDense => 85,
            Self::HighDetail => 92,
            Self::RegionCrop => 85,
            Self::Original => 95,
        }
    }

    /// Whether this profile prefers lossless encoding by default.
    pub fn prefers_lossless(self) -> bool {
        matches!(self, Self::HighDetail | Self::Original)
    }

    /// Whether this profile prefers 4:4:4 chroma subsampling when lossy encoding is used.
    pub fn prefers_444(self) -> bool {
        matches!(self, Self::TextDense | Self::RegionCrop)
    }

    /// Returns `true` if a crop with dimensions `width x height` qualifies as a small crop.
    pub fn is_small_crop_dimensions(width: u32, height: u32) -> bool {
        width.max(height) <= Self::SMALL_CROP_MAX_EDGE
    }

    /// Resolve concrete encoding parameters given caller preferences and runtime encoder support.
    pub fn resolve_encoding(
        self,
        requested_format: Option<FrameFormat>,
        default_format: FrameFormat,
        quality_override: Option<u8>,
        has_libwebp: bool,
        is_small_crop: bool,
    ) -> ResolvedEncoding {
        let max_edge = self.max_edge();
        let quality = quality_override
            .unwrap_or_else(|| self.default_quality())
            .clamp(1, 100);

        let wants_lossless = (self.prefers_lossless()
            || (self == Self::RegionCrop && is_small_crop))
            && quality_override.is_none();

        let (format, lossless) = match requested_format {
            Some(FrameFormat::Png) => (FrameFormat::Png, true),
            Some(FrameFormat::Jpeg) => (FrameFormat::Jpeg, false),
            Some(FrameFormat::Webp) => {
                // Pure-Rust image-webp fallback only encodes lossless WebP; FFmpeg libwebp
                // supports both lossy and lossless.
                let is_lossless = !has_libwebp || wants_lossless;
                (FrameFormat::Webp, is_lossless)
            }
            None => {
                if wants_lossless {
                    match default_format {
                        FrameFormat::Webp => (FrameFormat::Webp, true),
                        FrameFormat::Png | FrameFormat::Jpeg => (FrameFormat::Png, true),
                    }
                } else {
                    match default_format {
                        FrameFormat::Webp => {
                            if has_libwebp {
                                (FrameFormat::Webp, false)
                            } else {
                                // Avoid lossless-WebP payload bloat when FFmpeg lacks libwebp.
                                (FrameFormat::Jpeg, false)
                            }
                        }
                        FrameFormat::Jpeg => (FrameFormat::Jpeg, false),
                        FrameFormat::Png => (FrameFormat::Png, true),
                    }
                }
            }
        };

        let chroma = if lossless || format == FrameFormat::Png {
            ChromaSubsampling::Auto
        } else if self.prefers_444() {
            ChromaSubsampling::Yuv444
        } else {
            ChromaSubsampling::Yuv420
        };

        ResolvedEncoding {
            max_edge,
            format,
            quality,
            lossless,
            chroma,
        }
    }
}

impl From<FramePreset> for ImageProfile {
    fn from(preset: FramePreset) -> Self {
        Self::from_preset(preset)
    }
}

impl From<ImageProfile> for FramePreset {
    fn from(profile: ImageProfile) -> Self {
        profile.to_preset()
    }
}

/// Coordinate transformation metadata mapping output image pixels back to source screen space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransformMetadata {
    pub source_display_id: Option<String>,
    pub source_space: String,
    pub dpi_scale: f32,
    pub source_width: u32,
    pub source_height: u32,
    pub crop_rect: Option<RegionRect>,
    pub output_width: u32,
    pub output_height: u32,
    pub scale_x: f32,
    pub scale_y: f32,
}

impl TransformMetadata {
    /// Map a coordinate `(x, y)` in output image space back into source screen space.
    pub fn map_output_to_source(&self, x: f32, y: f32) -> (f32, f32) {
        let origin_x = self.crop_rect.map(|r| r.x as f32).unwrap_or(0.0);
        let origin_y = self.crop_rect.map(|r| r.y as f32).unwrap_or(0.0);
        let sx = if self.scale_x > 0.0 { self.scale_x } else { 1.0 };
        let sy = if self.scale_y > 0.0 { self.scale_y } else { 1.0 };
        (origin_x + x / sx, origin_y + y / sy)
    }
}

/// Request to extract a labeled sub-region crop from a captured frame.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RegionCropRequest {
    #[serde(default)]
    pub label: Option<String>,
    pub rect: RegionRect,
}

/// Encoded output and coordinate metadata for a cropped sub-region.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegionCropOutput {
    pub label: Option<String>,
    pub rect: RegionRect,
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
    pub dhash: String,
    pub transform: TransformMetadata,
    #[serde(skip)]
    pub bytes: std::sync::Arc<[u8]>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Arc;

    #[test]
    fn image_profile_serde_and_legacy_aliases() {
        assert_eq!(
            serde_json::from_str::<ImageProfile>("\"compact\"").unwrap(),
            ImageProfile::Overview
        );
        assert_eq!(
            serde_json::from_str::<ImageProfile>("\"overview\"").unwrap(),
            ImageProfile::Overview
        );
        assert_eq!(
            serde_json::from_str::<ImageProfile>("\"balanced\"").unwrap(),
            ImageProfile::Standard
        );
        assert_eq!(
            serde_json::from_str::<ImageProfile>("\"standard\"").unwrap(),
            ImageProfile::Standard
        );
        assert_eq!(
            serde_json::from_str::<ImageProfile>("\"text_dense\"").unwrap(),
            ImageProfile::TextDense
        );
        assert_eq!(
            serde_json::from_str::<ImageProfile>("\"crisp\"").unwrap(),
            ImageProfile::HighDetail
        );
        assert_eq!(
            serde_json::from_str::<ImageProfile>("\"high_detail\"").unwrap(),
            ImageProfile::HighDetail
        );
        assert_eq!(
            serde_json::from_str::<ImageProfile>("\"region_crop\"").unwrap(),
            ImageProfile::RegionCrop
        );
        assert_eq!(
            serde_json::from_str::<ImageProfile>("\"original\"").unwrap(),
            ImageProfile::Original
        );

        assert_eq!(
            serde_json::to_string(&ImageProfile::TextDense).unwrap(),
            "\"text_dense\""
        );
    }

    #[test]
    fn image_profile_properties_and_preset_mapping() {
        assert_eq!(ImageProfile::from_preset(FramePreset::Compact), ImageProfile::Overview);
        assert_eq!(ImageProfile::from_preset(FramePreset::Balanced), ImageProfile::Standard);
        assert_eq!(ImageProfile::from_preset(FramePreset::Crisp), ImageProfile::HighDetail);

        assert_eq!(ImageProfile::Overview.to_preset(), FramePreset::Compact);
        assert_eq!(ImageProfile::Standard.to_preset(), FramePreset::Balanced);
        assert_eq!(ImageProfile::RegionCrop.to_preset(), FramePreset::Balanced);
        assert_eq!(ImageProfile::TextDense.to_preset(), FramePreset::Crisp);
        assert_eq!(ImageProfile::HighDetail.to_preset(), FramePreset::Crisp);
        assert_eq!(ImageProfile::Original.to_preset(), FramePreset::Crisp);

        assert_eq!(ImageProfile::Overview.max_edge(), 768);
        assert_eq!(ImageProfile::Standard.max_edge(), 1280);
        assert_eq!(ImageProfile::TextDense.max_edge(), 1568);
        assert_eq!(ImageProfile::HighDetail.max_edge(), 1920);
        assert_eq!(ImageProfile::RegionCrop.max_edge(), 1280);
        assert_eq!(ImageProfile::Original.max_edge(), 0);

        assert_eq!(ImageProfile::Overview.default_quality(), 75);
        assert_eq!(ImageProfile::Standard.default_quality(), 80);
        assert_eq!(ImageProfile::TextDense.default_quality(), 85);
        assert_eq!(ImageProfile::HighDetail.default_quality(), 92);
        assert_eq!(ImageProfile::RegionCrop.default_quality(), 85);
        assert_eq!(ImageProfile::Original.default_quality(), 95);

        assert!(!ImageProfile::Overview.prefers_lossless());
        assert!(!ImageProfile::Standard.prefers_lossless());
        assert!(!ImageProfile::TextDense.prefers_lossless());
        assert!(ImageProfile::HighDetail.prefers_lossless());
        assert!(!ImageProfile::RegionCrop.prefers_lossless());
        assert!(ImageProfile::Original.prefers_lossless());

        assert!(!ImageProfile::Overview.prefers_444());
        assert!(!ImageProfile::Standard.prefers_444());
        assert!(ImageProfile::TextDense.prefers_444());
        assert!(!ImageProfile::HighDetail.prefers_444());
        assert!(ImageProfile::RegionCrop.prefers_444());
        assert!(!ImageProfile::Original.prefers_444());
    }

    #[test]
    fn resolve_encoding_adapts_to_profile_and_libwebp() {
        // Overview with libwebp -> lossy WebP Q75 4:2:0
        let enc = ImageProfile::Overview.resolve_encoding(None, FrameFormat::Webp, None, true, false);
        assert_eq!(
            enc,
            ResolvedEncoding {
                max_edge: 768,
                format: FrameFormat::Webp,
                quality: 75,
                lossless: false,
                chroma: ChromaSubsampling::Yuv420,
            }
        );

        // Standard without libwebp -> falls back to JPEG Q80 4:2:0 instead of bloated lossless WebP
        let enc = ImageProfile::Standard.resolve_encoding(None, FrameFormat::Webp, None, false, false);
        assert_eq!(
            enc,
            ResolvedEncoding {
                max_edge: 1280,
                format: FrameFormat::Jpeg,
                quality: 80,
                lossless: false,
                chroma: ChromaSubsampling::Yuv420,
            }
        );

        // TextDense without libwebp -> JPEG Q85 4:4:4 at 1568px
        let enc = ImageProfile::TextDense.resolve_encoding(None, FrameFormat::Webp, None, false, false);
        assert_eq!(
            enc,
            ResolvedEncoding {
                max_edge: 1568,
                format: FrameFormat::Jpeg,
                quality: 85,
                lossless: false,
                chroma: ChromaSubsampling::Yuv444,
            }
        );

        // HighDetail with default Webp -> clean lossless WebP at 1920px
        let enc = ImageProfile::HighDetail.resolve_encoding(None, FrameFormat::Webp, None, true, false);
        assert_eq!(
            enc,
            ResolvedEncoding {
                max_edge: 1920,
                format: FrameFormat::Webp,
                quality: 92,
                lossless: true,
                chroma: ChromaSubsampling::Auto,
            }
        );

        // Small RegionCrop -> lossless PNG/WebP
        let enc = ImageProfile::RegionCrop.resolve_encoding(None, FrameFormat::Jpeg, None, false, true);
        assert_eq!(enc.format, FrameFormat::Png);
        assert!(enc.lossless);
        assert_eq!(enc.chroma, ChromaSubsampling::Auto);

        // Larger RegionCrop -> lossy 4:4:4
        let enc = ImageProfile::RegionCrop.resolve_encoding(None, FrameFormat::Webp, None, false, false);
        assert_eq!(enc.format, FrameFormat::Jpeg);
        assert!(!enc.lossless);
        assert_eq!(enc.chroma, ChromaSubsampling::Yuv444);

        // Explicit format + quality clamping
        let enc = ImageProfile::HighDetail.resolve_encoding(
            Some(FrameFormat::Jpeg),
            FrameFormat::Webp,
            Some(120),
            true,
            false,
        );
        assert_eq!(enc.format, FrameFormat::Jpeg);
        assert_eq!(enc.quality, 100);
        assert!(!enc.lossless);
    }

    #[test]
    fn region_rect_format_and_resolved_encoding_are_hashable() {
        let mut rects = HashSet::new();
        rects.insert(RegionRect {
            x: 10,
            y: 20,
            width: 300,
            height: 200,
        });
        assert_eq!(rects.len(), 1);

        let mut formats = HashSet::new();
        formats.insert(FrameFormat::Jpeg);
        formats.insert(FrameFormat::Webp);
        formats.insert(FrameFormat::Png);
        assert_eq!(formats.len(), 3);

        let mut encodings = HashSet::new();
        encodings.insert(ImageProfile::Standard.resolve_encoding(None, FrameFormat::Webp, None, true, false));
        assert_eq!(encodings.len(), 1);
    }

    #[test]
    fn region_crop_output_skips_bytes_in_serde() {
        let out = RegionCropOutput {
            label: Some("dialog".into()),
            rect: RegionRect {
                x: 100,
                y: 50,
                width: 400,
                height: 300,
            },
            width: 400,
            height: 300,
            mime_type: "image/png".into(),
            dhash: "0123456789abcdef".into(),
            transform: TransformMetadata {
                source_display_id: Some("display-0".into()),
                source_space: "physical_px".into(),
                dpi_scale: 1.5,
                source_width: 2560,
                source_height: 1440,
                crop_rect: Some(RegionRect {
                    x: 100,
                    y: 50,
                    width: 400,
                    height: 300,
                }),
                output_width: 400,
                output_height: 300,
                scale_x: 1.0,
                scale_y: 1.0,
            },
            bytes: Arc::from(vec![1u8, 2, 3, 4]),
        };

        let json = serde_json::to_string(&out).unwrap();
        assert!(!json.contains("bytes"));
        let decoded: RegionCropOutput = serde_json::from_str(&json).unwrap();
        assert!(decoded.bytes.is_empty());
        assert_eq!(decoded.label.as_deref(), Some("dialog"));
        assert_eq!(decoded.transform.map_output_to_source(10.0, 20.0), (110.0, 70.0));
    }
}

