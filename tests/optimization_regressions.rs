use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use base64::Engine as _;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use image::{ImageBuffer, Rgb};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

use frametray::api::build_router_with_mcp;
use frametray::api::webhooks::WebhookDispatcher;
use frametray::capture::SyntheticCaptureBackend;
use frametray::config::AppConfig;
use frametray::engine::{CaptureScreenshotRequest, FrameTrayEngine};
use frametray::events::EventBus;
use frametray::ffmpeg::extract_frames_to_session;
use frametray::mcp::mcp_router;
use frametray::models::{
    CaptureTarget, ExtractionMode, ExtractionOptions, FrameFormat, FramePreset, ImageProfile,
    RegionCropRequest, RegionRect,
};
use frametray::storage::Storage;

fn make_engine(width: u32, height: u32, max_concurrent: usize) -> (TempDir, FrameTrayEngine) {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = AppConfig::default();
    cfg.storage.data_dir = Some(dir.path().to_path_buf());
    cfg.capture.max_concurrent_captures = max_concurrent;
    cfg.voxtray.enabled = false;
    cfg.voxtray.auto_link_meetings = false;
    let storage = Storage::open(dir.path()).expect("storage");
    let bus = EventBus::default();
    let backend = Arc::new(SyntheticCaptureBackend::with_size(width, height));
    let engine = FrameTrayEngine::new(cfg, storage, bus, backend);
    (dir, engine)
}

async fn response_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    serde_json::from_slice(&bytes).expect("valid json")
}

/// Generate a crisp 1920x1080 UI-like PNG image (light editor with text lines + optional red alert banner).
fn write_ui_png(path: &Path, with_red_banner: bool) {
    let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(1920u32, 1080u32, Rgb([250u8, 250, 252]));
    // Top bar
    for y in 0..48 {
        for x in 0..1920 {
            img.put_pixel(x, y, Rgb([32, 36, 44]));
        }
    }
    // Simulated editor text lines
    for line in 0..20u32 {
        let y0 = 120 + line * 40;
        let len = 480 + (line * 73) % 700;
        for y in y0..(y0 + 4) {
            for x in 80..(80 + len) {
                if (x / 7) % 4 != 0 {
                    img.put_pixel(x, y, Rgb([40, 44, 52]));
                }
            }
        }
    }
    // Optional 320x22 bright-red error banner (historically dropped by dHash <= 6 alone)
    if with_red_banner {
        for y in 200..222 {
            for x in 100..420 {
                img.put_pixel(x, y, Rgb([220, 38, 38]));
            }
        }
    }
    img.save(path).expect("save ui png");
}

fn generate_10s_video(path: &Path) {
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=10:duration=10",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            path.to_str().unwrap(),
        ])
        .status()
        .expect("ffmpeg must be installed");
    assert!(status.success(), "generate_10s_video failed");
}

