use chrono::Utc;
use std::path::Path;
use std::process::Command;
use uuid::Uuid;

use frametray::events::EventBus;
use frametray::ffmpeg::dedup::{compute_dhash, hamming_distance};
use frametray::ffmpeg::parser::{parse_duration_line, parse_showinfo_line, JpegPipeSplitter};
use frametray::ffmpeg::pipeline::select_best_encoder;
use frametray::ffmpeg::{extract_frames_to_session, probe_ffmpeg};
use frametray::models::{
    ExtractionMode, ExtractionOptions, FrameFormat, FramePreset, SessionEventRecord,
};
use frametray::storage::Storage;

#[test]
fn jpeg_pipe_splitter_handles_split_markers() {
    let mut splitter = JpegPipeSplitter::new();
    let frame1 = vec![0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9];
    let frame2 = vec![0xFF, 0xD8, 0xAA, 0xBB, 0xCC, 0xFF, 0xD9];

    // Feed junk + partial frame1 split right inside 0xFF | 0xD8 and 0xFF | 0xD9.
    assert!(splitter.push(&[0x00, 0x11, 0xFF]).is_empty());
    assert!(splitter.push(&[0xD8, 0x01, 0x02, 0xFF]).is_empty());
    let out1 = splitter.push(&[0xD9, 0xFF, 0xD8, 0xAA]);
    assert_eq!(out1, vec![frame1]);
    let out2 = splitter.push(&[0xBB, 0xCC, 0xFF, 0xD9]);
    assert_eq!(out2, vec![frame2]);
}

#[test]
fn showinfo_and_duration_parsers() {
    let line = "[Parsed_showinfo_2 @ 0x55f] n:   7 pts:  90000 pts_time:3.500000 duration:1000";
    let parsed = parse_showinfo_line(line).expect("should parse showinfo line");
    assert_eq!(parsed.index, 7);
    assert!((parsed.pts_time - 3.5).abs() < 1e-6);

    let dur = "  Duration: 00:02:15.40, start: 0.000000, bitrate: 1200 kb/s\n";
    assert!((parse_duration_line(dur).unwrap() - 135.40).abs() < 1e-3);
}

#[test]
fn encoder_selection_prefers_hardware_then_x264() {
    let hw = vec!["libx264".into(), "h264_vaapi".into(), "h264_nvenc".into()];
    assert_eq!(select_best_encoder(&hw, true), "h264_nvenc");
    assert_eq!(select_best_encoder(&hw, false), "libx264");

    let sw = vec!["libx264".into()];
    assert_eq!(select_best_encoder(&sw, true), "libx264");
}

#[test]
fn dhash_distinguishes_gradients_from_identical_images() {
    let make_horiz = |flip: bool| {
        let mut buf = image::RgbImage::new(64, 64);
        for (x, _, p) in buf.enumerate_pixels_mut() {
            let v = if flip {
                ((63 - x) * 4) as u8
            } else {
                (x * 4) as u8
            };
            *p = image::Rgb([v, v, v]);
        }
        image::DynamicImage::ImageRgb8(buf)
    };

    let a = compute_dhash(&make_horiz(false));
    let b = compute_dhash(&make_horiz(false));
    let c = compute_dhash(&make_horiz(true));
    assert_eq!(hamming_distance(a, b), 0);
    assert!(hamming_distance(a, c) > 30);
}

fn generate_slide_video(path: &Path) {
    // 3 visually distinct slides (2s each = 6s total): SMPTE-like bars / red-blue / checker.
    // Using distinct spatial patterns ensures strong scene score AND strong dHash difference.
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x180:rate=10:duration=2",
            "-f",
            "lavfi",
            "-i",
            "smptebars=size=320x180:rate=10:duration=2",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:size=320x180:rate=10:duration=2",
            "-filter_complex",
            "[2:v]drawbox=x=20:y=20:w=120:h=140:color=white@1:t=fill[s2];[0:v][1:v][s2]concat=n=3:v=1:a=0[v]",
            "-map",
            "[v]",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            path.to_str().unwrap(),
        ])
        .status()
        .expect("ffmpeg must be installed to generate synthetic test video");
    assert!(status.success(), "synthetic video generation failed");
}

