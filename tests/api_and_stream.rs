use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use futures_util::stream;
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::Sha256;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tower::ServiceExt;
use uuid::Uuid;

use frametray::api::webhooks::{sign_payload, WebhookDispatcher};
use frametray::api::{build_router, build_router_with_mcp};
use frametray::capture::SyntheticCaptureBackend;
use frametray::config::AppConfig;
use frametray::engine::FrameTrayEngine;
use frametray::events::EventBus;
use frametray::mcp::mcp_router;
use frametray::storage::Storage;

fn make_engine(auth_token: Option<&str>, voxtray_url: Option<&str>) -> (TempDir, FrameTrayEngine) {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = AppConfig::default();
    cfg.storage.data_dir = Some(dir.path().to_path_buf());
    cfg.server.auth_token = auth_token.map(str::to_string);
    if let Some(url) = voxtray_url {
        cfg.voxtray.enabled = true;
        cfg.voxtray.base_url = url.to_string();
        cfg.voxtray.api_key = Some("vt-secret-key-xyz".to_string());
        cfg.voxtray.auto_link_meetings = true;
    } else {
        cfg.voxtray.enabled = false;
        cfg.voxtray.api_key = Some("vt-secret-key-xyz".to_string());
        cfg.voxtray.auto_link_meetings = false;
    }
    let storage = Storage::open(dir.path()).expect("storage");
    let bus = EventBus::default();
    let backend = Arc::new(SyntheticCaptureBackend::with_size(320, 180));
    let engine = FrameTrayEngine::new(cfg, storage, bus, backend);
    (dir, engine)
}

async fn spawn_server(app: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, handle)
}

async fn response_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    serde_json::from_slice(&bytes).expect("valid json")
}

fn generate_test_video(path: &Path) {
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
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0[v]",
            "-map",
            "[v]",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            path.to_str().unwrap(),
        ])
        .status()
        .expect("ffmpeg must be installed");
    assert!(status.success(), "synthetic video generation failed");
}

#[tokio::test]
async fn health_auth_origin_and_redaction() {
    let (_dir, engine) = make_engine(Some("super-secret-token"), None);
    let webhooks = WebhookDispatcher::new(engine.storage().clone());
    let app = build_router_with_mcp(engine.clone(), webhooks, Some(mcp_router(engine)));

    // 1. /api/v1/health bypasses auth.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = response_json(resp).await;
    assert_eq!(json["status"], "ok");

    // 2. Protected route rejects missing or wrong token.
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let wrong = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .header(header::AUTHORIZATION, "Bearer wrong-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    // 3. /mcp is also protected by auth middleware.
    let mcp_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_unauth.status(), StatusCode::UNAUTHORIZED);

    // 4. Bearer header succeeds and /api/v1/config redacts secrets.
    let cfg_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/config")
                .header(header::AUTHORIZATION, "Bearer super-secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cfg_resp.status(), StatusCode::OK);
    let cfg_json = response_json(cfg_resp).await;
    assert_eq!(cfg_json["server"]["auth_token"], "[redacted]");
    assert_eq!(cfg_json["voxtray"]["api_key"], "[redacted]");
    let cfg_text = cfg_json.to_string();
    assert!(!cfg_text.contains("super-secret-token"));
    assert!(!cfg_text.contains("vt-secret-key-xyz"));

    // 5. ?token= query auth succeeds and /api/v1/status leaks no secrets.
    let st_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status?token=super-secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(st_resp.status(), StatusCode::OK);
    let st_json = response_json(st_resp).await;
    assert_eq!(st_json["state"], "idle");
    assert_eq!(st_json["backend"], "synthetic");
    assert!(!st_json.to_string().contains("super-secret-token"));
    assert!(!st_json.to_string().contains("vt-secret-key-xyz"));

    // 6. Origin guard blocks evil origins and allows loopback origins.
    for evil in [
        "https://evil.com",
        "http://localhost.evil.com",
        "http://127.0.0.1@evil.com",
        "null",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::AUTHORIZATION, "Bearer super-secret-token")
                    .header(header::ORIGIN, evil)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "origin={evil}");
    }

    for ok_origin in [
        "http://localhost",
        "http://localhost:3000",
        "http://127.0.0.1:4830",
        "http://[::1]:5173",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .header(header::AUTHORIZATION, "Bearer super-secret-token")
                    .header(header::ORIGIN, ok_origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "origin={ok_origin}");
    }
}

