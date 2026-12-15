//! End-to-end encrypted push dispatcher triggered by `ChatRuntime` host attention events.

use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::DeviceId;
use nmd_chat::host_events::{HostAttentionEvent, HostEvent};
use nmd_chat::runtime::ChatRuntime;
use nmd_remote_core::protocol::RemotePushKind;
use nmd_remote_core::{build_bounded_push_payload, derive_collapse_id, seal_push_payload};
use nmd_storage::records::RemoteDevicePushUpdate;
use reqwest::Client;
use serde::Serialize;
use tokio::sync::{Semaphore, broadcast, watch};
use tracing::{debug, info, warn};
use url::Url;

use crate::host_service::RELAY_ACCESS_KEY_AAD;

const PUSH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_INFLIGHT_PUSHES: usize = 32;

#[derive(Serialize)]
struct RelayPushBody {
    token: String,
    environment: &'static str,
    host: String,
    sealed: String,
    collapse: String,
}

/// Subscribes to `ChatRuntime::subscribe_host_events()` and sends ChaCha20-Poly1305 sealed pushes.
pub struct PushDispatcher {
    shutdown_tx: watch::Sender<bool>,
}

impl PushDispatcher {
    pub fn start(runtime: Arc<ChatRuntime>, host_id: DeviceId) -> Self {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let http = Client::builder()
            .timeout(PUSH_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());

        let permits = Arc::new(Semaphore::new(MAX_INFLIGHT_PUSHES));

        let mut events_rx = runtime.subscribe_host_events();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    event = events_rx.recv() => {
                        match event {
                            Ok(HostEvent::Attention(attention)) => {
                                dispatch_attention(
                                    &runtime,
                                    &host_id,
                                    &http,
                                    &permits,
                                    &attention,
                                )
                                .await;
                            }
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });

        Self { shutdown_tx }
    }

    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for PushDispatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn dispatch_attention(
    runtime: &Arc<ChatRuntime>,
    host_id: &DeviceId,
    http: &Client,
    permits: &Arc<Semaphore>,
    event: &HostAttentionEvent,
) {
    let push_kind: RemotePushKind = event.kind.into();

    let cipher = Arc::clone(runtime.cipher());
    let cipher_read = Arc::clone(&cipher);

    let Ok(Some((show_output_preview, relay_auth, devices))) = runtime
        .db()
        .read(move |db| {
            let host_cfg = db.get_remote_host_config().ok().flatten();
            let host_enabled = host_cfg.as_ref().is_some_and(|cfg| cfg.enabled);

            let (mobile_pref, show_output_preview) =
                db.get_preferences().ok().map_or((false, true), |prefs| {
                    (prefs.notify_mobile_push, prefs.notify_show_output_preview)
                });

            if !host_enabled || !mobile_pref {
                return Ok(None);
            }

            let relay_auth = host_cfg.and_then(|cfg| {
                let enc = cfg.relay_access_key_enc?;
                let key = cipher_read.decrypt_with_aad(&enc, RELAY_ACCESS_KEY_AAD)?;

                if key.trim().is_empty() {
                    return None;
                }

                let mut urls = Vec::new();

                for candidate in [cfg.relay_url.as_deref(), cfg.relay_fallback_url.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    let trimmed = candidate.trim();

                    if !trimmed.is_empty() && !urls.iter().any(|u| u == trimmed) {
                        urls.push(trimmed.to_string());
                    }
                }

                if urls.is_empty() {
                    return None;
                }

                Some((urls, key))
            });

            let devices = db.list_remote_paired_devices().unwrap_or_default();

            Ok(Some((show_output_preview, relay_auth, devices)))
        })
        .await
    else {
        return;
    };

    let push_body = resolve_push_body(push_kind, &event.body, show_output_preview);

    let payload = build_bounded_push_payload(
        host_id.clone(),
        event.chat_id.clone(),
        push_kind,
        &event.title,
        push_body,
        event.at_ms,
    );

    let collapse = derive_collapse_id(&event.chat_id);

    for device in devices {
        if !device.push_kinds.contains(&push_kind) {
            continue;
        }

        let (Some(endpoint), Some(token), Some(env), Some(enc_key)) = (
            device.push_endpoint,
            device.push_token,
            device.push_environment,
            device.push_key_enc,
        ) else {
            continue;
        };

        let aad = push_key_aad(&device.device_id);

        let Some(raw_key) = cipher.decrypt_bytes_with_aad(&enc_key, aad.as_bytes()) else {
            warn!(device = %device.device_id.as_str(), "failed to decrypt device push key");

            continue;
        };

        let Ok(key_arr): Result<[u8; 32], _> = raw_key.try_into() else {
            continue;
        };

        let Ok(sealed) = seal_push_payload(&key_arr, &payload) else {
            continue;
        };

        let body = RelayPushBody {
            token,
            environment: env.as_str(),
            host: host_id.as_str().to_string(),
            sealed,
            collapse: collapse.clone(),
        };

        let Ok(json) = serde_json::to_vec(&body) else {
            continue;
        };

        let Ok(permit) = Arc::clone(permits).try_acquire_owned() else {
            debug!("dropping push notification: concurrency cap reached");

            break;
        };

        let http_clone = http.clone();
        let runtime_clone = Arc::clone(runtime);
        let device_id = device.device_id;

        let bearer = relay_auth.as_ref().and_then(|(relay_urls, key)| {
            should_attach_relay_bearer(&endpoint, relay_urls).then(|| key.clone())
        });

        tokio::spawn(async move {
            let _permit = permit;

            let mut req = http_clone
                .post(&endpoint)
                .header("content-type", "application/json")
                .body(json);

            if let Some(access_key) = bearer {
                req = req.header("authorization", format!("Bearer {access_key}"));
            }

            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    info!(
                        device = %device_id.as_str(),
                        endpoint = %endpoint,
                        status = resp.status().as_u16(),
                        "push notification delivered"
                    );
                }
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let text = resp.text().await.unwrap_or_default();

                    if is_invalid_token_response(status, &text) {
                        warn!(
                            %status,
                            body = %text,
                            device = %device_id.as_str(),
                            "push registration expired; clearing"
                        );

                        clear_invalid_push_registration(&runtime_clone, &device_id).await;
                    } else {
                        warn!(
                            %status,
                            body = %text,
                            endpoint = %endpoint,
                            device = %device_id.as_str(),
                            "push gateway rejected push"
                        );
                    }
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        endpoint = %endpoint,
                        device = %device_id.as_str(),
                        "push HTTP request failed"
                    );
                }
            }
        });
    }
}