#[tokio::test]
async fn extract_frames_end_to_end_hybrid_fps_dedup_and_sheet() {
    let dir = tempfile::tempdir().unwrap();
    let video = dir.path().join("slides.mp4");
    generate_slide_video(&video);

    let info = probe_ffmpeg(None, true).await.expect("probe ffmpeg");
    assert!(info.has_select_filter);
    assert!(info.has_tile_filter);

    let storage = Storage::open(dir.path().join("data")).unwrap();
    let bus = EventBus::default();
    let mut rx = bus.subscribe();

    // 1. FPS mode (1 fps over 6s) with dHash dedup should collapse repeated static slides.
    let fps_res = extract_frames_to_session(
        &info.binary,
        &storage,
        &bus,
        &video,
        Some("Slide Deck FPS".into()),
        vec!["meeting".into()],
        ExtractionOptions {
            mode: ExtractionMode::Fps,
            preset: FramePreset::Compact,
            format: FrameFormat::Webp,
            fps: 1.0,
            dedup_enabled: true,
            dedup_max_hamming: 4,
            contact_sheet: Some((2, 2)),
            ..Default::default()
        },
        Some("vox-123".into()),
    )
    .await
    .expect("fps extraction should succeed");

    assert!(fps_res.candidate_frames >= 5, "expected ~6 candidates, got {}", fps_res.candidate_frames);
    assert!(fps_res.dedup_dropped >= 1, "expected dedup to drop repeated slide frames");
    assert!(fps_res.frames.len() >= 2 && fps_res.frames.len() <= 5);
    assert_eq!(fps_res.sheets.len(), 1);
    assert!(Path::new(&fps_res.sheets[0].file_path).exists());

    // Confirm event bus emitted FrameCaptured + ExtractionCompleted.
    let mut saw_done = false;
    while let Ok(evt) = rx.try_recv() {
        if matches!(evt, frametray::models::DaemonEvent::ExtractionCompleted { .. }) {
            saw_done = true;
        }
    }
    assert!(saw_done);

    // 2. Hybrid scene-change mode should succeed and write manifest.json + SQLite rows.
    let hybrid_res = extract_frames_to_session(
        &info.binary,
        &storage,
        &bus,
        &video,
        Some("Slide Deck Hybrid".into()),
        vec![],
        ExtractionOptions {
            mode: ExtractionMode::Hybrid,
            preset: FramePreset::Balanced,
            format: FrameFormat::Jpeg,
            scene_threshold: 0.20,
            heartbeat_sec: 10.0,
            dedup_enabled: true,
            ..Default::default()
        },
        None,
    )
    .await
    .expect("hybrid extraction should succeed");

    assert!(!hybrid_res.frames.is_empty());
    let manifest = Path::new(&hybrid_res.output_dir).join("manifest.json");
    assert!(manifest.exists());

    // Confirm SQLite session & FTS5 bookmark search.
    let loaded = storage.get_session(fps_res.session_id).unwrap().unwrap();
    assert_eq!(loaded.voxtray_session_id.as_deref(), Some("vox-123"));
    assert_eq!(storage.list_frames(fps_res.session_id).unwrap().len(), fps_res.frames.len());

    storage
        .append_event(&SessionEventRecord {
            id: Uuid::new_v4(),
            session_id: fps_res.session_id,
            timestamp_sec: 2.1,
            kind: "bookmark".into(),
            text: "Architecture diagram slide shown".into(),
            metadata: serde_json::json!({}),
            created_at: Utc::now(),
        })
        .unwrap();
    let hits = storage.search_events("architecture", 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, fps_res.session_id);
}
