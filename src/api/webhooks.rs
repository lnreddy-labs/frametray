use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::events::EventBus;
use crate::models::{DaemonEvent, WebhookRecord};
use crate::storage::Storage;

type HmacSha256 = Hmac<Sha256>;

/// Maximum number of recent webhook deliveries retained in memory.
pub const MAX_DELIVERIES: usize = 50;

/// Recorded outcome of a single webhook delivery attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookDelivery {
    pub id: Uuid,
    pub webhook_id: Uuid,
    pub url: String,
    pub event: String,
    pub status_code: Option<u16>,
    pub ok: bool,
    pub error: Option<String>,
    pub attempted_at: DateTime<Utc>,
    pub duration_ms: u64,
}

/// Compute `sha256=<hex>` HMAC-SHA256 signature for a webhook payload body.
pub fn sign_payload(secret: &str, body: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    format!("sha256={}", hex::encode(digest))
}

/// Map a [`DaemonEvent`] to its canonical snake_case event type name.
pub fn daemon_event_name(event: &DaemonEvent) -> &'static str {
    match event {
        DaemonEvent::SessionStarted { .. } => "session_started",
        DaemonEvent::SessionStateChanged { .. } => "session_state_changed",
        DaemonEvent::SessionEnded { .. } => "session_ended",
        DaemonEvent::FrameCaptured { .. } => "frame_captured",
        DaemonEvent::ExtractionCompleted { .. } => "extraction_completed",
        DaemonEvent::BookmarkAdded { .. } => "bookmark_added",
        DaemonEvent::TranscriptCue { .. } => "transcript_cue",
    }
}

/// Return true if a webhook subscription matches the given event name.
pub fn event_matches(subscribed: &[String], event_name: &str) -> bool {
    if subscribed.is_empty() {
        return true;
    }
    subscribed
        .iter()
        .any(|pattern| pattern == "*" || pattern == event_name)
}

