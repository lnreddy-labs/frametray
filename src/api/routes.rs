use axum::body::Bytes;
use axum::extract::{FromRequest, Multipart, Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path as FsPath, PathBuf};
use tokio::io::AsyncWriteExt;
use tracing::warn;
use uuid::Uuid;

use crate::api::webhooks::{is_valid_webhook_url, WebhookDelivery};
use crate::api::ApiState;
use crate::engine::{CaptureScreenshotRequest, ExtractionConfigPatch, StartRecordingRequest};
use crate::models::{
    CaptureTarget, ExtractionOptions, FrameFormat, FramePreset, ImageProfile, RegionCropRequest,
    RegionRect, SessionStatus, TransformMetadata, WebhookRecord,
};

/// Structured JSON error response for REST endpoints.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, msg)
    }

    pub fn internal(err: anyhow::Error) -> Self {
        warn!(error = %err, "API handler error");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({ "error": self.message })),
        )
            .into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        let msg = err.to_string();
        let lower = msg.to_lowercase();
        if lower.contains("not found") {
            Self::not_found(msg)
        } else {
            Self::internal(err)
        }
    }
}

/// Strictly resolve a single filename inside `base_dir`, preventing path traversal.
pub fn resolve_safe_session_file(base_dir: &FsPath, filename: &str) -> Result<PathBuf, ApiError> {
    if filename.is_empty()
        || filename == "."
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains('\0')
        || filename.contains("..")
    {
        return Err(ApiError::bad_request("invalid filename"));
    }

    let mut comps = FsPath::new(filename).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => return Err(ApiError::bad_request("invalid filename")),
    }

    let canonical_base = base_dir
        .canonicalize()
        .map_err(|_| ApiError::not_found("file not found"))?;
    let candidate = canonical_base.join(filename);
    let canonical_file = candidate
        .canonicalize()
        .map_err(|_| ApiError::not_found("file not found"))?;

    if !canonical_file.starts_with(&canonical_base) {
        return Err(ApiError::bad_request("path traversal denied"));
    }
    if !canonical_file.is_file() {
        return Err(ApiError::not_found("file not found"));
    }

    Ok(canonical_file)
}

fn content_type_for_path(path: &FsPath) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("png") => "image/png",
        Some("json") => "application/json",
        Some("mkv") => "video/x-matroska",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        _ => "application/octet-stream",
    }
}

fn sanitize_video_extension(filename: Option<&str>) -> String {
    let ext = filename
        .and_then(|name| FsPath::new(name).extension())
        .and_then(|e| e.to_str())
        .map(|s| {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(8)
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if ext.is_empty() {
        "mp4".to_string()
    } else {
        ext
    }
}

fn redact_webhook(mut hook: WebhookRecord) -> WebhookRecord {
    hook.secret = hook
        .secret
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|_| "[redacted]".to_string());
    hook
}

/// Sanitize a user search string into a safe FTS5 query by quoting each alphanumeric token.
pub fn sanitize_fts_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(|t| t.replace('"', ""))
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{t}\""))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

// ---------------------------------------------------------------------------
// Health / Status / Targets / Config / VoxTray
// ---------------------------------------------------------------------------

pub async fn health() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "ok",
        "service": "frametray",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

pub async fn status(State(state): State<ApiState>) -> Result<impl IntoResponse, ApiError> {
    let st = state.engine.status().await?;
    Ok(Json(st))
}

pub async fn list_targets(State(state): State<ApiState>) -> Result<impl IntoResponse, ApiError> {
    let targets = state.engine.list_targets().await?;
    Ok(Json(targets))
}

pub async fn get_config(State(state): State<ApiState>) -> impl IntoResponse {
    let mut cfg = state.engine.config().clone();
    cfg.extraction = state.engine.extraction_config().await;
    cfg.server.auth_token = cfg
        .server
        .auth_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|_| "[redacted]".to_string());
    cfg.voxtray.api_key = cfg
        .voxtray
        .api_key
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|_| "[redacted]".to_string());
    Json(cfg)
}

pub async fn get_extraction_config(State(state): State<ApiState>) -> impl IntoResponse {
    Json(state.engine.extraction_config().await)
}

