//! Native JSON-RPC 2.0 MCP server mirroring VoxTray's dual-transport design.
//!
//! Supports:
//! - Streamable HTTP (`POST /mcp`, `GET /mcp` SSE resource-update notifications, `DELETE /mcp`)
//! - Standalone stdio (`run_stdio_standalone`) driving `FrameTrayEngine` directly
//! - Stdio-to-HTTP bridge (`run_stdio_bridge`) proxying stdin JSON-RPC lines to a running daemon

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use chrono::Utc;
use futures_util::stream::{self, Stream};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::engine::{
    CaptureScreenshotRequest, ExtractionConfigPatch, FrameTrayEngine, StartRecordingRequest,
};
use crate::models::{
    CaptureTarget, DaemonEvent, ExtractionMode, ExtractionOptions, FrameFormat, FramePreset,
    ImageProfile, RegionCropRequest, RegionRect, SessionStatus, WebhookRecord,
};

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
pub const DEFAULT_MAX_INLINE_FRAMES: usize = 6;
pub const HARD_MAX_INLINE_FRAMES: usize = 20;

const HEADER_MCP_SESSION_ID: &str = "mcp-session-id";

// JSON-RPC 2.0 standard error codes
const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL: i64 = -32603;
const ERR_BRIDGE: i64 = -32000;
const ERR_RESOURCE_NOT_FOUND: i64 = -32002;

/// Shared state for MCP HTTP/SSE and stdio transports.
#[derive(Clone)]
pub struct McpState {
    engine: FrameTrayEngine,
    /// Global subscriptions for stateless clients that omit `Mcp-Session-Id`.
    global_subscriptions: Arc<RwLock<HashSet<String>>>,
    /// Per-session subscriptions keyed by `Mcp-Session-Id`.
    session_subscriptions: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    /// Reusable HTTP client for webhook test dispatches.
    http: reqwest::Client,
}

impl McpState {
    pub fn new(engine: FrameTrayEngine) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            engine,
            global_subscriptions: Arc::new(RwLock::new(HashSet::new())),
            session_subscriptions: Arc::new(RwLock::new(HashMap::new())),
            http,
        }
    }

    pub fn engine(&self) -> &FrameTrayEngine {
        &self.engine
    }

    async fn subscribe(&self, session_id: Option<&str>, uri: String) {
        if let Some(sid) = session_id {
            let mut sessions = self.session_subscriptions.write().await;
            sessions.entry(sid.to_string()).or_default().insert(uri);
        } else {
            self.global_subscriptions.write().await.insert(uri);
        }
    }

    async fn unsubscribe(&self, session_id: Option<&str>, uri: &str) {
        if let Some(sid) = session_id {
            let mut sessions = self.session_subscriptions.write().await;
            if let Some(set) = sessions.get_mut(sid) {
                set.remove(uri);
            }
        } else {
            self.global_subscriptions.write().await.remove(uri);
        }
    }

    async fn remove_session(&self, session_id: &str) {
        self.session_subscriptions.write().await.remove(session_id);
    }

    async fn is_subscribed(&self, session_id: Option<&str>, uri: &str) -> bool {
        if let Some(sid) = session_id {
            let sessions = self.session_subscriptions.read().await;
            if sessions.get(sid).is_some_and(|set| set.contains(uri)) {
                return true;
            }
        }
        self.global_subscriptions.read().await.contains(uri)
    }
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// Build the Axum router implementing Streamable HTTP MCP at `/mcp`.
pub fn mcp_router(engine: FrameTrayEngine) -> Router {
    let state = McpState::new(engine);
    Router::new()
        .route(
            "/mcp",
            post(http_post_handler)
                .get(sse_handler)
                .delete(http_delete_handler),
        )
        .with_state(state)
}

async fn http_post_handler(
    State(state): State<McpState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let incoming_sid = headers
        .get(HEADER_MCP_SESSION_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let parsed: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            let resp = JsonRpcResponse::err(Value::Null, ERR_PARSE, format!("invalid JSON: {e}"));
            return (StatusCode::OK, Json(resp)).into_response();
        }
    };

    let is_init = parsed
        .get("method")
        .and_then(|m| m.as_str())
        .is_some_and(|m| m == "initialize");
    let effective_sid = if is_init && incoming_sid.is_none() {
        Some(Uuid::new_v4().to_string())
    } else {
        incoming_sid
    };

    let mut out = match dispatch_value(&state, effective_sid.as_deref(), parsed).await {
        Some(value) => (StatusCode::OK, Json(value)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    };

    if let Some(sid) = effective_sid {
        if let Ok(hv) = HeaderValue::from_str(&sid) {
            out.headers_mut().insert(HEADER_MCP_SESSION_ID, hv);
        }
    }
    out
}

async fn http_delete_handler(State(state): State<McpState>, headers: HeaderMap) -> Response {
    if let Some(sid) = headers
        .get(HEADER_MCP_SESSION_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        state.remove_session(sid).await;
    }
    StatusCode::OK.into_response()
}

async fn sse_handler(
    State(state): State<McpState>,
    headers: HeaderMap,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let session_id = headers
        .get(HEADER_MCP_SESSION_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let rx = state.engine().bus().subscribe();
    let stream = stream::unfold(
        (rx, state, session_id, std::collections::VecDeque::<Event>::new()),
        |(mut rx, state, session_id, mut pending)| async move {
            loop {
                if let Some(ev) = pending.pop_front() {
                    return Some((Ok(ev), (rx, state, session_id, pending)));
                }
                match rx.recv().await {
                    Ok(daemon_event) => {
                        for uri in event_resource_uris(&daemon_event) {
                            if state.is_subscribed(session_id.as_deref(), &uri).await {
                                let payload = json!({
                                    "jsonrpc": "2.0",
                                    "method": "notifications/resources/updated",
                                    "params": { "uri": uri },
                                });
                                pending.push_back(Event::default().event("message").data(payload.to_string()));
                            }
                        }
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return None,
                }
            }
        },
    );

    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

/// Run the MCP server directly over stdin/stdout without needing a running HTTP daemon.
pub async fn run_stdio_standalone(engine: FrameTrayEngine) -> Result<()> {
    let state = McpState::new(engine);
    let session_id = Uuid::new_v4().to_string();
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await.context("failed reading stdin")? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let resp = serde_json::to_value(JsonRpcResponse::err(
                    Value::Null,
                    ERR_PARSE,
                    format!("invalid JSON: {e}"),
                ))?;
                write_json_line(&mut stdout, &resp).await?;
                continue;
            }
        };

        if let Some(resp) = dispatch_value(&state, Some(&session_id), parsed).await {
            write_json_line(&mut stdout, &resp).await?;
        }
    }

    Ok(())
}

/// Proxy JSON-RPC lines from stdin to a running FrameTray daemon's `POST <url>` endpoint.
pub async fn run_stdio_bridge(url: &str, auth_token: Option<&str>) -> Result<()> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(120))
        .build()
        .context("failed to build HTTP client for MCP stdio bridge")?;

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();
    let mut session_id: Option<String> = None;

    while let Some(line) = lines.next_line().await.context("failed reading stdin")? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req_id = serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|v| v.get("id").cloned());

        let mut req = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(trimmed.to_string());

        if let Some(token) = auth_token.filter(|t| !t.trim().is_empty()) {
            req = req.bearer_auth(token);
        }
        if let Some(sid) = session_id.as_deref() {
            req = req.header(HEADER_MCP_SESSION_ID, sid);
        }

        match req.send().await {
            Ok(resp) => {
                if let Some(new_sid) = resp
                    .headers()
                    .get(HEADER_MCP_SESSION_ID)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    session_id = Some(new_sid.to_string());
                }

                let status = resp.status();
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();

                let body_bytes = resp.bytes().await.unwrap_or_default();
                let trimmed_bytes = trim_ascii_whitespace(&body_bytes);
                if status == reqwest::StatusCode::ACCEPTED || trimmed_bytes.is_empty() {
                    continue;
                }

                if content_type.contains("text/event-stream") {
                    let body_str = String::from_utf8_lossy(trimmed_bytes);
                    for sse_line in body_str.lines() {
                        if let Some(data) = sse_line.strip_prefix("data:") {
                            let data = data.trim();
                            if !data.is_empty() {
                                stdout.write_all(data.as_bytes()).await?;
                                stdout.write_all(b"\n").await?;
                                stdout.flush().await?;
                            }
                        }
                    }
                } else if forward_bridge_json_bytes(&mut stdout, trimmed_bytes).await? {
                    // Forwarded validated JSON response directly without full DOM copy.
                } else if let Some(id) = req_id {
                    let preview = String::from_utf8_lossy(trimmed_bytes);
                    let err = serde_json::to_value(JsonRpcResponse::err(
                        id,
                        ERR_BRIDGE,
                        format!("upstream HTTP {status}: {preview}"),
                    ))?;
                    write_json_line(&mut stdout, &err).await?;
                }
            }
            Err(e) => {
                if let Some(id) = req_id {
                    let err = serde_json::to_value(JsonRpcResponse::err(
                        id,
                        ERR_BRIDGE,
                        format!("failed to reach FrameTray MCP endpoint {url}: {e}"),
                    ))?;
                    write_json_line(&mut stdout, &err).await?;
                } else {
                    tracing::warn!("MCP stdio bridge request failed: {e}");
                }
            }
        }
    }

    Ok(())
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

/// Validate raw JSON bytes and forward them to `writer` as a single NDJSON line.
///
/// For compact single-line JSON (the standard output of Axum's `Json` responder),
/// validates syntax with `serde::de::IgnoredAny` (zero DOM allocation) and writes the
/// raw bytes directly without `serde_json::from_slice::<Value>` + `serde_json::to_vec`.
/// Falls back to compact re-serialization only if the upstream JSON spans multiple lines.
/// Returns `Ok(true)` when valid JSON was forwarded, or `Ok(false)` when input is not JSON.
async fn forward_bridge_json_bytes<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    raw: &[u8],
) -> Result<bool> {
    let trimmed = trim_ascii_whitespace(raw);
    if trimmed.is_empty() {
        return Ok(false);
    }
    let is_single_line = !trimmed.iter().any(|&b| b == b'\n' || b == b'\r');
    if is_single_line {
        if serde_json::from_slice::<serde::de::IgnoredAny>(trimmed).is_ok() {
            writer.write_all(trimmed).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
            return Ok(true);
        }
        return Ok(false);
    }
    if let Ok(json_val) = serde_json::from_slice::<Value>(trimmed) {
        write_json_line(writer, &json_val).await?;
        return Ok(true);
    }
    Ok(false)
}