/// Validate that a webhook URL uses `http://` or `https://`.
pub fn is_valid_webhook_url(url: &str) -> bool {
    let trimmed = url.trim();
    (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
        && trimmed.len() > "https://".len()
}

/// Asynchronous HMAC-signed webhook dispatcher with an in-memory delivery ring buffer.
#[derive(Clone)]
pub struct WebhookDispatcher {
    client: reqwest::Client,
    storage: Storage,
    deliveries: Arc<Mutex<VecDeque<WebhookDelivery>>>,
}

impl WebhookDispatcher {
    pub fn new(storage: Storage) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();

        Self {
            client,
            storage,
            deliveries: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_DELIVERIES))),
        }
    }

    /// Return recent delivery logs, newest first (at most [`MAX_DELIVERIES`]).
    pub fn deliveries(&self) -> Vec<WebhookDelivery> {
        self.deliveries
            .lock()
            .expect("webhook deliveries mutex poisoned")
            .iter()
            .cloned()
            .collect()
    }

    pub fn record_delivery(&self, delivery: WebhookDelivery) {
        let mut ring = self
            .deliveries
            .lock()
            .expect("webhook deliveries mutex poisoned");
        ring.push_front(delivery);
        while ring.len() > MAX_DELIVERIES {
            ring.pop_back();
        }
    }

    /// Spawn a background task subscribing to `bus` and delivering matching events to enabled webhooks.
    pub fn spawn_listener(&self, bus: EventBus) -> JoinHandle<()> {
        let dispatcher = self.clone();
        let mut rx = bus.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        let event_name = daemon_event_name(&event);
                        let payload = match serde_json::to_value(&event) {
                            Ok(v) => v,
                            Err(err) => {
                                warn!(error = %err, "failed to serialize DaemonEvent for webhook");
                                continue;
                            }
                        };
                        let hooks = match dispatcher.storage.list_webhooks() {
                            Ok(h) => h,
                            Err(err) => {
                                warn!(error = %err, "failed to load webhooks from storage");
                                continue;
                            }
                        };

                        for hook in hooks {
                            if !hook.enabled || !event_matches(&hook.events, event_name) {
                                continue;
                            }
                            let d = dispatcher.clone();
                            let p = payload.clone();
                            let ev_name = event_name.to_string();
                            tokio::spawn(async move {
                                let res = d.deliver(&hook, &ev_name, &p).await;
                                debug!(
                                    webhook_id = %res.webhook_id,
                                    event = %res.event,
                                    ok = res.ok,
                                    status = ?res.status_code,
                                    "webhook delivery finished"
                                );
                            });
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "webhook listener lagged behind event bus");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        break;
                    }
                }
            }
        })
    }

    /// Deliver a JSON payload to a single webhook endpoint and record the outcome.
    pub async fn deliver(
        &self,
        hook: &WebhookRecord,
        event_name: &str,
        payload: &serde_json::Value,
    ) -> WebhookDelivery {
        let attempted_at = Utc::now();
        let started = Instant::now();

        if !is_valid_webhook_url(&hook.url) {
            let delivery = WebhookDelivery {
                id: Uuid::new_v4(),
                webhook_id: hook.id,
                url: hook.url.clone(),
                event: event_name.to_string(),
                status_code: None,
                ok: false,
                error: Some("invalid webhook URL scheme (expected http:// or https://)".into()),
                attempted_at,
                duration_ms: started.elapsed().as_millis() as u64,
            };
            self.record_delivery(delivery.clone());
            return delivery;
        }

        let body = match serde_json::to_vec(payload) {
            Ok(b) => b,
            Err(err) => {
                let delivery = WebhookDelivery {
                    id: Uuid::new_v4(),
                    webhook_id: hook.id,
                    url: hook.url.clone(),
                    event: event_name.to_string(),
                    status_code: None,
                    ok: false,
                    error: Some(format!("failed to serialize payload: {err}")),
                    attempted_at,
                    duration_ms: started.elapsed().as_millis() as u64,
                };
                self.record_delivery(delivery.clone());
                return delivery;
            }
        };

        let mut req = self
            .client
            .post(&hook.url)
            .header("Content-Type", "application/json")
            .header("X-FrameTray-Event", event_name);

        if let Some(secret) = hook.secret.as_deref().filter(|s| !s.is_empty()) {
            let sig = sign_payload(secret, &body);
            req = req.header("X-FrameTray-Signature-256", sig);
        }

        let delivery = match req.body(body).send().await {
            Ok(resp) => {
                let status = resp.status();
                let ok = status.is_success();
                WebhookDelivery {
                    id: Uuid::new_v4(),
                    webhook_id: hook.id,
                    url: hook.url.clone(),
                    event: event_name.to_string(),
                    status_code: Some(status.as_u16()),
                    ok,
                    error: if ok {
                        None
                    } else {
                        Some(format!("HTTP {}", status.as_u16()))
                    },
                    attempted_at,
                    duration_ms: started.elapsed().as_millis() as u64,
                }
            }
            Err(err) => WebhookDelivery {
                id: Uuid::new_v4(),
                webhook_id: hook.id,
                url: hook.url.clone(),
                event: event_name.to_string(),
                status_code: None,
                ok: false,
                error: Some(err.to_string()),
                attempted_at,
                duration_ms: started.elapsed().as_millis() as u64,
            },
        };

        self.record_delivery(delivery.clone());
        delivery
    }

    /// Send a synthetic test delivery to the given webhook.
    pub async fn send_test(&self, hook: &WebhookRecord) -> WebhookDelivery {
        let payload = serde_json::json!({
            "type": "webhook.test",
            "webhook_id": hook.id,
            "timestamp": Utc::now().to_rfc3339(),
            "message": "FrameTray webhook test delivery"
        });
        self.deliver(hook, "webhook.test", &payload).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_payload_matches_rfc_vector() {
        // HMAC-SHA256("key", "The quick brown fox jumps over the lazy dog")
        let sig = sign_payload("key", b"The quick brown fox jumps over the lazy dog");
        assert_eq!(
            sig,
            "sha256=f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[test]
    fn event_matching_rules() {
        assert!(event_matches(&[], "frame_captured"));
        assert!(event_matches(&["*".into()], "session_ended"));
        assert!(event_matches(
            &["session_started".into(), "session_ended".into()],
            "session_ended"
        ));
        assert!(!event_matches(
            &["session_started".into()],
            "frame_captured"
        ));
    }

    #[test]
    fn delivery_ring_buffer_caps_at_50() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path()).unwrap();
        let dispatcher = WebhookDispatcher::new(storage);
        for i in 0..75 {
            dispatcher.record_delivery(WebhookDelivery {
                id: Uuid::new_v4(),
                webhook_id: Uuid::new_v4(),
                url: "http://127.0.0.1:9999/hook".into(),
                event: format!("ev_{i}"),
                status_code: Some(200),
                ok: true,
                error: None,
                attempted_at: Utc::now(),
                duration_ms: 1,
            });
        }
        let logs = dispatcher.deliveries();
        assert_eq!(logs.len(), MAX_DELIVERIES);
        assert_eq!(logs[0].event, "ev_74");
        assert_eq!(logs[49].event, "ev_25");
    }

    #[test]
    fn webhook_url_validation() {
        assert!(is_valid_webhook_url("http://127.0.0.1:8080/hook"));
        assert!(is_valid_webhook_url("https://example.com/hook"));
        assert!(!is_valid_webhook_url("file:///etc/passwd"));
        assert!(!is_valid_webhook_url("ftp://example.com"));
        assert!(!is_valid_webhook_url("http://"));
    }
}
