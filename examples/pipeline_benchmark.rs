//! Reproducible Phase 5 benchmark harness for the FrameTray screenshot & streaming pipeline.
//!
//! Usage:
//!   cargo run --release --example pipeline_benchmark
//!   cargo run --release --example pipeline_benchmark -- --corpus /path/to/png/corpus
//!   cargo run --release --example pipeline_benchmark -- --extract-mem /path/to/video.mp4 10 5

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use futures_util::StreamExt;
use image::{ImageBuffer, Rgb};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::net::TcpListener;

use frametray::api::build_router;
use frametray::api::webhooks::WebhookDispatcher;
use frametray::capture::SyntheticCaptureBackend;
use frametray::config::AppConfig;
use frametray::engine::{CaptureScreenshotRequest, FrameTrayEngine};
use frametray::events::EventBus;
use frametray::ffmpeg::change_detect;
use frametray::ffmpeg::dedup::{
    compute_dhash, encode_image_with_options, resize_max_edge, resize_max_edge_fast, EncodeOptions,
    DEFAULT_FAST_RESIZE_FILTER,
};
use frametray::ffmpeg::extract_frames_to_session;
use frametray::ffmpeg::parser::JpegPipeSplitter;
use frametray::models::{
    CaptureTarget, ExtractionMode, ExtractionOptions, FrameFormat, FramePreset, ImageProfile,
    RegionCropRequest, RegionRect,
};
use frametray::storage::Storage;

fn read_proc_rss_kb() -> (usize, usize) {
    let text = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mut rss = 0usize;
    let mut hwm = 0usize;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        }
    }
    (rss, hwm)
}

fn make_engine(dir: &Path, max_concurrent: usize) -> FrameTrayEngine {
    let mut cfg = AppConfig::default();
    cfg.storage.data_dir = Some(dir.to_path_buf());
    cfg.capture.max_concurrent_captures = max_concurrent;
    cfg.voxtray.enabled = false;
    cfg.voxtray.auto_link_meetings = false;
    let storage = Storage::open(dir).expect("storage");
    let bus = EventBus::default();
    let backend = Arc::new(SyntheticCaptureBackend::with_size(1920, 1080));
    FrameTrayEngine::new(cfg, storage, bus, backend)
}

fn synthesize_fallback_corpus(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for (name, w, h, dark) in [
        ("01_notepad_1920x1080.png", 1920u32, 1080u32, false),
        ("03_vscode_1920x1080.png", 1920, 1080, true),
        ("06_multi_window_2560x1440.png", 2560, 1440, true),
    ] {
        let bg: Rgb<u8> = if dark {
            Rgb([28, 32, 40])
        } else {
            Rgb([248, 249, 250])
        };
        let fg: Rgb<u8> = if dark {
            Rgb([210, 220, 235])
        } else {
            Rgb([36, 40, 48])
        };
        let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_pixel(w, h, bg);
        for line in 0..24u32 {
            let y0 = 80 + line * 36;
            if y0 + 4 >= h {
                break;
            }
            for y in y0..(y0 + 3) {
                for x in 60..(w - 120) {
                    if (x / 8 + line) % 5 != 0 {
                        img.put_pixel(x, y, fg);
                    }
                }
            }
        }
        let p = dir.join(name);
        img.save(&p).expect("save synthetic corpus image");
        out.push(p);
    }
    out
}