async fn write_json_line<W: AsyncWriteExt + Unpin>(writer: &mut W, value: &Value) -> Result<()> {
    let encoded = serde_json::to_vec(value)?;
    writer.write_all(&encoded).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

/// Dispatch a single JSON-RPC request object or a batch array.
/// Returns `None` for notifications (or batches containing only notifications).
pub async fn dispatch_value(
    state: &McpState,
    session_id: Option<&str>,
    value: Value,
) -> Option<Value> {
    match value {
        Value::Array(items) => {
            if items.is_empty() {
                return Some(
                    serde_json::to_value(JsonRpcResponse::err(
                        Value::Null,
                        ERR_INVALID_REQUEST,
                        "empty JSON-RPC batch",
                    ))
                    .unwrap_or(Value::Null),
                );
            }
            let mut responses = Vec::new();
            for item in items {
                if let Some(resp) = dispatch_single(state, session_id, item).await {
                    responses.push(resp);
                }
            }
            if responses.is_empty() {
                None
            } else {
                Some(Value::Array(responses))
            }
        }
        other => dispatch_single(state, session_id, other).await,
    }
}

async fn dispatch_single(
    state: &McpState,
    session_id: Option<&str>,
    raw: Value,
) -> Option<Value> {
    let req: JsonRpcRequest = match serde_json::from_value(raw) {
        Ok(r) => r,
        Err(e) => {
            return Some(
                serde_json::to_value(JsonRpcResponse::err(
                    Value::Null,
                    ERR_INVALID_REQUEST,
                    format!("invalid JSON-RPC request: {e}"),
                ))
                .unwrap_or(Value::Null),
            );
        }
    };

    // Notifications have no `id` and MUST NOT produce a response.
    let id = match req.id {
        Some(id) => id,
        None => {
            if req.method == "notifications/initialized" || req.method == "notifications/cancelled" {
                return None;
            }
            return None;
        }
    };

    let resp = match req.method.as_str() {
        "initialize" => JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": true, "listChanged": false },
                    "prompts": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "frametray",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "notifications/initialized" => return None,
        "ping" => JsonRpcResponse::ok(id, json!({})),
        "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tools_call(state, id, &req.params).await,
        "resources/list" => {
            JsonRpcResponse::ok(id, json!({ "resources": resource_definitions(state).await }))
        }
        "resources/templates/list" => {
            JsonRpcResponse::ok(id, json!({ "resourceTemplates": resource_templates() }))
        }
        "resources/read" => handle_resources_read(state, id, &req.params).await,
        "resources/subscribe" => match req.params.get("uri").and_then(|v| v.as_str()) {
            Some(uri) if !uri.trim().is_empty() => {
                state.subscribe(session_id, uri.trim().to_string()).await;
                JsonRpcResponse::ok(id, json!({}))
            }
            _ => JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "missing required string param `uri`"),
        },
        "resources/unsubscribe" => match req.params.get("uri").and_then(|v| v.as_str()) {
            Some(uri) if !uri.trim().is_empty() => {
                state.unsubscribe(session_id, uri.trim()).await;
                JsonRpcResponse::ok(id, json!({}))
            }
            _ => JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "missing required string param `uri`"),
        },
        "prompts/list" => JsonRpcResponse::ok(id, json!({ "prompts": prompt_definitions() })),
        "prompts/get" => handle_prompts_get(id, &req.params),
        unknown => JsonRpcResponse::err(
            id,
            ERR_METHOD_NOT_FOUND,
            format!("method not found: {unknown}"),
        ),
    };

    Some(serde_json::to_value(resp).unwrap_or(Value::Null))
}

fn event_resource_uris(event: &DaemonEvent) -> Vec<String> {
    match event {
        DaemonEvent::FrameCaptured { session_id, .. } => {
            let mut uris = vec![
                "frametray://frame/latest".to_string(),
                "frametray://live/stream".to_string(),
            ];
            if let Some(sid) = session_id {
                uris.push(format!("frametray://sessions/{sid}/manifest"));
            }
            uris
        }
        DaemonEvent::SessionStarted { session_id, .. }
        | DaemonEvent::SessionStateChanged { session_id, .. }
        | DaemonEvent::SessionEnded { session_id, .. } => vec![
            "frametray://status".to_string(),
            "frametray://sessions".to_string(),
            format!("frametray://sessions/{session_id}/manifest"),
        ],
        DaemonEvent::ExtractionCompleted { session_id, .. } => vec![
            "frametray://sessions".to_string(),
            format!("frametray://sessions/{session_id}/manifest"),
        ],
        DaemonEvent::BookmarkAdded { session_id, .. }
        | DaemonEvent::TranscriptCue { session_id, .. } => {
            vec![format!("frametray://sessions/{session_id}/events")]
        }
    }
}

// ---------------------------------------------------------------------------
// Tools (19 total)
// ---------------------------------------------------------------------------

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "frametray_status",
            "description": "Get FrameTray daemon status including active session, FFmpeg info, backend, disk usage, and VoxTray pairing state.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "frametray_list_targets",
            "description": "List available capture displays, windows, OS backend, and screen-recording permission status.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "frametray_capture_screenshot",
            "description": "Capture a screenshot from a display, window, region, or primary display (or derive crops/variants from a recent capture) and return inline base64 image block(s) plus metadata.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "object", "description": "Optional CaptureTarget ({kind: primary_display|display|window|region|video_file, ...})." },
                    "preset": { "type": "string", "enum": ["compact", "balanced", "crisp"] },
                    "profile": {
                        "type": "string",
                        "enum": ["overview", "standard", "text_dense", "high_detail", "region_crop", "original", "compact", "balanced", "crisp"],
                        "description": "Optional adaptive image profile (backward-compatible aliases compact/balanced/crisp also accepted)."
                    },
                    "format": { "type": "string", "enum": ["jpeg", "webp", "png"] },
                    "quality": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Optional encoder quality override (1..=100)." },
                    "crop": {
                        "type": "object",
                        "description": "Optional post-capture crop rectangle ({x, y, width, height}).",
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "width": { "type": "integer", "minimum": 1 },
                            "height": { "type": "integer", "minimum": 1 }
                        },
                        "required": ["x", "y", "width", "height"]
                    },
                    "regions": {
                        "type": "array",
                        "description": "Optional list of named/unnamed crop regions ({label?, rect: {x, y, width, height}}) extracted from a single capture.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": { "type": "string" },
                                "rect": {
                                    "type": "object",
                                    "properties": {
                                        "x": { "type": "integer" },
                                        "y": { "type": "integer" },
                                        "width": { "type": "integer", "minimum": 1 },
                                        "height": { "type": "integer", "minimum": 1 }
                                    },
                                    "required": ["x", "y", "width", "height"]
                                }
                            },
                            "required": ["rect"]
                        }
                    },
                    "source_capture_id": { "type": "string", "description": "Optional UUID of a recent cached capture to crop or re-render without re-capturing." },
                    "max_age_ms": { "type": "integer", "minimum": 0, "description": "Optional freshness window in ms permitting reuse of a cached capture; omit or 0 for a fresh capture." },
                    "only_if_changed": { "type": "boolean", "default": false, "description": "If true and screen matches last_hash within max_hamming, return unchanged=true without image bytes." },
                    "last_hash": { "type": "string", "description": "Previous 16-char hex perceptual dHash for change gating." },
                    "max_hamming": { "type": "integer", "minimum": 0, "maximum": 64, "description": "Optional max dHash Hamming distance considered unchanged." },
                    "include_image": { "type": "boolean", "default": true, "description": "When false, omit inline image bytes and return metadata + capture_id for lazy retrieval." },
                    "save_to_session": { "type": "string", "description": "Optional session UUID to attach the screenshot to." }
                }
            }
        }),
        json!({
            "name": "frametray_start_recording",
            "description": "Start a single-capture dual-branch screen recording (.mkv + live deduped frames), optionally linking a VoxTray audio session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "target": { "type": "object" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "fps": { "type": "integer", "minimum": 1, "maximum": 60 },
                    "extraction": { "type": "object" },
                    "link_voxtray": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "frametray_stop_recording",
            "description": "Gracefully stop the active recording, finalize manifest.json, and optionally build tiled contact sheets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "build_contact_sheet": { "type": "boolean", "default": true }
                }
            }
        }),
        json!({
            "name": "frametray_pause_recording",
            "description": "Pause the active screen recording and mirror pause to VoxTray when linked.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "frametray_resume_recording",
            "description": "Resume a paused screen recording and mirror resume to VoxTray when linked.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "frametray_save_clip_buffer",
            "description": "Save the last N seconds from the active recording (or most recent video) as a new frame-extracted clip session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "last_seconds": { "type": "integer", "minimum": 1, "maximum": 3600 }
                }
            }
        }),
        json!({
            "name": "frametray_extract_frames",
            "description": "Extract deduped frames (and optional contact sheets) from a local video file using FFmpeg.",
            "inputSchema": {
                "type": "object",
                "required": ["video_path"],
                "properties": {
                    "video_path": { "type": "string" },
                    "title": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "extraction": { "type": "object" },
                    "mode": { "type": "string", "enum": ["hybrid", "scene", "fps", "range"] },
                    "preset": { "type": "string", "enum": ["compact", "balanced", "crisp"] },
                    "format": { "type": "string", "enum": ["jpeg", "webp", "png"] },
                    "scene_threshold": { "type": "number" },
                    "heartbeat_sec": { "type": "number" },
                    "fps": { "type": "number" },
                    "start_sec": { "type": "number" },
                    "end_sec": { "type": "number" },
                    "max_frames": { "type": "integer", "minimum": 1, "maximum": 2000 },
                    "dedup_enabled": { "type": "boolean" },
                    "dedup_max_hamming": { "type": "integer", "minimum": 0, "maximum": 64 },
                    "contact_sheet": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 2,
                        "maxItems": 2,
                        "description": "Optional [cols, rows] grid, e.g. [3, 3]."
                    }
                }
            }
        }),
        json!({
            "name": "frametray_list_sessions",
            "description": "List recorded and extracted sessions with optional search query, tag, status, and limit filters.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "q": { "type": "string" },
                    "tag": { "type": "string" },
                    "status": { "type": "string", "enum": ["recording", "paused", "processing", "completed", "failed"] },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50 }
                }
            }
        }),
        json!({
            "name": "frametray_get_session_frames",
            "description": "Retrieve session frame metadata and optionally inline base64 images (max_inline defaults to 6, capped at 20).",
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "session_id": { "type": "string" },
                    "inline_images": { "type": "boolean", "default": false },
                    "max_inline": { "type": "integer", "minimum": 0, "maximum": 20, "default": 6 },
                    "start_index": { "type": "integer", "minimum": 0 },
                    "end_index": { "type": "integer", "minimum": 0 },
                    "profile": {
                        "type": "string",
                        "enum": ["overview", "standard", "text_dense", "high_detail", "region_crop", "original", "compact", "balanced", "crisp"],
                        "description": "Optional adaptive image profile to derive inline frames on demand."
                    },
                    "crop": {
                        "type": "object",
                        "description": "Optional crop rectangle ({x, y, width, height}) applied to inline frames.",
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "width": { "type": "integer", "minimum": 1 },
                            "height": { "type": "integer", "minimum": 1 }
                        },
                        "required": ["x", "y", "width", "height"]
                    },
                    "format": { "type": "string", "enum": ["jpeg", "webp", "png"] }
                }
            }
        }),
        json!({
            "name": "frametray_get_live_frame",
            "description": "Return the latest live frame. Pass only_if_changed=true with last_hash (and optional max_hamming) to receive { unchanged: true, dhash } without image bytes when unchanged.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "only_if_changed": { "type": "boolean", "default": false },
                    "last_hash": { "type": "string", "description": "Previous 16-char hex perceptual dHash." },
                    "max_hamming": { "type": "integer", "minimum": 0, "maximum": 64, "description": "Optional max dHash Hamming distance considered unchanged (defaults to 0 exact match)." },
                    "include_image": { "type": "boolean", "default": true },
                    "profile": {
                        "type": "string",
                        "enum": ["overview", "standard", "text_dense", "high_detail", "region_crop", "original", "compact", "balanced", "crisp"],
                        "description": "Optional adaptive image profile to derive the live frame on demand."
                    },
                    "crop": {
                        "type": "object",
                        "description": "Optional crop rectangle ({x, y, width, height}) applied to the live frame.",
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "width": { "type": "integer", "minimum": 1 },
                            "height": { "type": "integer", "minimum": 1 }
                        },
                        "required": ["x", "y", "width", "height"]
                    },
                    "format": { "type": "string", "enum": ["jpeg", "webp", "png"] }
                }
            }
        }),
        json!({
            "name": "frametray_get_meeting_bundle",
            "description": "Return a combined meeting bundle: session metadata, extracted frames, contact sheets, timeline events, and linked VoxTray transcript.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "session_id": { "type": "string" },
                    "inline_images": { "type": "boolean", "default": false },
                    "max_inline": { "type": "integer", "minimum": 0, "maximum": 20, "default": 6 }
                }
            }
        }),
        json!({
            "name": "frametray_annotate_session",
            "description": "Append a timestamped bookmark annotation to a session timeline.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id", "text"],
                "properties": {
                    "session_id": { "type": "string" },
                    "text": { "type": "string" },
                    "timestamp_sec": { "type": "number" }
                }
            }
        }),
        json!({
            "name": "frametray_manage_webhooks",
            "description": "Manage HMAC-SHA256 push webhooks (actions: list, create, delete, test).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "create", "delete", "test"] },
                    "id": { "type": "string" },
                    "url": { "type": "string" },
                    "events": { "type": "array", "items": { "type": "string" } },
                    "secret": { "type": "string" },
                    "enabled": { "type": "boolean", "default": true }
                }
            }
        }),
        json!({
            "name": "frametray_search_events",
            "description": "Search bookmarks, timeline events, and synced VoxTray transcript cues across all sessions using SQLite FTS5 + BM25.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "description": "Search keywords." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 }
                }
            }
        }),
        json!({
            "name": "frametray_get_recent_context",
            "description": "Return frames, bookmarks, and events recorded within the last N minutes (read-only; optionally include bounded inline images).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "minutes": { "type": "integer", "minimum": 1, "maximum": 1440, "default": 15 },
                    "max_frames": { "type": "integer", "minimum": 1, "maximum": 200, "default": 30 },
                    "inline_images": { "type": "boolean", "default": false },
                    "max_inline": { "type": "integer", "minimum": 1, "maximum": 20, "default": 6 }
                }
            }
        }),
        json!({
            "name": "frametray_configure_extraction",
            "description": "Hot-update default FFmpeg extraction & capture settings (mode, preset, format, scene_threshold, heartbeat_sec, dedup, fps, max_frames) without restarting the daemon.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["hybrid", "scene", "fps", "range"] },
                    "preset": { "type": "string", "enum": ["compact", "balanced", "crisp"] },
                    "format": { "type": "string", "enum": ["jpeg", "webp", "png"] },
                    "scene_threshold": { "type": "number", "minimum": 0.01, "maximum": 0.90 },
                    "heartbeat_sec": { "type": "number", "minimum": 1.0 },
                    "dedup_enabled": { "type": "boolean" },
                    "dedup_max_hamming": { "type": "integer", "minimum": 0, "maximum": 64 },
                    "default_fps": { "type": "number", "minimum": 0.05, "maximum": 30.0 },
                    "max_frames": { "type": "integer", "minimum": 1, "maximum": 2000 }
                }
            }
        }),
        json!({
            "name": "frametray_delete_session",
            "description": "Delete a recorded or extracted session, its FTS5 index rows, and its session directory from disk.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "session_id": { "type": "string" }
                }
            }
        }),
    ]
}

