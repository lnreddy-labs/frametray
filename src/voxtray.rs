use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

use crate::config::VoxTrayConfig;
use crate::events::EventBus;
use crate::models::{DaemonEvent, SessionEventRecord};
use crate::storage::Storage;

/// Reachability and active session snapshot of the companion VoxTray daemon (`127.0.0.1:4829`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoxTrayStatus {
    pub enabled: bool,
    pub reachable: bool,
    pub base_url: String,
    pub active_session_id: Option<String>,
    pub error: Option<String>,
}

/// Normalized transcript cue received from VoxTray's SSE stream.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VoxTrayTranscriptCue {
    pub speaker: String,
    pub timestamp_sec: f64,
    pub text: String,
}

/// Lightweight HTTP/SSE client for pairing FrameTray with VoxTray (`127.0.0.1:4829`).
#[derive(Clone)]
pub struct VoxTrayClient {
    config: VoxTrayConfig,
    http: reqwest::Client,
    stream_http: reqwest::Client,
}

impl VoxTrayClient {
    pub fn new(cfg: VoxTrayConfig) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        // Separate client for long-lived SSE streams: short connect timeout, no total read timeout.
        let stream_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            config: cfg,
            http,
            stream_http,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    pub fn base_url(&self) -> &str {
        &self.config.base_url
    }