#[tokio::test]
async fn single_hop_profiles_produce_expected_dimensions_and_codecs() {
    let (dir, engine) = make_engine(1920, 1080, 4);
    let src_png = dir.path().join("ui_1080p.png");
    write_ui_png(&src_png, false);
    let target = CaptureTarget::VideoFile {
        path: src_png.to_string_lossy().to_string(),
    };

    // 1. Overview (768px) -> downscaled cleanly via FFmpeg single-hop
    let overview = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: target.clone(),
            profile: Some(ImageProfile::Overview),
            ..Default::default()
        })
        .await
        .expect("overview capture");
    assert_eq!(overview.width, 768);
    assert_eq!(overview.height, 432);
    assert!(!overview.from_cache);
    assert!(!overview.unchanged);
    assert!(!overview.bytes.is_empty());

    // 2. Standard (1280px) -> downscaled cleanly, much smaller than legacy lossless WebP bloat
    let standard = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: target.clone(),
            profile: Some(ImageProfile::Standard),
            ..Default::default()
        })
        .await
        .expect("standard capture");
    assert_eq!(standard.width, 1280);
    assert_eq!(standard.height, 720);
    assert_ne!(standard.capture_id, overview.capture_id);

    // 3. TextDense (1568px, JPEG 4:4:4 or WebP Q85)
    let text_dense = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: target.clone(),
            profile: Some(ImageProfile::TextDense),
            format: Some(FrameFormat::Jpeg),
            ..Default::default()
        })
        .await
        .expect("text_dense capture");
    assert_eq!(text_dense.width, 1568);
    assert_eq!(text_dense.height, 882);
    assert_eq!(text_dense.mime_type, "image/jpeg");
    assert_eq!(&text_dense.bytes[..3], &[0xFF, 0xD8, 0xFF]);

    // 4. HighDetail (1920px, lossless PNG)
    let high_detail = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target,
            profile: Some(ImageProfile::HighDetail),
            format: Some(FrameFormat::Png),
            ..Default::default()
        })
        .await
        .expect("high_detail capture");
    assert_eq!(high_detail.width, 1920);
    assert_eq!(high_detail.height, 1080);
    assert_eq!(high_detail.mime_type, "image/png");
    assert_eq!(&high_detail.bytes[..4], &[0x89, 0x50, 0x4E, 0x47]);
}

#[tokio::test]
async fn freshness_guarantee_never_returns_stale_without_opt_in_and_prevents_res_downgrade() {
    let (dir, engine) = make_engine(1920, 1080, 4);
    let src_png = dir.path().join("fresh_1080p.png");
    write_ui_png(&src_png, false);
    let target = CaptureTarget::VideoFile {
        path: src_png.to_string_lossy().to_string(),
    };

    // Capture 1: Overview (768px)
    let cap1 = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: target.clone(),
            profile: Some(ImageProfile::Overview),
            ..Default::default()
        })
        .await
        .expect("cap1");
    assert!(!cap1.from_cache);
    assert_eq!(cap1.width, 768);

    // Capture 2: Fresh request (no source_capture_id, no max_age_ms) MUST capture fresh
    let cap2 = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: target.clone(),
            profile: Some(ImageProfile::Overview),
            ..Default::default()
        })
        .await
        .expect("cap2");
    assert!(!cap2.from_cache, "fresh request must never return cached frame");
    assert_ne!(cap2.capture_id, cap1.capture_id);

    // Capture 3: Opt-in max_age_ms with same/lower profile reuses cached frame
    let cap3 = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: target.clone(),
            profile: Some(ImageProfile::Overview),
            max_age_ms: Some(5_000),
            ..Default::default()
        })
        .await
        .expect("cap3");
    assert!(cap3.from_cache, "opt-in max_age_ms with matching profile should hit cache");
    assert_eq!(cap3.capture_id, cap2.capture_id);

    // Capture 4: Opt-in max_age_ms requesting HIGHER resolution (HighDetail 1920px)
    // must NOT downgrade to the cached 768px Overview frame!
    let cap4 = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: target.clone(),
            profile: Some(ImageProfile::HighDetail),
            max_age_ms: Some(5_000),
            ..Default::default()
        })
        .await
        .expect("cap4");
    assert!(!cap4.from_cache, "higher-resolution profile must not reuse 768px downscaled cache");
    assert_eq!(cap4.width, 1920);
    assert_eq!(cap4.height, 1080);

    // Capture 5: Now that a 1920x1080 frame is cached, an opt-in max_age_ms Overview request CAN reuse it!
    let cap5 = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target,
            profile: Some(ImageProfile::Overview),
            max_age_ms: Some(5_000),
            ..Default::default()
        })
        .await
        .expect("cap5");
    assert!(cap5.from_cache, "lower-resolution profile can safely derive from cached 1920p frame");
    assert_eq!(cap5.capture_id, cap4.capture_id);
    assert_eq!(cap5.width, 768);
}