fn tool_text_result(payload: &Value) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string())
            }
        ],
        "isError": false
    })
}

fn tool_error_result(message: impl Into<String>) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": message.into()
            }
        ],
        "isError": true
    })
}

async fn handle_tools_call(state: &McpState, id: Value, params: &Value) -> JsonRpcResponse {
    let name = match params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n,
        None => {
            return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "missing required param `name`")
        }
    };
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

    let result = match name {
        "frametray_status" => call_status(state).await,
        "frametray_list_targets" => call_list_targets(state).await,
        "frametray_capture_screenshot" => call_capture_screenshot(state, &args).await,
        "frametray_start_recording" => call_start_recording(state, &args).await,
        "frametray_stop_recording" => call_stop_recording(state, &args).await,
        "frametray_pause_recording" => call_pause_recording(state).await,
        "frametray_resume_recording" => call_resume_recording(state).await,
        "frametray_save_clip_buffer" => call_save_clip_buffer(state, &args).await,
        "frametray_extract_frames" => call_extract_frames(state, &args).await,
        "frametray_list_sessions" => call_list_sessions(state, &args),
        "frametray_get_session_frames" => call_get_session_frames(state, &args).await,
        "frametray_get_live_frame" => call_get_live_frame(state, &args).await,
        "frametray_get_meeting_bundle" => call_get_meeting_bundle(state, &args).await,
        "frametray_annotate_session" => call_annotate_session(state, &args).await,
        "frametray_manage_webhooks" => call_manage_webhooks(state, &args).await,
        "frametray_search_events" => call_search_events(state, &args),
        "frametray_get_recent_context" => call_get_recent_context(state, &args).await,
        "frametray_configure_extraction" => call_configure_extraction(state, &args).await,
        "frametray_delete_session" => call_delete_session(state, &args).await,
        unknown => {
            return JsonRpcResponse::err(
                id,
                ERR_INVALID_PARAMS,
                format!("unknown tool: {unknown}"),
            );
        }
    };

    match result {
        Ok(value) => JsonRpcResponse::ok(id, value),
        Err(e) => JsonRpcResponse::ok(id, tool_error_result(format!("{e:#}"))),
    }
}

async fn call_status(state: &McpState) -> Result<Value> {
    let status = state.engine().status().await?;
    Ok(tool_text_result(&serde_json::to_value(status)?))
}

async fn call_list_targets(state: &McpState) -> Result<Value> {
    let inventory = state.engine().list_targets().await?;
    Ok(tool_text_result(&serde_json::to_value(inventory)?))
}

async fn call_capture_screenshot(state: &McpState, args: &Value) -> Result<Value> {
    let target: CaptureTarget = match args.get("target") {
        Some(v) if !v.is_null() => {
            serde_json::from_value(v.clone()).context("invalid `target` object")?
        }
        _ => CaptureTarget::PrimaryDisplay,
    };
    let preset: Option<FramePreset> = match args.get("preset") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `preset`")?)
        }
        _ => None,
    };
    let profile: Option<ImageProfile> = match args.get("profile") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `profile`")?)
        }
        _ => None,
    };
    let format: Option<FrameFormat> = match args.get("format") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `format`")?)
        }
        _ => None,
    };
    let quality = args
        .get("quality")
        .and_then(|v| v.as_u64())
        .map(|q| q.clamp(1, 100) as u8);
    let crop: Option<RegionRect> = match args.get("crop") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `crop` rect")?)
        }
        _ => None,
    };
    let regions: Vec<RegionCropRequest> = match args.get("regions") {
        Some(v) if !v.is_null() => {
            serde_json::from_value(v.clone()).context("invalid `regions` array")?
        }
        _ => Vec::new(),
    };
    let source_capture_id = match args.get("source_capture_id").and_then(|v| v.as_str()) {
        Some(raw) if !raw.trim().is_empty() => {
            Some(Uuid::parse_str(raw.trim()).context("invalid `source_capture_id` UUID")?)
        }
        _ => None,
    };
    let max_age_ms = args.get("max_age_ms").and_then(|v| v.as_u64());
    let only_if_changed = args
        .get("only_if_changed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let last_hash = args
        .get("last_hash")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let max_hamming = args
        .get("max_hamming")
        .and_then(|v| v.as_u64())
        .map(|h| h.min(64) as u32);
    let include_image = args.get("include_image").and_then(|v| v.as_bool());
    let save_to_session = match args.get("save_to_session").and_then(|v| v.as_str()) {
        Some(raw) if !raw.trim().is_empty() => {
            Some(Uuid::parse_str(raw.trim()).context("invalid `save_to_session` UUID")?)
        }
        _ => None,
    };

    let shot = state
        .engine()
        .capture_screenshot(CaptureScreenshotRequest {
            target,
            preset,
            format,
            save_to_session,
            profile,
            quality,
            crop,
            regions,
            source_capture_id,
            max_age_ms,
            only_if_changed,
            last_hash,
            max_hamming,
            include_image,
        })
        .await?;

    let mut meta_map = serde_json::Map::new();
    meta_map.insert("capture_id".into(), json!(shot.capture_id));
    meta_map.insert("captured_at".into(), json!(shot.captured_at));
    meta_map.insert("from_cache".into(), json!(shot.from_cache));
    meta_map.insert("unchanged".into(), json!(shot.unchanged));
    meta_map.insert("session_id".into(), json!(shot.session_id));
    meta_map.insert("timestamp_sec".into(), json!(shot.timestamp_sec));
    meta_map.insert("width".into(), json!(shot.width));
    meta_map.insert("height".into(), json!(shot.height));
    meta_map.insert("dhash".into(), json!(shot.dhash));
    meta_map.insert("mime_type".into(), json!(shot.mime_type));
    meta_map.insert("file_path".into(), json!(shot.file_path));
    meta_map.insert("bytes_len".into(), json!(shot.bytes.len()));
    if let Some(ref transform) = shot.transform {
        meta_map.insert("transform".into(), json!(transform));
    }

    let mut content = Vec::with_capacity(2 + shot.regions.len());
    let emit_images = !shot.unchanged && include_image != Some(false);

    if emit_images && !shot.bytes.is_empty() {
        content.push(json!({
            "type": "image",
            "data": BASE64.encode(&shot.bytes),
            "mimeType": shot.mime_type
        }));
    }

    if !shot.regions.is_empty() {
        let mut regions_meta = Vec::with_capacity(shot.regions.len());
        for r in &shot.regions {
            if emit_images && !r.bytes.is_empty() {
                content.push(json!({
                    "type": "image",
                    "data": BASE64.encode(&r.bytes),
                    "mimeType": r.mime_type
                }));
            }
            regions_meta.push(json!({
                "label": r.label,
                "rect": r.rect,
                "width": r.width,
                "height": r.height,
                "mime_type": r.mime_type,
                "dhash": r.dhash,
                "bytes_len": r.bytes.len(),
                "transform": r.transform,
            }));
        }
        meta_map.insert("regions".into(), Value::Array(regions_meta));
    }

    let meta = Value::Object(meta_map);
    content.push(json!({
        "type": "text",
        "text": serde_json::to_string_pretty(&meta).unwrap_or_else(|_| meta.to_string())
    }));

    Ok(json!({
        "content": content,
        "isError": false
    }))
}

async fn call_start_recording(state: &McpState, args: &Value) -> Result<Value> {
    let target: CaptureTarget = match args.get("target") {
        Some(v) if !v.is_null() => {
            serde_json::from_value(v.clone()).context("invalid `target` object")?
        }
        _ => CaptureTarget::PrimaryDisplay,
    };
    let tags: Vec<String> = match args.get("tags") {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone()).context("invalid `tags`")?,
        _ => Vec::new(),
    };
    let extraction: Option<ExtractionOptions> = match args.get("extraction") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `extraction` options")?)
        }
        _ => None,
    };

    let session = state
        .engine()
        .start_recording(StartRecordingRequest {
            title: args.get("title").and_then(|v| v.as_str()).map(str::to_string),
            target,
            tags,
            fps: args.get("fps").and_then(|v| v.as_u64()).map(|n| n as u32),
            extraction,
            link_voxtray: args.get("link_voxtray").and_then(|v| v.as_bool()),
        })
        .await?;

    Ok(tool_text_result(&serde_json::to_value(session)?))
}

