pub mod change_detect;
pub mod dedup;
pub mod parser;
pub mod pipeline;

use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::events::EventBus;
use crate::models::{
    CaptureTarget, ContactSheetRecord, DaemonEvent, ExtractionMode, ExtractionOptions,
    ExtractionResult, FrameFormat, FrameRecord, Session, SessionStatus,
};
use crate::storage::Storage;

/// Default L2 8×8 block mean-luminance delta threshold for hybrid duplicate detection.
const DEFAULT_BLOCK_DIFF_THRESHOLD: u8 = 18;

/// Detected FFmpeg installation capabilities reported by `frametray devices` & `frametray_status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FfmpegInfo {
    pub binary: String,
    pub version: String,
    pub selected_encoder: String,
    pub hardware_encoders: Vec<String>,
    pub has_tile_filter: bool,
    pub has_select_filter: bool,
    #[serde(default)]
    pub has_libwebp: bool,
}

/// Resolve FFmpeg binary path from config override or system `PATH`.
pub fn resolve_ffmpeg_bin(configured: Option<&str>) -> String {
    configured
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("ffmpeg")
        .to_string()
}

/// Probe FFmpeg version, available H.264 / image encoders, and required filters.
pub async fn probe_ffmpeg(configured: Option<&str>, prefer_hardware: bool) -> Result<FfmpegInfo> {
    let bin = resolve_ffmpeg_bin(configured);

    let ver_out = Command::new(&bin)
        .arg("-version")
        .output()
        .await
        .with_context(|| format!("failed to execute `{bin} -version` (is ffmpeg installed?)"))?;
    if !ver_out.status.success() {
        anyhow::bail!("`{bin} -version` exited with {}", ver_out.status);
    }
    let version = String::from_utf8_lossy(&ver_out.stdout)
        .lines()
        .next()
        .unwrap_or("unknown")
        .to_string();

    let enc_out = Command::new(&bin)
        .args(["-hide_banner", "-encoders"])
        .output()
        .await
        .context("failed to query ffmpeg encoders")?;
    let enc_text = String::from_utf8_lossy(&enc_out.stdout);
    let mut all_encoders = Vec::new();
    for line in enc_text.lines() {
        let trimmed = line.trim();
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 2 && parts[0].starts_with('V') {
            all_encoders.push(parts[1].to_string());
        }
    }
    let has_libwebp = all_encoders.iter().any(|e| e == "libwebp");
    let hardware_encoders: Vec<String> = pipeline::HARDWARE_ENCODER_PRIORITY
        .iter()
        .filter(|c| all_encoders.iter().any(|e| e == *c))
        .map(|s| (*s).to_string())
        .collect();
    let selected_encoder = pipeline::select_best_encoder(&all_encoders, prefer_hardware);

    let flt_out = Command::new(&bin)
        .args(["-hide_banner", "-filters"])
        .output()
        .await
        .context("failed to query ffmpeg filters")?;
    let flt_text = String::from_utf8_lossy(&flt_out.stdout);
    let has_tile_filter = flt_text.lines().any(|l| l.contains(" tile "));
    let has_select_filter = flt_text.lines().any(|l| l.contains(" select "));

    Ok(FfmpegInfo {
        binary: bin,
        version,
        selected_encoder,
        hardware_encoders,
        has_tile_filter,
        has_select_filter,
        has_libwebp,
    })
}

/// Read media duration in seconds using `ffmpeg -i <path>` stderr fallback (zero `ffprobe` hard dep).
pub async fn probe_duration_sec(ffmpeg_bin: &str, video_path: &str) -> Option<f64> {
    let out = Command::new(ffmpeg_bin)
        .args(["-hide_banner", "-i", video_path])
        .output()
        .await
        .ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    parser::parse_duration_line(&stderr)
}

/// Gracefully stop an interactive FFmpeg recording process by sending `q\n` to stdin
/// so `.mkv` / fragmented `.mp4` containers finalize cleanly before resorting to kill.
pub async fn graceful_stop(child: &mut Child, timeout: Duration) -> Result<()> {
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"q\n").await;
        let _ = stdin.flush().await;
    }
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(res) => {
            let _ = res?;
            Ok(())
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Ok(())
        }
    }
}