    fn endpoint(&self, path: &str) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        let suffix = path.trim_start_matches('/');
        format!("{base}/{suffix}")
    }

    fn normalized_api_key(&self) -> Option<&str> {
        self.config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn with_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(key) = self.normalized_api_key() {
            req.bearer_auth(key)
        } else {
            req
        }
    }

    /// Check VoxTray reachability via `GET /api/v1/status`, falling back to `GET /api/v1/health`.
    pub async fn status(&self) -> VoxTrayStatus {
        let base_url = self.config.base_url.clone();
        if !self.config.enabled {
            return VoxTrayStatus {
                enabled: false,
                reachable: false,
                base_url,
                active_session_id: None,
                error: None,
            };
        }

        let status_url = self.endpoint("/api/v1/status");
        match self.with_auth(self.http.get(&status_url)).send().await {
            Ok(resp) if resp.status().is_success() => {
                let body = resp.json::<serde_json::Value>().await.ok();
                let active_session_id = body.as_ref().and_then(extract_active_session_id);
                VoxTrayStatus {
                    enabled: true,
                    reachable: true,
                    base_url,
                    active_session_id,
                    error: None,
                }
            }
            Ok(resp) => {
                let status_code = resp.status();
                // Fall back to /api/v1/health if /api/v1/status isn't exposed or returns 404.
                let health_url = self.endpoint("/api/v1/health");
                match self.with_auth(self.http.get(&health_url)).send().await {
                    Ok(hresp) if hresp.status().is_success() => {
                        let body = hresp.json::<serde_json::Value>().await.ok();
                        let active_session_id = body.as_ref().and_then(extract_active_session_id);
                        VoxTrayStatus {
                            enabled: true,
                            reachable: true,
                            base_url,
                            active_session_id,
                            error: None,
                        }
                    }
                    Ok(hresp) => VoxTrayStatus {
                        enabled: true,
                        reachable: false,
                        base_url,
                        active_session_id: None,
                        error: Some(format!(
                            "VoxTray status returned {status_code}; health returned {}",
                            hresp.status()
                        )),
                    },
                    Err(err) => VoxTrayStatus {
                        enabled: true,
                        reachable: false,
                        base_url,
                        active_session_id: None,
                        error: Some(format!(
                            "VoxTray status returned {status_code}; health failed: {err}"
                        )),
                    },
                }
            }
            Err(status_err) => {
                // Connection-level failure might still be unreachable quickly; try health only if not refused/timed out?
                // Actually trying /api/v1/health once handles servers exposing only health, while keeping error crisp.
                let health_url = self.endpoint("/api/v1/health");
                if let Ok(hresp) = self.with_auth(self.http.get(&health_url)).send().await {
                    if hresp.status().is_success() {
                        let body = hresp.json::<serde_json::Value>().await.ok();
                        let active_session_id = body.as_ref().and_then(extract_active_session_id);
                        return VoxTrayStatus {
                            enabled: true,
                            reachable: true,
                            base_url,
                            active_session_id,
                            error: None,
                        };
                    }
                }
                VoxTrayStatus {
                    enabled: true,
                    reachable: false,
                    base_url,
                    active_session_id: None,
                    error: Some(status_err.to_string()),
                }
            }
        }
    }

    /// Mirror recording start to VoxTray (`POST /api/v1/recording/start`) and return its session ID if provided.
    pub async fn start_recording(&self, title: &str, tags: &[String]) -> Result<Option<String>> {
        if !self.config.enabled {
            return Err(anyhow!("VoxTray integration is disabled"));
        }
        let url = self.endpoint("/api/v1/recording/start");
        let resp = self
            .with_auth(self.http.post(&url))
            .json(&serde_json::json!({
                "title": title,
                "tags": tags,
            }))
            .send()
            .await
            .with_context(|| format!("failed to contact VoxTray at {url}"))?;

        if !resp.status().is_success() {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "VoxTray start_recording failed ({code}): {}",
                truncate_str(&body, 240)
            ));
        }

        let payload = resp.json::<serde_json::Value>().await.ok();
        Ok(payload.as_ref().and_then(extract_started_session_id))
    }

    /// Mirror recording pause to VoxTray (`POST /api/v1/recording/pause`).
    pub async fn pause_recording(&self) -> Result<()> {
        self.simple_post("/api/v1/recording/pause", "pause_recording")
            .await
    }

    /// Mirror recording resume to VoxTray (`POST /api/v1/recording/resume`).
    pub async fn resume_recording(&self) -> Result<()> {
        self.simple_post("/api/v1/recording/resume", "resume_recording")
            .await
    }

    /// Mirror recording stop to VoxTray (`POST /api/v1/recording/stop`).
    pub async fn stop_recording(&self) -> Result<()> {
        self.simple_post("/api/v1/recording/stop", "stop_recording")
            .await
    }

    async fn simple_post(&self, path: &str, op: &str) -> Result<()> {
        if !self.config.enabled {
            return Err(anyhow!("VoxTray integration is disabled"));
        }
        let url = self.endpoint(path);
        let resp = self
            .with_auth(self.http.post(&url))
            .send()
            .await
            .with_context(|| format!("failed to contact VoxTray at {url}"))?;
        if !resp.status().is_success() {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "VoxTray {op} failed ({code}): {}",
                truncate_str(&body, 240)
            ));
        }
        Ok(())
    }

    /// Fetch the transcript JSON for a linked VoxTray session (`GET /api/v1/sessions/{id}/transcript?format=json`).
    pub async fn get_transcript(&self, session_id: &str) -> Result<serde_json::Value> {
        if !self.config.enabled {
            return Err(anyhow!("VoxTray integration is disabled"));
        }
        let encoded_id = percent_encode(session_id);
        let url = self.endpoint(&format!("/api/v1/sessions/{encoded_id}/transcript?format=json"));
        let resp = self
            .with_auth(self.http.get(&url))
            .send()
            .await
            .with_context(|| format!("failed to fetch VoxTray transcript from {url}"))?;
        if !resp.status().is_success() {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "VoxTray get_transcript failed ({code}): {}",
                truncate_str(&body, 240)
            ));
        }
        let json = resp
            .json::<serde_json::Value>()
            .await
            .context("failed to parse VoxTray transcript JSON")?;
        Ok(json)
    }

    /// Spawn a background task reading VoxTray's SSE stream (`GET /api/v1/stream/sse`).
    /// Transcript cues are persisted as `voxtray.transcript` events in `storage` and broadcast
    /// as `DaemonEvent::TranscriptCue` on `bus`. Exits cleanly on abort, disconnect, or error.
    pub fn spawn_sse_listener(
        &self,
        session_id: Uuid,
        started_at: DateTime<Utc>,
        storage: Storage,
        bus: EventBus,
    ) -> tokio::task::JoinHandle<()> {
        let mut url = self.endpoint("/api/v1/stream/sse");
        if let Some(key) = self.normalized_api_key() {
            url.push_str("?token=");
            url.push_str(&percent_encode(key));
        }
        let client = self.stream_http.clone();
        let api_key = self.normalized_api_key().map(ToOwned::to_owned);
        let enabled = self.config.enabled;

        tokio::spawn(async move {
            if !enabled {
                return;
            }
            let mut req = client.get(&url).header("Accept", "text/event-stream");
            if let Some(key) = api_key {
                req = req.bearer_auth(key);
            }

            let resp = match req.send().await {
                Ok(r) if r.status().is_success() => r,
                Ok(r) => {
                    tracing::debug!("VoxTray SSE returned HTTP {}", r.status());
                    return;
                }
                Err(err) => {
                    tracing::debug!("VoxTray SSE connection failed: {err}");
                    return;
                }
            };

            let mut stream = resp.bytes_stream();
            let mut byte_buf: Vec<u8> = Vec::new();
            let mut data_lines: Vec<String> = Vec::new();
            let mut event_name: Option<String> = None;

            while let Some(chunk_res) = stream.next().await {
                let chunk = match chunk_res {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        tracing::debug!("VoxTray SSE stream ended with error: {err}");
                        break;
                    }
                };
                byte_buf.extend_from_slice(&chunk);

                while let Some(nl_pos) = byte_buf.iter().position(|&b| b == b'\n') {
                    let mut raw_line = byte_buf.drain(..=nl_pos).collect::<Vec<u8>>();
                    raw_line.pop(); // remove '\n'
                    if raw_line.last() == Some(&b'\r') {
                        raw_line.pop();
                    }
                    let line = String::from_utf8_lossy(&raw_line);

                    if line.is_empty() {
                        if !data_lines.is_empty() {
                            let payload = data_lines.join("\n");
                            handle_sse_event(
                                event_name.as_deref(),
                                &payload,
                                session_id,
                                started_at,
                                &storage,
                                &bus,
                            );
                            data_lines.clear();
                        }
                        event_name = None;
                    } else if let Some(rest) = line.strip_prefix(':') {
                        let _ = rest; // SSE comment / keepalive
                    } else if let Some(rest) = line.strip_prefix("event:") {
                        event_name = Some(rest.trim().to_string());
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        data_lines.push(rest.trim_start().to_string());
                    }
                }
            }

            // Flush trailing buffered data if the stream closed without a final blank line.
            if !data_lines.is_empty() {
                let payload = data_lines.join("\n");
                handle_sse_event(
                    event_name.as_deref(),
                    &payload,
                    session_id,
                    started_at,
                    &storage,
                    &bus,
                );
            }
        })
    }
}