async fn call_stop_recording(state: &McpState, args: &Value) -> Result<Value> {
    let build_contact_sheet = args
        .get("build_contact_sheet")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let session = state.engine().stop_recording(build_contact_sheet).await?;
    Ok(tool_text_result(&serde_json::to_value(session)?))
}

async fn call_pause_recording(state: &McpState) -> Result<Value> {
    let session = state.engine().pause_recording().await?;
    Ok(tool_text_result(&serde_json::to_value(session)?))
}

async fn call_resume_recording(state: &McpState) -> Result<Value> {
    let session = state.engine().resume_recording().await?;
    Ok(tool_text_result(&serde_json::to_value(session)?))
}

async fn call_save_clip_buffer(state: &McpState, args: &Value) -> Result<Value> {
    let default_sec = state.engine().config().capture.rolling_buffer_sec.max(1);
    let last_seconds = args
        .get("last_seconds")
        .and_then(|v| v.as_u64())
        .map(|n| n.clamp(1, 3600) as u32)
        .unwrap_or(default_sec);
    let result = state.engine().save_clip_buffer(last_seconds).await?;
    Ok(tool_text_result(&serde_json::to_value(result)?))
}

async fn call_extract_frames(state: &McpState, args: &Value) -> Result<Value> {
    let video_path = args
        .get("video_path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("missing required string argument `video_path`")?;

    let title = args.get("title").and_then(|v| v.as_str()).map(str::to_string);
    let tags: Vec<String> = match args.get("tags") {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone()).context("invalid `tags`")?,
        _ => Vec::new(),
    };

    let mut opts: ExtractionOptions = match args.get("extraction") {
        Some(v) if !v.is_null() => {
            serde_json::from_value(v.clone()).context("invalid `extraction` options")?
        }
        _ => ExtractionOptions::default(),
    };

    if let Some(v) = args.get("mode").filter(|v| !v.is_null()) {
        opts.mode = serde_json::from_value(v.clone()).context("invalid `mode`")?;
    }
    if let Some(v) = args.get("preset").filter(|v| !v.is_null()) {
        opts.preset = serde_json::from_value(v.clone()).context("invalid `preset`")?;
    }
    if let Some(v) = args.get("format").filter(|v| !v.is_null()) {
        opts.format = serde_json::from_value(v.clone()).context("invalid `format`")?;
    }
    if let Some(v) = args.get("scene_threshold").and_then(|v| v.as_f64()) {
        opts.scene_threshold = v as f32;
    }
    if let Some(v) = args.get("heartbeat_sec").and_then(|v| v.as_f64()) {
        opts.heartbeat_sec = v as f32;
    }
    if let Some(v) = args.get("fps").and_then(|v| v.as_f64()) {
        opts.fps = v as f32;
    }
    if let Some(v) = args.get("start_sec").and_then(|v| v.as_f64()) {
        opts.start_sec = Some(v);
    }
    if let Some(v) = args.get("end_sec").and_then(|v| v.as_f64()) {
        opts.end_sec = Some(v);
    }
    if let Some(v) = args.get("max_frames").and_then(|v| v.as_u64()) {
        opts.max_frames = (v as usize).clamp(1, 2000);
    }
    if let Some(v) = args.get("dedup_enabled").and_then(|v| v.as_bool()) {
        opts.dedup_enabled = v;
    }
    if let Some(v) = args.get("dedup_max_hamming").and_then(|v| v.as_u64()) {
        opts.dedup_max_hamming = (v as u32).min(64);
    }
    if let Some(arr) = args.get("contact_sheet").and_then(|v| v.as_array()) {
        if arr.len() == 2 {
            let cols = arr[0].as_u64().context("contact_sheet[0] must be integer")? as u32;
            let rows = arr[1].as_u64().context("contact_sheet[1] must be integer")? as u32;
            opts.contact_sheet = Some((cols.max(1), rows.max(1)));
        }
    }

    let result = state
        .engine()
        .extract_video(Path::new(video_path), title, tags, opts)
        .await?;
    Ok(tool_text_result(&serde_json::to_value(result)?))
}

fn call_list_sessions(state: &McpState, args: &Value) -> Result<Value> {
    let query = args.get("q").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
    let tag = args.get("tag").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
    let status = match args.get("status").and_then(|v| v.as_str()) {
        Some(raw) if !raw.trim().is_empty() => Some(parse_session_status(raw.trim())?),
        _ => None,
    };
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| n.clamp(1, 500) as usize)
        .unwrap_or(50);

    let sessions = state
        .engine()
        .storage()
        .list_sessions_filtered(query, tag, status, limit)?;
    Ok(tool_text_result(&json!({
        "count": sessions.len(),
        "sessions": sessions
    })))
}

fn resolve_max_inline(raw: Option<u64>) -> usize {
    raw.map(|n| n as usize)
        .unwrap_or(DEFAULT_MAX_INLINE_FRAMES)
        .min(HARD_MAX_INLINE_FRAMES)
}

async fn call_get_session_frames(state: &McpState, args: &Value) -> Result<Value> {
    let session_id = parse_required_uuid(args, "session_id")?;
    let inline_images = args
        .get("inline_images")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let max_inline = resolve_max_inline(args.get("max_inline").and_then(|v| v.as_u64()));
    let start_index = args.get("start_index").and_then(|v| v.as_u64()).map(|n| n as usize);
    let end_index = args.get("end_index").and_then(|v| v.as_u64()).map(|n| n as usize);
    let profile: Option<ImageProfile> = match args.get("profile") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `profile`")?)
        }
        _ => None,
    };
    let crop: Option<RegionRect> = match args.get("crop") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `crop` rect")?)
        }
        _ => None,
    };
    let format: Option<FrameFormat> = match args.get("format") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `format`")?)
        }
        _ => None,
    };
    let needs_variant = profile.is_some() || crop.is_some() || format.is_some();

    let storage = state.engine().storage();
    let session = storage
        .get_session(session_id)?
        .with_context(|| format!("session not found: {session_id}"))?;
    let all_frames = storage.list_frames(session_id)?;
    let total_frames = all_frames.len();

    let filtered: Vec<_> = all_frames
        .into_iter()
        .filter(|f| start_index.is_none_or(|s| f.index >= s))
        .filter(|f| end_index.is_none_or(|e| f.index <= e))
        .collect();

    let session_dir = storage.session_dir(session_id);
    let mut image_blocks = Vec::new();
    let mut inline_skipped = 0usize;

    if inline_images {
        for frame in filtered.iter().take(max_inline) {
            match read_safe_artifact(&session_dir, "frames", &frame.file_path).await {
                Ok((bytes, mime)) => {
                    if needs_variant {
                        match state
                            .engine()
                            .derive_variant_from_cache(
                                frame.id,
                                Some(&bytes),
                                profile,
                                format,
                                None,
                                crop,
                            )
                            .await
                        {
                            Ok(variant) => {
                                image_blocks.push(json!({
                                    "type": "image",
                                    "data": BASE64.encode(&variant.bytes),
                                    "mimeType": variant.mime_type
                                }));
                            }
                            Err(e) => {
                                tracing::debug!(
                                    session_id = %session_id,
                                    frame_index = frame.index,
                                    error = %e,
                                    "skipping inline frame variant derivation failure"
                                );
                                inline_skipped += 1;
                            }
                        }
                    } else {
                        image_blocks.push(json!({
                            "type": "image",
                            "data": BASE64.encode(bytes),
                            "mimeType": mime
                        }));
                    }
                }
                Err(e) => {
                    tracing::debug!(
                        session_id = %session_id,
                        frame_index = frame.index,
                        error = %e,
                        "skipping unreadable inline frame"
                    );
                    inline_skipped += 1;
                }
            }
        }
    }

    let summary = json!({
        "session_id": session.id,
        "title": session.title,
        "status": session.status,
        "total_frames": total_frames,
        "returned_frames": filtered.len(),
        "inline_images_requested": inline_images,
        "max_inline_applied": max_inline,
        "inline_count": image_blocks.len(),
        "inline_skipped": inline_skipped,
        "frames": filtered,
    });

    let mut content = Vec::with_capacity(1 + image_blocks.len());
    content.push(json!({
        "type": "text",
        "text": serde_json::to_string_pretty(&summary).unwrap_or_else(|_| summary.to_string())
    }));
    content.extend(image_blocks);

    Ok(json!({
        "content": content,
        "isError": false
    }))
}

async fn call_get_live_frame(state: &McpState, args: &Value) -> Result<Value> {
    let only_if_changed = args
        .get("only_if_changed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let last_hash = args
        .get("last_hash")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let max_hamming = args
        .get("max_hamming")
        .and_then(|v| v.as_u64())
        .map(|h| h.min(64) as u32);
    let include_image = args
        .get("include_image")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let profile: Option<ImageProfile> = match args.get("profile") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `profile`")?)
        }
        _ => None,
    };
    let crop: Option<RegionRect> = match args.get("crop") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `crop` rect")?)
        }
        _ => None,
    };
    let format: Option<FrameFormat> = match args.get("format") {
        Some(v) if !v.is_null() => {
            Some(serde_json::from_value(v.clone()).context("invalid `format`")?)
        }
        _ => None,
    };

    let frame = match state.engine().get_live_frame().await {
        Some(f) => f,
        None => {
            return Ok(tool_text_result(&json!({
                "available": false,
                "unchanged": false,
                "message": "no live frame captured yet"
            })));
        }
    };

    let is_unchanged = only_if_changed
        && last_hash.is_some_and(|h| {
            if let Some(max_h) = max_hamming.filter(|&m| m > 0) {
                match (
                    crate::ffmpeg::dedup::parse_dhash(h),
                    crate::ffmpeg::dedup::parse_dhash(&frame.dhash),
                ) {
                    (Some(a), Some(b)) => crate::ffmpeg::dedup::hamming_distance(a, b) <= max_h,
                    _ => h.eq_ignore_ascii_case(&frame.dhash),
                }
            } else {
                h.eq_ignore_ascii_case(&frame.dhash)
            }
        });

    if is_unchanged {
        return Ok(tool_text_result(&json!({
            "unchanged": true,
            "capture_id": frame.capture_id,
            "dhash": frame.dhash,
            "session_id": frame.session_id,
            "index": frame.index,
            "timestamp_sec": frame.timestamp_sec
        })));
    }

    let needs_variant = profile.is_some() || crop.is_some() || format.is_some();
    let (out_bytes, out_mime, out_width, out_height, out_dhash, out_transform, from_cache) =
        if needs_variant {
            let variant = state
                .engine()
                .derive_variant_from_cache(
                    frame.capture_id,
                    Some(&frame.bytes),
                    profile,
                    format,
                    None,
                    crop,
                )
                .await?;
            (
                variant.bytes,
                variant.mime_type,
                variant.width,
                variant.height,
                variant.dhash,
                Some(variant.transform),
                variant.from_cache,
            )
        } else {
            (
                frame.bytes,
                frame.mime_type,
                frame.width,
                frame.height,
                frame.dhash,
                frame.transform,
                false,
            )
        };

    let mut meta_map = serde_json::Map::new();
    meta_map.insert("available".into(), json!(true));
    meta_map.insert("unchanged".into(), json!(false));
    meta_map.insert("capture_id".into(), json!(frame.capture_id));
    meta_map.insert("session_id".into(), json!(frame.session_id));
    meta_map.insert("index".into(), json!(frame.index));
    meta_map.insert("timestamp_sec".into(), json!(frame.timestamp_sec));
    meta_map.insert("width".into(), json!(out_width));
    meta_map.insert("height".into(), json!(out_height));
    meta_map.insert("dhash".into(), json!(out_dhash));
    meta_map.insert("diff_score".into(), json!(frame.diff_score));
    meta_map.insert("reason".into(), json!(frame.reason));
    meta_map.insert("mime_type".into(), json!(out_mime));
    meta_map.insert("file_path".into(), json!(frame.file_path));
    meta_map.insert("captured_at".into(), json!(frame.captured_at));
    meta_map.insert("bytes_len".into(), json!(out_bytes.len()));
    if needs_variant {
        meta_map.insert("from_cache".into(), json!(from_cache));
    }
    if let Some(ref transform) = out_transform {
        meta_map.insert("transform".into(), json!(transform));
    }
    let meta = Value::Object(meta_map);

    let mut content = Vec::with_capacity(2);
    if include_image && !out_bytes.is_empty() {
        content.push(json!({
            "type": "image",
            "data": BASE64.encode(&out_bytes),
            "mimeType": out_mime
        }));
    }
    content.push(json!({
        "type": "text",
        "text": serde_json::to_string_pretty(&meta).unwrap_or_else(|_| meta.to_string())
    }));

    Ok(json!({
        "content": content,
        "isError": false
    }))
}

