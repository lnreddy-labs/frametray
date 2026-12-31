use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

use frametray::api::build_router_with_mcp;
use frametray::api::webhooks::WebhookDispatcher;
use frametray::capture::SyntheticCaptureBackend;
use frametray::config::AppConfig;
use frametray::engine::FrameTrayEngine;
use frametray::events::EventBus;
use frametray::mcp::{mcp_router, MCP_PROTOCOL_VERSION};
use frametray::storage::Storage;

fn make_engine(voxtray_url: Option<&str>) -> (TempDir, FrameTrayEngine) {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = AppConfig::default();
    cfg.storage.data_dir = Some(dir.path().to_path_buf());
    cfg.voxtray.enabled = voxtray_url.is_some();
    if let Some(url) = voxtray_url {
        cfg.voxtray.base_url = url.to_string();
        cfg.voxtray.auto_link_meetings = true;
    } else {
        cfg.voxtray.auto_link_meetings = false;
    }
    let storage = Storage::open(dir.path()).expect("storage");
    let bus = EventBus::default();
    let backend = Arc::new(SyntheticCaptureBackend::with_size(320, 180));
    let engine = FrameTrayEngine::new(cfg, storage, bus, backend);
    (dir, engine)
}

async fn spawn_mcp_http(engine: FrameTrayEngine) -> (String, tokio::task::JoinHandle<()>) {
    let webhooks = WebhookDispatcher::new(engine.storage().clone());
    let app = build_router_with_mcp(engine.clone(), webhooks, Some(mcp_router(engine)));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/mcp"), handle)
}

async fn rpc_post(
    client: &reqwest::Client,
    url: &str,
    session_id: Option<&str>,
    body: Value,
) -> (Option<String>, Value) {
    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .json(&body);
    if let Some(sid) = session_id {
        req = req.header("Mcp-Session-Id", sid);
    }
    let resp = req.send().await.expect("POST /mcp");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let json: Value = resp.json().await.expect("valid JSON-RPC response");
    (sid, json)
}

fn generate_multi_slide_video(path: &Path) {
    let status = StdCommand::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x180:rate=5:duration=2",
            "-f",
            "lavfi",
            "-i",
            "smptebars=size=320x180:rate=5:duration=2",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:size=320x180:rate=5:duration=2",
            "-filter_complex",
            "[2:v]drawbox=x=10:y=10:w=100:h=100:color=yellow@1:t=fill[s2];[0:v][1:v][s2]concat=n=3:v=1:a=0[v]",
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
    assert!(status.success(), "failed to generate test video");
}