#[tokio::test]
async fn hybrid_change_detection_catches_small_red_error_banner_and_skips_identical() {
    let (dir, engine) = make_engine(1920, 1080, 4);
    let clean_png = dir.path().join("notepad_clean.png");
    let banner_png = dir.path().join("notepad_banner.png");
    write_ui_png(&clean_png, false);
    write_ui_png(&banner_png, true);

    // Baseline capture of clean screen
    let base = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: CaptureTarget::VideoFile {
                path: clean_png.to_string_lossy().to_string(),
            },
            profile: Some(ImageProfile::Standard),
            ..Default::default()
        })
        .await
        .expect("base capture");
    assert!(!base.unchanged);
    assert!(!base.bytes.is_empty());

    // Identical screen with only_if_changed=true -> skipped!
    let same = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: CaptureTarget::VideoFile {
                path: clean_png.to_string_lossy().to_string(),
            },
            profile: Some(ImageProfile::Standard),
            only_if_changed: true,
            last_hash: Some(base.dhash.clone()),
            max_hamming: Some(6),
            ..Default::default()
        })
        .await
        .expect("same capture");
    assert!(same.unchanged, "identical frame should report unchanged=true");
    assert!(same.bytes.is_empty(), "unchanged frame must omit image bytes");

    // Screen with 320x22 red error banner -> MUST NOT be dropped even with max_hamming=6!
    let changed = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: CaptureTarget::VideoFile {
                path: banner_png.to_string_lossy().to_string(),
            },
            profile: Some(ImageProfile::Standard),
            only_if_changed: true,
            last_hash: Some(base.dhash),
            max_hamming: Some(6),
            ..Default::default()
        })
        .await
        .expect("banner capture");
    assert!(
        !changed.unchanged,
        "320x22 red error banner must be detected as changed by hybrid L2 block delta"
    );
    assert!(!changed.bytes.is_empty());
}