async fn call_get_meeting_bundle(state: &McpState, args: &Value) -> Result<Value> {
    let session_id = parse_required_uuid(args, "session_id")?;
    let inline_images = args
        .get("inline_images")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let max_inline = resolve_max_inline(args.get("max_inline").and_then(|v| v.as_u64()));

    let bundle = state.engine().get_meeting_bundle(session_id).await?;
    let session_dir = state.engine().storage().session_dir(session_id);
    let mut image_blocks = Vec::new();

    if inline_images && max_inline > 0 {
        if !bundle.sheets.is_empty() {
            for sheet in bundle.sheets.iter().take(max_inline) {
                if let Ok((bytes, mime)) =
                    read_safe_artifact(&session_dir, "sheets", &sheet.file_path).await
                {
                    image_blocks.push(json!({
                        "type": "image",
                        "data": BASE64.encode(bytes),
                        "mimeType": mime
                    }));
                }
            }
        } else {
            for frame in bundle.frames.iter().take(max_inline) {
                if let Ok((bytes, mime)) =
                    read_safe_artifact(&session_dir, "frames", &frame.file_path).await
                {
                    image_blocks.push(json!({
                        "type": "image",
                        "data": BASE64.encode(bytes),
                        "mimeType": mime
                    }));
                }
            }
        }
    }

    let payload = serde_json::to_value(&bundle)?;
    let mut content = Vec::with_capacity(1 + image_blocks.len());
    content.push(json!({
        "type": "text",
        "text": serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
    }));
    content.extend(image_blocks);

    Ok(json!({
        "content": content,
        "isError": false
    }))
}

async fn call_annotate_session(state: &McpState, args: &Value) -> Result<Value> {
    let session_id = parse_required_uuid(args, "session_id")?;
    let text = args
        .get("text")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("missing required non-empty string argument `text`")?
        .to_string();
    let timestamp_sec = args.get("timestamp_sec").and_then(|v| v.as_f64());

    let event = state
        .engine()
        .annotate_session(session_id, timestamp_sec, text)
        .await?;
    Ok(tool_text_result(&serde_json::to_value(event)?))
}

async fn call_manage_webhooks(state: &McpState, args: &Value) -> Result<Value> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .context("missing required string argument `action`")?;

    let storage = state.engine().storage();

    match action {
        "list" => {
            let hooks: Vec<Value> = storage
                .list_webhooks()?
                .into_iter()
                .map(|h| redacted_webhook(&h))
                .collect();
            Ok(tool_text_result(&json!({
                "count": hooks.len(),
                "webhooks": hooks
            })))
        }
        "create" => {
            let url = args
                .get("url")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| crate::api::webhooks::is_valid_webhook_url(s) && is_valid_http_url(s))
                .context("`url` must be a valid http:// or https:// URL with a non-empty host")?
                .to_string();
            let events: Vec<String> = match args.get("events") {
                Some(v) if !v.is_null() => {
                    serde_json::from_value(v.clone()).context("invalid `events` array")?
                }
                _ => vec!["*".to_string()],
            };
            let secret = args
                .get("secret")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .filter(|s| !s.is_empty());
            let enabled = args.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);

            let hook = WebhookRecord {
                id: Uuid::new_v4(),
                url,
                events,
                secret,
                enabled,
                created_at: Utc::now(),
            };
            storage.upsert_webhook(&hook)?;
            Ok(tool_text_result(&redacted_webhook(&hook)))
        }
        "delete" => {
            let id = parse_required_uuid(args, "id")?;
            let deleted = storage.delete_webhook(id)?;
            Ok(tool_text_result(&json!({ "id": id, "deleted": deleted })))
        }
        "test" => {
            let id = parse_required_uuid(args, "id")?;
            let hook = storage
                .get_webhook(id)?
                .with_context(|| format!("webhook not found: {id}"))?;
            let payload = json!({
                "event": "webhook.test",
                "webhook_id": hook.id,
                "timestamp": Utc::now().to_rfc3339(),
                "source": "frametray-mcp"
            });
            let body = serde_json::to_vec(&payload)?;

            let mut req = state
                .http
                .post(&hook.url)
                .header("Content-Type", "application/json")
                .header("X-FrameTray-Event", "webhook.test");

            let signature_sent = if let Some(secret) = hook.secret.as_deref().filter(|s| !s.is_empty())
            {
                let sig = sign_hmac_sha256(secret, &body);
                req = req.header("X-FrameTray-Signature-256", sig);
                true
            } else {
                false
            };

            let resp = req.body(body).send().await;
            match resp {
                Ok(r) => Ok(tool_text_result(&json!({
                    "id": hook.id,
                    "url": hook.url,
                    "ok": r.status().is_success(),
                    "status_code": r.status().as_u16(),
                    "signature_sent": signature_sent
                }))),
                Err(e) => Ok(tool_text_result(&json!({
                    "id": hook.id,
                    "url": hook.url,
                    "ok": false,
                    "error": e.to_string(),
                    "signature_sent": signature_sent
                }))),
            }
        }
        other => anyhow::bail!("unsupported webhook action `{other}` (expected list, create, delete, or test)"),
    }
}

fn redacted_webhook(hook: &WebhookRecord) -> Value {
    json!({
        "id": hook.id,
        "url": hook.url,
        "events": hook.events,
        "enabled": hook.enabled,
        "secret_configured": hook.secret.as_deref().is_some_and(|s| !s.is_empty()),
        "created_at": hook.created_at
    })
}

fn sign_hmac_sha256(secret: &str, body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn is_valid_http_url(raw: &str) -> bool {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    if rest.is_empty()
        || rest.starts_with(['/', '?', '#', ':', '@'])
        || rest.chars().any(char::is_whitespace)
    {
        return false;
    }
    reqwest::Url::parse(raw).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty())
    })
}

// ---------------------------------------------------------------------------
// Parity tools: search_events, get_recent_context, configure_extraction, delete_session
// ---------------------------------------------------------------------------

fn call_search_events(state: &McpState, args: &Value) -> Result<Value> {
    let raw_query = args
        .get("query")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing required parameter `query`"))?;
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(20)
        .clamp(1, 100) as usize;

    let events = match crate::api::routes::sanitize_fts_query(raw_query) {
        Some(fts_q) => state.engine().storage().search_events(&fts_q, limit)?,
        None => Vec::new(),
    };
    Ok(tool_text_result(&json!({
        "query": raw_query,
        "count": events.len(),
        "events": events,
    })))
}

async fn call_get_recent_context(state: &McpState, args: &Value) -> Result<Value> {
    let minutes = args
        .get("minutes")
        .and_then(|v| v.as_u64())
        .unwrap_or(15)
        .clamp(1, 1440) as u32;
    let max_frames = args
        .get("max_frames")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(1, 200) as usize;
    let inline_images = args
        .get("inline_images")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let max_inline = args
        .get("max_inline")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_MAX_INLINE_FRAMES as u64)
        .clamp(1, HARD_MAX_INLINE_FRAMES as u64) as usize;

    let ctx = state.engine().recent_context(minutes, max_frames).await?;
    let mut content = vec![json!({
        "type": "text",
        "text": serde_json::to_string_pretty(&ctx).unwrap_or_default(),
    })];

    if inline_images {
        // Prefer the most recent frames safely verified inside data_dir.
        let canonical_root = state
            .engine()
            .storage()
            .data_dir()
            .canonicalize()
            .ok();
        let mut attached = 0usize;
        for frame in ctx.frames.iter().rev() {
            if attached >= max_inline {
                break;
            }
            let path = PathBuf::from(&frame.file_path);
            let Ok(canon) = path.canonicalize() else {
                continue;
            };
            if let Some(ref root) = canonical_root {
                if !canon.starts_with(root) {
                    continue;
                }
            } else {
                continue;
            }
            if let Ok(bytes) = tokio::fs::read(&canon).await {
                let mime = match canon
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .as_deref()
                {
                    Some("jpg") | Some("jpeg") => "image/jpeg",
                    Some("png") => "image/png",
                    _ => "image/webp",
                };
                content.push(json!({
                    "type": "image",
                    "data": BASE64.encode(bytes),
                    "mimeType": mime,
                }));
                attached += 1;
            }
        }
    }

    Ok(json!({
        "content": content,
        "isError": false,
    }))
}

async fn call_configure_extraction(state: &McpState, args: &Value) -> Result<Value> {
    let parse_mode = |v: &Value| -> Result<Option<ExtractionMode>> {
        match v.get("mode") {
            None | Some(Value::Null) => Ok(None),
            Some(raw) => serde_json::from_value(raw.clone())
                .map(Some)
                .map_err(|e| anyhow::anyhow!("invalid `mode`: {e}")),
        }
    };
    let parse_preset = |v: &Value| -> Result<Option<FramePreset>> {
        match v.get("preset") {
            None | Some(Value::Null) => Ok(None),
            Some(raw) => serde_json::from_value(raw.clone())
                .map(Some)
                .map_err(|e| anyhow::anyhow!("invalid `preset`: {e}")),
        }
    };
    let parse_format = |v: &Value| -> Result<Option<FrameFormat>> {
        match v.get("format") {
            None | Some(Value::Null) => Ok(None),
            Some(raw) => serde_json::from_value(raw.clone())
                .map(Some)
                .map_err(|e| anyhow::anyhow!("invalid `format`: {e}")),
        }
    };

    let patch = ExtractionConfigPatch {
        mode: parse_mode(args)?,
        preset: parse_preset(args)?,
        format: parse_format(args)?,
        scene_threshold: args
            .get("scene_threshold")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32),
        heartbeat_sec: args
            .get("heartbeat_sec")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32),
        dedup_enabled: args.get("dedup_enabled").and_then(|v| v.as_bool()),
        dedup_max_hamming: args
            .get("dedup_max_hamming")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32),
        default_fps: args
            .get("default_fps")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32),
        max_frames: args
            .get("max_frames")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize),
    };

    let updated = state.engine().update_extraction_config(patch).await;
    Ok(tool_text_result(&serde_json::to_value(updated)?))
}

