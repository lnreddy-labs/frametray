use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::Response;
use chrono::Utc;
use futures_util::stream::{self, Stream};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::convert::Infallible;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio_stream::wrappers::BroadcastStream;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::api::webhooks::daemon_event_name;
use crate::api::ApiState;
use crate::engine::FrameTrayEngine;
use crate::models::DaemonEvent;

/// `GET /api/v1/stream/sse` — Server-Sent Events stream of JSON `DaemonEvent` payloads.
pub async fn sse_stream(
    State(state): State<ApiState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.engine.bus().subscribe();
    let event_stream = BroadcastStream::new(rx).filter_map(|item| async move {
        match item {
            Ok(event) => {
                let name = daemon_event_name(&event);
                match serde_json::to_string(&event) {
                    Ok(json) => Some(Ok(Event::default().event(name).data(json))),
                    Err(err) => {
                        warn!(error = %err, "failed to serialize SSE DaemonEvent");
                        None
                    }
                }
            }
            Err(_) => None,
        }
    });

    Sse::new(event_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

/// `GET /api/v1/stream/ws` — Bidirectional WebSocket emitting `DaemonEvent` and handling JSON commands.
pub async fn ws_stream(ws: WebSocketUpgrade, State(state): State<ApiState>) -> Response {
    ws.on_upgrade(move |socket| handle_ws(socket, state.engine))
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum WsCommand {
    Ping,
    Pause,
    Resume,
    Bookmark {
        #[serde(default)]
        session_id: Option<Uuid>,
        #[serde(default)]
        timestamp_sec: Option<f64>,
        text: String,
    },
}

async fn handle_ws(socket: WebSocket, engine: FrameTrayEngine) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = engine.bus().subscribe();

    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(event) => {
                        match serde_json::to_string(&event) {
                            Ok(json) => {
                                if sender.send(Message::Text(json.into())).await.is_err() {
                                    break;
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "failed to serialize WS DaemonEvent");
                            }
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        debug!(skipped, "WS client lagged behind event bus");
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let reply = process_ws_command(&engine, &text).await;
                        if let Ok(json) = serde_json::to_string(&reply) {
                            if sender.send(Message::Text(json.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if sender.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        debug!(error = %err, "WS receive error");
                        break;
                    }
                }
            }
        }
    }
}

async fn process_ws_command(engine: &FrameTrayEngine, raw: &str) -> serde_json::Value {
    let cmd = match serde_json::from_str::<WsCommand>(raw) {
        Ok(c) => c,
        Err(err) => {
            return serde_json::json!({
                "type": "error",
                "error": format!("invalid command: {err}")
            });
        }
    };

    match cmd {
        WsCommand::Ping => serde_json::json!({
            "type": "pong",
            "timestamp": Utc::now().to_rfc3339()
        }),
        WsCommand::Pause => match engine.pause_recording().await {
            Ok(session) => serde_json::json!({
                "type": "ack",
                "cmd": "pause",
                "ok": true,
                "session_id": session.id,
                "status": session.status
            }),
            Err(err) => serde_json::json!({
                "type": "ack",
                "cmd": "pause",
                "ok": false,
                "error": err.to_string()
            }),
        },
        WsCommand::Resume => match engine.resume_recording().await {
            Ok(session) => serde_json::json!({
                "type": "ack",
                "cmd": "resume",
                "ok": true,
                "session_id": session.id,
                "status": session.status
            }),
            Err(err) => serde_json::json!({
                "type": "ack",
                "cmd": "resume",
                "ok": false,
                "error": err.to_string()
            }),
        },
        WsCommand::Bookmark {
            session_id,
            timestamp_sec,
            text,
        } => {
            let sid = match session_id {
                Some(id) => Some(id),
                None => engine.active_session().await.map(|s| s.id),
            };
            let Some(sid) = sid else {
                return serde_json::json!({
                    "type": "ack",
                    "cmd": "bookmark",
                    "ok": false,
                    "error": "no active session and session_id not provided"
                });
            };
            match engine.annotate_session(sid, timestamp_sec, text).await {
                Ok(event) => serde_json::json!({
                    "type": "ack",
                    "cmd": "bookmark",
                    "ok": true,
                    "event": event
                }),
                Err(err) => serde_json::json!({
                    "type": "ack",
                    "cmd": "bookmark",
                    "ok": false,
                    "error": err.to_string()
                }),
            }
        }
    }
}

/// Return pre-encoded shared JPEG bytes for the latest live frame with zero per-client
/// decoding/transcoding, offloading fallback transcoding to `tokio::task::spawn_blocking`
/// only when `jpeg_bytes` is `None`.
async fn resolve_live_jpeg(engine: &FrameTrayEngine) -> Option<Arc<[u8]>> {
    if let Some(jpeg) = engine.get_live_frame_jpeg().await {
        return Some(jpeg);
    }
    let frame = engine.get_live_frame().await?;
    if let Some(jpeg) = frame.jpeg_bytes {
        return Some(jpeg);
    }
    let bytes = Arc::clone(&frame.bytes);
    let mime = frame.mime_type;
    tokio::task::spawn_blocking(move || ensure_jpeg_bytes(&bytes, &mime).map(Arc::<[u8]>::from))
        .await
        .ok()
        .flatten()
}

/// `GET /api/v1/stream/mjpeg` — `multipart/x-mixed-replace; boundary=frame` live JPEG stream.
pub async fn mjpeg_stream(State(state): State<ApiState>) -> Response {
    let engine = state.engine;
    let initial = resolve_live_jpeg(&engine).await;
    let rx = engine.bus().subscribe();

    struct MjpegState {
        engine: FrameTrayEngine,
        rx: tokio::sync::broadcast::Receiver<DaemonEvent>,
        pending: Option<Arc<[u8]>>,
    }

    let body_stream = stream::unfold(
        MjpegState {
            engine,
            rx,
            pending: initial,
        },
        |mut st| async move {
            if let Some(jpeg) = st.pending.take() {
                return Some((Ok::<Bytes, Infallible>(format_mjpeg_part(&jpeg)), st));
            }

            loop {
                match st.rx.recv().await {
                    Ok(DaemonEvent::FrameCaptured { .. }) => {
                        if let Some(jpeg) = resolve_live_jpeg(&st.engine).await {
                            return Some((Ok(format_mjpeg_part(&jpeg)), st));
                        }
                    }
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => {
                        if let Some(jpeg) = resolve_live_jpeg(&st.engine).await {
                            return Some((Ok(format_mjpeg_part(&jpeg)), st));
                        }
                    }
                    Err(RecvError::Closed) => return None,
                }
            }
        },
    );

    let mut resp = Response::new(Body::from_stream(body_stream));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("multipart/x-mixed-replace; boundary=frame"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate"),
    );
    resp.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

/// Wrap raw JPEG bytes in an MJPEG multipart boundary chunk.
pub(crate) fn format_mjpeg_part(jpeg: &[u8]) -> Bytes {
    let header = format!(
        "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
        jpeg.len()
    );
    let mut buf = Vec::with_capacity(header.len() + jpeg.len() + 2);
    buf.extend_from_slice(header.as_bytes());
    buf.extend_from_slice(jpeg);
    buf.extend_from_slice(b"\r\n");
    Bytes::from(buf)
}

/// Return JPEG bytes directly if already JPEG, otherwise transcode PNG/WebP to JPEG.
pub(crate) fn ensure_jpeg_bytes(bytes: &[u8], mime_type: &str) -> Option<Vec<u8>> {
    if bytes.is_empty() {
        return None;
    }
    let is_jpeg_magic = bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF;
    if mime_type.eq_ignore_ascii_case("image/jpeg") || is_jpeg_magic {
        return Some(bytes.to_vec());
    }

    let img = image::load_from_memory(bytes).ok()?;
    let rgb = img.to_rgb8();
    let mut out = Cursor::new(Vec::new());
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80);
    encoder.encode_image(&rgb).ok()?;
    Some(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_jpeg_transcodes_png_to_jpeg() {
        let img = image::RgbImage::from_fn(4, 4, |x, y| {
            image::Rgb([(x * 60) as u8, (y * 60) as u8, 128])
        });
        let mut png_bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut png_bytes, image::ImageFormat::Png)
            .unwrap();

        let jpg = ensure_jpeg_bytes(&png_bytes.into_inner(), "image/png").unwrap();
        assert!(jpg.len() > 3);
        assert_eq!(&jpg[..3], &[0xFF, 0xD8, 0xFF]);

        let part = format_mjpeg_part(&jpg);
        assert!(part.starts_with(b"--frame\r\nContent-Type: image/jpeg\r\n"));
        assert!(part.ends_with(b"\r\n"));
    }

    #[test]
    fn ensure_jpeg_passes_through_jpeg() {
        let fake_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let out = ensure_jpeg_bytes(&fake_jpeg, "image/jpeg").unwrap();
        assert_eq!(out, fake_jpeg);
    }
}
