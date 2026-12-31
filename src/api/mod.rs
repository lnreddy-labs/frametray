pub mod routes;
pub mod stream;
pub mod webhooks;

use anyhow::Result;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use tower_http::trace::TraceLayer;
use tracing::info;

use crate::api::webhooks::WebhookDispatcher;
use crate::engine::FrameTrayEngine;

/// Shared state passed to REST and streaming route handlers.
#[derive(Clone)]
pub struct ApiState {
    pub engine: FrameTrayEngine,
    pub webhooks: WebhookDispatcher,
}

/// Build the FrameTray HTTP/WS/SSE/MJPEG router without mounting MCP routes.
pub fn build_router(engine: FrameTrayEngine, webhooks: WebhookDispatcher) -> Router {
    build_router_with_mcp(engine, webhooks, None)
}

/// Build the FrameTray router, optionally merging an MCP router (e.g. `crate::mcp::mcp_router`).
pub fn build_router_with_mcp(
    engine: FrameTrayEngine,
    webhooks: WebhookDispatcher,
    mcp_router: Option<Router>,
) -> Router {
    let state = ApiState { engine, webhooks };

    let api_router = Router::new()
        // Health & status
        .route("/api/v1/health", get(routes::health))
        .route("/api/v1/status", get(routes::status))
        .route("/api/v1/targets", get(routes::list_targets))
        .route("/api/v1/config", get(routes::get_config))
        .route(
            "/api/v1/config/extraction",
            get(routes::get_extraction_config).patch(routes::patch_extraction_config),
        )
        .route("/api/v1/voxtray/status", get(routes::voxtray_status))
        // Capture & recording
        .route("/api/v1/capture", post(routes::capture))
        .route("/api/v1/recording/start", post(routes::recording_start))
        .route("/api/v1/recording/stop", post(routes::recording_stop))
        .route("/api/v1/recording/pause", post(routes::recording_pause))
        .route("/api/v1/recording/resume", post(routes::recording_resume))
        .route("/api/v1/recording/toggle", post(routes::recording_toggle))
        .route("/api/v1/buffer/save", post(routes::buffer_save))
        .route(
            "/api/v1/extract",
            post(routes::extract_video).layer(DefaultBodyLimit::max(512 * 1024 * 1024)),
        )
        // Sessions & search
        .route("/api/v1/sessions", get(routes::list_sessions))
        .route("/api/v1/sessions/current", get(routes::current_session))
        .route(
            "/api/v1/sessions/{id}",
            get(routes::get_session)
                .patch(routes::patch_session)
                .delete(routes::delete_session),
        )
        .route(
            "/api/v1/sessions/{id}/frames",
            get(routes::list_session_frames),
        )
        .route(
            "/api/v1/sessions/{id}/frames/{file}",
            get(routes::get_session_frame_file),
        )
        .route(
            "/api/v1/sessions/{id}/sheets/{file}",
            get(routes::get_session_sheet_file),
        )
        .route(
            "/api/v1/sessions/{id}/bookmarks",
            post(routes::add_bookmark),
        )
        .route(
            "/api/v1/sessions/{id}/bundle",
            get(routes::get_session_bundle),
        )
        .route("/api/v1/context/recent", get(routes::recent_context))
        .route("/api/v1/search", get(routes::search))
        // Webhooks
        .route(
            "/api/v1/webhooks",
            get(routes::list_webhooks).post(routes::create_webhook),
        )
        .route(
            "/api/v1/webhooks/deliveries",
            get(routes::list_webhook_deliveries),
        )
        .route("/api/v1/webhooks/{id}", delete(routes::delete_webhook))
        .route("/api/v1/webhooks/{id}/test", post(routes::test_webhook))
        // Real-time streams
        .route("/api/v1/stream/sse", get(stream::sse_stream))
        .route("/api/v1/stream/ws", get(stream::ws_stream))
        .route("/api/v1/stream/mjpeg", get(stream::mjpeg_stream))
        .with_state(state.clone());

    let mut router = api_router;
    if let Some(mcp) = mcp_router {
        router = router.merge(mcp);
    }

    router
        .layer(middleware::from_fn_with_state(state, auth_middleware))
        .layer(middleware::from_fn(origin_guard_middleware))
        .layer(TraceLayer::new_for_http())
}

