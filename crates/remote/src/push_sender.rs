//! End-to-end encrypted push dispatcher triggered by `ChatRuntime` host attention events.

use std::sync::Arc;
use std::time::Duration;

use chrono::{Datelike, Local, Timelike};
use nmd_base::id::DeviceId;
use nmd_chat::host_events::{HostAttentionEvent, HostEvent};
use nmd_chat::runtime::ChatRuntime;
use nmd_protocol::remote::{MobilePushQuietHours, format_time_of_day};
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
    let (day_index_from_monday, minute_of_day) = current_local_schedule_time();

    dispatch_attention_at(
        runtime,
        host_id,
        http,
        permits,
        event,
        day_index_from_monday,
        minute_of_day,
    )
    .await;
}

fn current_local_schedule_time() -> (u8, u16) {
    let now = Local::now();
    let day_index = now.weekday().num_days_from_monday() as u8;
    let minute_of_day = (now.hour() * 60 + now.minute()) as u16;

    (day_index, minute_of_day)
}

/// Evaluates whether `quiet_hours` is active right now in the host's local timezone.
pub fn is_quiet_hours_active_now(quiet_hours: MobilePushQuietHours) -> bool {
    if !quiet_hours.enabled {
        return false;
    }

    let (day_index, minute_of_day) = current_local_schedule_time();

    quiet_hours.is_active_at(day_index, minute_of_day)
}

