//! End-to-end encrypted push dispatcher triggered by `AppRuntime` host attention events.

use std::sync::Arc;
use std::time::Duration;

use nmd_protocol::id::DeviceId;
use nmd_protocol::remote::{RemotePushEnvironment, RemotePushKind};
use nmd_remote_core::{build_bounded_push_payload, derive_collapse_id, seal_push_payload};
use nmd_runtime::app_runtime::AppRuntime;
use nmd_runtime::host_events::{HostAttentionEvent, HostEvent};
use nmd_storage::records::RemoteDevicePushUpdate;
use reqwest::Client;
use serde::Serialize;
use tokio::sync::{Semaphore, broadcast, watch};
use tracing::{debug, warn};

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

/// Subscribes to `AppRuntime::subscribe_host_events()` and sends ChaCha20-Poly1305 sealed pushes.
pub struct PushDispatcher {
    shutdown_tx: watch::Sender<bool>,
}

impl PushDispatcher {
    pub fn start(runtime: Arc<AppRuntime>, host_id: DeviceId) -> Self {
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
                                );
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

fn dispatch_attention(
    runtime: &Arc<AppRuntime>,
    host_id: &DeviceId,
    http: &Client,
    permits: &Arc<Semaphore>,
    event: &HostAttentionEvent,
) {
    let push_kind: RemotePushKind = event.kind.into();

    let (enabled, notify_mobile, devices) = {
        let db = runtime.db().lock();

        let host_enabled = db
            .get_remote_host_config()
            .ok()
            .flatten()
            .is_some_and(|cfg| cfg.enabled);

        let mobile_pref = db
            .get_persisted_app_state()
            .ok()
            .is_some_and(|state| state.preferences.notify_mobile_push);

        if !host_enabled || !mobile_pref {
            return;
        }

        let devices = db.list_remote_paired_devices().unwrap_or_default();

        (host_enabled, mobile_pref, devices)
    };

    if !enabled || !notify_mobile {
        return;
    }

    let payload = build_bounded_push_payload(
        host_id.clone(),
        event.chat_id.clone(),
        push_kind,
        &event.title,
        &event.body,
        event.at_ms,
    );

    let collapse = derive_collapse_id(&event.chat_id);
    let cipher = runtime.cipher();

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

        tokio::spawn(async move {
            let _permit = permit;

            match http_clone
                .post(&endpoint)
                .header("content-type", "application/json")
                .body(json)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {}
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let text = resp.text().await.unwrap_or_default();

                    if is_invalid_token_response(status, &text) {
                        clear_invalid_push_registration(&runtime_clone, &device_id);
                    } else {
                        debug!(%status, device = %device_id.as_str(), "push gateway rejected push");
                    }
                }
                Err(err) => {
                    debug!(error = %err, device = %device_id.as_str(), "push HTTP request failed");
                }
            }
        });
    }
}

pub fn push_key_aad(device_id: &DeviceId) -> String {
    format!("remote:push_key:{}", device_id.as_str())
}

fn is_invalid_token_response(status: u16, body: &str) -> bool {
    status == 410
        || (status == 400
            && (body.contains("BadDeviceToken")
                || body.contains("DeviceTokenNotForTopic")
                || body.contains("Unregistered")))
}

fn clear_invalid_push_registration(runtime: &AppRuntime, device_id: &DeviceId) {
    let _ = runtime
        .db()
        .lock()
        .update_remote_paired_device_push(&RemoteDevicePushUpdate {
            device_id: device_id.clone(),
            push_endpoint: None,
            push_token: None,
            push_environment: None,
            push_key_enc: None,
            push_kinds: Vec::new(),
        });
}

#[allow(dead_code)]
fn _assert_env_str(env: RemotePushEnvironment) -> &'static str {
    env.as_str()
}