/// Bind and serve the FrameTray REST, streaming, webhook, and MCP HTTP server.
pub async fn serve(engine: FrameTrayEngine) -> Result<()> {
    let host = engine.config().server.host.clone();
    let port = engine.config().server.port;
    let addr = format!("{host}:{port}");

    let webhooks = WebhookDispatcher::new(engine.storage().clone());
    let webhook_task = webhooks.spawn_listener(engine.bus().clone());
    let mcp_router = Some(crate::mcp::mcp_router(engine.clone()));
    let app = build_router_with_mcp(engine, webhooks, mcp_router);

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!(address = %addr, "FrameTray HTTP/MCP server listening");

    let serve_result = axum::serve(listener, app).await;
    webhook_task.abort();
    serve_result?;
    Ok(())
}

/// Reject cross-origin requests carrying a non-loopback `Origin` header (403 Forbidden).
async fn origin_guard_middleware(req: Request, next: Next) -> Response {
    if let Some(origin_val) = req.headers().get(header::ORIGIN) {
        let allowed = origin_val
            .to_str()
            .map(is_loopback_origin)
            .unwrap_or(false);
        if !allowed {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "forbidden origin" })),
            )
                .into_response();
        }
    }
    next.run(req).await
}

/// Enforce optional Bearer token authentication on all routes except `/api/v1/health`.
async fn auth_middleware(State(state): State<ApiState>, req: Request, next: Next) -> Response {
    let expected = state
        .engine
        .config()
        .server
        .auth_token
        .as_deref()
        .filter(|t| !t.is_empty());

    let Some(expected) = expected else {
        return next.run(req).await;
    };

    if req.uri().path() == "/api/v1/health" {
        return next.run(req).await;
    }

    let provided_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(extract_bearer_token);

    let provided_query = req
        .uri()
        .query()
        .and_then(|q| extract_query_param(q, "token"));

    let authorized = provided_header
        .map(|tok| constant_time_eq(tok.as_bytes(), expected.as_bytes()))
        .unwrap_or(false)
        || provided_query
            .as_deref()
            .map(|tok| constant_time_eq(tok.as_bytes(), expected.as_bytes()))
            .unwrap_or(false);

    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "unauthorized" })),
        )
            .into_response();
    }

    next.run(req).await
}

/// Return true if `origin` is empty or an exact HTTP loopback origin with optional port.
pub fn is_loopback_origin(origin: &str) -> bool {
    let trimmed = origin.trim();
    if trimmed.is_empty() {
        return true;
    }

    for base in ["http://localhost", "http://127.0.0.1", "http://[::1]"] {
        if trimmed == base {
            return true;
        }
        if let Some(rest) = trimmed.strip_prefix(base) {
            if let Some(port_str) = rest.strip_prefix(':') {
                if !port_str.is_empty() && port_str.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(port) = port_str.parse::<u32>() {
                        return (1..=65535).contains(&port);
                    }
                }
            }
        }
    }
    false
}

/// Constant-time byte slice equality check.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_bearer_token(header_val: &str) -> Option<&str> {
    if header_val.len() < 7 {
        return None;
    }
    let (scheme, rest) = header_val.split_at(7);
    if scheme.eq_ignore_ascii_case("bearer ") {
        Some(rest.trim())
    } else {
        None
    }
}

fn extract_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let mut iter = pair.splitn(2, '=');
        let k = iter.next()?;
        if k == key {
            let v = iter.next().unwrap_or("");
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_origin_validation() {
        assert!(is_loopback_origin(""));
        assert!(is_loopback_origin("http://localhost"));
        assert!(is_loopback_origin("http://localhost:3000"));
        assert!(is_loopback_origin("http://127.0.0.1:4830"));
        assert!(is_loopback_origin("http://[::1]"));
        assert!(is_loopback_origin("http://[::1]:5173"));

        assert!(!is_loopback_origin("https://evil.com"));
        assert!(!is_loopback_origin("http://localhost.evil.com"));
        assert!(!is_loopback_origin("http://127.0.0.1.evil.com:4830"));
        assert!(!is_loopback_origin("http://127.0.0.1@evil.com"));
        assert!(!is_loopback_origin("http://localhost:4830/path"));
        assert!(!is_loopback_origin("http://localhost:99999"));
        assert!(!is_loopback_origin("http://localhost:0"));
        assert!(!is_loopback_origin("null"));
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreu"));
        assert!(!constant_time_eq(b"secret", b"short"));
    }

    #[test]
    fn bearer_and_query_extraction() {
        assert_eq!(extract_bearer_token("Bearer abc123"), Some("abc123"));
        assert_eq!(extract_bearer_token("bearer abc123"), Some("abc123"));
        assert_eq!(extract_bearer_token("Basic abc123"), None);
        assert_eq!(
            extract_query_param("foo=bar&token=my%20tok", "token").as_deref(),
            Some("my tok")
        );
        assert_eq!(extract_query_param("foo=bar", "token"), None);
    }
}