async fn call_delete_session(state: &McpState, args: &Value) -> Result<Value> {
    let raw_id = args
        .get("session_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing required parameter `session_id`"))?;
    let session_id = Uuid::parse_str(raw_id)
        .map_err(|e| anyhow::anyhow!("invalid `session_id` UUID: {e}"))?;

    if state
        .engine()
        .active_session()
        .await
        .is_some_and(|s| s.id == session_id)
    {
        anyhow::bail!("cannot delete active recording session {session_id}; stop it first");
    }

    let deleted = state.engine().storage().delete_session(session_id)?;
    Ok(tool_text_result(&json!({
        "session_id": session_id,
        "deleted": deleted,
    })))
}

// ---------------------------------------------------------------------------
// Resources (9 total)
// ---------------------------------------------------------------------------

async fn resource_definitions(state: &McpState) -> Vec<Value> {
    let latest_mime = match state.engine().get_live_frame().await {
        Some(frame) if !frame.mime_type.is_empty() => frame.mime_type,
        _ => state
            .engine()
            .extraction_config()
            .await
            .format
            .mime_type()
            .to_string(),
    };
    vec![
        json!({
            "uri": "frametray://status",
            "name": "Daemon Status",
            "description": "Live FrameTray daemon state, active session, FFmpeg capabilities, and VoxTray pairing status.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "frametray://frame/latest",
            "name": "Latest Live Frame",
            "description": "Most recently captured screenshot or live recording frame (base64 image blob matching the active frame's mimeType — WebP, JPEG, or PNG; returns JSON status if no frame is captured yet).",
            "mimeType": latest_mime
        }),
        json!({
            "uri": "frametray://live/stream",
            "name": "Live Stream Descriptor",
            "description": "Metadata for the active live stream endpoints (MJPEG/SSE/WS) and latest frame dHash.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "frametray://context/recent",
            "name": "Recent Context (Last 15 min)",
            "description": "Recent frames, bookmarks, and events recorded in the last 15 minutes.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "frametray://sessions",
            "name": "Sessions Index",
            "description": "List of recent recorded and extracted sessions.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "frametray://sessions/{id}/manifest",
            "name": "Session Manifest",
            "description": "Session metadata, frame index, and contact sheet manifest for a session UUID.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "frametray://sessions/{id}/frame/{n}",
            "name": "Session Frame",
            "description": "Single extracted frame image (1-based index n) safely resolved from session storage.",
            "mimeType": "image/webp"
        }),
        json!({
            "uri": "frametray://sessions/{id}/sheet/{n}",
            "name": "Session Contact Sheet",
            "description": "Tiled storyboard contact sheet image (1-based index n) safely resolved from session storage.",
            "mimeType": "image/jpeg"
        }),
        json!({
            "uri": "frametray://sessions/{id}/events",
            "name": "Session Events",
            "description": "Timestamped bookmarks and synced VoxTray transcript cues for a session UUID.",
            "mimeType": "application/json"
        }),
    ]
}

fn resource_templates() -> Vec<Value> {
    vec![
        json!({
            "uriTemplate": "frametray://sessions/{id}/manifest",
            "name": "Session Manifest",
            "mimeType": "application/json"
        }),
        json!({
            "uriTemplate": "frametray://sessions/{id}/frame/{n}",
            "name": "Session Frame",
            "mimeType": "image/webp"
        }),
        json!({
            "uriTemplate": "frametray://sessions/{id}/sheet/{n}",
            "name": "Session Contact Sheet",
            "mimeType": "image/jpeg"
        }),
        json!({
            "uriTemplate": "frametray://sessions/{id}/events",
            "name": "Session Events",
            "mimeType": "application/json"
        }),
    ]
}

async fn handle_resources_read(state: &McpState, id: Value, params: &Value) -> JsonRpcResponse {
    let uri = match params.get("uri").and_then(|v| v.as_str()) {
        Some(u) if !u.trim().is_empty() => u.trim(),
        _ => return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "missing required param `uri`"),
    };

    match read_resource(state, uri).await {
        Ok(contents) => JsonRpcResponse::ok(id, json!({ "contents": [contents] })),
        Err(ResourceError::NotFound(msg)) => JsonRpcResponse::err(id, ERR_RESOURCE_NOT_FOUND, msg),
        Err(ResourceError::Invalid(msg)) => JsonRpcResponse::err(id, ERR_INVALID_PARAMS, msg),
        Err(ResourceError::Internal(msg)) => JsonRpcResponse::err(id, ERR_INTERNAL, msg),
    }
}

enum ResourceError {
    NotFound(String),
    Invalid(String),
    Internal(String),
}

async fn read_resource(state: &McpState, uri: &str) -> std::result::Result<Value, ResourceError> {
    match uri {
        "frametray://status" => {
            let status = state
                .engine()
                .status()
                .await
                .map_err(|e| ResourceError::Internal(e.to_string()))?;
            Ok(json_resource(uri, &serde_json::to_value(status).unwrap_or(Value::Null)))
        }
        "frametray://frame/latest" => match state.engine().get_live_frame().await {
            Some(frame) if !frame.bytes.is_empty() => Ok(json!({
                "uri": uri,
                "mimeType": frame.mime_type,
                "blob": BASE64.encode(&frame.bytes)
            })),
            _ => Ok(json_resource(
                uri,
                &json!({ "available": false, "message": "no live frame captured yet" }),
            )),
        },
        "frametray://live/stream" => {
            let cfg = &state.engine().config().server;
            let base = format!("http://{}:{}", cfg.host, cfg.port);
            let latest = state.engine().get_live_frame().await.map(|f| {
                json!({
                    "session_id": f.session_id,
                    "index": f.index,
                    "timestamp_sec": f.timestamp_sec,
                    "width": f.width,
                    "height": f.height,
                    "dhash": f.dhash,
                    "mime_type": f.mime_type,
                    "captured_at": f.captured_at
                })
            });
            let active = state.engine().active_session().await;
            Ok(json_resource(
                uri,
                &json!({
                    "active_session_id": active.as_ref().map(|s| s.id),
                    "active_status": active.as_ref().map(|s| s.status),
                    "latest_frame": latest,
                    "endpoints": {
                        "mjpeg": format!("{base}/api/v1/stream/mjpeg"),
                        "sse": format!("{base}/api/v1/stream/sse"),
                        "ws": format!("ws://{}:{}/api/v1/stream/ws", cfg.host, cfg.port),
                        "mcp": format!("{base}/mcp")
                    }
                }),
            ))
        }
        "frametray://context/recent" => {
            let ctx = state
                .engine()
                .recent_context(15, 30)
                .await
                .map_err(|e| ResourceError::Internal(e.to_string()))?;
            Ok(json_resource(uri, &serde_json::to_value(ctx).unwrap_or(Value::Null)))
        }
        "frametray://sessions" => {
            let sessions = state
                .engine()
                .storage()
                .list_sessions(100)
                .map_err(|e| ResourceError::Internal(e.to_string()))?;
            Ok(json_resource(uri, &json!({ "sessions": sessions })))
        }
        _ => read_session_resource(state, uri).await,
    }
}

async fn read_session_resource(
    state: &McpState,
    uri: &str,
) -> std::result::Result<Value, ResourceError> {
    let rest = uri
        .strip_prefix("frametray://sessions/")
        .ok_or_else(|| ResourceError::NotFound(format!("unknown resource URI: {uri}")))?;

    let parts: Vec<&str> = rest.split('/').collect();
    if parts.is_empty() || parts.iter().any(|p| p.is_empty() || *p == "." || *p == "..") {
        return Err(ResourceError::Invalid(format!("invalid session resource URI: {uri}")));
    }

    let session_id = Uuid::parse_str(parts[0])
        .map_err(|_| ResourceError::Invalid(format!("invalid session UUID in URI: {uri}")))?;
    let storage = state.engine().storage();

    match parts.as_slice() {
        [_, "manifest"] => {
            let session = storage
                .get_session(session_id)
                .map_err(|e| ResourceError::Internal(e.to_string()))?
                .ok_or_else(|| ResourceError::NotFound(format!("session not found: {session_id}")))?;
            let frames = storage
                .list_frames(session_id)
                .map_err(|e| ResourceError::Internal(e.to_string()))?;
            let sheets = storage
                .list_sheets(session_id)
                .map_err(|e| ResourceError::Internal(e.to_string()))?;
            Ok(json_resource(
                uri,
                &json!({
                    "session": session,
                    "frames": frames,
                    "sheets": sheets
                }),
            ))
        }
        [_, "events"] => {
            let _session = storage
                .get_session(session_id)
                .map_err(|e| ResourceError::Internal(e.to_string()))?
                .ok_or_else(|| ResourceError::NotFound(format!("session not found: {session_id}")))?;
            let events = storage
                .list_events(session_id)
                .map_err(|e| ResourceError::Internal(e.to_string()))?;
            Ok(json_resource(uri, &json!({ "session_id": session_id, "events": events })))
        }
        [_, "frame", n_str] => {
            let index: usize = n_str
                .parse()
                .map_err(|_| ResourceError::Invalid(format!("invalid frame index: {n_str}")))?;
            let frames = storage
                .list_frames(session_id)
                .map_err(|e| ResourceError::Internal(e.to_string()))?;
            let frame = frames
                .into_iter()
                .find(|f| f.index == index)
                .ok_or_else(|| {
                    ResourceError::NotFound(format!(
                        "frame {index} not found in session {session_id}"
                    ))
                })?;
            let (bytes, mime) =
                read_safe_artifact(&storage.session_dir(session_id), "frames", &frame.file_path)
                    .await
                    .map_err(|e| ResourceError::NotFound(e.to_string()))?;
            Ok(json!({
                "uri": uri,
                "mimeType": mime,
                "blob": BASE64.encode(bytes)
            }))
        }
        [_, "sheet", n_str] => {
            let index: usize = n_str
                .parse()
                .map_err(|_| ResourceError::Invalid(format!("invalid sheet index: {n_str}")))?;
            let sheets = storage
                .list_sheets(session_id)
                .map_err(|e| ResourceError::Internal(e.to_string()))?;
            let sheet = sheets
                .into_iter()
                .find(|s| s.index == index)
                .ok_or_else(|| {
                    ResourceError::NotFound(format!(
                        "sheet {index} not found in session {session_id}"
                    ))
                })?;
            let (bytes, mime) =
                read_safe_artifact(&storage.session_dir(session_id), "sheets", &sheet.file_path)
                    .await
                    .map_err(|e| ResourceError::NotFound(e.to_string()))?;
            Ok(json!({
                "uri": uri,
                "mimeType": mime,
                "blob": BASE64.encode(bytes)
            }))
        }
        _ => Err(ResourceError::NotFound(format!("unknown resource URI: {uri}"))),
    }
}

fn json_resource(uri: &str, payload: &Value) -> Value {
    json!({
        "uri": uri,
        "mimeType": "application/json",
        "text": serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string())
    })
}

// ---------------------------------------------------------------------------
// Prompts (3 total)
// ---------------------------------------------------------------------------