pub async fn patch_extraction_config(
    State(state): State<ApiState>,
    Json(patch): Json<ExtractionConfigPatch>,
) -> impl IntoResponse {
    let updated = state.engine.update_extraction_config(patch).await;
    Json(updated)
}

#[derive(Debug, Default, Deserialize)]
pub struct RecentContextQuery {
    pub minutes: Option<u32>,
    pub max_frames: Option<usize>,
}

pub async fn recent_context(
    State(state): State<ApiState>,
    Query(q): Query<RecentContextQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let minutes = q.minutes.unwrap_or(15);
    let max_frames = q.max_frames.unwrap_or(30);
    let ctx = state.engine.recent_context(minutes, max_frames).await?;
    Ok(Json(ctx))
}

pub async fn voxtray_status(State(state): State<ApiState>) -> impl IntoResponse {
    Json(state.engine.voxtray().status().await)
}

// ---------------------------------------------------------------------------
// Capture / Recording / Buffer / Extraction
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct CaptureDto {
    #[serde(default)]
    pub target: CaptureTarget,
    #[serde(default)]
    pub preset: Option<FramePreset>,
    #[serde(default)]
    pub format: Option<FrameFormat>,
    #[serde(default)]
    pub save_to_session: Option<Uuid>,
    #[serde(default)]
    pub include_base64: Option<bool>,
    #[serde(default)]
    pub profile: Option<ImageProfile>,
    #[serde(default)]
    pub quality: Option<u8>,
    #[serde(default)]
    pub crop: Option<RegionRect>,
    #[serde(default)]
    pub regions: Vec<RegionCropRequest>,
    #[serde(default)]
    pub source_capture_id: Option<Uuid>,
    #[serde(default)]
    pub max_age_ms: Option<u64>,
    #[serde(default)]
    pub only_if_changed: bool,
    #[serde(default)]
    pub last_hash: Option<String>,
    #[serde(default)]
    pub max_hamming: Option<u32>,
    #[serde(default)]
    pub include_image: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct RegionCropResponseDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub rect: RegionRect,
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
    pub dhash: String,
    pub size_bytes: usize,
    pub transform: TransformMetadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CaptureResponseDto {
    pub capture_id: Uuid,
    pub captured_at: DateTime<Utc>,
    pub from_cache: bool,
    pub unchanged: bool,
    pub session_id: Option<Uuid>,
    pub timestamp_sec: f64,
    pub width: u32,
    pub height: u32,
    pub dhash: String,
    pub mime_type: String,
    pub file_path: String,
    pub size_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transform: Option<TransformMetadata>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<RegionCropResponseDto>,
}

fn parse_optional_json<T: serde::de::DeserializeOwned + Default>(
    bytes: &Bytes,
) -> Result<T, ApiError> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        Ok(T::default())
    } else {
        serde_json::from_slice(bytes)
            .map_err(|err| ApiError::bad_request(format!("invalid JSON body: {err}")))
    }
}