fn resolve_push_body(kind: RemotePushKind, raw_body: &str, show_output_preview: bool) -> &str {
    if show_output_preview {
        return raw_body;
    }

    match kind {
        RemotePushKind::TurnFinished => "Turn completed",
        RemotePushKind::TurnFailed => "Turn failed",
        RemotePushKind::ApprovalNeeded => "Approval needed",
        RemotePushKind::QuestionAsked => "Question asked",
        RemotePushKind::ArtifactReviewNeeded => "Review ready",
    }
}

pub fn push_key_aad(device_id: &DeviceId) -> String {
    format!("remote:push_key:{}", device_id.as_str())
}

fn normalize_http_origin(raw: &str) -> Option<(String, String, Option<u16>)> {
    let parsed = Url::parse(raw.trim()).ok()?;

    let scheme = match parsed.scheme() {
        "http" | "ws" => "http",
        "https" | "wss" => "https",
        _ => return None,
    };

    let host = parsed.host_str()?.to_ascii_lowercase();

    Some((scheme.to_string(), host, parsed.port_or_known_default()))
}

fn should_attach_relay_bearer(endpoint: &str, relay_urls: &[String]) -> bool {
    let Some(ep) = normalize_http_origin(endpoint) else {
        return false;
    };

    relay_urls
        .iter()
        .filter_map(|raw| normalize_http_origin(raw))
        .any(|relay| ep == relay)
}

fn is_invalid_token_response(status: u16, body: &str) -> bool {
    status == 404
        || status == 410
        || (status == 400
            && (body.contains("BadDeviceToken")
                || body.contains("DeviceTokenNotForTopic")
                || body.contains("Unregistered")))
}

async fn clear_invalid_push_registration(runtime: &ChatRuntime, device_id: &DeviceId) {
    let device_id = device_id.clone();

    let _ = runtime
        .db()
        .write(move |db| {
            db.update_remote_paired_device_push(&RemoteDevicePushUpdate {
                device_id,
                push_endpoint: None,
                push_token: None,
                push_environment: None,
                push_key_enc: None,
                push_kinds: Vec::new(),
            })
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attaches_relay_bearer_only_for_matching_origin() {
        let relays = vec![
            "https://relay-vps.f32.io".to_string(),
            "https://nmd-relay.f32.io".to_string(),
        ];

        assert!(should_attach_relay_bearer(
            "https://nmd-relay.f32.io/v3/webpush",
            &relays,
        ));
        assert!(should_attach_relay_bearer(
            "https://relay-vps.f32.io/v3/webpush",
            &["wss://relay-vps.f32.io/".to_string()],
        ));
        assert!(!should_attach_relay_bearer(
            "https://evil.example/v3/webpush",
            &relays,
        ));
        assert!(!should_attach_relay_bearer(
            "http://nmd-relay.f32.io/v3/webpush",
            &relays,
        ));
    }

    #[test]
    fn recognizes_expired_webpush_and_apns_statuses() {
        assert!(is_invalid_token_response(404, ""));
        assert!(is_invalid_token_response(410, ""));
        assert!(is_invalid_token_response(400, "BadDeviceToken"));
        assert!(!is_invalid_token_response(500, "internal error"));
    }

    #[test]
    fn resolve_push_body_hides_harness_output_when_preview_disabled() {
        assert_eq!(
            resolve_push_body(RemotePushKind::TurnFinished, "Secret output", true),
            "Secret output"
        );
        assert_eq!(
            resolve_push_body(RemotePushKind::TurnFinished, "Secret output", false),
            "Turn completed"
        );
        assert_eq!(
            resolve_push_body(RemotePushKind::ApprovalNeeded, "rm -rf /tmp/a", false),
            "Approval needed"
        );
        assert_eq!(
            resolve_push_body(RemotePushKind::QuestionAsked, "Deploy to prod?", false),
            "Question asked"
        );
    }
}