fn prompt_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "summarize_meeting_visual",
            "description": "Summarize a recorded meeting by combining visual frames/contact sheets with synced VoxTray transcript cues.",
            "arguments": [
                { "name": "session_id", "description": "FrameTray session UUID", "required": true },
                { "name": "focus", "description": "Optional topic or decision area to focus on", "required": false }
            ]
        }),
        json!({
            "name": "debug_screen_recording",
            "description": "Analyze a screen recording chronologically to identify UI bugs, errors, regressions, and root causes.",
            "arguments": [
                { "name": "session_id", "description": "FrameTray session UUID", "required": true },
                { "name": "symptom", "description": "Optional bug symptom or timestamp hint", "required": false }
            ]
        }),
        json!({
            "name": "explain_current_screen",
            "description": "Capture or fetch the current live frame and explain what is visible on screen.",
            "arguments": [
                { "name": "question", "description": "Optional specific question about the screen", "required": false },
                { "name": "preset", "description": "Frame resolution preset: compact, balanced, or crisp", "required": false }
            ]
        }),
    ]
}

fn handle_prompts_get(id: Value, params: &Value) -> JsonRpcResponse {
    let name = match params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n,
        None => {
            return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "missing required param `name`")
        }
    };
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

    match name {
        "summarize_meeting_visual" => {
            let sid = args
                .get("session_id")
                .and_then(|v| v.as_str())
                .unwrap_or("<session_id>");
            let focus = args
                .get("focus")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(|f| format!(" Pay special attention to: {f}."))
                .unwrap_or_default();
            JsonRpcResponse::ok(
                id,
                json!({
                    "description": "Visual + transcript meeting summary workflow",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": format!(
                                "Call `frametray_get_meeting_bundle` with session_id `{sid}` and `inline_images: true` (and `frametray_get_session_frames` for any detailed slides). Produce a structured chronological summary correlating screen changes, bookmarks, and VoxTray transcript cues, plus decisions and action items.{focus}"
                            )
                        }
                    }]
                }),
            )
        }
        "debug_screen_recording" => {
            let sid = args
                .get("session_id")
                .and_then(|v| v.as_str())
                .unwrap_or("<session_id>");
            let symptom = args
                .get("symptom")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!(" Reported symptom: {s}."))
                .unwrap_or_default();
            JsonRpcResponse::ok(
                id,
                json!({
                    "description": "Step-by-step screen recording debugging workflow",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": format!(
                                "Inspect session `{sid}` using `frametray_get_meeting_bundle` and `frametray_get_session_frames` (bounded inline images). Trace the UI state transitions chronologically, pinpoint the first frame where unexpected behavior or errors appear, quote visible error text, and propose likely root causes and reproduction steps.{symptom}"
                            )
                        }
                    }]
                }),
            )
        }
        "explain_current_screen" => {
            let question = args
                .get("question")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Explain what is currently visible on screen and highlight anything notable or actionable.");
            let preset = args
                .get("preset")
                .and_then(|v| v.as_str())
                .unwrap_or("balanced");
            JsonRpcResponse::ok(
                id,
                json!({
                    "description": "Live screen inspection workflow",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": format!(
                                "Fetch the current screen via `frametray_get_live_frame` (or capture a fresh frame with `frametray_capture_screenshot` using preset `{preset}` if no live frame is available). Then answer: {question}"
                            )
                        }
                    }]
                }),
            )
        }
        unknown => JsonRpcResponse::err(id, ERR_INVALID_PARAMS, format!("unknown prompt: {unknown}")),
    }
}

// ---------------------------------------------------------------------------
// Safe filesystem & parsing helpers
// ---------------------------------------------------------------------------

fn safe_resolve_inside(session_dir: &Path, sub_dir: &str, candidate: &str) -> Result<PathBuf> {
    if candidate.is_empty() || candidate.contains('\0') {
        anyhow::bail!("invalid artifact path");
    }
    let base_dir = session_dir.join(sub_dir);
    let base_canon = base_dir
        .canonicalize()
        .with_context(|| format!("artifact directory unavailable: {}", base_dir.display()))?;

    let cand_path = Path::new(candidate);
    let resolved = if cand_path.is_absolute() {
        cand_path.to_path_buf()
    } else if candidate.starts_with(&format!("{sub_dir}/"))
        || candidate.starts_with(&format!("{sub_dir}\\"))
    {
        session_dir.join(cand_path)
    } else {
        base_dir.join(cand_path)
    };

    let resolved_canon = resolved
        .canonicalize()
        .context("artifact file not found")?;

    if !resolved_canon.starts_with(&base_canon) {
        anyhow::bail!("refusing to read path outside session {sub_dir}/ directory");
    }
    if !resolved_canon.is_file() {
        anyhow::bail!("artifact path is not a regular file");
    }
    Ok(resolved_canon)
}

async fn read_safe_artifact(
    session_dir: &Path,
    sub_dir: &str,
    candidate: &str,
) -> Result<(Vec<u8>, &'static str)> {
    let path = safe_resolve_inside(session_dir, sub_dir, candidate)?;
    let bytes = tokio::fs::read(&path)
        .await
        .context("failed to read artifact file")?;
    let mime = guess_image_mime(&path);
    Ok((bytes, mime))
}

fn guess_image_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    }
}

fn parse_required_uuid(args: &Value, key: &str) -> Result<Uuid> {
    let raw = args
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing required UUID argument `{key}`"))?;
    Uuid::parse_str(raw).with_context(|| format!("invalid UUID for `{key}`: {raw}"))
}

