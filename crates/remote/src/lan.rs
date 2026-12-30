//! LAN IPv4 interface ranking and `/v3` WebSocket listener.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use if_addrs::{IfAddr, get_if_addrs};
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
pub(crate) const LAN_PATH_V3: &str = "/v3";

const IGNORED_IFACE_PREFIXES: &[&str] = &[
    "utun",
    "tun",
    "tap",
    "wg",
    "docker",
    "br-",
    "veth",
    "vethernet",
    "wsl",
    "awdl",
    "llw",
    "bridge",
];

/// Reachable physical LAN IPv4 interface discovered from OS network adapters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LanIpv4Interface {
    pub(crate) ip: Ipv4Addr,
    pub(crate) netmask: Ipv4Addr,
    pub(crate) index: Option<u32>,
}

impl LanIpv4Interface {
    /// Returns true when `peer` belongs to the same IPv4 subnet as this interface.
    pub(crate) fn contains(self, peer: Ipv4Addr) -> bool {
        let mask = u32::from(self.netmask);
        mask != 0 && (u32::from(peer) & mask) == (u32::from(self.ip) & mask)
    }
}

/// Lists reachable physical LAN IPv4 interfaces sorted with private physical NICs first.
pub(crate) fn enumerate_lan_ipv4_interfaces() -> Vec<LanIpv4Interface> {
    let Ok(ifaces) = get_if_addrs() else {
        return Vec::new();
    };

    let mut ranked: Vec<(u8, LanIpv4Interface)> = Vec::new();

    for iface in ifaces {
        if iface.is_loopback() || is_ignored_interface(&iface.name) {
            continue;
        }

        let IfAddr::V4(v4) = iface.addr else {
            continue;
        };

        let ip = v4.ip;

        if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || is_fake_ip_tun(ip) {
            continue;
        }

        let priority = address_priority(ip);

        if !ranked.iter().any(|(_, existing)| existing.ip == ip) {
            ranked.push((
                priority,
                LanIpv4Interface {
                    ip,
                    netmask: v4.netmask,
                    index: iface.index,
                },
            ));
        }
    }

    ranked.sort_by_key(|(priority, entry)| (*priority, entry.ip.octets()));

    ranked.into_iter().map(|(_, entry)| entry).collect()
}

/// Lists reachable LAN IPv4 `ip:port` endpoints sorted with private physical NICs first.
pub fn enumerate_lan_addresses(port: u16) -> Vec<String> {
    enumerate_lan_ipv4_interfaces()
        .into_iter()
        .map(|iface| format!("{}:{port}", iface.ip))
        .collect()
}

fn is_ignored_interface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    IGNORED_IFACE_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

/// Excludes `198.18.0.0/15` commonly reserved by fake-IP proxy TUN interfaces.
fn is_fake_ip_tun(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [198, 18 | 19, _, _])
}

fn address_priority(ip: Ipv4Addr) -> u8 {
    match ip.octets() {
        [192, 168, _, _] => 0,
        [10, _, _, _] => 1,
        [172, 16..=31, _, _] => 2,
        // CGNAT / Tailscale-style overlay addresses come after direct LAN subnets.
        [100, 64..=127, _, _] => 3,
        _ => 4,
    }
}