fn handle_sse_event(
    event_name: Option<&str>,
    payload: &str,
    session_id: Uuid,
    started_at: DateTime<Utc>,
    storage: &Storage,
    bus: &EventBus,
) {
    let trimmed = payload.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return;
    }

    let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return;
    };

    if let Some(cue) = parse_transcript_cue(event_name, &json, started_at) {
        let display_text = if cue.speaker.trim().is_empty() {
            cue.text.clone()
        } else {
            format!("{}: {}", cue.speaker.trim(), cue.text)
        };
        let record = SessionEventRecord {
            id: Uuid::new_v4(),
            session_id,
            timestamp_sec: cue.timestamp_sec,
            kind: "voxtray.transcript".to_string(),
            text: display_text,
            metadata: serde_json::json!({
                "speaker": cue.speaker,
                "text": cue.text,
                "raw": json,
            }),
            created_at: Utc::now(),
        };
        if let Err(err) = storage.append_event(&record) {
            tracing::warn!("failed to persist VoxTray transcript cue: {err}");
        }
        bus.publish(DaemonEvent::TranscriptCue {
            session_id,
            speaker: cue.speaker,
            timestamp_sec: cue.timestamp_sec,
            text: cue.text,
        });
    }
}

/// Parse a VoxTray SSE JSON payload into a normalized [`VoxTrayTranscriptCue`].
pub fn parse_transcript_cue(
    event_name: Option<&str>,
    json: &serde_json::Value,
    started_at: DateTime<Utc>,
) -> Option<VoxTrayTranscriptCue> {
    let obj = json.as_object()?;

    let declared_type = obj
        .get("type")
        .and_then(|v| v.as_str())
        .or(event_name)
        .map(str::to_lowercase);

    if let Some(ref kind) = declared_type {
        let is_transcript = matches!(
            kind.as_str(),
            "transcript"
                | "transcript_cue"
                | "voxtray.transcript"
                | "cue"
                | "segment"
                | "caption"
                | "speech"
        ) || kind.contains("transcript");
        if !is_transcript {
            return None;
        }
    }

    let text = obj
        .get("text")
        .or_else(|| obj.get("transcript"))
        .or_else(|| obj.get("utterance"))
        .and_then(|v| v.as_str())?
        .trim()
        .to_string();

    if text.is_empty() {
        return None;
    }

    let speaker = obj
        .get("speaker")
        .or_else(|| obj.get("speaker_name"))
        .or_else(|| obj.get("author"))
        .and_then(|v| v.as_str())
        .unwrap_or("Speaker")
        .to_string();

    let timestamp_sec = obj
        .get("timestamp_sec")
        .or_else(|| obj.get("start_sec"))
        .or_else(|| obj.get("offset_sec"))
        .or_else(|| obj.get("start"))
        .and_then(|v| v.as_f64())
        .unwrap_or_else(|| ((Utc::now() - started_at).num_milliseconds() as f64 / 1000.0).max(0.0))
        .max(0.0);

    Some(VoxTrayTranscriptCue {
        speaker,
        timestamp_sec,
        text,
    })
}