#[tokio::test]
async fn mcp_streamable_http_full_contract() {
    // Mock VoxTray transcript endpoint for frametray_get_meeting_bundle.
    let vt_app = Router::new()
        .route(
            "/api/v1/sessions/{id}/transcript",
            get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
                Json(json!({
                    "session_id": id,
                    "cues": [
                        { "speaker": "Devon", "timestamp_sec": 0.5, "text": "Testing MCP meeting bundle" }
                    ]
                }))
            }),
        )
        .route(
            "/api/v1/status",
            get(|State(()): State<()>| async move { Json(json!({ "status": "ok" })) }),
        )
        .with_state(());
    let vt_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vt_addr = vt_listener.local_addr().unwrap();
    let vt_srv = tokio::spawn(async move {
        let _ = axum::serve(vt_listener, vt_app).await;
    });
    let vt_url = format!("http://{vt_addr}");

    let (dir, engine) = make_engine(Some(&vt_url));
    let (mcp_url, server) = spawn_mcp_http(engine.clone()).await;
    let client = reqwest::Client::new();

    // 1. initialize
    let (sid_opt, init) = rpc_post(
        &client,
        &mcp_url,
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "clientInfo": { "name": "verifier", "version": "0.1" }
            }
        }),
    )
    .await;
    let sid = sid_opt.expect("Mcp-Session-Id header returned");
    assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
    assert_eq!(init["result"]["serverInfo"]["name"], "frametray");

    // 2. tools/list — all 19 tools
    let (_, tools_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 19);
    let tool_names: HashSet<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for expected in [
        "frametray_status",
        "frametray_list_targets",
        "frametray_capture_screenshot",
        "frametray_start_recording",
        "frametray_stop_recording",
        "frametray_pause_recording",
        "frametray_resume_recording",
        "frametray_save_clip_buffer",
        "frametray_extract_frames",
        "frametray_list_sessions",
        "frametray_get_session_frames",
        "frametray_get_live_frame",
        "frametray_get_meeting_bundle",
        "frametray_annotate_session",
        "frametray_manage_webhooks",
        "frametray_search_events",
        "frametray_get_recent_context",
        "frametray_configure_extraction",
        "frametray_delete_session",
    ] {
        assert!(tool_names.contains(expected), "missing tool {expected}");
    }

    // 3. resources/list — all 9
    let (_, res_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }),
    )
    .await;
    assert_eq!(res_resp["result"]["resources"].as_array().unwrap().len(), 9);

    // 4. prompts/list — all 3
    let (_, prompts_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "prompts/list" }),
    )
    .await;
    assert_eq!(
        prompts_resp["result"]["prompts"].as_array().unwrap().len(),
        3
    );

    // 5. frametray_capture_screenshot returns inline base64 image block + metadata text block.
    let (_, cap_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "frametray_capture_screenshot",
                "arguments": { "preset": "compact", "format": "jpeg" }
            }
        }),
    )
    .await;
    assert_eq!(cap_resp["result"]["isError"], false);
    let content = cap_resp["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["mimeType"], "image/jpeg");
    let shot_bytes = base64::engine::general_purpose::STANDARD
        .decode(content[0]["data"].as_str().unwrap())
        .expect("valid base64 image");
    assert_eq!(&shot_bytes[..3], &[0xFF, 0xD8, 0xFF]);

    // 6. start_recording -> get_live_frame (only_if_changed dedup) -> stop_recording.
    let (_, start_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "frametray_start_recording",
                "arguments": {
                    "title": "MCP Live Test",
                    "fps": 5,
                    "link_voxtray": false,
                    "extraction": {
                        "mode": "fps",
                        "fps": 2.0,
                        "preset": "compact",
                        "format": "jpeg",
                        "dedup_enabled": false
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(start_resp["result"]["isError"], false);
    let started_meta: Value =
        serde_json::from_str(start_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let rec_id = started_meta["id"].as_str().unwrap().to_string();

    tokio::time::sleep(Duration::from_millis(800)).await;

    // Pause so animated lavfi testsrc cannot overwrite latest_frame between live1 and live_same.
    let (_, pause_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 70,
            "method": "tools/call",
            "params": { "name": "frametray_pause_recording", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(pause_resp["result"]["isError"], false);

    let (_, live1) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "frametray_get_live_frame",
                "arguments": { "include_image": true }
            }
        }),
    )
    .await;
    assert_eq!(live1["result"]["isError"], false);
    let live1_blocks = live1["result"]["content"].as_array().unwrap();
    assert_eq!(live1_blocks.len(), 2);
    assert_eq!(live1_blocks[0]["type"], "image");
    let live1_meta: Value = serde_json::from_str(live1_blocks[1]["text"].as_str().unwrap()).unwrap();
    let dhash = live1_meta["dhash"].as_str().unwrap().to_string();

    // Passing matching dhash with only_if_changed=true skips image bytes!
    let (_, live_same) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "frametray_get_live_frame",
                "arguments": { "only_if_changed": true, "last_hash": dhash }
            }
        }),
    )
    .await;
    let same_blocks = live_same["result"]["content"].as_array().unwrap();
    assert_eq!(same_blocks.len(), 1);
    let same_meta: Value = serde_json::from_str(same_blocks[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(same_meta["unchanged"], true);
    assert_eq!(same_meta["dhash"], dhash);

    let (_, resume_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 71,
            "method": "tools/call",
            "params": { "name": "frametray_resume_recording", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(resume_resp["result"]["isError"], false);

    let (_, stop_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "frametray_stop_recording",
                "arguments": { "build_contact_sheet": true }
            }
        }),
    )
    .await;
    assert_eq!(stop_resp["result"]["isError"], false);
    let stopped_meta: Value =
        serde_json::from_str(stop_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(stopped_meta["status"], "completed");

    // 7. frametray_extract_frames on synthetic multi-slide video (25 frames with dedup off -> tests max_inline cap!).
    let video = dir.path().join("slides_mcp.mp4");
    generate_multi_slide_video(&video);
    let (_, ext_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "frametray_extract_frames",
                "arguments": {
                    "video_path": video.to_string_lossy(),
                    "title": "MCP Extract Slides",
                    "mode": "fps",
                    "fps": 4.0,
                    "preset": "compact",
                    "format": "jpeg",
                    "dedup_enabled": false,
                    "max_frames": 30,
                    "contact_sheet": [3, 3]
                }
            }
        }),
    )
    .await;
    assert_eq!(ext_resp["result"]["isError"], false);
    let ext_meta: Value =
        serde_json::from_str(ext_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let ext_sid = ext_meta["session_id"].as_str().unwrap().to_string();
    let ext_count = ext_meta["frames"].as_array().unwrap().len();
    assert!(ext_count >= 21, "expected >= 21 frames for max_inline cap test, got {ext_count}");

    // 8. frametray_get_session_frames enforces max_inline cap of 20.
    let (_, frames_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "frametray_get_session_frames",
                "arguments": {
                    "session_id": ext_sid,
                    "inline_images": true,
                    "max_inline": 50
                }
            }
        }),
    )
    .await;
    assert_eq!(frames_resp["result"]["isError"], false);
    let fblocks = frames_resp["result"]["content"].as_array().unwrap();
    let image_count = fblocks.iter().filter(|b| b["type"] == "image").count();
    assert_eq!(image_count, 20, "max_inline must be capped at 20");
    let fmeta: Value = serde_json::from_str(fblocks[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(fmeta["max_inline_applied"], 20);
    assert_eq!(fmeta["inline_count"], 20);

    // 9. Attach a VoxTray session id to the extracted session & call frametray_get_meeting_bundle.
    let ext_uuid = uuid::Uuid::parse_str(&ext_sid).unwrap();
    let mut sess = engine.storage().get_session(ext_uuid).unwrap().unwrap();
    sess.voxtray_session_id = Some("vt-mcp-99".to_string());
    engine.storage().upsert_session(&sess).unwrap();

    let (_, bm_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "frametray_annotate_session",
                "arguments": { "session_id": ext_sid, "timestamp_sec": 1.0, "text": "MCP bookmark" }
            }
        }),
    )
    .await;
    assert_eq!(bm_resp["result"]["isError"], false);

    let (_, bundle_resp) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "frametray_get_meeting_bundle",
                "arguments": { "session_id": ext_sid, "inline_images": true, "max_inline": 2 }
            }
        }),
    )
    .await;
    assert_eq!(bundle_resp["result"]["isError"], false);
    let bblocks = bundle_resp["result"]["content"].as_array().unwrap();
    let bmeta: Value = serde_json::from_str(bblocks[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(bmeta["session"]["id"], ext_sid);
    assert_eq!(bmeta["voxtray_transcript"]["session_id"], "vt-mcp-99");
    assert!(bmeta["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["text"] == "MCP bookmark"));
    assert!(
        bblocks.iter().filter(|b| b["type"] == "image").count() <= 2,
        "bundle inline_images must respect max_inline"
    );

    // Confirm resources/read can fetch safe frame & manifest for recorded session.
    let (_, manifest_res) = rpc_post(
        &client,
        &mcp_url,
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "resources/read",
            "params": { "uri": format!("frametray://sessions/{rec_id}/manifest") }
        }),
    )
    .await;
    assert!(manifest_res["result"]["contents"].as_array().unwrap().len() == 1);

    server.abort();
    vt_srv.abort();
}

#[tokio::test]
async fn mcp_stdio_standalone_over_real_pipes() {
    let dir = TempDir::new().expect("tempdir");
    let bin = env!("CARGO_BIN_EXE_frametray");

    let mut child = Command::new(bin)
        .args(["mcp", "--standalone", "--synthetic"])
        .env("FRAMETRAY_DATA_DIR", dir.path())
        .env("FRAMETRAY_VOXTRAY_URL", "http://127.0.0.1:1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn frametray mcp --standalone");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut lines = BufReader::new(stdout).lines();

    async fn send_and_recv(
        stdin: &mut tokio::process::ChildStdin,
        lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        msg: Value,
    ) -> Value {
        let line = format!("{}\n", serde_json::to_string(&msg).unwrap());
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
        let raw = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("stdio reply timeout")
            .expect("stdio read io")
            .expect("stdio non-eof");
        serde_json::from_str::<Value>(&raw).expect("valid JSON line on stdout")
    }

    // 1. initialize
    let init = send_and_recv(
        &mut stdin,
        &mut lines,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

    // 2. notifications/initialized (must not emit a reply)
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    stdin.flush().await.unwrap();

    // 3. tools/list returns all 19 tools cleanly without interleaved stderr logs.
    let tools = send_and_recv(
        &mut stdin,
        &mut lines,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    assert_eq!(tools["id"], 2);
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 19);

    // 4. Capture a real screenshot via stdio standalone.
    let cap = send_and_recv(
        &mut stdin,
        &mut lines,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "frametray_capture_screenshot",
                "arguments": { "preset": "compact", "format": "jpeg" }
            }
        }),
    )
    .await;
    assert_eq!(cap["id"], 3);
    assert_eq!(cap["result"]["isError"], false);
    assert_eq!(cap["result"]["content"][0]["type"], "image");

    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("child exit timeout")
        .expect("child wait");
    assert!(status.success(), "stdio standalone exited with {status}");
}
