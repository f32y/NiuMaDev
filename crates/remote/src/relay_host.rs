//! Persistent host-side v4 Relay control connection, warm standby data pool, and on-demand acceptor.

pub use crate::utils::to_ws_origin;

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::{SinkExt, StreamExt};
use nmd_base::id::DeviceId;
use nmd_remote_core::protocol::RemoteRelayStatus;
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Request};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_tls_with_config};
use tracing::{debug, warn};

use crate::error::RemoteTransportError;
use crate::utils::shared_tls_connector;

const CONTROL_PING_INTERVAL: Duration = Duration::from_secs(25);
const CONTROL_PONG_TIMEOUT: Duration = Duration::from_secs(10);
const STANDBY_PING_INTERVAL: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const BACKOFF_SECS: &[u64] = &[1, 2, 4, 8, 15, 30];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayRuntimeStatus {
    pub status: RemoteRelayStatus,
    pub last_error: Option<String>,
}

pub struct IncomingRelaySocket {
    pub stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    pub conn_id: String,
    pub prefetched_init: Option<Vec<u8>>,
}

#[derive(Deserialize)]
struct ControlFrame {
    t: String,
    #[serde(default)]
    id: Option<String>,
}

/// Manages the host's control WebSocket and warm standby data socket to a v4 Relay.
pub struct RelayHostClient {
    shutdown_tx: watch::Sender<bool>,
}