#[tokio::test]
async fn capture_recording_extract_and_session_crud_with_path_traversal() {
    let (dir, engine) = make_engine(None, None);
    let webhooks = WebhookDispatcher::new(engine.storage().clone());
    let app = build_router(engine.clone(), webhooks);

    // Capture screenshot with inline base64.
    let cap_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/capture")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "preset": "compact", "format": "jpeg", "include_base64": true })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap_resp.status(), StatusCode::OK);
    let cap_json = response_json(cap_resp).await;
    assert_eq!(cap_json["mime_type"], "image/jpeg");
    let b64 = cap_json["data_base64"].as_str().expect("data_base64");
    let raw_jpg = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("base64 decode");
    assert_eq!(&raw_jpg[..3], &[0xFF, 0xD8, 0xFF]);

    // Recording lifecycle: start -> pause -> resume -> stop.
    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/recording/start")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "title": "API Lifecycle Rec",
                        "tags": ["api-test"],
                        "fps": 5,
                        "extraction": {
                            "mode": "fps",
                            "fps": 2.0,
                            "preset": "compact",
                            "format": "jpeg",
                            "dedup_enabled": false,
                            "contact_sheet": [2, 1]
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);
    let started = response_json(start_resp).await;
    let rec_id = Uuid::parse_str(started["id"].as_str().unwrap()).unwrap();
    assert_eq!(started["status"], "recording");

    tokio::time::sleep(Duration::from_millis(900)).await;

    let pause_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/recording/pause")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pause_resp.status(), StatusCode::OK);
    assert_eq!(response_json(pause_resp).await["status"], "paused");

    let resume_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/recording/resume")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resume_resp.status(), StatusCode::OK);
    assert_eq!(response_json(resume_resp).await["status"], "recording");

    let stop_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/recording/stop")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "build_contact_sheet": true }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stop_resp.status(), StatusCode::OK);
    let stopped = response_json(stop_resp).await;
    assert_eq!(stopped["status"], "completed");
    let mkv_path = stopped["video_path"].as_str().expect("video_path");
    assert!(Path::new(mkv_path).exists());
    assert!(std::fs::metadata(mkv_path).unwrap().len() > 0);
    // Verify graceful FFmpeg shutdown finalized a readable MKV duration.
    let dur = frametray::ffmpeg::probe_duration_sec(&engine.ffmpeg_bin(), mkv_path).await;
    assert!(dur.is_some(), "finalized MKV should report valid duration");

    // Extract via JSON path on synthetic MP4.
    let video = dir.path().join("sample.mp4");
    generate_test_video(&video);
    let extract_json_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/extract")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "video_path": video.to_string_lossy(),
                        "title": "Extracted JSON",
                        "tags": ["extract-json"],
                        "extraction": {
                            "mode": "fps",
                            "fps": 1.0,
                            "preset": "compact",
                            "format": "jpeg",
                            "dedup_enabled": true,
                            "contact_sheet": [2, 2]
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(extract_json_resp.status(), StatusCode::OK);
    let ext_json = response_json(extract_json_resp).await;
    let ext_id = Uuid::parse_str(ext_json["session_id"].as_str().unwrap()).unwrap();
    assert!(!ext_json["frames"].as_array().unwrap().is_empty());
    assert_eq!(ext_json["sheets"].as_array().unwrap().len(), 1);

    // Fetch real frame & sheet files from session.
    let frame_name = Path::new(ext_json["frames"][0]["file_path"].as_str().unwrap())
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let sheet_name = Path::new(ext_json["sheets"][0]["file_path"].as_str().unwrap())
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();

    let frame_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/sessions/{ext_id}/frames/{frame_name}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(frame_ok.status(), StatusCode::OK);
    assert_eq!(
        frame_ok.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );

    let sheet_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/sessions/{ext_id}/sheets/{sheet_name}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sheet_ok.status(), StatusCode::OK);

    // Path traversal attempts must fail with 400 or 404.
    let secret_file = engine.storage().session_dir(ext_id).join("manifest.json");
    assert!(secret_file.exists());
    for bad in [
        "..%2Fmanifest.json",
        "..%5Cmanifest.json",
        "sub%2Ffile.jpg",
        "..",
        "missing_file.jpg",
    ] {
        for kind in ["frames", "sheets"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/v1/sessions/{ext_id}/{kind}/{bad}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(
                resp.status() == StatusCode::BAD_REQUEST || resp.status() == StatusCode::NOT_FOUND,
                "expected 400/404 for {kind}/{bad}, got {}",
                resp.status()
            );
        }
    }

    // Extract via multipart/form-data upload.
    let video_bytes = std::fs::read(&video).unwrap();
    let boundary = "----FrameTrayTestBoundary";
    let mut mp_body = Vec::new();
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nUploaded Demo\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"extraction\"\r\n\r\n{{\"mode\":\"fps\",\"fps\":1.0,\"preset\":\"compact\",\"format\":\"jpeg\"}}\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"upload.mp4\"\r\nContent-Type: video/mp4\r\n\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(&video_bytes);
    mp_body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let mp_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/extract")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(mp_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mp_resp.status(), StatusCode::OK);
    let mp_json = response_json(mp_resp).await;
    assert!(!mp_json["frames"].as_array().unwrap().is_empty());

    // Sessions CRUD: PATCH, bookmark, search, DELETE.
    let patch_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/sessions/{ext_id}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "title": "Renamed Quarterly Review", "tags": ["q4"] }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::OK);
    assert_eq!(
        response_json(patch_resp).await["title"],
        "Renamed Quarterly Review"
    );

    let bm_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/sessions/{ext_id}/bookmarks"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "timestamp_sec": 1.2, "text": "Revenue chart spike" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bm_resp.status(), StatusCode::CREATED);

    let search_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/search?q=Revenue")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_resp.status(), StatusCode::OK);
    let search_json = response_json(search_resp).await;
    assert!(!search_json["events"].as_array().unwrap().is_empty());

    let del_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/sessions/{rec_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    let get_deleted = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/sessions/{rec_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_deleted.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sse_ws_and_mjpeg_streams_deliver_real_events_and_frames() {
    let (_dir, engine) = make_engine(Some("stream-tok"), None);
    let webhooks = WebhookDispatcher::new(engine.storage().clone());
    let app = build_router(engine.clone(), webhooks);
    let (addr, server) = spawn_server(app).await;
    let client = reqwest::Client::new();

    // 1. SSE receives real FrameCaptured event.
    let sse_resp = client
        .get(format!(
            "http://{addr}/api/v1/stream/sse?token=stream-tok"
        ))
        .send()
        .await
        .expect("sse connect");
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut sse_stream = sse_resp.bytes_stream();

    // Trigger screenshot capture after SSE connected.
    let cap_engine = engine.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = cap_engine
            .capture_screenshot(frametray::engine::CaptureScreenshotRequest {
                preset: Some(frametray::models::FramePreset::Compact),
                format: Some(frametray::models::FrameFormat::Jpeg),
                ..Default::default()
            })
            .await;
    });

    let mut sse_buf = String::new();
    let got_sse = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(chunk) = sse_stream.next().await {
            let bytes = chunk.expect("sse chunk");
            sse_buf.push_str(&String::from_utf8_lossy(&bytes));
            if sse_buf.contains("frame_captured") && sse_buf.contains("data:") {
                return true;
            }
        }
        false
    })
    .await
    .expect("sse timeout");
    assert!(got_sse, "expected frame_captured SSE event, got: {sse_buf}");

    // 2. WebSocket responds to ping and receives real FrameCaptured event.
    let ws_url = format!("ws://{addr}/api/v1/stream/ws?token=stream-tok");
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("ws connect");
    ws.send(WsMsg::Text(r#"{"cmd":"ping"}"#.into()))
        .await
        .expect("ws ping");
    let pong_msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .expect("pong timeout")
        .expect("pong frame")
        .expect("pong ok");
    let pong_json: Value = serde_json::from_str(pong_msg.to_text().unwrap()).unwrap();
    assert_eq!(pong_json["type"], "pong");

    let cap_engine2 = engine.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = cap_engine2
            .capture_screenshot(frametray::engine::CaptureScreenshotRequest {
                preset: Some(frametray::models::FramePreset::Compact),
                format: Some(frametray::models::FrameFormat::Jpeg),
                ..Default::default()
            })
            .await;
    });
    let ev_msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("ws event timeout")
        .expect("ws event")
        .expect("ws ok");
    let ev_text = ev_msg.to_text().unwrap();
    assert!(
        ev_text.contains("frame_captured") || ev_text.contains("FrameCaptured"),
        "unexpected ws event: {ev_text}"
    );
    let _ = ws.close(None).await;

    // 3. MJPEG returns multipart/x-mixed-replace with valid JPEG bytes.
    let mjpeg_resp = client
        .get(format!(
            "http://{addr}/api/v1/stream/mjpeg?token=stream-tok"
        ))
        .send()
        .await
        .expect("mjpeg connect");
    assert_eq!(mjpeg_resp.status(), StatusCode::OK);
    let ct = mjpeg_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        ct.contains("multipart/x-mixed-replace") && ct.contains("boundary=frame"),
        "unexpected MJPEG content-type: {ct}"
    );
    let mut mjpeg_stream = mjpeg_resp.bytes_stream();
    let first_part = tokio::time::timeout(Duration::from_secs(5), mjpeg_stream.next())
        .await
        .expect("mjpeg chunk timeout")
        .expect("mjpeg chunk")
        .expect("mjpeg ok");
    assert!(first_part.starts_with(b"--frame\r\nContent-Type: image/jpeg\r\n"));
    let sep = b"\r\n\r\n";
    let hdr_end = first_part
        .windows(sep.len())
        .position(|w| w == sep)
        .expect("multipart header end");
    let jpeg_payload = &first_part[hdr_end + 4..];
    assert!(jpeg_payload.len() > 3);
    assert_eq!(&jpeg_payload[..3], &[0xFF, 0xD8, 0xFF]);

    server.abort();
}

