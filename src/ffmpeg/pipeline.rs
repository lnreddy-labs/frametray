use crate::models::{
    ExtractionMode, ExtractionOptions, FrameFormat, FramePreset, RegionRect, ResolvedEncoding,
};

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

/// Build an FFmpeg `-vf` scale filter capping the longest edge to `max_edge` without upscaling.
///
/// Returns `None` when `max_edge == 0` (preserve native resolution). Uses `flags=area` for clean
/// SIMD downscaling without Lanczos3 ringing overshoot on 1px UI lines and text.
pub fn scale_filter_max_edge(max_edge: u32) -> Option<String> {
    if max_edge == 0 {
        return None;
    }
    Some(format!(
        "scale='if(gte(iw,ih),min(iw,{max_edge}),-2)':'if(gte(iw,ih),-2,min(ih,{max_edge}))':flags=area"
    ))
}

/// Build an FFmpeg `-vf` crop filter (`crop=w:h:x:y`).
pub fn crop_filter(rect: RegionRect) -> String {
    format!(
        "crop={}:{}:{}:{}",
        rect.width,
        rect.height,
        rect.x.max(0),
        rect.y.max(0)
    )
}

/// Codec configuration for single-hop FFmpeg single-frame capture via `image2pipe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SingleFrameCodec {
    /// Clean lossless PNG (`-c:v png -compression_level 1`) for lossless output or clean
    /// intermediate decoding/cropping without an intermediate lossy MJPEG hop.
    Png,
    /// Direct single-hop lossy WebP via FFmpeg `libwebp` (`-c:v libwebp -quality Q -compression_level 2`).
    WebpLossy { quality: u8 },
    /// Direct single-hop lossless WebP via FFmpeg `libwebp` (`-c:v libwebp -lossless 1 -compression_level 2`).
    WebpLossless,
    /// Direct single-hop JPEG via FFmpeg `mjpeg` (`-c:v mjpeg`, `-pix_fmt yuvj444p` when `yuv444`
    /// is true, mapping JPEG quality `1..=100` to FFmpeg `-q:v` `2..=31`).
    Jpeg { quality: u8, yuv444: bool },
}

impl SingleFrameCodec {
    /// Resolve the best single-hop FFmpeg codec for a [`ResolvedEncoding`].
    ///
    /// When `FrameFormat::Webp` is requested without `has_libwebp`, returns [`Self::Png`] so the
    /// caller gets a clean lossless intermediate frame (zero MJPEG noise) for Rust encoding.
    pub fn from_resolved(enc: ResolvedEncoding, has_libwebp: bool) -> Self {
        match enc.format {
            FrameFormat::Png => Self::Png,
            FrameFormat::Webp if has_libwebp => {
                if enc.lossless {
                    Self::WebpLossless
                } else {
                    Self::WebpLossy {
                        quality: enc.quality,
                    }
                }
            }
            FrameFormat::Webp => Self::Png,
            FrameFormat::Jpeg => Self::Jpeg {
                quality: enc.quality,
                yuv444: enc.chroma.is_444(),
            },
        }
    }

    /// Output [`FrameFormat`] produced by this codec.
    pub fn format(self) -> FrameFormat {
        match self {
            Self::Png => FrameFormat::Png,
            Self::WebpLossy { .. } | Self::WebpLossless => FrameFormat::Webp,
            Self::Jpeg { .. } => FrameFormat::Jpeg,
        }
    }

    /// MIME type of the encoded image output.
    pub fn mime_type(self) -> &'static str {
        self.format().mime_type()
    }

    /// File extension of the encoded image output.
    pub fn extension(self) -> &'static str {
        self.format().extension()
    }
}

/// Map a standard JPEG quality percentage (`1..=100`, higher is better) to an FFmpeg MJPEG
/// `-q:v` quantizer value (`2..=31`, lower is better).
///
/// Uses a smooth monotonic curve tuned so common UI presets align with FFmpeg MJPEG quality:
/// `100..=95 -> 2`, `90 -> 3`, `85 -> 4`, `80 -> 5`, `75 -> 6`, `70 -> 7`, `1 -> 31`.
pub fn jpeg_quality_to_ffmpeg_q(quality: u8) -> u32 {
    let q = quality.clamp(1, 100) as f32;
    let normalized = (100.0 - q) / 99.0;
    let mapped = 2.0 + 29.0 * normalized.powf(1.4);
    (mapped.round() as u32).clamp(2, 31)
}