async fn run_extract_mem_mode(video_path: &Path, fps: f32, max_frames: usize) {
    let tmp = TempDir::new().unwrap();
    let storage = Storage::open(tmp.path()).unwrap();
    let bus = EventBus::default();

    let (rss0, hwm0) = read_proc_rss_kb();
    let t0 = Instant::now();
    let res = extract_frames_to_session(
        "ffmpeg",
        &storage,
        &bus,
        video_path,
        Some("Mem Bench".into()),
        vec![],
        ExtractionOptions {
            mode: ExtractionMode::Fps,
            fps,
            preset: FramePreset::Balanced,
            format: FrameFormat::Jpeg,
            dedup_enabled: false,
            max_frames,
            contact_sheet: None,
            ..Default::default()
        },
        None,
    )
    .await
    .expect("extract_frames_to_session");
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (rss1, hwm1) = read_proc_rss_kb();
    println!(
        "kept={} candidates={} elapsed_ms={:.1} rss_before_kb={} rss_after_kb={} vmhwm_before_kb={} vmhwm_after_kb={} vmhwm_delta_kb={}",
        res.frames.len(),
        res.candidate_frames,
        elapsed_ms,
        rss0,
        rss1,
        hwm0,
        hwm1,
        hwm1.saturating_sub(hwm0)
    );
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--extract-mem") {
        let vid = PathBuf::from(args.get(2).expect("missing video path"));
        let fps: f32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(10.0);
        let max_frames: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(5);
        run_extract_mem_mode(&vid, fps, max_frames).await;
        return;
    }

    let tmp = TempDir::new().unwrap();
    let corpus_dir = args
        .windows(2)
        .find(|w| w[0] == "--corpus")
        .map(|w| PathBuf::from(&w[1]));

    let mut corpus_files: Vec<PathBuf> = if let Some(dir) = corpus_dir {
        fs::read_dir(&dir)
            .expect("corpus dir")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("png"))
            .collect()
    } else {
        synthesize_fallback_corpus(tmp.path())
    };
    corpus_files.sort();
    assert!(!corpus_files.is_empty(), "corpus directory has no PNG files");

    let engine = make_engine(tmp.path(), 4);

    // Warm up FFmpeg probe & OS page cache
    let _ = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: CaptureTarget::VideoFile {
                path: corpus_files[0].to_string_lossy().to_string(),
            },
            profile: Some(ImageProfile::Standard),
            ..Default::default()
        })
        .await
        .expect("warmup");
    println!("FFmpeg libwebp detected: {}\n", engine.has_libwebp().await);

    println!("=== [AFTER] 1. END-TO-END capture_screenshot ACROSS CORPUS (Standard 1280px WebP vs JPEG vs Overview 768px vs TextDense 1568px) ===");
    println!(
        "{:<30} | {:>9} | {:>8} | {:>8} | {:>9} | {:>8} | {:>8} | {:>8}",
        "Archetype", "StdW ms", "StdW KB", "B64 KB", "StdJ ms", "StdJ KB", "Ovw KB", "TxtD KB"
    );
    let mut sum_std_w_ms = 0.0;
    let mut sum_std_w_kb = 0.0;
    let mut sum_b64_kb = 0.0;
    let mut sum_std_j_ms = 0.0;
    let mut sum_std_j_kb = 0.0;
    let mut sum_ovw_kb = 0.0;
    let mut sum_txt_kb = 0.0;

    for p in &corpus_files {
        let name = p.file_name().unwrap().to_string_lossy();
        let target = CaptureTarget::VideoFile {
            path: p.to_string_lossy().to_string(),
        };

        let t0 = Instant::now();
        let std_w = engine
            .capture_screenshot(CaptureScreenshotRequest {
                target: target.clone(),
                profile: Some(ImageProfile::Standard),
                format: Some(FrameFormat::Webp),
                ..Default::default()
            })
            .await
            .unwrap();
        let std_w_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let b64_kb = BASE64.encode(&std_w.bytes).len() as f64 / 1024.0;

        let t1 = Instant::now();
        let std_j = engine
            .capture_screenshot(CaptureScreenshotRequest {
                target: target.clone(),
                profile: Some(ImageProfile::Standard),
                format: Some(FrameFormat::Jpeg),
                ..Default::default()
            })
            .await
            .unwrap();
        let std_j_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let ovw = engine
            .capture_screenshot(CaptureScreenshotRequest {
                target: target.clone(),
                profile: Some(ImageProfile::Overview),
                format: Some(FrameFormat::Webp),
                ..Default::default()
            })
            .await
            .unwrap();

        let txt = engine
            .capture_screenshot(CaptureScreenshotRequest {
                target,
                profile: Some(ImageProfile::TextDense),
                format: Some(FrameFormat::Jpeg),
                ..Default::default()
            })
            .await
            .unwrap();

        let std_w_kb = std_w.bytes.len() as f64 / 1024.0;
        let std_j_kb = std_j.bytes.len() as f64 / 1024.0;
        let ovw_kb = ovw.bytes.len() as f64 / 1024.0;
        let txt_kb = txt.bytes.len() as f64 / 1024.0;

        sum_std_w_ms += std_w_ms;
        sum_std_w_kb += std_w_kb;
        sum_b64_kb += b64_kb;
        sum_std_j_ms += std_j_ms;
        sum_std_j_kb += std_j_kb;
        sum_ovw_kb += ovw_kb;
        sum_txt_kb += txt_kb;

        println!(
            "{:<30} | {:>7.1}ms | {:>6.1}KB | {:>6.1}KB | {:>7.1}ms | {:>6.1}KB | {:>6.1}KB | {:>6.1}KB",
            name, std_w_ms, std_w_kb, b64_kb, std_j_ms, std_j_kb, ovw_kb, txt_kb
        );
    }
    let n = corpus_files.len() as f64;
    println!(
        "{:<30} | {:>7.1}ms | {:>6.1}KB | {:>6.1}KB | {:>7.1}ms | {:>6.1}KB | {:>6.1}KB | {:>6.1}KB",
        format!("MEAN ({} images)", corpus_files.len()),
        sum_std_w_ms / n,
        sum_std_w_kb / n,
        sum_b64_kb / n,
        sum_std_j_ms / n,
        sum_std_j_kb / n,
        sum_ovw_kb / n,
        sum_txt_kb / n
    );

    // Pick 1440p Multi-Window image if present, else last image
    let mw_path = corpus_files
        .iter()
        .find(|p| p.to_string_lossy().contains("2560x1440"))
        .unwrap_or_else(|| corpus_files.last().unwrap())
        .clone();

    println!(
        "\n=== [AFTER] 2. PURE-RUST MICROBENCHMARKS ({}) ===",
        mw_path.file_name().unwrap().to_string_lossy()
    );
    let mw = image::open(&mw_path).unwrap();
    let t0 = Instant::now();
    let rsz_lanczos = resize_max_edge(mw.clone(), 1280);
    let rsz_lanczos_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = Instant::now();
    let rsz_fast = resize_max_edge_fast(mw.clone(), 1280, DEFAULT_FAST_RESIZE_FILTER);
    let rsz_fast_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let t2 = Instant::now();
    let _dh = compute_dhash(&rsz_fast);
    let dh_ms = t2.elapsed().as_secs_f64() * 1000.0;
    let t3 = Instant::now();
    let _fp = change_detect::compute_fingerprint(&rsz_fast);
    let fp_ms = t3.elapsed().as_secs_f64() * 1000.0;
    let t4 = Instant::now();
    let enc_png_fast = encode_image_with_options(
        &rsz_fast,
        EncodeOptions {
            format: FrameFormat::Png,
            quality: 92,
            lossless: true,
            fast_png: true,
        },
    )
    .unwrap();
    let ep_fast_ms = t4.elapsed().as_secs_f64() * 1000.0;
    let t5 = Instant::now();
    let enc_jpg = encode_image_with_options(
        &rsz_fast,
        EncodeOptions {
            format: FrameFormat::Jpeg,
            quality: 80,
            lossless: false,
            fast_png: false,
        },
    )
    .unwrap();
    let ej_ms = t5.elapsed().as_secs_f64() * 1000.0;
    let _ = rsz_lanczos;
    println!("  resize_max_edge (legacy Lanczos3):     {rsz_lanczos_ms:.2} ms");
    println!("  resize_max_edge_fast (Triangle):       {rsz_fast_ms:.2} ms");
    println!("  compute_dhash (strided 9x8):           {dh_ms:.3} ms");
    println!("  compute_fingerprint (dHash+8x8 L2):    {fp_ms:.3} ms");
    println!(
        "  encode PNG (Fast+Sub):                 {ep_fast_ms:.2} ms ({:.1} KB)",
        enc_png_fast.len() as f64 / 1024.0
    );
    println!(
        "  encode JPEG (Q80):                     {ej_ms:.2} ms ({:.1} KB)",
        enc_jpg.len() as f64 / 1024.0
    );

    println!("\n=== [AFTER] 3. JpegPipeSplitter THROUGHPUT (20 x 400KB frames in 64KB & 1KB chunks) ===");
    let mut big_stream = Vec::new();
    for _ in 0..20 {
        big_stream.extend_from_slice(&[0xFF, 0xD8]);
        big_stream.extend(std::iter::repeat_n(0x42u8, 400 * 1024));
        big_stream.extend_from_slice(&[0xFF, 0xD9]);
    }
    for chunk_sz in [64 * 1024, 1024] {
        let t0 = Instant::now();
        let mut splitter = JpegPipeSplitter::new();
        let mut count = 0usize;
        for chunk in big_stream.chunks(chunk_sz) {
            count += splitter.push(chunk).len();
        }
        let split_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("  chunk={chunk_sz:>5}B: parsed {count} frames (8 MB) in {split_ms:.2} ms");
    }

    println!("\n=== [AFTER] 4. CONCURRENT CAPTURE THROUGHPUT (8 concurrent captures, semaphore=4) ===");
    let vscode_path = corpus_files
        .iter()
        .find(|p| p.to_string_lossy().contains("vscode"))
        .unwrap_or(&corpus_files[0])
        .clone();
    let t0 = Instant::now();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let eng = engine.clone();
        let p = vscode_path.to_string_lossy().to_string();
        handles.push(tokio::spawn(async move {
            eng.capture_screenshot(CaptureScreenshotRequest {
                target: CaptureTarget::VideoFile { path: p },
                profile: Some(ImageProfile::Standard),
                format: Some(FrameFormat::Webp),
                ..Default::default()
            })
            .await
            .unwrap()
        }));
    }
    for h in handles {
        let _ = h.await.unwrap();
    }
    let conc_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "  8 concurrent captures total wall: {conc_ms:.1} ms ({:.2} req/s)",
        8000.0 / conc_ms
    );

    println!("\n=== [AFTER] 5. MULTIPLE MJPEG CLIENTS (8 subscribers on WebP LiveFrame, shared Arc JPEG) ===");
    let term_path = corpus_files
        .iter()
        .find(|p| p.to_string_lossy().contains("terminal"))
        .unwrap_or(&corpus_files[0])
        .clone();
    let _ = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: CaptureTarget::VideoFile {
                path: term_path.to_string_lossy().to_string(),
            },
            profile: Some(ImageProfile::Standard),
            format: Some(FrameFormat::Webp),
            ..Default::default()
        })
        .await
        .unwrap();
    // Pre-populate shared jpeg_bytes (as happens automatically during live streaming / when subscribers exist)
    let shared_a = engine.get_live_frame_jpeg().await.unwrap();
    let shared_b = engine.get_live_frame_jpeg().await.unwrap();
    println!(
        "  Arc::ptr_eq across subscribers: {} ({:.1} KB shared JPEG)",
        Arc::ptr_eq(&shared_a, &shared_b),
        shared_a.len() as f64 / 1024.0
    );

    let webhooks = WebhookDispatcher::new(engine.storage().clone());
    let app = build_router(engine.clone(), webhooks);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = reqwest::Client::new();
    let t0 = Instant::now();
    let mut mjpeg_handles = Vec::new();
    for _ in 0..8 {
        let c = client.clone();
        let url = format!("http://{addr}/api/v1/stream/mjpeg");
        mjpeg_handles.push(tokio::spawn(async move {
            let t_sub = Instant::now();
            let resp = c.get(&url).send().await.unwrap();
            let mut st = resp.bytes_stream();
            let first = tokio::time::timeout(Duration::from_secs(10), st.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            (t_sub.elapsed().as_secs_f64() * 1000.0, first.len())
        }));
    }
    let mut mjpeg_latencies = Vec::new();
    for h in mjpeg_handles {
        let (ms, _len) = h.await.unwrap();
        mjpeg_latencies.push(ms);
    }
    let mjpeg_total = t0.elapsed().as_secs_f64() * 1000.0;
    let avg_lat: f64 = mjpeg_latencies.iter().sum::<f64>() / mjpeg_latencies.len() as f64;
    let max_lat = mjpeg_latencies.iter().cloned().fold(0.0_f64, f64::max);
    println!(
        "  8 MJPEG clients first-frame wall: {mjpeg_total:.1} ms | avg={avg_lat:.1} ms | max={max_lat:.1} ms"
    );
    srv.abort();

    println!("\n=== [AFTER] 6. CROP, MULTI-REGION & CACHE HIT/MISS + FRESHNESS ===");
    let mw_target = CaptureTarget::VideoFile {
        path: mw_path.to_string_lossy().to_string(),
    };
    let regions = vec![
        RegionCropRequest {
            label: Some("active_win".into()),
            rect: RegionRect { x: 180, y: 160, width: 1020, height: 680 },
        },
        RegionCropRequest {
            label: Some("notes_win".into()),
            rect: RegionRect { x: 1520, y: 120, width: 820, height: 560 },
        },
        RegionCropRequest {
            label: Some("terminal".into()),
            rect: RegionRect { x: 920, y: 900, width: 1180, height: 420 },
        },
        RegionCropRequest {
            label: Some("precision".into()),
            rect: RegionRect { x: 180, y: 160, width: 640, height: 360 },
        },
    ];

    // 6a. Single capture + 4 regions in ONE call
    let t0 = Instant::now();
    let multi = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: mw_target.clone(),
            regions: regions.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let multi_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let multi_bytes: usize = multi.regions.iter().map(|r| r.bytes.len()).sum();
    println!(
        "  Multi-region (1 capture -> 4 crops):   {multi_ms:.1} ms | total={:.1} KB ({} crops)",
        multi_bytes as f64 / 1024.0,
        multi.regions.len()
    );

    // 6b. Follow-up single crop from source_capture_id (RawFrameCache hit, VariantCache miss then hit)
    let t1 = Instant::now();
    let crop_miss = engine
        .capture_screenshot(CaptureScreenshotRequest {
            source_capture_id: Some(multi.capture_id),
            crop: Some(RegionRect { x: 200, y: 180, width: 600, height: 340 }),
            ..Default::default()
        })
        .await
        .unwrap();
    let crop_miss_ms = t1.elapsed().as_secs_f64() * 1000.0;
    assert!(crop_miss.from_cache);

    let t2 = Instant::now();
    let crop_hit = engine
        .capture_screenshot(CaptureScreenshotRequest {
            source_capture_id: Some(multi.capture_id),
            crop: Some(RegionRect { x: 200, y: 180, width: 600, height: 340 }),
            ..Default::default()
        })
        .await
        .unwrap();
    let crop_hit_ms = t2.elapsed().as_secs_f64() * 1000.0;
    assert!(crop_hit.from_cache);
    assert!(Arc::ptr_eq(&crop_miss.bytes, &crop_hit.bytes));

    // 6c. Fresh capture without source_capture_id/max_age_ms MUST NOT reuse cache
    let t3 = Instant::now();
    let fresh = engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: mw_target,
            profile: Some(ImageProfile::Standard),
            ..Default::default()
        })
        .await
        .unwrap();
    let fresh_ms = t3.elapsed().as_secs_f64() * 1000.0;
    assert!(!fresh.from_cache, "fresh request MUST never return cached frame");
    assert_ne!(fresh.capture_id, multi.capture_id);

    println!(
        "  source_capture_id crop (Raw hit / Var miss): {crop_miss_ms:.2} ms ({:.1} KB)",
        crop_miss.bytes.len() as f64 / 1024.0
    );
    println!(
        "  source_capture_id crop (Raw+Var hit, Arc):   {crop_hit_ms:.3} ms (ptr_eq={})",
        Arc::ptr_eq(&crop_miss.bytes, &crop_hit.bytes)
    );
    println!(
        "  Fresh request (no opt-in, guaranteed live):  {fresh_ms:.1} ms (from_cache={})",
        fresh.from_cache
    );
    println!("  RawFrameCache stats:   {:?}", engine.raw_cache_stats());
    println!("  VariantCache stats:    {:?}", engine.variant_cache_stats());
    let (rss_end, hwm_end) = read_proc_rss_kb();
    println!("  Process RSS={rss_end} KB | VmHWM={hwm_end} KB");
}
