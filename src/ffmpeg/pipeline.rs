use crate::models::{ExtractionMode, ExtractionOptions, FramePreset};

/// Preferred hardware encoders checked in priority order before falling back to `libx264`.
pub const HARDWARE_ENCODER_PRIORITY: &[&str] = &[
    "h264_videotoolbox",
    "h264_nvenc",
    "h264_qsv",
    "h264_vaapi",
    "h264_amf",
];

/// Choose the best available H.264 encoder given FFmpeg's reported encoder list.
pub fn select_best_encoder(available_encoders: &[String], prefer_hardware: bool) -> String {
    if prefer_hardware {
        for candidate in HARDWARE_ENCODER_PRIORITY {
            if available_encoders.iter().any(|e| e == candidate) {
                return (*candidate).to_string();
            }
        }
    }
    if available_encoders.iter().any(|e| e == "libx264") {
        "libx264".to_string()
    } else {
        "mpeg4".to_string()
    }
}

/// Build the FFmpeg `-vf` scale filter capping the longest edge without upscaling.
pub fn scale_filter(preset: FramePreset) -> String {
    let max_edge = preset.max_edge();
    format!(
        "scale='if(gte(iw,ih),min(iw,{max_edge}),-2)':'if(gte(iw,ih),-2,min(ih,{max_edge}))'"
    )
}

/// Build the complete `-vf` filtergraph for frame extraction (always ending with `showinfo`).
pub fn build_extract_filter(opts: &ExtractionOptions) -> String {
    let scene_t = opts.scene_threshold.clamp(0.01, 0.90);
    let fps = opts.fps.clamp(0.05, 30.0);
    let heartbeat = opts.heartbeat_sec.max(1.0);
    let scale = scale_filter(opts.preset);

    let selector = match opts.mode {
        ExtractionMode::Hybrid => {
            // Always emit frame 0, any frame with scene diff > threshold, or heartbeat gap elapsed.
            format!("select='eq(n,0)+gt(scene,{scene_t:.3})+gte(t-prev_selected_t,{heartbeat:.2})'")
        }
        ExtractionMode::Scene => {
            format!("select='eq(n,0)+gt(scene,{scene_t:.3})'")
        }
        ExtractionMode::Fps | ExtractionMode::Range => {
            format!("fps={fps:.4}")
        }
    };

    format!("{selector},{scale},showinfo")
}

/// Build FFmpeg CLI arguments to stream extracted candidate frames via `image2pipe` MJPEG.
/// Using `-fps_mode vfr` (supported since FFmpeg 5.1; replaces `-vsync`, removed in FFmpeg 9.0)
/// preserves variable frame spacing when `select=...` drops static frames.
pub fn build_extract_pipe_args(video_path: &str, opts: &ExtractionOptions) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-loglevel".to_string(),
        "info".to_string(),
    ];

    if let Some(start) = opts.start_sec.filter(|s| *s > 0.0) {
        args.push("-ss".to_string());
        args.push(format!("{start:.3}"));
    }

    args.push("-i".to_string());
    args.push(video_path.to_string());

    if let Some(end) = opts.end_sec {
        if let Some(start) = opts.start_sec.filter(|s| *s > 0.0) {
            if end > start {
                args.push("-t".to_string());
                args.push(format!("{:.3}", end - start));
            }
        } else if end > 0.0 {
            args.push("-to".to_string());
            args.push(format!("{end:.3}"));
        }
    }

    let vf = build_extract_filter(opts);
    args.extend([
        "-vf".to_string(),
        vf,
        "-fps_mode".to_string(),
        "vfr".to_string(),
        "-f".to_string(),
        "image2pipe".to_string(),
        "-c:v".to_string(),
        "mjpeg".to_string(),
        "-q:v".to_string(),
        opts.preset.ffmpeg_mjpeg_q().to_string(),
        "pipe:1".to_string(),
    ]);

    args
}