/// Shared accept-loop lifecycle and unauthenticated handshake limiter for LAN listeners.
pub(crate) struct LanListenerHandle {
    bound_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl LanListenerHandle {
    pub(crate) fn spawn<AcceptFut, Item, F, HandshakeFut, Out>(
        bound_addr: SocketAddr,
        incoming_tx: mpsc::Sender<Out>,
        transport: &'static str,
        mut accept_next: impl FnMut() -> AcceptFut + Send + 'static,
        handshake: F,
    ) -> Self
    where
        AcceptFut: Future<Output = Option<Item>> + Send,
        Item: Send + 'static,
        F: Fn(Item) -> HandshakeFut + Send + Sync + 'static,
        HandshakeFut: Future<Output = Option<Out>> + Send + 'static,
        Out: Send + 'static,
    {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let handshake_slots = Arc::new(Semaphore::new(MAX_UNAUTHENTICATED_HANDSHAKES));
        let handshake = Arc::new(handshake);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;

                    _ = wait_shutdown(&mut shutdown_rx) => break,

                    accepted = accept_next() => {
                        let Some(item) = accepted else {
                            continue;
                        };

                        let Ok(permit) = Arc::clone(&handshake_slots).try_acquire_owned() else {
                            debug!(transport, "dropped LAN connection: unauthenticated cap reached");
                            continue;
                        };

                        let tx = incoming_tx.clone();
                        let handshake = Arc::clone(&handshake);

                        tokio::spawn(async move {
                            let outcome = timeout(LAN_HANDSHAKE_TIMEOUT, handshake(item)).await;
                            drop(permit);

                            match outcome {
                                Ok(Some(stream)) => {
                                    let _ = tx.send(stream).await;
                                }
                                Ok(None) => {
                                    debug!(transport, "LAN handshake rejected or failed");
                                }
                                Err(_) => {
                                    debug!(transport, "LAN handshake timed out");
                                }
                            }
                        });
                    }
                }
            }
        });

        Self {
            bound_addr,
            shutdown_tx,
            task: Some(task),
        }
    }

    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub(crate) fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub(crate) async fn shutdown(&mut self) {
        self.stop();

        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for LanListenerHandle {
    fn drop(&mut self) {
        self.stop();

        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&stopped| stopped).await;
}

pub struct IncomingLanSocket {
    pub stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    pub peer_addr: SocketAddr,
}

/// Running LAN WebSocket listener bound to `0.0.0.0:<port>`.
pub struct LanWebSocketServer {
    listener: LanListenerHandle,
}

impl LanWebSocketServer {
    pub async fn bind(
        bind_addr: SocketAddr,
        incoming_tx: mpsc::Sender<IncomingLanSocket>,
    ) -> Result<Self, RemoteTransportError> {
        let tcp_listener = Arc::new(TcpListener::bind(bind_addr).await?);
        let bound_addr = tcp_listener.local_addr()?;

        let listener = LanListenerHandle::spawn(
            bound_addr,
            incoming_tx,
            "ws",
            move || {
                let tcp_listener = Arc::clone(&tcp_listener);

                async move {
                    match tcp_listener.accept().await {
                        Ok(pair) => Some(pair),
                        Err(err) => {
                            warn!(error = %err, "LAN TCP accept failed");
                            None
                        }
                    }
                }
            },
            |(tcp, peer_addr)| async move {
                let _ = tcp.set_nodelay(true);
                let ws_config = WebSocketConfig::default()
                    .max_message_size(Some(MAX_WS_FRAME_BYTES))
                    .max_frame_size(Some(MAX_WS_FRAME_BYTES));

                match accept_hdr_async_with_config(
                    MaybeTlsStream::Plain(tcp),
                    |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                        if req.uri().path() != LAN_PATH_V3 {
                            let mut err = ErrorResponse::new(Some("not found".into()));
                            *err.status_mut() = StatusCode::NOT_FOUND;
                            return Err(err);
                        }

                        Ok(resp)
                    },
                    Some(ws_config),
                )
                .await
                {
                    Ok(stream) => Some(IncomingLanSocket { stream, peer_addr }),
                    Err(err) => {
                        debug!(%peer_addr, error = %err, "LAN WebSocket upgrade failed");
                        None
                    }
                }
            },
        );

        Ok(Self { listener })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listener.local_addr()
    }

    pub fn stop(&self) {
        self.listener.stop();
    }

    /// Stops the accept loop and waits for the underlying `TcpListener` to be dropped.
    pub async fn shutdown(mut self) {
        self.listener.shutdown().await;
    }
}