async fn dispatch_attention_at(
    runtime: &Arc<ChatRuntime>,
    host_id: &DeviceId,
    http: &Client,
    permits: &Arc<Semaphore>,
    event: &HostAttentionEvent,
    day_index_from_monday: u8,
    minute_of_day: u16,
) {
    let push_kind: RemotePushKind = event.kind.into();
    let chat_id_for_log = event.chat_id.clone();

    let cipher = Arc::clone(runtime.cipher());
    let cipher_read = Arc::clone(&cipher);

    let Ok(Some((show_output_preview, relay_auth, devices))) = runtime
        .db()
        .read(move |db| {
            let host_cfg = db.get_remote_host_config().ok().flatten();
            let host_enabled = host_cfg.as_ref().is_some_and(|cfg| cfg.enabled);

            let (mobile_pref, show_output_preview, quiet_hours) = db.get_preferences().ok().map_or(
                (false, true, MobilePushQuietHours::default()),
                |prefs| {
                    (
                        prefs.notify_mobile_push,
                        prefs.notify_show_output_preview,
                        prefs.notify_mobile_push_quiet_hours,
                    )
                },
            );

            if !host_enabled || !mobile_pref {
                return Ok(None);
            }

            if quiet_hours.is_active_at(day_index_from_monday, minute_of_day) {
                debug!(
                    chat_id = %chat_id_for_log.as_str(),
                    kind = ?push_kind,
                    start = %format_time_of_day(quiet_hours.start_minute),
                    end = %format_time_of_day(quiet_hours.end_minute),
                    weekdays = quiet_hours.weekdays,
                    "skipping mobile push during quiet hours"
                );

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

    #[tokio::test]
    async fn dispatch_attention_skips_during_quiet_hours_and_sends_outside() {
        use nmd_base::id::{ChatId, WorkspaceId};
        use nmd_chat::host_events::HostAttentionKind;
        use nmd_chat::runtime::ChatRuntimeConfig;
        use nmd_protocol::remote::{
            MobilePushQuietHoursPatch, QUIET_HOURS_WEEKDAYS_WORKDAYS, RemoteDevicePlatform,
            RemotePushEnvironment,
        };
        use nmd_storage::Database;
        use nmd_storage::blob_store::BlobStore;
        use nmd_storage::html_render_store::HtmlRenderStore;
        use nmd_storage::preferences::AppPreferencesPatch;
        use nmd_storage::records::{StoredRemoteHostConfig, StoredRemotePairedDevice};
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::mpsc;
        use tokio::time::timeout;

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
        let html_renders = Arc::new(HtmlRenderStore::open(dir.path().join("html")).unwrap());

        let runtime = ChatRuntime::start(ChatRuntimeConfig::new(db, blobs, html_renders))
            .await
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (hit_tx, mut hit_rx) = mpsc::unbounded_channel::<()>();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };

                let mut buf = [0u8; 2048];

                let _ = socket.read(&mut buf).await;

                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;

                let _ = hit_tx.send(());
            }
        });

        let device_id = DeviceId::from("dev-1");
        let aad = push_key_aad(&device_id);

        let enc_key = runtime
            .cipher()
            .encrypt_bytes_with_aad(&[7u8; 32], aad.as_bytes())
            .unwrap();

        let endpoint = format!("http://{addr}/push");

        runtime
            .db()
            .write(move |db| {
                db.upsert_remote_host_config(&StoredRemoteHostConfig {
                    enabled: true,
                    device_name: "Host".to_string(),
                    lan_enabled: false,
                    lan_port: 47470,
                    lan_announce: false,
                    lan_wss_urls: Vec::new(),
                    web_app_url: None,
                    relay_url: None,
                    relay_fallback_url: None,
                    relay_access_key_enc: None,
                    relay_host_token_enc: None,
                    device_private_key_enc: Vec::new(),
                    device_public_key_b64: "pub".to_string(),
                    wt_cert_current: None,
                    wt_cert_next: None,
                    updated_at_ms: 1,
                })?;

                db.upsert_remote_paired_device(&StoredRemotePairedDevice {
                    device_id: device_id.clone(),
                    public_key_b64: "client-pub".to_string(),
                    name: "iPhone".to_string(),
                    platform: RemoteDevicePlatform::Ios,
                    app_version: "1.0.0".to_string(),
                    paired_at_ms: 1,
                    last_seen_at_ms: 1,
                    last_hello_ms: 1,
                    push_endpoint: Some(endpoint),
                    push_token: Some("tok".to_string()),
                    push_environment: Some(RemotePushEnvironment::Production),
                    push_key_enc: Some(enc_key),
                    push_kinds: vec![RemotePushKind::TurnFinished],
                })?;

                db.patch_preferences(
                    AppPreferencesPatch {
                        notify_mobile_push: Some(true),
                        notify_mobile_push_quiet_hours: Some(MobilePushQuietHoursPatch {
                            enabled: Some(true),
                            start_minute: Some(22 * 60 + 45),
                            end_minute: Some(7 * 60 + 15),
                            weekdays: Some(QUIET_HOURS_WEEKDAYS_WORKDAYS),
                        }),
                        ..AppPreferencesPatch::default()
                    },
                    2,
                )?;

                Ok(())
            })
            .await
            .unwrap();

        let http = Client::builder().timeout(PUSH_TIMEOUT).build().unwrap();
        let permits = Arc::new(Semaphore::new(MAX_INFLIGHT_PUSHES));
        let host_id = DeviceId::from("host-1");

        let event = HostAttentionEvent {
            chat_id: ChatId::from("chat-1"),
            workspace_id: WorkspaceId::from("ws-1"),
            chat_title: "Chat 1".to_string(),
            kind: HostAttentionKind::TurnFinished,
            title: "Build done".to_string(),
            body: "All green".to_string(),
            at_ms: 100,
        };

        // Saturday (5) 03:00 falls in Friday night's quiet window -> suppressed.
        dispatch_attention_at(&runtime, &host_id, &http, &permits, &event, 5, 3 * 60).await;

        assert!(
            timeout(Duration::from_millis(120), hit_rx.recv())
                .await
                .is_err(),
            "push should be suppressed during Friday overnight quiet hours"
        );

        // Saturday (5) 07:15 is the exclusive end boundary -> delivered.
        dispatch_attention_at(&runtime, &host_id, &http, &permits, &event, 5, 7 * 60 + 15).await;

        assert!(
            timeout(Duration::from_secs(2), hit_rx.recv())
                .await
                .is_ok_and(|hit| hit.is_some()),
            "push should be delivered once quiet hours end"
        );

        // Saturday (5) 23:30 is outside workday-only schedule -> delivered.
        dispatch_attention_at(&runtime, &host_id, &http, &permits, &event, 5, 23 * 60 + 30).await;

        assert!(
            timeout(Duration::from_secs(2), hit_rx.recv())
                .await
                .is_ok_and(|hit| hit.is_some()),
            "push should be delivered on unselected weekday evenings"
        );

        server.abort();
    }
}
