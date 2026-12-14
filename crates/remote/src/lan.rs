//! LAN IPv4 interface ranking and `/v3` WebSocket listener.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use if_addrs::get_if_addrs;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, accept_hdr_async_with_config};
use tracing::{debug, warn};

use crate::error::RemoteTransportError;

const MAX_UNAUTHENTICATED_HANDSHAKES: usize = 16;
const LAN_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_WS_FRAME_BYTES: usize = 65_535 + 1024;
const WS_PATH_V3: &str = "/v3";

/// Lists reachable LAN IPv4 `ip:port` endpoints sorted with private physical NICs first.
pub fn enumerate_lan_addresses(port: u16) -> Vec<String> {
    let Ok(ifaces) = get_if_addrs() else {
        return Vec::new();
    };

    let mut ranked: Vec<(u8, Ipv4Addr)> = Vec::new();

    for iface in ifaces {
        if iface.is_loopback() || is_ignored_interface(&iface.name) {
            continue;
        }

        let IpAddr::V4(ip) = iface.ip() else {
            continue;
        };

        if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || is_fake_ip_tun(ip) {
            continue;
        }

        let priority = address_priority(ip);

        if !ranked.iter().any(|(_, existing)| *existing == ip) {
            ranked.push((priority, ip));
        }
    }

    ranked.sort_by_key(|(priority, ip)| (*priority, ip.octets()));

    ranked
        .into_iter()
        .map(|(_, ip)| format!("{ip}:{port}"))
        .collect()
}

fn is_ignored_interface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();

    lower.starts_with("utun")
        || lower.starts_with("tun")
        || lower.starts_with("tap")
        || lower.starts_with("wg")
        || lower.starts_with("docker")
        || lower.starts_with("br-")
        || lower.starts_with("veth")
        || lower.starts_with("vethernet")
        || lower.starts_with("wsl")
        || lower.starts_with("awdl")
        || lower.starts_with("llw")
        || lower.starts_with("bridge")
}

/// Excludes `198.18.0.0/15` commonly reserved by fake-IP proxy TUN interfaces.
fn is_fake_ip_tun(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();

    a == 198 && (b == 18 || b == 19)
}

fn address_priority(ip: Ipv4Addr) -> u8 {
    let [a, b, _, _] = ip.octets();

    if a == 192 && b == 168 {
        0
    } else if a == 10 {
        1
    } else if a == 172 && (16..=31).contains(&b) {
        2
    } else if a == 100 && (64..=127).contains(&b) {
        // CGNAT / Tailscale-style overlay addresses come after direct LAN subnets.
        3
    } else {
        4
    }
}

pub struct IncomingLanSocket {
    pub stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    pub peer_addr: SocketAddr,
}

/// Running LAN WebSocket listener bound to `0.0.0.0:<port>`.
pub struct LanWebSocketServer {
    bound_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl LanWebSocketServer {
    pub async fn bind(
        bind_addr: SocketAddr,
        incoming_tx: mpsc::Sender<IncomingLanSocket>,
    ) -> Result<Self, RemoteTransportError> {
        let listener = TcpListener::bind(bind_addr).await?;
        let bound_addr = listener.local_addr()?;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let handshake_slots = Arc::new(Semaphore::new(MAX_UNAUTHENTICATED_HANDSHAKES));

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;

                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    accepted = listener.accept() => {
                        let (tcp, peer_addr) = match accepted {
                            Ok(pair) => pair,
                            Err(err) => {
                                warn!(error = %err, "LAN TCP accept failed");

                                continue;
                            }
                        };

                        let Ok(permit) = Arc::clone(&handshake_slots).try_acquire_owned() else {
                            debug!(%peer_addr, "dropped LAN socket: unauthenticated cap reached");

                            continue;
                        };

                        let tx = incoming_tx.clone();

                        tokio::spawn(async move {
                            let _ = tcp.set_nodelay(true);

                            let ws_config = WebSocketConfig::default()
                                .max_message_size(Some(MAX_WS_FRAME_BYTES))
                                .max_frame_size(Some(MAX_WS_FRAME_BYTES));

                            let result = timeout(
                                LAN_HANDSHAKE_TIMEOUT,
                                accept_hdr_async_with_config(
                                    MaybeTlsStream::Plain(tcp),
                                    |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                                        if req.uri().path() != WS_PATH_V3 {
                                            let mut err = ErrorResponse::new(Some("not found".into()));

                                            *err.status_mut() = StatusCode::NOT_FOUND;

                                            return Err(err);
                                        }

                                        Ok(resp)
                                    },
                                    Some(ws_config),
                                ),
                            )
                            .await;

                            drop(permit);

                            match result {
                                Ok(Ok(stream)) => {
                                    let _ = tx.send(IncomingLanSocket { stream, peer_addr }).await;
                                }
                                Ok(Err(err)) => {
                                    debug!(%peer_addr, error = %err, "LAN WebSocket upgrade failed");
                                }
                                Err(_) => {
                                    debug!(%peer_addr, "LAN WebSocket upgrade timed out");
                                }
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            bound_addr,
            shutdown_tx,
            task: Some(task),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Stops the accept loop and waits for the underlying `TcpListener` to be dropped.
    pub async fn shutdown(mut self) {
        self.stop();

        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for LanWebSocketServer {
    fn drop(&mut self) {
        self.stop();

        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_ignored_interface;

    #[test]
    fn ignores_virtual_and_tunnel_interfaces_across_platforms() {
        assert!(is_ignored_interface("vEthernet (WSL)"));
        assert!(is_ignored_interface("vEthernet (Default Switch)"));
        assert!(is_ignored_interface("WSL"));
        assert!(is_ignored_interface("utun3"));
        assert!(is_ignored_interface("docker0"));
        assert!(!is_ignored_interface("Ethernet"));
        assert!(!is_ignored_interface("Wi-Fi"));
        assert!(!is_ignored_interface("en0"));
    }
}