impl RelayHostClient {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        relay_url: String,
        access_key: String,
        host_token: String,
        host_id: DeviceId,
        host_name: String,
        host_platform: &'static str,
        incoming_tx: mpsc::Sender<IncomingRelaySocket>,
        status_tx: watch::Sender<RelayRuntimeStatus>,
    ) -> Result<Self, RemoteTransportError> {
        let ws_origin = to_ws_origin(&relay_url)?;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        tokio::spawn(async move {
            let mut attempt: usize = 0;

            loop {
                if *shutdown_rx.borrow() {
                    break;
                }

                let _ = status_tx.send(RelayRuntimeStatus {
                    status: RemoteRelayStatus::Connecting,
                    last_error: None,
                });
                let control_url = format!("{ws_origin}/v4/host/{}", host_id.as_str());

                let request = match build_relay_control_request(
                    &control_url,
                    &access_key,
                    &host_token,
                    &host_name,
                    host_platform,
                ) {
                    Ok(req) => req,
                    Err(err) => {
                        let _ = status_tx.send(RelayRuntimeStatus {
                            status: RemoteRelayStatus::Error,
                            last_error: Some(err.to_string()),
                        });
                        break;
                    }
                };

                let connect_result = timeout(
                    CONNECT_TIMEOUT,
                    connect_async_tls_with_config(
                        request,
                        None,
                        true,
                        Some(shared_tls_connector()),
                    ),
                )
                .await;

                match connect_result {
                    Ok(Ok((mut ws, _))) => {
                        attempt = 0;
                        let _ = status_tx.send(RelayRuntimeStatus {
                            status: RemoteRelayStatus::Connected,
                            last_error: None,
                        });
                        let mut waiting_pong = false;
                        let (standby_stop_tx, standby_stop_rx) = watch::channel(false);
                        let (replenish_tx, mut replenish_rx) = mpsc::channel::<()>(8);

                        // Pre-open 1 warm standby socket so the first client avoids Relay -> Host RTT.
                        spawn_standby_socket(
                            ws_origin.clone(),
                            host_id.clone(),
                            access_key.clone(),
                            host_token.clone(),
                            incoming_tx.clone(),
                            replenish_tx.clone(),
                            standby_stop_rx.clone(),
                            Duration::ZERO,
                        );

                        let mut standby_count = 1usize;

                        loop {
                            let wait = if waiting_pong {
                                CONTROL_PONG_TIMEOUT
                            } else {
                                CONTROL_PING_INTERVAL
                            };

                            tokio::select! {
                                changed = shutdown_rx.changed() => {
                                    if changed.is_err() || *shutdown_rx.borrow() {
                                        let _ = standby_stop_tx.send(true);
                                        let _ = ws.close(None).await;
                                        return;
                                    }
                                }

                                Some(()) = replenish_rx.recv() => {
                                    standby_count = standby_count.saturating_sub(1);

                                    if standby_count == 0 {
                                        spawn_standby_socket(
                                            ws_origin.clone(),
                                            host_id.clone(),
                                            access_key.clone(),
                                            host_token.clone(),
                                            incoming_tx.clone(),
                                            replenish_tx.clone(),
                                            standby_stop_rx.clone(),
                                            Duration::from_millis(50),
                                        );

                                        standby_count = 1;
                                    }
                                }

                                _ = sleep(wait) => {
                                    if waiting_pong {
                                        warn!("relay control pong timed out; reconnecting");
                                        break;
                                    }
                                    if ws.send(Message::Text(r#"{"t":"ping"}"#.into())).await.is_err() {
                                        break;
                                    }

                                    waiting_pong = true;
                                }

                                msg = ws.next() => {
                                    match msg {
                                        Some(Ok(Message::Text(text))) => {
                                            if let Ok(ctrl) = serde_json::from_str::<ControlFrame>(&text) {
                                                match ctrl.t.as_str() {
                                                    "pong" => {
                                                        waiting_pong = false;
                                                    }
                                                    "replenish" => {
                                                        if standby_count == 0 {
                                                            spawn_standby_socket(
                                                                ws_origin.clone(),
                                                                host_id.clone(),
                                                                access_key.clone(),
                                                                host_token.clone(),
                                                                incoming_tx.clone(),
                                                                replenish_tx.clone(),
                                                                standby_stop_rx.clone(),
                                                                Duration::ZERO,
                                                            );

                                                            standby_count = 1;
                                                        }
                                                    }
                                                    "conn" => {
                                                        if let Some(conn_id) = ctrl.id {
                                                            spawn_accept_data_socket(
                                                                ws_origin.clone(),
                                                                host_id.clone(),
                                                                conn_id,
                                                                access_key.clone(),
                                                                host_token.clone(),
                                                                incoming_tx.clone(),
                                                            );
                                                        }
                                                    }
                                                    _ => {}
                                                }
                                            }
                                        }
                                        Some(Ok(Message::Ping(data))) => {
                                            let _ = ws.send(Message::Pong(data)).await;
                                        }
                                        Some(Ok(Message::Pong(_))) => {
                                            waiting_pong = false;
                                        }
                                        Some(Ok(Message::Close(_))) | None => break,
                                        Some(Err(err)) => {
                                            warn!(error = %err, "relay control stream error");
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }

                        let _ = standby_stop_tx.send(true);
                        let _ = status_tx.send(RelayRuntimeStatus {
                            status: RemoteRelayStatus::Connecting,
                            last_error: Some("Relay disconnected, reconnecting…".to_string()),
                        });
                    }
                    Ok(Err(err)) => {
                        let _ = status_tx.send(RelayRuntimeStatus {
                            status: RemoteRelayStatus::Error,
                            last_error: Some(err.to_string()),
                        });
                    }
                    Err(_) => {
                        let _ = status_tx.send(RelayRuntimeStatus {
                            status: RemoteRelayStatus::Error,
                            last_error: Some("Relay connection timed out".to_string()),
                        });
                    }
                }

                let backoff = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];
                attempt = attempt.saturating_add(1);

                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    _ = sleep(Duration::from_secs(backoff)) => {}
                }
            }

            let _ = status_tx.send(RelayRuntimeStatus {
                status: RemoteRelayStatus::Disabled,
                last_error: None,
            });
        });

        Ok(Self { shutdown_tx })
    }

    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for RelayHostClient {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_standby_socket(
    ws_origin: String,
    host_id: DeviceId,
    access_key: String,
    host_token: String,
    incoming_tx: mpsc::Sender<IncomingRelaySocket>,
    replenish_tx: mpsc::Sender<()>,
    mut stop_rx: watch::Receiver<bool>,
    initial_delay: Duration,
) {
    tokio::spawn(async move {
        if !initial_delay.is_zero() {
            tokio::select! {
                _ = stop_rx.changed() => return,
                _ = sleep(initial_delay) => {}
            }
        }

        if *stop_rx.borrow() {
            return;
        }

        let standby_url = format!("{ws_origin}/v4/host/{}/standby", host_id.as_str());

        let Ok(request) = build_relay_request(&standby_url, &access_key, &host_token) else {
            return;
        };

        let Ok(Ok((mut stream, _))) = timeout(
            CONNECT_TIMEOUT,
            connect_async_tls_with_config(request, None, true, Some(shared_tls_connector())),
        )
        .await
        else {
            debug!("failed to open relay standby socket");
            tokio::select! {
                _ = stop_rx.changed() => return,
                _ = sleep(Duration::from_secs(5)) => {}
            }

            if !*stop_rx.borrow() {
                let _ = replenish_tx.try_send(());
            }

            return;
        };

        loop {
            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        let _ = stream.close(None).await;
                        return;
                    }
                }

                _ = sleep(STANDBY_PING_INTERVAL) => {
                    if stream.send(Message::Text(r#"{"t":"ping"}"#.into())).await.is_err() {
                        break;
                    }
                }

                msg = stream.next() => {
                    match msg {
                        Some(Ok(Message::Binary(first_bytes))) => {
                            let _ = replenish_tx.try_send(());

                            let _ = incoming_tx
                                .send(IncomingRelaySocket {
                                    stream,
                                    conn_id: "standby".to_string(),
                                    prefetched_init: Some(first_bytes.to_vec()),
                                })
                                .await;

                            return;
                        }
                        Some(Ok(Message::Ping(data))) => {
                            if stream.send(Message::Pong(data)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Text(_))) | Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    }
                }
            }
        }

        if !*stop_rx.borrow() {
            tokio::select! {
                _ = stop_rx.changed() => return,
                _ = sleep(Duration::from_secs(2)) => {}
            }

            if !*stop_rx.borrow() {
                let _ = replenish_tx.try_send(());
            }
        }
    });
}

fn spawn_accept_data_socket(
    ws_origin: String,
    host_id: DeviceId,
    conn_id: String,
    access_key: String,
    host_token: String,
    incoming_tx: mpsc::Sender<IncomingRelaySocket>,
) {
    tokio::spawn(async move {
        let accept_url = format!("{ws_origin}/v4/host/{}/accept/{conn_id}", host_id.as_str());

        let Ok(request) = build_relay_request(&accept_url, &access_key, &host_token) else {
            return;
        };

        match timeout(
            CONNECT_TIMEOUT,
            connect_async_tls_with_config(request, None, true, Some(shared_tls_connector())),
        )
        .await
        {
            Ok(Ok((stream, _))) => {
                let _ = incoming_tx
                    .send(IncomingRelaySocket {
                        stream,
                        conn_id,
                        prefetched_init: None,
                    })
                    .await;
            }
            Ok(Err(err)) => {
                debug!(%conn_id, error = %err, "failed to open relay accept data socket");
            }
            Err(_) => {
                debug!(%conn_id, "relay accept data socket timed out");
            }
        }
    });
}

fn build_relay_control_request(
    ws_url: &str,
    access_key: &str,
    host_token: &str,
    host_name: &str,
    host_platform: &str,
) -> Result<Request<()>, RemoteTransportError> {
    let mut request = build_relay_request(ws_url, access_key, host_token)?;
    let trimmed_name = host_name.trim();

    if !trimmed_name.is_empty() {
        let truncated: String = trimmed_name.chars().take(64).collect();
        let encoded = URL_SAFE_NO_PAD.encode(truncated.as_bytes());
        if let Ok(val) = HeaderValue::from_str(&encoded) {
            request.headers_mut().insert("x-host-name", val);
        }
    }

    if let Ok(val) = HeaderValue::from_str(host_platform) {
        request.headers_mut().insert("x-host-platform", val);
    }

    Ok(request)
}

fn build_relay_request(
    ws_url: &str,
    access_key: &str,
    host_token: &str,
) -> Result<Request<()>, RemoteTransportError> {
    let mut request = ws_url
        .into_client_request()
        .map_err(|err| RemoteTransportError::Config(format!("invalid relay URL: {err}")))?;
    let auth_value = HeaderValue::from_str(&format!("Bearer {access_key}"))
        .map_err(|err| RemoteTransportError::Config(format!("invalid relay access key: {err}")))?;
    let host_token_value = HeaderValue::from_str(host_token)
        .map_err(|err| RemoteTransportError::Config(format!("invalid host token: {err}")))?;
    request.headers_mut().insert("authorization", auth_value);
    request
        .headers_mut()
        .insert("x-host-token", host_token_value);

    Ok(request)
}