enum ProcessedCandidate {
    Dropped,
    Kept {
        fingerprint: change_detect::FrameFingerprint,
        hamming: Option<u32>,
        width: u32,
        height: u32,
        encoded: Vec<u8>,
    },
}

/// Match the `showinfo` `pts_time` entry for 0-based `candidate_idx` from the bounded stderr channel.
async fn next_pts_for(
    candidate_idx: usize,
    pts_rx: &mut mpsc::Receiver<parser::ShowInfoFrame>,
    pending: &mut Option<parser::ShowInfoFrame>,
) -> Option<f64> {
    loop {
        let item = if let Some(p) = pending.take() {
            p
        } else {
            tokio::time::timeout(Duration::from_secs(2), pts_rx.recv())
                .await
                .ok()
                .flatten()?
        };
        if item.index < candidate_idx {
            continue;
        }
        if item.index == candidate_idx {
            return Some(item.pts_time);
        }
        // Received a future frame's showinfo line; preserve it for that later candidate.
        *pending = Some(item);
        return None;
    }
}

/// Extract deduplicated, timestamped AI-ready frames (and optional contact sheets)
/// from any local video file using streaming FFmpeg `image2pipe` + `showinfo` +
/// hybrid `dHash`/block-delta deduplication.
///
/// Frames are processed incrementally as they arrive from FFmpeg's stdout pipe with
/// bounded memory, CPU decode/dedup/encode offloaded to `spawn_blocking`, async disk
/// writes via `tokio::fs::write`, and immediate FFmpeg termination once `opts.max_frames`
/// is reached.
#[allow(clippy::too_many_arguments)]
pub async fn extract_frames_to_session(
    ffmpeg_bin: &str,
    storage: &Storage,
    bus: &EventBus,
    video_path: &Path,
    title: Option<String>,
    tags: Vec<String>,
    opts: ExtractionOptions,
    voxtray_session_id: Option<String>,
) -> Result<ExtractionResult> {
    let video_str = video_path.to_string_lossy().to_string();
    if !video_path.exists() {
        anyhow::bail!("video file not found: {video_str}");
    }

    let duration_sec = probe_duration_sec(ffmpeg_bin, &video_str).await;
    let session_id = Uuid::new_v4();
    let (session_dir, frames_dir, sheets_dir) = storage.ensure_session_dirs(session_id)?;

    let session_title = title.unwrap_or_else(|| {
        video_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("extracted-video")
            .to_string()
    });

    let mut session = Session {
        id: session_id,
        title: session_title,
        status: SessionStatus::Processing,
        tags,
        target: CaptureTarget::VideoFile {
            path: video_str.clone(),
        },
        created_at: Utc::now(),
        ended_at: None,
        duration_sec,
        video_path: Some(video_str.clone()),
        frame_count: 0,
        sheet_count: 0,
        voxtray_session_id,
        extraction: opts.clone(),
    };
    storage.upsert_session(&session)?;

    let args = pipeline::build_extract_pipe_args(&video_str, &opts);
    let mut child = Command::new(ffmpeg_bin)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn `{ffmpeg_bin}` with args {args:?}"))?;

    let stdout = child.stdout.take().context("missing ffmpeg stdout pipe")?;
    let stderr = child.stderr.take().context("missing ffmpeg stderr pipe")?;

    // Stream `showinfo` PTS timestamps through a bounded channel so memory stays O(1).
    let (pts_tx, mut pts_rx) = mpsc::channel::<parser::ShowInfoFrame>(256);
    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();
        let mut tail_err = Vec::new();
        while let Ok(Some(line)) = reader.next_line().await {
            if let Some(info) = parser::parse_showinfo_line(&line) {
                // Ignore send errors if the consumer stopped early on `max_frames`.
                let _ = pts_tx.send(info).await;
            } else if tail_err.len() < 30 {
                tail_err.push(line);
            }
        }
        tail_err
    });

    let start_offset = opts.start_sec.unwrap_or(0.0);
    let reason_label = match opts.mode {
        ExtractionMode::Hybrid => "hybrid",
        ExtractionMode::Scene => "scene",
        ExtractionMode::Fps => "fps",
        ExtractionMode::Range => "range",
    };

    let max_edge = opts.preset.max_edge();
    let jpeg_quality = dedup::preset_jpeg_quality(max_edge);
    let dedup_enabled = opts.dedup_enabled;
    let dedup_max_hamming = opts.dedup_max_hamming;
    let format = opts.format;

    // Stream raw MJPEG frames from stdout and process incrementally without buffering the whole video.
    let mut reader = BufReader::new(stdout);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut splitter = parser::JpegPipeSplitter::new();

    let mut candidate_frames = 0usize;
    let mut dedup_dropped = 0usize;
    let mut prev_fp: Option<change_detect::FrameFingerprint> = None;
    let mut kept_frames: Vec<FrameRecord> = Vec::new();
    let mut kept_paths: Vec<PathBuf> = Vec::new();
    let mut pending_pts: Option<parser::ShowInfoFrame> = None;
    let mut stopped_early = false;

    'read_loop: loop {
        if kept_frames.len() >= opts.max_frames {
            stopped_early = true;
            break;
        }
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let frames = splitter.push(&chunk[..n]);
        for jpeg_bytes in frames {
            if kept_frames.len() >= opts.max_frames {
                stopped_early = true;
                break 'read_loop;
            }
            let candidate_idx = candidate_frames;
            candidate_frames += 1;

            let pts_time = next_pts_for(candidate_idx, &mut pts_rx, &mut pending_pts).await;
            let prev_for_worker = prev_fp;

            let outcome = tokio::task::spawn_blocking(move || -> Result<ProcessedCandidate> {
                let img = image::load_from_memory_with_format(&jpeg_bytes, image::ImageFormat::Jpeg)
                    .with_context(|| {
                        format!("failed to decode frame #{candidate_idx} from ffmpeg pipe")
                    })?;
                let fp = change_detect::compute_fingerprint(&img);

                let hamming = if let Some(prev) = prev_for_worker {
                    let (is_dup, dist, _block_delta) = change_detect::is_duplicate(
                        &prev,
                        &fp,
                        dedup_max_hamming,
                        DEFAULT_BLOCK_DIFF_THRESHOLD,
                    );
                    if dedup_enabled && is_dup {
                        return Ok(ProcessedCandidate::Dropped);
                    }
                    Some(dist)
                } else {
                    None
                };

                let (orig_w, orig_h) = (img.width(), img.height());
                let needs_resize = max_edge > 0 && orig_w.max(orig_h) > max_edge;

                let (width, height, encoded) = if format == FrameFormat::Jpeg && !needs_resize {
                    // FFmpeg already scaled to <= preset.max_edge() and emitted MJPEG;
                    // pass through original JPEG bytes to avoid redundant double-JPEG loss.
                    (orig_w, orig_h, jpeg_bytes)
                } else {
                    let resized = if needs_resize {
                        dedup::resize_max_edge_fast(img, max_edge, dedup::DEFAULT_FAST_RESIZE_FILTER)
                    } else {
                        img
                    };
                    let (rw, rh) = (resized.width(), resized.height());
                    let enc = dedup::encode_image_with_options(
                        &resized,
                        dedup::EncodeOptions {
                            format,
                            quality: jpeg_quality,
                            lossless: matches!(format, FrameFormat::Png | FrameFormat::Webp),
                            fast_png: true,
                        },
                    )?;
                    (rw, rh, enc)
                };

                Ok(ProcessedCandidate::Kept {
                    fingerprint: fp,
                    hamming,
                    width,
                    height,
                    encoded,
                })
            })
            .await
            .context("frame extraction worker panicked")??;

            let (fp, hamming, width, height, encoded) = match outcome {
                ProcessedCandidate::Dropped => {
                    dedup_dropped += 1;
                    continue;
                }
                ProcessedCandidate::Kept {
                    fingerprint,
                    hamming,
                    width,
                    height,
                    encoded,
                } => (fingerprint, hamming, width, height, encoded),
            };

            prev_fp = Some(fp);

            let frame_idx = kept_frames.len() + 1;
            let ts_sec = pts_time
                .map(|t| t + start_offset)
                .unwrap_or(start_offset);
            let ts_slug = format_ts_slug(ts_sec);
            let file_name = format!("{frame_idx:05}_{ts_slug}.{}", opts.format.extension());
            let file_path = frames_dir.join(&file_name);
            tokio::fs::write(&file_path, encoded)
                .await
                .with_context(|| format!("failed to write extracted frame {}", file_path.display()))?;

            let diff_score = hamming.map(|d| d as f32 / 64.0).unwrap_or(1.0);
            let record = FrameRecord {
                id: Uuid::new_v4(),
                session_id,
                index: frame_idx,
                timestamp_sec: ts_sec,
                file_path: file_path.to_string_lossy().to_string(),
                width,
                height,
                dhash: dedup::format_dhash(fp.dhash),
                diff_score,
                reason: reason_label.to_string(),
                created_at: Utc::now(),
            };

            bus.publish(DaemonEvent::FrameCaptured {
                session_id: Some(session_id),
                index: record.index,
                timestamp_sec: record.timestamp_sec,
                file_path: record.file_path.clone(),
                dhash: record.dhash.clone(),
                diff_score: record.diff_score,
                reason: record.reason.clone(),
            });

            kept_paths.push(file_path);
            kept_frames.push(record);

            if kept_frames.len() >= opts.max_frames {
                stopped_early = true;
                break 'read_loop;
            }
        }
    }

    // Close pipes and reap FFmpeg cleanly (terminating early if max_frames was reached).
    drop(reader);
    drop(pts_rx);
    let status = if stopped_early {
        let _ = child.kill().await;
        child.wait().await.ok()
    } else {
        Some(child.wait().await?)
    };
    let tail_err = stderr_task.await.unwrap_or_default();

    if !stopped_early {
        if let Some(st) = status {
            if !st.success() {
                session.status = SessionStatus::Failed;
                storage.upsert_session(&session)?;
                anyhow::bail!(
                    "ffmpeg frame extraction failed ({st}): {}",
                    tail_err.join(" | ")
                );
            }
        }
    }

    // Optional tiled contact sheets for low-token timeline scanning.
    let mut sheets = Vec::new();
    if let Some((cols, rows)) = opts.contact_sheet {
        let per_sheet = (cols.max(1) * rows.max(1)) as usize;
        for (sheet_i, chunk_paths) in kept_paths.chunks(per_sheet).enumerate() {
            let chunk_frames =
                &kept_frames[sheet_i * per_sheet..(sheet_i * per_sheet + chunk_paths.len())];
            let sheet_idx = sheet_i + 1;
            let sheet_path = sheets_dir.join(format!("sheet_{sheet_idx:03}.jpg"));
            let input_strs: Vec<String> = chunk_paths
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect();
            let cs_args = pipeline::build_contact_sheet_args(
                &input_strs,
                &sheet_path.to_string_lossy(),
                cols,
                rows,
                480,
            );
            let cs_out = Command::new(ffmpeg_bin).args(&cs_args).output().await?;
            if cs_out.status.success() && sheet_path.exists() {
                sheets.push(ContactSheetRecord {
                    id: Uuid::new_v4(),
                    session_id,
                    index: sheet_idx,
                    start_sec: chunk_frames.first().map(|f| f.timestamp_sec).unwrap_or(0.0),
                    end_sec: chunk_frames.last().map(|f| f.timestamp_sec).unwrap_or(0.0),
                    cols,
                    rows,
                    frame_count: chunk_paths.len(),
                    file_path: sheet_path.to_string_lossy().to_string(),
                });
            } else {
                tracing::warn!(
                    "contact sheet generation failed for sheet {sheet_idx}: {}",
                    String::from_utf8_lossy(&cs_out.stderr)
                );
            }
        }
    }

    storage.insert_frames(&kept_frames)?;
    if !sheets.is_empty() {
        storage.insert_sheets(&sheets)?;
    }

    session.status = SessionStatus::Completed;
    session.ended_at = Some(Utc::now());
    session.frame_count = kept_frames.len();
    session.sheet_count = sheets.len();
    storage.upsert_session(&session)?;
    storage.write_manifest(&session, &kept_frames, &sheets)?;

    bus.publish(DaemonEvent::ExtractionCompleted {
        session_id,
        frame_count: kept_frames.len(),
        sheet_count: sheets.len(),
    });

    Ok(ExtractionResult {
        session_id,
        source_video: video_str,
        output_dir: session_dir.to_string_lossy().to_string(),
        duration_sec,
        candidate_frames,
        dedup_dropped,
        frames: kept_frames,
        sheets,
    })
}

fn format_ts_slug(sec: f64) -> String {
    let total = sec.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{h:02}-{m:02}-{s:02}")
}