/// Build FFmpeg CLI arguments for a single-hop single-frame capture with optional filtergraph
/// crop, SIMD downscaling (`scale_filter_max_edge`), and clean direct codec output to `pipe:1`.
pub fn build_single_frame_args(
    input_args: &[String],
    crop: Option<RegionRect>,
    max_edge: u32,
    codec: SingleFrameCodec,
) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
    ];
    args.extend_from_slice(input_args);

    let mut filters = Vec::new();
    if let Some(rect) = crop {
        filters.push(crop_filter(rect));
    }
    if let Some(scale) = scale_filter_max_edge(max_edge) {
        filters.push(scale);
    }
    if !filters.is_empty() {
        args.push("-vf".to_string());
        args.push(filters.join(","));
    }

    args.extend([
        "-frames:v".to_string(),
        "1".to_string(),
        "-f".to_string(),
        "image2pipe".to_string(),
    ]);

    match codec {
        SingleFrameCodec::Png => {
            args.extend([
                "-c:v".to_string(),
                "png".to_string(),
                "-compression_level".to_string(),
                "1".to_string(),
            ]);
        }
        SingleFrameCodec::WebpLossy { quality } => {
            args.extend([
                "-c:v".to_string(),
                "libwebp".to_string(),
                "-quality".to_string(),
                quality.clamp(1, 100).to_string(),
                "-compression_level".to_string(),
                "2".to_string(),
            ]);
        }
        SingleFrameCodec::WebpLossless => {
            args.extend([
                "-c:v".to_string(),
                "libwebp".to_string(),
                "-lossless".to_string(),
                "1".to_string(),
                "-compression_level".to_string(),
                "2".to_string(),
            ]);
        }
        SingleFrameCodec::Jpeg { quality, yuv444 } => {
            args.extend(["-c:v".to_string(), "mjpeg".to_string()]);
            if yuv444 {
                args.extend(["-pix_fmt".to_string(), "yuvj444p".to_string()]);
            }
            args.extend([
                "-q:v".to_string(),
                jpeg_quality_to_ffmpeg_q(quality).to_string(),
            ]);
        }
    }

    args.push("pipe:1".to_string());
    args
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

    #[test]
    fn scale_filter_max_edge_handles_zero_and_area_flag() {
        assert_eq!(scale_filter_max_edge(0), None);
        let f = scale_filter_max_edge(1280).expect("non-zero max_edge should emit scale filter");
        assert!(f.contains("min(iw,1280)"));
        assert!(f.contains("min(ih,1280)"));
        assert!(f.contains("flags=area"));
    }

    #[test]
    fn crop_filter_formats_whxy_and_clamps_negative_origin() {
        let rect = RegionRect {
            x: 180,
            y: 160,
            width: 1020,
            height: 680,
        };
        assert_eq!(crop_filter(rect), "crop=1020:680:180:160");

        let neg = RegionRect {
            x: -50,
            y: -10,
            width: 640,
            height: 360,
        };
        assert_eq!(crop_filter(neg), "crop=640:360:0:0");
    }

    #[test]
    fn jpeg_quality_maps_monotonically_to_ffmpeg_q_range() {
        assert_eq!(jpeg_quality_to_ffmpeg_q(100), 2);
        assert_eq!(jpeg_quality_to_ffmpeg_q(1), 31);
        assert_eq!(jpeg_quality_to_ffmpeg_q(0), 31);
        assert_eq!(jpeg_quality_to_ffmpeg_q(80), 5);

        let mut prev = 31;
        for q in 1..=100u8 {
            let fq = jpeg_quality_to_ffmpeg_q(q);
            assert!((2..=31).contains(&fq));
            assert!(fq <= prev, "expected monotonic decrease at q={q}: {fq} > {prev}");
            prev = fq;
        }
    }

    #[test]
    fn build_single_frame_args_clean_png_with_crop_and_scale() {
        let input = vec![
            "-f".to_string(),
            "lavfi".to_string(),
            "-i".to_string(),
            "testsrc=size=1920x1080:rate=1".to_string(),
        ];
        let rect = RegionRect {
            x: 100,
            y: 50,
            width: 800,
            height: 600,
        };
        let args = build_single_frame_args(&input, Some(rect), 1280, SingleFrameCodec::Png);

        assert!(args.windows(2).any(|w| w == ["-frames:v", "1"]));
        assert!(args.windows(2).any(|w| w == ["-f", "image2pipe"]));
        assert!(args.windows(2).any(|w| w == ["-c:v", "png"]));
        assert!(args.windows(2).any(|w| w == ["-compression_level", "1"]));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));

        let vf_pos = args.iter().position(|a| a == "-vf").expect("expected -vf");
        let vf = &args[vf_pos + 1];
        assert!(vf.starts_with("crop=800:600:100:50,scale="));
        assert!(vf.contains("flags=area"));
    }

    #[test]
    fn build_single_frame_args_omits_vf_when_no_crop_and_zero_max_edge() {
        let input = vec!["-i".to_string(), "sample.mp4".to_string()];
        let args = build_single_frame_args(&input, None, 0, SingleFrameCodec::Png);
        assert!(!args.iter().any(|a| a == "-vf"));
    }

    #[test]
    fn build_single_frame_args_webp_lossy_and_lossless() {
        let input = vec!["-i".to_string(), "sample.mp4".to_string()];

        let lossy =
            build_single_frame_args(&input, None, 1280, SingleFrameCodec::WebpLossy { quality: 80 });
        assert!(lossy.windows(2).any(|w| w == ["-c:v", "libwebp"]));
        assert!(lossy.windows(2).any(|w| w == ["-quality", "80"]));
        assert!(lossy.windows(2).any(|w| w == ["-compression_level", "2"]));
        assert!(!lossy.iter().any(|a| a == "-lossless"));

        let lossless = build_single_frame_args(&input, None, 1920, SingleFrameCodec::WebpLossless);
        assert!(lossless.windows(2).any(|w| w == ["-c:v", "libwebp"]));
        assert!(lossless.windows(2).any(|w| w == ["-lossless", "1"]));
        assert!(lossless.windows(2).any(|w| w == ["-compression_level", "2"]));
        assert!(!lossless.iter().any(|a| a == "-quality"));
    }

    #[test]
    fn build_single_frame_args_jpeg_420_and_444() {
        let input = vec!["-i".to_string(), "sample.mp4".to_string()];

        let jpg_420 = build_single_frame_args(
            &input,
            None,
            1280,
            SingleFrameCodec::Jpeg {
                quality: 80,
                yuv444: false,
            },
        );
        assert!(jpg_420.windows(2).any(|w| w == ["-c:v", "mjpeg"]));
        assert!(!jpg_420.iter().any(|a| a == "-pix_fmt"));
        assert!(jpg_420.windows(2).any(|w| w == ["-q:v", "5"]));

        let jpg_444 = build_single_frame_args(
            &input,
            None,
            1568,
            SingleFrameCodec::Jpeg {
                quality: 85,
                yuv444: true,
            },
        );
        assert!(jpg_444.windows(2).any(|w| w == ["-c:v", "mjpeg"]));
        assert!(jpg_444.windows(2).any(|w| w == ["-pix_fmt", "yuvj444p"]));
        assert!(jpg_444.windows(2).any(|w| w == ["-q:v", "4"]));
    }

    #[test]
    fn single_frame_codec_from_resolved_maps_all_cases() {
        use crate::models::ChromaSubsampling;

        let webp_lossy = ResolvedEncoding {
            max_edge: 1280,
            format: FrameFormat::Webp,
            quality: 80,
            lossless: false,
            chroma: ChromaSubsampling::Auto,
        };
        assert_eq!(
            SingleFrameCodec::from_resolved(webp_lossy, true),
            SingleFrameCodec::WebpLossy { quality: 80 }
        );
        assert_eq!(
            SingleFrameCodec::from_resolved(webp_lossy, false),
            SingleFrameCodec::Png
        );

        let webp_ll = ResolvedEncoding {
            max_edge: 1920,
            format: FrameFormat::Webp,
            quality: 92,
            lossless: true,
            chroma: ChromaSubsampling::Auto,
        };
        assert_eq!(
            SingleFrameCodec::from_resolved(webp_ll, true),
            SingleFrameCodec::WebpLossless
        );

        let jpg_444 = ResolvedEncoding {
            max_edge: 1568,
            format: FrameFormat::Jpeg,
            quality: 85,
            lossless: false,
            chroma: ChromaSubsampling::Yuv444,
        };
        assert_eq!(
            SingleFrameCodec::from_resolved(jpg_444, false),
            SingleFrameCodec::Jpeg {
                quality: 85,
                yuv444: true
            }
        );

        let png = ResolvedEncoding {
            max_edge: 0,
            format: FrameFormat::Png,
            quality: 95,
            lossless: true,
            chroma: ChromaSubsampling::Auto,
        };
        assert_eq!(
            SingleFrameCodec::from_resolved(png, true),
            SingleFrameCodec::Png
        );
    }
}