fn extract_active_session_id(val: &serde_json::Value) -> Option<String> {
    val.get("active_session_id")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| {
            val.get("active_session")
                .and_then(|s| s.get("id"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            val.get("recording")
                .and_then(|s| s.get("session_id"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            val.get("session_id")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })
}

fn extract_started_session_id(val: &serde_json::Value) -> Option<String> {
    val.get("session_id")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| val.get("id").and_then(|v| v.as_str()).map(ToOwned::to_owned))
        .or_else(|| {
            val.get("session")
                .and_then(|s| s.get("id"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

fn truncate_str(s: &str, max_len: usize) -> &str {
    if s.len() <= max_len {
        return s;
    }
    let mut end = max_len;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unreachable_voxtray_returns_clean_fallback() {
        let cfg = VoxTrayConfig {
            enabled: true,
            // Port 1 is almost certainly closed locally without external deps.
            base_url: "http://127.0.0.1:1".to_string(),
            api_key: None,
            auto_link_meetings: true,
        };
        let client = VoxTrayClient::new(cfg);
        let status = client.status().await;
        assert!(status.enabled);
        assert!(!status.reachable);
        assert!(status.active_session_id.is_none());
        assert!(status.error.is_some());

        assert!(client.start_recording("test", &[]).await.is_err());
        assert!(client.pause_recording().await.is_err());
        assert!(client.resume_recording().await.is_err());
        assert!(client.stop_recording().await.is_err());
        assert!(client.get_transcript("abc").await.is_err());
    }

    #[tokio::test]
    async fn disabled_voxtray_skips_network() {
        let cfg = VoxTrayConfig {
            enabled: false,
            base_url: "http://127.0.0.1:4829".to_string(),
            api_key: None,
            auto_link_meetings: false,
        };
        let client = VoxTrayClient::new(cfg);
        let status = client.status().await;
        assert!(!status.enabled);
        assert!(!status.reachable);
        assert!(status.error.is_none());
    }

    #[test]
    fn parse_transcript_cue_accepts_expected_shapes() {
        let now = Utc::now();
        let cue = parse_transcript_cue(
            None,
            &serde_json::json!({
                "type": "transcript_cue",
                "speaker": "Alice",
                "timestamp_sec": 12.5,
                "text": "Let's check the metrics slide."
            }),
            now,
        )
        .expect("cue should parse");
        assert_eq!(cue.speaker, "Alice");
        assert!((cue.timestamp_sec - 12.5).abs() < 1e-6);
        assert_eq!(cue.text, "Let's check the metrics slide.");

        // Non-transcript events should be ignored.
        let ignored = parse_transcript_cue(
            None,
            &serde_json::json!({ "type": "heartbeat", "text": "ok" }),
            now,
        );
        assert!(ignored.is_none());

        // Event name fallback when no type field is present.
        let cue2 = parse_transcript_cue(
            Some("voxtray.transcript"),
            &serde_json::json!({ "speaker": "Bob", "start": 4.2, "text": "Agreed." }),
            now,
        )
        .expect("event-named cue should parse");
        assert_eq!(cue2.speaker, "Bob");
        assert!((cue2.timestamp_sec - 4.2).abs() < 1e-6);
    }

    #[test]
    fn percent_encode_escapes_special_chars() {
        assert_eq!(percent_encode("abc-123_4.5~"), "abc-123_4.5~");
        assert_eq!(percent_encode("a b/c?d&e=f"), "a%20b%2Fc%3Fd%26e%3Df");
    }
}