#[tokio::test]
async fn webhook_hmac_signing_and_delivery_ring() {
    type Captured = Arc<Mutex<Vec<(String, Option<String>, Vec<u8>)>>>;
    let received: Captured = Arc::new(Mutex::new(Vec::new()));
    let rec_clone = received.clone();

    let hook_app = Router::new().route(
        "/hook",
        post(move |headers: HeaderMap, body: axum::body::Bytes| {
            let rec = rec_clone.clone();
            async move {
                let ev = headers
                    .get("x-frametray-event")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let sig = headers
                    .get("x-frametray-signature-256")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                rec.lock().unwrap().push((ev, sig, body.to_vec()));
                StatusCode::OK
            }
        }),
    );
    let (hook_addr, hook_srv) = spawn_server(hook_app).await;

    let (_dir, engine) = make_engine(None, None);
    let webhooks = WebhookDispatcher::new(engine.storage().clone());
    let listener = webhooks.spawn_listener(engine.bus().clone());
    let app = build_router(engine.clone(), webhooks);
    let (api_addr, api_srv) = spawn_server(app).await;
    let client = reqwest::Client::new();

    let secret = "whsec_integration_test_key";
    let created: Value = client
        .post(format!("http://{api_addr}/api/v1/webhooks"))
        .json(&json!({
            "url": format!("http://{hook_addr}/hook"),
            "events": ["webhook.test", "frame_captured"],
            "secret": secret,
            "enabled": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["secret"], "[redacted]");
    let hook_id = created["id"].as_str().unwrap();

    // Test delivery endpoint.
    let test_deliv: Value = client
        .post(format!("http://{api_addr}/api/v1/webhooks/{hook_id}/test"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(test_deliv["ok"], true);
    assert_eq!(test_deliv["status_code"], 200);

    // Verify independent HMAC-SHA256 calculation matches received header.
    let captured = received.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    let (ev, sig_opt, body) = &captured[0];
    assert_eq!(ev, "webhook.test");
    let sig = sig_opt.as_deref().expect("signature header");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    let expected = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    assert_eq!(sig, expected);
    assert_eq!(sig, sign_payload(secret, body));

    // Deliveries ring buffer records the test delivery.
    let deliveries: Value = client
        .get(format!("http://{api_addr}/api/v1/webhooks/deliveries"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deliveries.as_array().unwrap().len(), 1);

    // LIST also redacts secret.
    let list_json: Value = client
        .get(format!("http://{api_addr}/api/v1/webhooks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_json[0]["secret"], "[redacted]");

    listener.abort();
    api_srv.abort();
    hook_srv.abort();
}

#[derive(Clone)]
struct MockVoxTrayState {
    started: Arc<Mutex<bool>>,
    stopped: Arc<Mutex<bool>>,
    session_id: String,
}

#[tokio::test]
async fn mock_voxtray_http_and_sse_populate_meeting_bundle() {
    let vt_state = MockVoxTrayState {
        started: Arc::new(Mutex::new(false)),
        stopped: Arc::new(Mutex::new(false)),
        session_id: "vt-session-42".to_string(),
    };

    let vt_app = Router::new()
        .route(
            "/api/v1/status",
            get(|State(st): State<MockVoxTrayState>| async move {
                Json(json!({
                    "status": "ok",
                    "active_session_id": st.session_id
                }))
            }),
        )
        .route(
            "/api/v1/recording/start",
            post(|State(st): State<MockVoxTrayState>| async move {
                *st.started.lock().unwrap() = true;
                Json(json!({ "session_id": st.session_id }))
            }),
        )
        .route(
            "/api/v1/recording/stop",
            post(|State(st): State<MockVoxTrayState>| async move {
                *st.stopped.lock().unwrap() = true;
                Json(json!({ "ok": true }))
            }),
        )
        .route(
            "/api/v1/stream/sse",
            get(|| async move {
                let cue = json!({
                    "type": "transcript_cue",
                    "speaker": "Priya",
                    "timestamp_sec": 1.25,
                    "text": "Let's finalize the roadmap slide."
                });
                let ev = Event::default()
                    .event("voxtray.transcript")
                    .data(cue.to_string());
                let s = stream::once(async move { Ok::<Event, Infallible>(ev) }).chain(
                    stream::pending(),
                );
                Sse::new(s)
            }),
        )
        .route(
            "/api/v1/sessions/{id}/transcript",
            get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
                Json(json!({
                    "session_id": id,
                    "cues": [
                        { "speaker": "Priya", "timestamp_sec": 1.25, "text": "Let's finalize the roadmap slide." }
                    ]
                }))
            }),
        )
        .with_state(vt_state.clone());

    let (vt_addr, vt_srv) = spawn_server(vt_app).await;
    let vt_url = format!("http://{vt_addr}");

    let (_dir, engine) = make_engine(None, Some(&vt_url));
    let webhooks = WebhookDispatcher::new(engine.storage().clone());
    let app = build_router(engine.clone(), webhooks);
    let (api_addr, api_srv) = spawn_server(app).await;
    let client = reqwest::Client::new();

    // Confirm VoxTray status is reachable.
    let vt_status: Value = client
        .get(format!("http://{api_addr}/api/v1/voxtray/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(vt_status["reachable"], true);
    assert_eq!(vt_status["active_session_id"], "vt-session-42");

    // Start recording linked to VoxTray.
    let started: Value = client
        .post(format!("http://{api_addr}/api/v1/recording/start"))
        .json(&json!({
            "title": "Paired Meeting",
            "link_voxtray": true,
            "fps": 5,
            "extraction": {
                "mode": "fps",
                "fps": 2.0,
                "preset": "compact",
                "format": "jpeg",
                "dedup_enabled": false
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = started["id"].as_str().unwrap();
    assert_eq!(started["voxtray_session_id"], "vt-session-42");
    assert!(*vt_state.started.lock().unwrap());

    // Wait briefly for FFmpeg frames & mock VoxTray SSE cue.
    tokio::time::sleep(Duration::from_millis(900)).await;

    // Stop recording and fetch combined meeting bundle.
    let stopped: Value = client
        .post(format!("http://{api_addr}/api/v1/recording/stop"))
        .json(&json!({ "build_contact_sheet": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stopped["status"], "completed");
    assert!(*vt_state.stopped.lock().unwrap());

    let bundle: Value = client
        .get(format!("http://{api_addr}/api/v1/sessions/{sid}/bundle"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bundle["session"]["voxtray_session_id"], "vt-session-42");
    assert!(
        bundle["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "voxtray.transcript"
                && e["text"].as_str().unwrap_or("").contains("roadmap slide")),
        "expected voxtray.transcript event in bundle: {}",
        bundle["events"]
    );
    assert_eq!(
        bundle["voxtray_transcript"]["session_id"],
        "vt-session-42"
    );
    assert!(!bundle["frames"].as_array().unwrap().is_empty());

    api_srv.abort();
    vt_srv.abort();
}
