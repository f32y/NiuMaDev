//! Persistent host-side Cloudflare Relay control connection and per-client data socket acceptor.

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
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use tracing::{debug, warn};

use crate::error::RemoteTransportError;

const CONTROL_PING_INTERVAL: Duration = Duration::from_secs(25);
const CONTROL_PONG_TIMEOUT: Duration = Duration::from_secs(10);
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
}

#[derive(Deserialize)]
struct ControlFrame {
    t: String,
    #[serde(default)]
    id: Option<String>,
}

/// Manages the host's control WebSocket to a Cloudflare Relay worker.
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
                let control_url = format!("{ws_origin}/v3/host/{}", host_id.as_str());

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
                    connect_async_with_config(request, None, true),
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

                        loop {
                            let wait = if waiting_pong {
                                CONTROL_PONG_TIMEOUT
                            } else {
                                CONTROL_PING_INTERVAL
                            };

                            tokio::select! {
                                changed = shutdown_rx.changed() => {
                                    if changed.is_err() || *shutdown_rx.borrow() {
                                        let _ = ws.close(None).await;
                                        return;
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

fn spawn_accept_data_socket(
    ws_origin: String,
    host_id: DeviceId,
    conn_id: String,
    access_key: String,
    host_token: String,
    incoming_tx: mpsc::Sender<IncomingRelaySocket>,
) {
    tokio::spawn(async move {
        let accept_url = format!("{ws_origin}/v3/host/{}/accept/{conn_id}", host_id.as_str());

        let Ok(request) = build_relay_request(&accept_url, &access_key, &host_token) else {
            return;
        };

        match timeout(
            CONNECT_TIMEOUT,
            connect_async_with_config(request, None, true),
        )
        .await
        {
            Ok(Ok((stream, _))) => {
                let _ = incoming_tx
                    .send(IncomingRelaySocket { stream, conn_id })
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