fn parse_session_status(raw: &str) -> Result<SessionStatus> {
    match raw {
        "recording" => Ok(SessionStatus::Recording),
        "paused" => Ok(SessionStatus::Paused),
        "processing" => Ok(SessionStatus::Processing),
        "completed" => Ok(SessionStatus::Completed),
        "failed" => Ok(SessionStatus::Failed),
        other => anyhow::bail!("invalid session status `{other}`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::SyntheticCaptureBackend;
    use crate::config::AppConfig;
    use crate::events::EventBus;
    use crate::models::FrameRecord;
    use crate::storage::Storage;
    use tempfile::TempDir;

    fn make_test_state() -> (TempDir, McpState) {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = AppConfig::default();
        cfg.storage.data_dir = Some(dir.path().to_path_buf());
        cfg.voxtray.enabled = false;
        let storage = Storage::open(dir.path()).expect("storage");
        let bus = EventBus::default();
        let backend = Arc::new(SyntheticCaptureBackend::default());
        let engine = FrameTrayEngine::new(cfg, storage, bus, backend);
        (dir, McpState::new(engine))
    }

    #[tokio::test]
    async fn initialize_returns_capabilities_and_protocol_version() {
        let (_dir, state) = make_test_state();
        let resp = dispatch_value(
            &state,
            Some("sess-1"),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {}
            }),
        )
        .await
        .expect("response");
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(resp["result"]["serverInfo"]["name"], "frametray");
        assert_eq!(resp["result"]["capabilities"]["resources"]["subscribe"], true);
    }

    #[tokio::test]
    async fn tools_list_exposes_all_15_tools() {
        let (_dir, state) = make_test_state();
        let resp = dispatch_value(
            &state,
            None,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        )
        .await
        .expect("response");
        let tools = resp["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 19);
        let names: HashSet<&str> = tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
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
            assert!(names.contains(expected), "missing tool {expected}");
        }
    }

    #[tokio::test]
    async fn resources_and_prompts_list_counts_match_contract() {
        let (_dir, state) = make_test_state();
        let res = dispatch_value(
            &state,
            None,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }),
        )
        .await
        .expect("resources response");
        assert_eq!(res["result"]["resources"].as_array().unwrap().len(), 9);

        let prompts = dispatch_value(
            &state,
            None,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "prompts/list" }),
        )
        .await
        .expect("prompts response");
        assert_eq!(prompts["result"]["prompts"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn dispatch_notification_returns_none() {
        let (_dir, state) = make_test_state();
        let resp = dispatch_value(
            &state,
            None,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;
        assert!(resp.is_none());
    }

    #[tokio::test]
    async fn get_live_frame_only_if_changed_skips_image_on_matching_hash() {
        let (_dir, state) = make_test_state();
        // Capture a real synthetic frame via FFmpeg lavfi.
        let cap = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "frametray_capture_screenshot",
                    "arguments": { "preset": "compact", "format": "jpeg" }
                }
            }),
        )
        .await
        .expect("capture response");
        assert_eq!(cap["result"]["isError"], false);
        let meta_text = cap["result"]["content"][1]["text"].as_str().unwrap();
        let meta: Value = serde_json::from_str(meta_text).unwrap();
        let dhash = meta["dhash"].as_str().unwrap().to_string();

        // Matching hash -> unchanged: true and NO image block.
        let same = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "frametray_get_live_frame",
                    "arguments": { "only_if_changed": true, "last_hash": dhash }
                }
            }),
        )
        .await
        .expect("live frame same");
        let same_blocks = same["result"]["content"].as_array().unwrap();
        assert_eq!(same_blocks.len(), 1);
        let same_json: Value = serde_json::from_str(same_blocks[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(same_json["unchanged"], true);
        assert_eq!(same_json["dhash"], dhash);

        // Different hash -> unchanged: false WITH image block.
        let diff = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "frametray_get_live_frame",
                    "arguments": { "only_if_changed": true, "last_hash": "0000000000000000" }
                }
            }),
        )
        .await
        .expect("live frame diff");
        let diff_blocks = diff["result"]["content"].as_array().unwrap();
        assert_eq!(diff_blocks.len(), 2);
        assert_eq!(diff_blocks[0]["type"], "image");
    }

    #[test]
    fn max_inline_bounds_to_20() {
        assert_eq!(resolve_max_inline(None), 6);
        assert_eq!(resolve_max_inline(Some(0)), 0);
        assert_eq!(resolve_max_inline(Some(12)), 12);
        assert_eq!(resolve_max_inline(Some(20)), 20);
        assert_eq!(resolve_max_inline(Some(99)), 20);
    }

    #[test]
    fn safe_resolve_inside_blocks_traversal() {
        let dir = TempDir::new().unwrap();
        let session_dir = dir.path().join("session-1");
        let frames_dir = session_dir.join("frames");
        std::fs::create_dir_all(&frames_dir).unwrap();
        let good = frames_dir.join("00001.jpg");
        std::fs::write(&good, b"jpg").unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, b"nope").unwrap();

        assert!(safe_resolve_inside(&session_dir, "frames", "00001.jpg").is_ok());
        assert!(safe_resolve_inside(&session_dir, "frames", "frames/00001.jpg").is_ok());
        assert!(safe_resolve_inside(&session_dir, "frames", &good.to_string_lossy()).is_ok());
        assert!(safe_resolve_inside(&session_dir, "frames", "../../secret.txt").is_err());
        assert!(safe_resolve_inside(&session_dir, "frames", &secret.to_string_lossy()).is_err());
    }

    #[tokio::test]
    async fn resource_read_rejects_traversal_and_enforces_safe_storage_lookup() {
        let (_dir, state) = make_test_state();
        let bad = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "resources/read",
                "params": { "uri": "frametray://sessions/../../etc/passwd/frame/1" }
            }),
        )
        .await
        .unwrap();
        assert!(bad.get("error").is_some());

        // Seed a session whose frame row points outside its session frames/ dir.
        let outside = _dir.path().join("outside.jpg");
        std::fs::write(&outside, b"secret").unwrap();
        let sid = Uuid::new_v4();
        let storage = state.engine().storage();
        storage.ensure_session_dirs(sid).unwrap();
        let session = crate::models::Session {
            id: sid,
            title: "traversal-test".to_string(),
            status: SessionStatus::Completed,
            tags: vec![],
            target: CaptureTarget::PrimaryDisplay,
            created_at: Utc::now(),
            ended_at: Some(Utc::now()),
            duration_sec: Some(1.0),
            video_path: None,
            frame_count: 1,
            sheet_count: 0,
            voxtray_session_id: None,
            extraction: ExtractionOptions::default(),
        };
        storage.upsert_session(&session).unwrap();
        storage
            .insert_frames(&[FrameRecord {
                id: Uuid::new_v4(),
                session_id: sid,
                index: 1,
                timestamp_sec: 0.0,
                file_path: outside.to_string_lossy().to_string(),
                width: 10,
                height: 10,
                dhash: "0000000000000000".to_string(),
                diff_score: 0.0,
                reason: "manual".to_string(),
                created_at: Utc::now(),
            }])
            .unwrap();

        let escaped = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "resources/read",
                "params": { "uri": format!("frametray://sessions/{sid}/frame/1") }
            }),
        )
        .await
        .unwrap();
        assert!(escaped.get("error").is_some());
    }

    #[test]
    fn sign_hmac_sha256_matches_known_vector() {
        let sig = sign_hmac_sha256("secret", b"hello");
        assert_eq!(
            sig,
            "sha256=88aab3ede8d3adf94d26ab90d3bafd4a2083070c3bcce9c014ee04a443847c0b"
        );
    }

    #[test]
    fn event_resource_uris_maps_daemon_events() {
        let sid = Uuid::new_v4();
        let uris = event_resource_uris(&DaemonEvent::FrameCaptured {
            session_id: Some(sid),
            index: 1,
            timestamp_sec: 0.0,
            file_path: "x".to_string(),
            dhash: "0000000000000000".to_string(),
            diff_score: 1.0,
            reason: "manual".to_string(),
        });
        assert!(uris.contains(&"frametray://frame/latest".to_string()));
        assert!(uris.contains(&"frametray://live/stream".to_string()));
        assert!(uris.contains(&format!("frametray://sessions/{sid}/manifest")));
    }

    #[tokio::test]
    async fn prompts_get_returns_messages_for_all_three_prompts() {
        let (_dir, state) = make_test_state();
        for name in [
            "summarize_meeting_visual",
            "debug_screen_recording",
            "explain_current_screen",
        ] {
            let resp = dispatch_value(
                &state,
                None,
                json!({
                    "jsonrpc": "2.0",
                    "id": 30,
                    "method": "prompts/get",
                    "params": { "name": name, "arguments": { "session_id": "abc" } }
                }),
            )
            .await
            .unwrap();
            assert!(resp["result"]["messages"].as_array().is_some_and(|m| !m.is_empty()));
        }
    }

    #[tokio::test]
    async fn manage_webhooks_create_rejects_empty_host_and_bad_scheme() {
        let (_dir, state) = make_test_state();
        for bad_url in [
            "",
            "http://",
            "https://",
            "http:///path",
            "http://:8080",
            "ftp://example.com/hook",
        ] {
            let resp = dispatch_value(
                &state,
                None,
                json!({
                    "jsonrpc": "2.0",
                    "id": 40,
                    "method": "tools/call",
                    "params": {
                        "name": "frametray_manage_webhooks",
                        "arguments": { "action": "create", "url": bad_url }
                    }
                }),
            )
            .await
            .unwrap();
            assert_eq!(
                resp["result"]["isError"], true,
                "expected webhook url `{bad_url}` to be rejected"
            );
        }

        let ok_resp = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 41,
                "method": "tools/call",
                "params": {
                    "name": "frametray_manage_webhooks",
                    "arguments": {
                        "action": "create",
                        "url": "https://example.com/hook",
                        "secret": "top-secret"
                    }
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(ok_resp["result"]["isError"], false);
        let text = ok_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("top-secret"));
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["secret_configured"], true);
    }

    #[tokio::test]
    async fn stdio_bridge_forwards_compact_json_bytes_directly() {
        let mut out = Vec::new();
        // Compact JSON with intentional key ordering/whitespace that DOM round-trip would alter.
        let raw = br#"  {"z":1,"a":"hello","nested":[1,2,3]}  "#;
        assert!(forward_bridge_json_bytes(&mut out, raw).await.unwrap());
        assert_eq!(out, b"{\"z\":1,\"a\":\"hello\",\"nested\":[1,2,3]}\n");

        // Multi-line JSON falls back to compact single-line NDJSON.
        let mut out2 = Vec::new();
        let pretty = b"{\n  \"jsonrpc\": \"2.0\",\n  \"id\": 1\n}\n";
        assert!(forward_bridge_json_bytes(&mut out2, pretty).await.unwrap());
        assert!(!out2[..out2.len() - 1].contains(&b'\n'));
        assert_eq!(out2.last(), Some(&b'\n'));

        // Non-JSON payload returns Ok(false) without writing bytes.
        let mut out3 = Vec::new();
        assert!(!forward_bridge_json_bytes(&mut out3, b"<html>502 Bad Gateway</html>").await.unwrap());
        assert!(out3.is_empty());
    }

    #[tokio::test]
    async fn frame_latest_resource_reports_accurate_mime_type() {
        let (_dir, state) = make_test_state();

        // Idle default format is WebP -> should report image/webp (not hardcoded image/jpeg).
        let list_idle = dispatch_value(
            &state,
            None,
            json!({ "jsonrpc": "2.0", "id": 50, "method": "resources/list", "params": {} }),
        )
        .await
        .unwrap();
        let latest_idle = list_idle["result"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["uri"] == "frametray://frame/latest")
            .unwrap();
        assert_eq!(latest_idle["mimeType"], "image/webp");

        // After capturing a PNG screenshot, frametray://frame/latest reports image/png.
        let cap = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 51,
                "method": "tools/call",
                "params": {
                    "name": "frametray_capture_screenshot",
                    "arguments": { "format": "png", "profile": "overview" }
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(cap["result"]["isError"], false);

        let list_after = dispatch_value(
            &state,
            None,
            json!({ "jsonrpc": "2.0", "id": 52, "method": "resources/list", "params": {} }),
        )
        .await
        .unwrap();
        let latest_after = list_after["result"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["uri"] == "frametray://frame/latest")
            .unwrap();
        assert_eq!(latest_after["mimeType"], "image/png");
    }

    #[tokio::test]
    async fn capture_screenshot_supports_lazy_multiregion_unchanged_and_live_hamming() {
        let (_dir, state) = make_test_state();

        // 1. Lazy metadata-only capture (include_image: false).
        let lazy_resp = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 60,
                "method": "tools/call",
                "params": {
                    "name": "frametray_capture_screenshot",
                    "arguments": { "profile": "standard", "include_image": false }
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(lazy_resp["result"]["isError"], false);
        let lazy_content = lazy_resp["result"]["content"].as_array().unwrap();
        assert_eq!(lazy_content.len(), 1);
        assert_eq!(lazy_content[0]["type"], "text");
        let lazy_meta: Value =
            serde_json::from_str(lazy_content[0]["text"].as_str().unwrap()).unwrap();
        let capture_id = lazy_meta["capture_id"].as_str().unwrap().to_string();
        assert!(!lazy_meta["dhash"].as_str().unwrap().is_empty());
        assert_eq!(lazy_meta["unchanged"], false);

        // 2. Multi-region extraction from cached source_capture_id.
        let multi_resp = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 61,
                "method": "tools/call",
                "params": {
                    "name": "frametray_capture_screenshot",
                    "arguments": {
                        "source_capture_id": capture_id,
                        "format": "png",
                        "regions": [
                            { "label": "top_left", "rect": { "x": 0, "y": 0, "width": 160, "height": 90 } },
                            { "label": "center", "rect": { "x": 80, "y": 40, "width": 160, "height": 90 } }
                        ]
                    }
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(multi_resp["result"]["isError"], false);
        let multi_content = multi_resp["result"]["content"].as_array().unwrap();
        // 2 region image blocks + 1 text metadata block.
        assert_eq!(multi_content.len(), 3);
        assert_eq!(multi_content[0]["type"], "image");
        assert_eq!(multi_content[1]["type"], "image");
        assert_eq!(multi_content[2]["type"], "text");
        let multi_meta: Value =
            serde_json::from_str(multi_content[2]["text"].as_str().unwrap()).unwrap();
        assert_eq!(multi_meta["from_cache"], true);
        assert_eq!(multi_meta["regions"].as_array().unwrap().len(), 2);
        assert_eq!(multi_meta["regions"][0]["label"], "top_left");
        assert_eq!(multi_meta["regions"][1]["label"], "center");

        // 3. Normal capture populates latest_frame, and only_if_changed with same hash returns unchanged=true.
        let full_resp = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 62,
                "method": "tools/call",
                "params": {
                    "name": "frametray_capture_screenshot",
                    "arguments": { "profile": "standard" }
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(full_resp["result"]["isError"], false);
        let full_content = full_resp["result"]["content"].as_array().unwrap();
        assert_eq!(full_content.len(), 2);
        let full_meta: Value =
            serde_json::from_str(full_content[1]["text"].as_str().unwrap()).unwrap();
        let live_dhash = full_meta["dhash"].as_str().unwrap().to_string();

        let unchanged_shot = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 63,
                "method": "tools/call",
                "params": {
                    "name": "frametray_capture_screenshot",
                    "arguments": {
                        "only_if_changed": true,
                        "last_hash": live_dhash,
                        "max_hamming": 6
                    }
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(unchanged_shot["result"]["isError"], false);
        let uc_content = unchanged_shot["result"]["content"].as_array().unwrap();
        assert_eq!(uc_content.len(), 1);
        let uc_meta: Value =
            serde_json::from_str(uc_content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(uc_meta["unchanged"], true);

        // 4. Get live frame with max_hamming tolerance (flip 1 bit of dhash -> still unchanged).
        let hash_val = crate::ffmpeg::dedup::parse_dhash(&live_dhash).unwrap();
        let one_bit_off = crate::ffmpeg::dedup::format_dhash(hash_val ^ 1);
        let live_unchanged = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 64,
                "method": "tools/call",
                "params": {
                    "name": "frametray_get_live_frame",
                    "arguments": {
                        "only_if_changed": true,
                        "last_hash": one_bit_off,
                        "max_hamming": 2
                    }
                }
            }),
        )
        .await
        .unwrap();
        let live_meta: Value = serde_json::from_str(
            live_unchanged["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(live_meta["unchanged"], true);

        // 5. Get live frame with crop + format variant derivation.
        let live_crop = dispatch_value(
            &state,
            None,
            json!({
                "jsonrpc": "2.0",
                "id": 65,
                "method": "tools/call",
                "params": {
                    "name": "frametray_get_live_frame",
                    "arguments": {
                        "crop": { "x": 10, "y": 10, "width": 120, "height": 80 },
                        "format": "jpeg"
                    }
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(live_crop["result"]["isError"], false);
        let lc_content = live_crop["result"]["content"].as_array().unwrap();
        assert_eq!(lc_content.len(), 2);
        assert_eq!(lc_content[0]["mimeType"], "image/jpeg");
        let lc_meta: Value =
            serde_json::from_str(lc_content[1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(lc_meta["width"], 120);
        assert_eq!(lc_meta["height"], 80);
        assert!(lc_meta["transform"].is_object());
    }
}