#[tokio::test]
async fn rest_and_mcp_multiregion_crop_transform_and_lazy_followup() {
    let (dir, engine) = make_engine(1920, 1080, 4);
    let src_png = dir.path().join("desktop_1080p.png");
    write_ui_png(&src_png, true);

    let webhooks = WebhookDispatcher::new(engine.storage().clone());
    let app = build_router_with_mcp(engine.clone(), webhooks, Some(mcp_router(engine.clone())));

    // 1. REST POST /api/v1/capture with include_image=false (lazy capture -> returns capture_id)
    let lazy_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/capture")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "target": { "kind": "video_file", "path": src_png.to_string_lossy() },
                        "include_image": false,
                        "include_base64": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(lazy_resp.status(), StatusCode::OK);
    let lazy_json = response_json(lazy_resp).await;
    let capture_id = lazy_json["capture_id"].as_str().expect("capture_id");
    assert!(lazy_json.get("data_base64").is_none());
    assert_eq!(lazy_json["width"], 1280);
    assert_eq!(lazy_json["height"], 720);
    assert_eq!(lazy_json["transform"]["source_width"], 1920);
    assert_eq!(lazy_json["transform"]["source_height"], 1080);

    // 2. REST POST /api/v1/capture with source_capture_id + multi-region extraction (zero FFmpeg re-capture!)
    let multi_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/capture")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "source_capture_id": capture_id,
                        "include_base64": true,
                        "regions": [
                            { "label": "banner", "rect": { "x": 80, "y": 180, "width": 400, "height": 120 } },
                            { "label": "header", "rect": { "x": 0, "y": 0, "width": 600, "height": 48 } }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(multi_resp.status(), StatusCode::OK);
    let multi_json = response_json(multi_resp).await;
    assert_eq!(multi_json["from_cache"], true);
    assert_eq!(multi_json["capture_id"], capture_id);
    let regions = multi_json["regions"].as_array().expect("regions array");
    assert_eq!(regions.len(), 2);
    assert_eq!(regions[0]["label"], "banner");
    assert_eq!(regions[0]["width"], 400);
    assert_eq!(regions[0]["height"], 120);
    assert_eq!(regions[0]["transform"]["source_width"], 1920);
    assert_eq!(regions[0]["transform"]["crop_rect"]["x"], 80);
    assert_eq!(regions[0]["transform"]["scale_x"], 1.0);
    let b64 = regions[0]["data_base64"].as_str().expect("region base64");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("valid base64");
    // Small crop (<= 640px) defaults to clean lossless WebP (when default=webp) or PNG
    let mime = regions[0]["mime_type"].as_str().expect("mime_type");
    assert!(
        mime == "image/webp" || mime == "image/png",
        "expected lossless webp or png for small crop, got {mime}"
    );
    if mime == "image/webp" {
        assert_eq!(&decoded[..4], b"RIFF");
        assert_eq!(&decoded[8..12], b"WEBP");
    } else {
        assert_eq!(&decoded[..4], &[0x89, 0x50, 0x4E, 0x47]);
    }
    let img = image::load_from_memory(&decoded).expect("crop decodes cleanly");
    assert_eq!((img.width(), img.height()), (400, 120));

    // 3. MCP frametray_capture_screenshot with source_capture_id + regions
    let mcp_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 42,
                        "method": "tools/call",
                        "params": {
                            "name": "frametray_capture_screenshot",
                            "arguments": {
                                "source_capture_id": capture_id,
                                "regions": [
                                    { "label": "r1", "rect": { "x": 100, "y": 200, "width": 320, "height": 100 } },
                                    { "label": "r2", "rect": { "x": 500, "y": 300, "width": 200, "height": 150 } }
                                ]
                            }
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_resp.status(), StatusCode::OK);
    let mcp_json = response_json(mcp_resp).await;
    assert_eq!(mcp_json["result"]["isError"], false);
    let blocks = mcp_json["result"]["content"].as_array().unwrap();
    let img_blocks = blocks.iter().filter(|b| b["type"] == "image").count();
    assert_eq!(img_blocks, 2, "expected 2 multi-region image blocks");
    let meta: Value =
        serde_json::from_str(blocks.last().unwrap()["text"].as_str().unwrap()).unwrap();
    assert_eq!(meta["from_cache"], true);
    assert_eq!(meta["regions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn streaming_extract_stops_early_on_max_frames() {
    let dir = TempDir::new().unwrap();
    let video = dir.path().join("ten_sec.mp4");
    generate_10s_video(&video);

    let storage = Storage::open(dir.path().join("data")).unwrap();
    let bus = EventBus::default();

    // 10s video at 5 fps = 50 total candidate frames; max_frames = 3 should terminate FFmpeg early!
    let res = extract_frames_to_session(
        "ffmpeg",
        &storage,
        &bus,
        &video,
        Some("Early Stop Test".into()),
        vec![],
        ExtractionOptions {
            mode: ExtractionMode::Fps,
            fps: 5.0,
            preset: FramePreset::Compact,
            format: FrameFormat::Jpeg,
            dedup_enabled: false,
            max_frames: 3,
            contact_sheet: None,
            ..Default::default()
        },
        None,
    )
    .await
    .expect("early-stop extraction");

    assert_eq!(res.frames.len(), 3);
    assert!(
        res.candidate_frames <= 10,
        "streaming extraction should stop FFmpeg early instead of buffering all 50 frames (got {} candidates)",
        res.candidate_frames
    );
    for f in &res.frames {
        let bytes = std::fs::read(&f.file_path).expect("frame file exists");
        assert_eq!(&bytes[..3], &[0xFF, 0xD8, 0xFF]);
    }
}

#[tokio::test]
async fn multiple_mjpeg_clients_share_preencoded_jpeg_on_webp_live_frame() {
    let (_dir, engine) = make_engine(640, 360, 4);
    let webhooks = WebhookDispatcher::new(engine.storage().clone());
    let app = build_router_with_mcp(engine.clone(), webhooks, None);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Seed latest_frame with a default WebP screenshot
    let shot = engine
        .capture_screenshot(CaptureScreenshotRequest {
            profile: Some(ImageProfile::Standard),
            format: Some(FrameFormat::Webp),
            ..Default::default()
        })
        .await
        .expect("seed webp frame");
    assert_eq!(shot.mime_type, "image/webp");

    // Pre-warm shared jpeg_bytes once and verify pointer identity across concurrent subscribers
    let shared_jpeg = engine.get_live_frame_jpeg().await.expect("shared jpeg");
    let shared_jpeg_2 = engine.get_live_frame_jpeg().await.expect("shared jpeg 2");
    assert!(
        Arc::ptr_eq(&shared_jpeg, &shared_jpeg_2),
        "subsequent MJPEG subscribers must share the exact same Arc<[u8]> JPEG buffer without re-encoding"
    );

    let client = reqwest::Client::new();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let c = client.clone();
        let url = format!("http://{addr}/api/v1/stream/mjpeg");
        handles.push(tokio::spawn(async move {
            let resp = c.get(&url).send().await.expect("mjpeg send");
            assert_eq!(resp.status(), StatusCode::OK);
            let mut st = resp.bytes_stream();
            let chunk = tokio::time::timeout(Duration::from_secs(5), st.next())
                .await
                .expect("mjpeg timeout")
                .expect("mjpeg item")
                .expect("mjpeg ok");
            assert!(chunk.starts_with(b"--frame\r\nContent-Type: image/jpeg\r\n"));
            let sep = b"\r\n\r\n";
            let pos = chunk.windows(sep.len()).position(|w| w == sep).unwrap();
            let payload = &chunk[pos + 4..];
            assert_eq!(&payload[..3], &[0xFF, 0xD8, 0xFF]);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    srv.abort();
}

#[tokio::test]
async fn bounded_concurrency_and_storage_retention_work_end_to_end() {
    let (dir, engine) = make_engine(320, 180, 2);

    // 1. Fire 6 concurrent captures against max_concurrent_captures=2
    let mut handles = Vec::new();
    for _ in 0..6 {
        let eng = engine.clone();
        handles.push(tokio::spawn(async move {
            eng.capture_screenshot(CaptureScreenshotRequest {
                profile: Some(ImageProfile::Overview),
                format: Some(FrameFormat::Jpeg),
                ..Default::default()
            })
            .await
            .expect("concurrent capture")
        }));
    }
    let mut ids = std::collections::HashSet::new();
    for h in handles {
        let shot = h.await.unwrap();
        assert!(!shot.bytes.is_empty());
        ids.insert(shot.capture_id);
    }
    assert_eq!(ids.len(), 6, "each fresh concurrent capture must get a distinct capture_id");

    // 2. Plant an expired capture (>72h old) and run storage retention
    let old_cap = dir.path().join("captures/shot_expired_test.webp");
    std::fs::create_dir_all(old_cap.parent().unwrap()).unwrap();
    std::fs::write(&old_cap, b"expired-capture-bytes").unwrap();
    let old_mtime = SystemTime::now() - Duration::from_secs(100 * 3600);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&old_cap)
        .unwrap()
        .set_modified(old_mtime)
        .unwrap();

    let report = engine
        .run_storage_retention()
        .await
        .expect("storage retention");
    assert!(report.pruned_captures >= 1);
    assert!(!old_cap.exists(), "expired capture file should be pruned");

    // Verify RegionCropRequest helper compiles cleanly with direct engine multi-region call
    let multi = engine
        .capture_screenshot(CaptureScreenshotRequest {
            regions: vec![RegionCropRequest {
                label: Some("tl".into()),
                rect: RegionRect {
                    x: 0,
                    y: 0,
                    width: 160,
                    height: 90,
                },
            }],
            ..Default::default()
        })
        .await
        .expect("direct multi-region");
    assert_eq!(multi.regions.len(), 1);
    assert_eq!(multi.regions[0].width, 160);
    assert_eq!(multi.regions[0].height, 90);
}