pub async fn capture(
    State(state): State<ApiState>,
    body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    let dto: CaptureDto = parse_optional_json(&body)?;
    let include_b64 = dto.include_base64.unwrap_or(false) && dto.include_image != Some(false);
    let shot = state
        .engine
        .capture_screenshot(CaptureScreenshotRequest {
            target: dto.target,
            preset: dto.preset,
            format: dto.format,
            save_to_session: dto.save_to_session,
            profile: dto.profile,
            quality: dto.quality,
            crop: dto.crop,
            regions: dto.regions,
            source_capture_id: dto.source_capture_id,
            max_age_ms: dto.max_age_ms,
            only_if_changed: dto.only_if_changed,
            last_hash: dto.last_hash,
            max_hamming: dto.max_hamming,
            include_image: dto.include_image,
        })
        .await?;

    let size_bytes = shot.bytes.len();
    let data_base64 = if include_b64 && !shot.bytes.is_empty() {
        Some(base64::engine::general_purpose::STANDARD.encode(&shot.bytes))
    } else {
        None
    };

    let regions = shot
        .regions
        .into_iter()
        .map(|r| {
            let r_size = r.bytes.len();
            let r_b64 = if include_b64 && !r.bytes.is_empty() {
                Some(base64::engine::general_purpose::STANDARD.encode(&r.bytes))
            } else {
                None
            };
            RegionCropResponseDto {
                label: r.label,
                rect: r.rect,
                width: r.width,
                height: r.height,
                mime_type: r.mime_type,
                dhash: r.dhash,
                size_bytes: r_size,
                transform: r.transform,
                data_base64: r_b64,
            }
        })
        .collect();

    Ok(Json(CaptureResponseDto {
        capture_id: shot.capture_id,
        captured_at: shot.captured_at,
        from_cache: shot.from_cache,
        unchanged: shot.unchanged,
        session_id: shot.session_id,
        timestamp_sec: shot.timestamp_sec,
        width: shot.width,
        height: shot.height,
        dhash: shot.dhash,
        mime_type: shot.mime_type,
        file_path: shot.file_path,
        size_bytes,
        data_base64,
        transform: shot.transform,
        regions,
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct StartRecordingDto {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub target: CaptureTarget,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub extraction: Option<ExtractionOptions>,
    #[serde(default)]
    pub link_voxtray: Option<bool>,
}

pub async fn recording_start(
    State(state): State<ApiState>,
    body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    let dto: StartRecordingDto = parse_optional_json(&body)?;
    let session = state
        .engine
        .start_recording(StartRecordingRequest {
            title: dto.title,
            target: dto.target,
            tags: dto.tags,
            fps: dto.fps,
            extraction: dto.extraction,
            link_voxtray: dto.link_voxtray,
        })
        .await?;
    Ok((StatusCode::OK, Json(session)))
}

#[derive(Debug, Default, Deserialize)]
pub struct StopRecordingDto {
    #[serde(default)]
    pub build_contact_sheet: Option<bool>,
}

pub async fn recording_stop(
    State(state): State<ApiState>,
    body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    let dto: StopRecordingDto = parse_optional_json(&body)?;
    let build_sheet = dto.build_contact_sheet.unwrap_or(true);
    let session = state.engine.stop_recording(build_sheet).await?;
    Ok(Json(session))
}

pub async fn recording_pause(State(state): State<ApiState>) -> Result<impl IntoResponse, ApiError> {
    let session = state.engine.pause_recording().await?;
    Ok(Json(session))
}

pub async fn recording_resume(
    State(state): State<ApiState>,
) -> Result<impl IntoResponse, ApiError> {
    let session = state.engine.resume_recording().await?;
    Ok(Json(session))
}

pub async fn recording_toggle(
    State(state): State<ApiState>,
) -> Result<impl IntoResponse, ApiError> {
    let session = state.engine.toggle_recording().await?;
    Ok(Json(session))
}

#[derive(Debug, Default, Deserialize)]
pub struct BufferSaveDto {
    #[serde(default)]
    pub last_seconds: Option<u32>,
}

pub async fn buffer_save(
    State(state): State<ApiState>,
    body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    let dto: BufferSaveDto = parse_optional_json(&body)?;
    let default_sec = state.engine.config().capture.rolling_buffer_sec;
    let last_seconds = dto.last_seconds.unwrap_or(default_sec).max(1);
    let result = state.engine.save_clip_buffer(last_seconds).await?;
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct ExtractJsonDto {
    video_path: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    extraction: Option<ExtractionOptions>,
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn set(&mut self, path: PathBuf) {
        if let Some(prev) = self.0.replace(path) {
            let _ = std::fs::remove_file(prev);
        }
    }

    fn take(&mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub async fn extract_video(
    State(state): State<ApiState>,
    req: Request,
) -> Result<impl IntoResponse, ApiError> {
    let is_multipart = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.to_ascii_lowercase().starts_with("multipart/form-data"))
        .unwrap_or(false);

    if is_multipart {
        let mut multipart = Multipart::from_request(req, &state)
            .await
            .map_err(|err| ApiError::bad_request(format!("invalid multipart body: {err}")))?;

        let mut temp_guard = TempFileGuard(None);
        let mut title: Option<String> = None;
        let mut tags: Vec<String> = Vec::new();
        let mut extraction: Option<ExtractionOptions> = None;

        while let Some(field) = multipart
            .next_field()
            .await
            .map_err(|err| ApiError::bad_request(format!("multipart read error: {err}")))?
        {
            let name = field.name().unwrap_or("").to_string();
            match name.as_str() {
                "file" | "video" => {
                    let ext = sanitize_video_extension(field.file_name());
                    let path = std::env::temp_dir()
                        .join(format!("frametray_upload_{}.{}", Uuid::new_v4(), ext));
                    // Register temp guard before streaming so partial uploads are removed on error.
                    temp_guard.set(path.clone());
                    let mut file = tokio::fs::File::create(&path)
                        .await
                        .map_err(|err| ApiError::internal(err.into()))?;
                    let mut field = field;
                    while let Some(chunk) = field.chunk().await.map_err(|err| {
                        ApiError::bad_request(format!("failed to read uploaded file: {err}"))
                    })? {
                        file.write_all(&chunk)
                            .await
                            .map_err(|err| ApiError::internal(err.into()))?;
                    }
                    file.flush()
                        .await
                        .map_err(|err| ApiError::internal(err.into()))?;
                }
                "title" => {
                    let text = field
                        .text()
                        .await
                        .map_err(|err| ApiError::bad_request(err.to_string()))?;
                    if !text.trim().is_empty() {
                        title = Some(text);
                    }
                }
                "tags" => {
                    let text = field
                        .text()
                        .await
                        .map_err(|err| ApiError::bad_request(err.to_string()))?;
                    if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&text) {
                        tags = parsed;
                    } else {
                        tags = text
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                    }
                }
                "extraction" => {
                    let text = field
                        .text()
                        .await
                        .map_err(|err| ApiError::bad_request(err.to_string()))?;
                    let opts: ExtractionOptions = serde_json::from_str(&text).map_err(|err| {
                        ApiError::bad_request(format!("invalid extraction options JSON: {err}"))
                    })?;
                    extraction = Some(opts);
                }
                _ => {}
            }
        }

        let Some(video_path) = temp_guard.0.clone() else {
            return Err(ApiError::bad_request(
                "multipart upload missing 'file' or 'video' field",
            ));
        };

        let result = state
            .engine
            .extract_video(&video_path, title, tags, extraction.unwrap_or_default())
            .await;

        if let Some(path) = temp_guard.take() {
            let _ = tokio::fs::remove_file(path).await;
        }
        Ok(Json(result?))
    } else {
        let Json(dto) = Json::<ExtractJsonDto>::from_request(req, &state)
            .await
            .map_err(|err| ApiError::bad_request(format!("invalid JSON body: {err}")))?;

        let path = FsPath::new(&dto.video_path);
        if !path.exists() {
            return Err(ApiError::not_found(format!(
                "video file not found: {}",
                dto.video_path
            )));
        }

        let result = state
            .engine
            .extract_video(
                path,
                dto.title,
                dto.tags,
                dto.extraction.unwrap_or_default(),
            )
            .await?;
        Ok(Json(result))
    }
}

// ---------------------------------------------------------------------------
// Sessions / Frames / Sheets / Bookmarks / Bundle / Search
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListSessionsQuery {
    pub q: Option<String>,
    pub tag: Option<String>,
    pub status: Option<String>,
    pub limit: Option<usize>,
}

fn parse_session_status(raw: &str) -> Result<SessionStatus, ApiError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "recording" => Ok(SessionStatus::Recording),
        "paused" => Ok(SessionStatus::Paused),
        "processing" => Ok(SessionStatus::Processing),
        "completed" => Ok(SessionStatus::Completed),
        "failed" => Ok(SessionStatus::Failed),
        other => Err(ApiError::bad_request(format!("invalid status '{other}'"))),
    }
}

pub async fn list_sessions(
    State(state): State<ApiState>,
    Query(query): Query<ListSessionsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let status = match query.status.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(parse_session_status(s)?),
        _ => None,
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let sessions = state.engine.storage().list_sessions_filtered(
        query.q.as_deref().filter(|s| !s.trim().is_empty()),
        query.tag.as_deref().filter(|s| !s.trim().is_empty()),
        status,
        limit,
    )?;
    Ok(Json(sessions))
}

pub async fn current_session(State(state): State<ApiState>) -> impl IntoResponse {
    Json(state.engine.active_session().await)
}

pub async fn get_session(
    State(state): State<ApiState>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, ApiError> {
    let session = state
        .engine
        .storage()
        .get_session(id)?
        .ok_or_else(|| ApiError::not_found(format!("session {id} not found")))?;
    Ok(Json(session))
}

#[derive(Debug, Deserialize)]
pub struct PatchSessionDto {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub voxtray_session_id: Option<String>,
}

pub async fn patch_session(
    State(state): State<ApiState>,
    Path(id): Path<Uuid>,
    Json(dto): Json<PatchSessionDto>,
) -> Result<impl IntoResponse, ApiError> {
    let mut session = state
        .engine
        .storage()
        .get_session(id)?
        .ok_or_else(|| ApiError::not_found(format!("session {id} not found")))?;

    if let Some(title) = dto.title {
        session.title = title;
    }
    if let Some(tags) = dto.tags {
        session.tags = tags;
    }
    if dto.voxtray_session_id.is_some() {
        session.voxtray_session_id = dto.voxtray_session_id;
    }

    state.engine.storage().upsert_session(&session)?;
    Ok(Json(session))
}

pub async fn delete_session(
    State(state): State<ApiState>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, ApiError> {
    let deleted = state.engine.storage().delete_session(id)?;
    if !deleted {
        return Err(ApiError::not_found(format!("session {id} not found")));
    }
    Ok(Json(serde_json::json!({ "deleted": true, "id": id })))
}

pub async fn list_session_frames(
    State(state): State<ApiState>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, ApiError> {
    if state.engine.storage().get_session(id)?.is_none() {
        return Err(ApiError::not_found(format!("session {id} not found")));
    }
    let frames = state.engine.storage().list_frames(id)?;
    Ok(Json(frames))
}

async fn serve_session_asset(
    base_dir: PathBuf,
    file: String,
) -> Result<Response, ApiError> {
    let safe_path = resolve_safe_session_file(&base_dir, &file)?;
    let bytes = tokio::fs::read(&safe_path)
        .await
        .map_err(|_| ApiError::not_found("file not found"))?;
    let ct = content_type_for_path(&safe_path);

    let mut resp = bytes.into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    Ok(resp)
}

pub async fn get_session_frame_file(
    State(state): State<ApiState>,
    Path((id, file)): Path<(Uuid, String)>,
) -> Result<Response, ApiError> {
    let frames_dir = state.engine.storage().session_dir(id).join("frames");
    serve_session_asset(frames_dir, file).await
}

pub async fn get_session_sheet_file(
    State(state): State<ApiState>,
    Path((id, file)): Path<(Uuid, String)>,
) -> Result<Response, ApiError> {
    let sheets_dir = state.engine.storage().session_dir(id).join("sheets");
    serve_session_asset(sheets_dir, file).await
}

#[derive(Debug, Deserialize)]
pub struct BookmarkDto {
    #[serde(default)]
    pub timestamp_sec: Option<f64>,
    pub text: String,
}

pub async fn add_bookmark(
    State(state): State<ApiState>,
    Path(id): Path<Uuid>,
    Json(dto): Json<BookmarkDto>,
) -> Result<impl IntoResponse, ApiError> {
    if state.engine.storage().get_session(id)?.is_none() {
        return Err(ApiError::not_found(format!("session {id} not found")));
    }
    let event = state
        .engine
        .annotate_session(id, dto.timestamp_sec, dto.text)
        .await?;
    Ok((StatusCode::CREATED, Json(event)))
}

pub async fn get_session_bundle(
    State(state): State<ApiState>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, ApiError> {
    if state.engine.storage().get_session(id)?.is_none() {
        return Err(ApiError::not_found(format!("session {id} not found")));
    }
    let bundle = state.engine.get_meeting_bundle(id).await?;
    Ok(Json(bundle))
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub q: String,
    pub limit: Option<usize>,
}

pub async fn search(
    State(state): State<ApiState>,
    Query(query): Query<SearchQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let limit = query.limit.unwrap_or(25).clamp(1, 200);
    let trimmed = query.q.trim();
    if trimmed.is_empty() {
        return Ok(Json(serde_json::json!({
            "query": "",
            "sessions": [],
            "events": []
        })));
    }

    let sessions = state
        .engine
        .storage()
        .search_sessions_by_title(trimmed, limit)?;
    let events = match sanitize_fts_query(trimmed) {
        Some(fts_q) => state
            .engine
            .storage()
            .search_events(&fts_q, limit)
            .unwrap_or_default(),
        None => Vec::new(),
    };

    Ok(Json(serde_json::json!({
        "query": trimmed,
        "sessions": sessions,
        "events": events
    })))
}

// ---------------------------------------------------------------------------
// Webhooks
// ---------------------------------------------------------------------------

pub async fn list_webhooks(State(state): State<ApiState>) -> Result<impl IntoResponse, ApiError> {
    let hooks: Vec<WebhookRecord> = state
        .engine
        .storage()
        .list_webhooks()?
        .into_iter()
        .map(redact_webhook)
        .collect();
    Ok(Json(hooks))
}

#[derive(Debug, Deserialize)]
pub struct CreateWebhookDto {
    pub url: String,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

pub async fn create_webhook(
    State(state): State<ApiState>,
    Json(dto): Json<CreateWebhookDto>,
) -> Result<impl IntoResponse, ApiError> {
    if !is_valid_webhook_url(&dto.url) {
        return Err(ApiError::bad_request(
            "webhook url must start with http:// or https://",
        ));
    }

    let hook = WebhookRecord {
        id: Uuid::new_v4(),
        url: dto.url.trim().to_string(),
        events: dto.events,
        secret: dto.secret.filter(|s| !s.is_empty()),
        enabled: dto.enabled,
        created_at: Utc::now(),
    };
    state.engine.storage().upsert_webhook(&hook)?;
    Ok((StatusCode::CREATED, Json(redact_webhook(hook))))
}

pub async fn delete_webhook(
    State(state): State<ApiState>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, ApiError> {
    let deleted = state.engine.storage().delete_webhook(id)?;
    if !deleted {
        return Err(ApiError::not_found(format!("webhook {id} not found")));
    }
    Ok(Json(serde_json::json!({ "deleted": true, "id": id })))
}

pub async fn test_webhook(
    State(state): State<ApiState>,
    Path(id): Path<Uuid>,
) -> Result<Json<WebhookDelivery>, ApiError> {
    let hook = state
        .engine
        .storage()
        .get_webhook(id)?
        .ok_or_else(|| ApiError::not_found(format!("webhook {id} not found")))?;
    let delivery = state.webhooks.send_test(&hook).await;
    Ok(Json(delivery))
}

pub async fn list_webhook_deliveries(State(state): State<ApiState>) -> impl IntoResponse {
    Json(state.webhooks.deliveries())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_safe_session_file_blocks_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let frames = dir.path().join("frames");
        std::fs::create_dir_all(&frames).unwrap();
        let inside = frames.join("frame_0001.webp");
        std::fs::write(&inside, b"ok").unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, b"nope").unwrap();

        assert!(resolve_safe_session_file(&frames, "frame_0001.webp").is_ok());
        assert!(resolve_safe_session_file(&frames, "../secret.txt").is_err());
        assert!(resolve_safe_session_file(&frames, "..\\secret.txt").is_err());
        assert!(resolve_safe_session_file(&frames, "sub/file.webp").is_err());
        assert!(resolve_safe_session_file(&frames, "..").is_err());
        assert!(resolve_safe_session_file(&frames, ".").is_err());
        assert!(resolve_safe_session_file(&frames, "").is_err());
        assert!(resolve_safe_session_file(&frames, "missing.webp").is_err());
    }

    #[test]
    fn sanitize_fts_query_quotes_tokens() {
        assert_eq!(
            sanitize_fts_query("hello (world)").as_deref(),
            Some("\"hello\" \"(world)\"")
        );
        assert_eq!(sanitize_fts_query("   "), None);
    }

    #[test]
    fn sanitize_video_extension_filters_chars() {
        assert_eq!(sanitize_video_extension(Some("demo.MKV")), "mkv");
        assert_eq!(sanitize_video_extension(Some("evil.mp4;rm")), "mp4rm");
        assert_eq!(sanitize_video_extension(None), "mp4");
    }
}