/// Build FFmpeg CLI arguments for a single-capture dual-branch live pipeline:
/// - Branch 1 writes a crash-safe `.mkv` recording.
/// - Branch 2 emits live scaled/filtered MJPEG frames on `pipe:1` with `showinfo` timestamps.
pub fn build_dual_branch_live_args(
    input_args: &[String],
    output_mkv_path: &str,
    encoder: &str,
    opts: &ExtractionOptions,
) -> Vec<String> {
    let mut args = vec!["-hide_banner".to_string(), "-loglevel".to_string(), "info".to_string()];
    args.extend_from_slice(input_args);

    // Output 1: Crash-safe MKV recording.
    args.extend(["-map".to_string(), "0:v".to_string(), "-c:v".to_string(), encoder.to_string()]);
    if encoder == "libx264" {
        args.extend([
            "-preset".to_string(),
            "ultrafast".to_string(),
            "-tune".to_string(),
            "zerolatency".to_string(),
            "-pix_fmt".to_string(),
            "yuv420p".to_string(),
        ]);
    }
    args.push(output_mkv_path.to_string());

    // Output 2: Live image2pipe MJPEG branch for real-time SSE/WS/MJPEG & MCP streaming.
    // `-fps_mode` is per-output-stream (unlike removed global `-vsync`).
    let vf = build_extract_filter(opts);
    args.extend([
        "-map".to_string(),
        "0:v".to_string(),
        "-vf".to_string(),
        vf,
        "-fps_mode".to_string(),
        "vfr".to_string(),
        "-f".to_string(),
        "image2pipe".to_string(),
        "-c:v".to_string(),
        "mjpeg".to_string(),
        "-q:v".to_string(),
        opts.preset.ffmpeg_mjpeg_q().to_string(),
        "pipe:1".to_string(),
    ]);

    args
}

/// Build FFmpeg CLI arguments to stitch a batch of image files into a tiled contact sheet.
pub fn build_contact_sheet_args(
    frame_paths: &[String],
    output_path: &str,
    cols: u32,
    rows: u32,
    cell_width: u32,
) -> Vec<String> {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let mut args = vec!["-hide_banner".to_string(), "-y".to_string()];
    for path in frame_paths {
        args.push("-i".to_string());
        args.push(path.clone());
    }

    let n = frame_paths.len();
    let mut filters = Vec::new();
    let mut labels = Vec::new();
    for i in 0..n {
        filters.push(format!("[{i}:v]scale={cell_width}:-2[s{i}]"));
        labels.push(format!("[s{i}]"));
    }

    let filter_complex = if n == 1 {
        format!("[0:v]scale={cell_width}:-2[out]")
    } else {
        let joined = labels.join("");
        // Use xstack / hstack-friendly concat? Simpler: normalize to fixed canvas with pad then tile!
        let cell_h = ((cell_width as f32 * 9.0 / 16.0).round() as u32).max(2);
        let mut norm_filters = Vec::new();
        for i in 0..n {
            norm_filters.push(format!(
                "[{i}:v]scale={cell_width}:{cell_h}:force_original_aspect_ratio=decrease,pad={cell_width}:{cell_h}:(ow-iw)/2:(oh-ih)/2:color=0x111827[s{i}]"
            ));
        }
        format!(
            "{};{}concat=n={n}:v=1:a=0,tile={cols}x{rows}:margin=6:padding=6:color=0x0b0f19[out]",
            norm_filters.join(";"),
            joined
        )
    };

    args.extend([
        "-filter_complex".to_string(),
        filter_complex,
        "-map".to_string(),
        "[out]".to_string(),
        "-frames:v".to_string(),
        "1".to_string(),
        output_path.to_string(),
    ]);

    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_args_use_fps_mode_not_removed_vsync() {
        let opts = ExtractionOptions::default();

        let extract = build_extract_pipe_args("meeting.mp4", &opts);
        assert!(!extract.iter().any(|a| a == "-vsync"));
        assert!(!extract.iter().any(|a| a == "-vcodec"));
        assert!(extract.windows(2).any(|w| w == ["-fps_mode", "vfr"]));
        assert!(extract.windows(2).any(|w| w == ["-c:v", "mjpeg"]));

        let live = build_dual_branch_live_args(
            &["-f".into(), "lavfi".into(), "-i".into(), "testsrc".into()],
            "out.mkv",
            "libx264",
            &opts,
        );
        assert!(!live.iter().any(|a| a == "-vsync"));
        assert!(!live.iter().any(|a| a == "-vcodec"));
        // `-fps_mode vfr` must sit on the second (image2pipe) output after `out.mkv`.
        let mkv_pos = live.iter().position(|a| a == "out.mkv").unwrap();
        assert!(live[mkv_pos..].windows(2).any(|w| w == ["-fps_mode", "vfr"]));
        assert!(live[mkv_pos..].windows(2).any(|w| w == ["-c:v", "mjpeg"]));
    }
}
