//! Standalone NiuMaDev v4 zero-knowledge WebSocket + WebTransport Relay server for self-hosted VPS.
//!
//! Protocol-compatible with `infra/cloudflare/relay/src/index.ts` for WebSocket relay traffic
//! (`/health`, `/v4/ticket`, `/v4/host/{hostId}`, `/v4/host/{hostId}/standby`,
//! `/v4/host/{hostId}/accept/{connId}`, `/v4/client/{hostId}`). Push endpoints return `501` so
//! clients automatically route push registration to a Cloudflare Worker Relay in dual-relay mode.

pub use crate::wt::{RelayWebTransportConfig, RelayWebTransportTls};

pub mod auth;
pub mod state;
pub mod wt;

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::str::from_utf8;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, ORIGIN,
    SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL, UPGRADE,
};
use http::{Method, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1::Builder as Http1ServerBuilder;
use hyper::service::service_fn;
use hyper::upgrade::{OnUpgrade, on as upgrade_on};
use hyper_util::rt::TokioIo;
use nmd_remote_core::protocol::is_valid_remote_device_id;
use nmd_remote_core::transport_policy::{WS_CLOSE_HOST_OFFLINE, WS_MUX_OPEN_HEADER, WsMuxFrame};
use parking_lot::RwLock;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, info, warn};

use crate::auth::{
    AccessKeysTable, CorsPolicy, RateLimiter, authenticate_client_socket, derive_ticket_key,
    extract_client_ip, mint_relay_ticket,
};
use crate::state::{
    BindingCheckError, BindingStore, ControlSignal, HostSocketAcquisition, RelayHub, UpgradedWs,
};
use crate::wt::{WebTransportRuntime, resolve_acquired_host_ws};

pub const MAX_RELAY_FRAME_BYTES: usize = 128 * 1024;
pub const DEFAULT_ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);
pub const CLOSE_HOST_OFFLINE: u16 = WS_CLOSE_HOST_OFFLINE;

type RespBody = Full<Bytes>;

#[derive(Clone, Debug)]
pub enum AccessKeysSource {
    InlineJson(String),
    File(PathBuf),
}

#[derive(Clone, Debug)]
pub struct RelayServerConfig {
    pub bind_addr: SocketAddr,
    pub access_keys: AccessKeysSource,
    pub ticket_secret: Option<String>,
    pub cors_origins: Option<String>,
    pub trusted_proxies: Vec<IpAddr>,
    pub bindings_path: Option<PathBuf>,
    pub accept_timeout: Duration,
    pub webtransport: Option<RelayWebTransportConfig>,
}

impl RelayServerConfig {
    pub fn default_trusted_proxies() -> Vec<IpAddr> {
        vec![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ]
    }
}

pub(crate) struct AuthMaterial {
    pub(crate) access_keys: AccessKeysTable,
    pub(crate) ticket_key: [u8; 32],
}

pub(crate) struct WebTransportHealth {
    pub(crate) port: u16,
    pub(crate) cert_sha256: Option<String>,
}

pub(crate) struct AppContext {
    auth: RwLock<Arc<AuthMaterial>>,
    access_keys_source: AccessKeysSource,
    ticket_secret: Option<String>,
    pub(crate) cors: CorsPolicy,
    pub(crate) trusted_proxies: Vec<IpAddr>,
    pub(crate) rate_limiter: RateLimiter,
    pub(crate) bindings: BindingStore,
    pub(crate) hub: RelayHub,
    pub(crate) accept_timeout: Duration,
    pub(crate) wt_health: OnceLock<WebTransportHealth>,
    pub(crate) shutdown_tx: watch::Sender<bool>,
}

impl AppContext {
    pub(crate) fn load_auth(&self) -> Arc<AuthMaterial> {
        Arc::clone(&self.auth.read())
    }

    fn reload_access_keys(&self) -> Result<usize, String> {
        let table = match &self.access_keys_source {
            AccessKeysSource::InlineJson(raw) => AccessKeysTable::from_json_str(raw)?,
            AccessKeysSource::File(path) => AccessKeysTable::from_file(path)?,
        };

        let count = table.len();
        let ticket_key = derive_ticket_key(self.ticket_secret.as_deref(), &table);
        *self.auth.write() = Arc::new(AuthMaterial {
            access_keys: table,
            ticket_key,
        });

        Ok(count)
    }
}

/// Running standalone v4 WebSocket (+ optional WebTransport/QUIC) relay server.
pub struct RelayServer {
    local_addr: SocketAddr,
    ctx: Arc<AppContext>,
    task: Option<JoinHandle<()>>,
    wt_runtime: Option<WebTransportRuntime>,
}

impl RelayServer {
    pub async fn bind(config: RelayServerConfig) -> Result<Self, anyhow::Error> {
        let table = match &config.access_keys {
            AccessKeysSource::InlineJson(raw) => {
                AccessKeysTable::from_json_str(raw).map_err(anyhow::Error::msg)?
            }
            AccessKeysSource::File(path) => {
                AccessKeysTable::from_file(path).map_err(anyhow::Error::msg)?
            }
        };

        let ticket_key = derive_ticket_key(config.ticket_secret.as_deref(), &table);
        let bindings = BindingStore::load(config.bindings_path).map_err(anyhow::Error::msg)?;
        let cors = CorsPolicy::from_csv(config.cors_origins.as_deref());
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let listener = TcpListener::bind(config.bind_addr).await?;
        let local_addr = listener.local_addr()?;

        let ctx = Arc::new(AppContext {
            auth: RwLock::new(Arc::new(AuthMaterial {
                access_keys: table,
                ticket_key,
            })),
            access_keys_source: config.access_keys,
            ticket_secret: config.ticket_secret,
            cors,
            trusted_proxies: config.trusted_proxies,
            rate_limiter: RateLimiter::default(),
            bindings,
            hub: RelayHub::default(),
            accept_timeout: config.accept_timeout,
            wt_health: OnceLock::new(),
            shutdown_tx,
        });

        let wt_runtime = match config.webtransport {
            Some(wt_cfg) => {
                let runtime = WebTransportRuntime::bind(wt_cfg, Arc::clone(&ctx)).await?;
                let _ = ctx.wt_health.set(WebTransportHealth {
                    port: runtime.local_addr.port(),
                    cert_sha256: runtime.cert_sha256_b64url.clone(),
                });
                Some(runtime)
            }
            None => None,
        };

        let accept_ctx = Arc::clone(&ctx);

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
                        let (stream, peer_addr) = match accepted {
                            Ok(pair) => pair,
                            Err(err) => {
                                warn!(error = %err, "TCP accept error");
                                continue;
                            }
                        };

                        let _ = stream.set_nodelay(true);
                        let conn_ctx = Arc::clone(&accept_ctx);

                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);

                            let service = service_fn(move |req| {
                                let req_ctx = Arc::clone(&conn_ctx);
                                async move {
                                    Ok::<_, Infallible>(
                                        handle_request(req, peer_addr, req_ctx).await,
                                    )
                                }
                            });

                            if let Err(err) = Http1ServerBuilder::new()
                                .serve_connection(io, service)
                                .with_upgrades()
                                .await
                            {
                                debug!(%peer_addr, error = %err, "HTTP connection ended");
                            }
                        });
                    }
                }
            }
        });

        info!(%local_addr, "NiuMaDev v4 VPS Relay listening");

        Ok(Self {
            local_addr,
            ctx,
            task: Some(task),
            wt_runtime,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn wt_local_addr(&self) -> Option<SocketAddr> {
        self.wt_runtime.as_ref().map(|rt| rt.local_addr)
    }

    pub fn wt_cert_sha256_b64url(&self) -> Option<&str> {
        self.wt_runtime
            .as_ref()
            .and_then(|rt| rt.cert_sha256_b64url.as_deref())
    }

    pub fn reload_access_keys(&self) -> Result<usize, String> {
        self.ctx.reload_access_keys()
    }

    pub fn stop(&self) {
        let _ = self.ctx.shutdown_tx.send(true);
    }

    pub async fn shutdown(mut self) {
        self.stop();

        if let Some(wt) = self.wt_runtime.take() {
            wt.shutdown().await;
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for RelayServer {
    fn drop(&mut self) {
        self.stop();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn handle_request(
    req: Request<Incoming>,
    peer_addr: SocketAddr,
    ctx: Arc<AppContext>,
) -> Response<RespBody> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let cors = ctx.cors.build_headers(req.headers());

    if method == Method::OPTIONS
        && matches!(
            path.as_str(),
            "/health" | "/v4/ticket" | "/v4/hosts" | "/v4/webpush/vapid-key" | "/v4/webpush"
        )
    {
        return build_response(StatusCode::NO_CONTENT, None, &cors, Bytes::new());
    }

    if path == "/health" {
        let wt = ctx.wt_health.get();

        let mut payload = serde_json::json!({
            "ok": true,
            "version": 4,
            "capabilities": {
                "webpush": false,
                "apns": false,
                "standby": true,
                "piggyback": true,
                "wsMux": true,
                "webtransport": wt.is_some()
            }
        });

        if let Some(wt_info) = wt {
            payload["webtransportPort"] = serde_json::json!(wt_info.port);

            if let Some(hash) = wt_info.cert_sha256.as_deref() {
                payload["wtCertHashes"] = serde_json::json!([hash]);
            }
        }

        return json_response(StatusCode::OK, &cors, payload, None);
    }

    if path == "/v4/webpush/vapid-key" {
        if method != Method::GET {
            return text_response(StatusCode::METHOD_NOT_ALLOWED, &cors, "method not allowed");
        }

        return json_response(
            StatusCode::NOT_IMPLEMENTED,
            &cors,
            serde_json::json!({ "error": "webpush_not_configured" }),
            None,
        );
    }
    if path == "/v4/push" {
        if method != Method::POST {
            return text_response(
                StatusCode::METHOD_NOT_ALLOWED,
                &HeaderMap::new(),
                "method not allowed",
            );
        }

        return json_response(
            StatusCode::NOT_IMPLEMENTED,
            &HeaderMap::new(),
            serde_json::json!({ "error": "apns_not_configured" }),
            None,
        );
    }

    let client_ip = extract_client_ip(peer_addr, req.headers(), &ctx.trusted_proxies);

    if ctx.rate_limiter.is_failed_auth_limited(client_ip) {
        return text_response(StatusCode::TOO_MANY_REQUESTS, &cors, "too many requests");
    }

    let auth = ctx.load_auth();

    if path == "/v4/ticket" {
        if method != Method::POST {
            return text_response(StatusCode::METHOD_NOT_ALLOWED, &cors, "method not allowed");
        }
        let Some(user) = auth.access_keys.authenticate_bearer(req.headers()) else {
            ctx.rate_limiter.record_failed_auth(client_ip);
            return text_response(StatusCode::UNAUTHORIZED, &cors, "unauthorized");
        };
        if !ctx.rate_limiter.allow_auth_burst(client_ip) {
            return text_response(StatusCode::TOO_MANY_REQUESTS, &cors, "too many requests");
        }

        let issued = mint_relay_ticket(&user, &auth.ticket_key);

        return json_response(
            StatusCode::OK,
            &cors,
            serde_json::to_value(issued).expect("ticket JSON"),
            Some((CACHE_CONTROL, HeaderValue::from_static("no-store"))),
        );
    }

    if path == "/v4/hosts" {
        if method != Method::GET {
            return text_response(StatusCode::METHOD_NOT_ALLOWED, &cors, "method not allowed");
        }
        let Some(user) = auth.access_keys.authenticate_bearer(req.headers()) else {
            ctx.rate_limiter.record_failed_auth(client_ip);
            return text_response(StatusCode::UNAUTHORIZED, &cors, "unauthorized");
        };
        if !ctx.rate_limiter.allow_auth_burst(client_ip) {
            return text_response(StatusCode::TOO_MANY_REQUESTS, &cors, "too many requests");
        }

        let hosts = ctx.hub.online_hosts_for_owner(&ctx.bindings, &user);

        return json_response(
            StatusCode::OK,
            &cors,
            serde_json::json!({ "hosts": hosts }),
            Some((CACHE_CONTROL, HeaderValue::from_static("no-store"))),
        );
    }

    if path == "/v4/client/mux" {
        if let Some(origin) = req.headers().get(ORIGIN).and_then(|v| v.to_str().ok())
            && !ctx.cors.is_allowed(origin)
        {
            return text_response(StatusCode::FORBIDDEN, &HeaderMap::new(), "forbidden origin");
        }
        let Some(client_auth) =
            authenticate_client_socket(req.headers(), &auth.access_keys, &auth.ticket_key)
        else {
            ctx.rate_limiter.record_failed_auth(client_ip);
            return text_response(StatusCode::UNAUTHORIZED, &HeaderMap::new(), "unauthorized");
        };
        if !ctx.rate_limiter.allow_auth_burst(client_ip) {
            return text_response(
                StatusCode::TOO_MANY_REQUESTS,
                &HeaderMap::new(),
                "too many requests",
            );
        }

        let initial_open = parse_ws_mux_open_header(req.headers());

        return handle_client_mux_upgrade(
            req,
            client_auth.user,
            client_auth.subprotocol,
            initial_open,
            ctx,
        );
    }

    if let Some(host_id) = parse_client_path(&path) {
        if let Some(origin) = req.headers().get(ORIGIN).and_then(|v| v.to_str().ok())
            && !ctx.cors.is_allowed(origin)
        {
            return text_response(StatusCode::FORBIDDEN, &HeaderMap::new(), "forbidden origin");
        }
        let Some(client_auth) =
            authenticate_client_socket(req.headers(), &auth.access_keys, &auth.ticket_key)
        else {
            ctx.rate_limiter.record_failed_auth(client_ip);
            return text_response(StatusCode::UNAUTHORIZED, &HeaderMap::new(), "unauthorized");
        };
        if !ctx.rate_limiter.allow_auth_burst(client_ip) {
            return text_response(
                StatusCode::TOO_MANY_REQUESTS,
                &HeaderMap::new(),
                "too many requests",
            );
        }

        return handle_client_upgrade(
            req,
            host_id.to_string(),
            client_auth.user,
            client_auth.subprotocol,
            client_auth.piggyback_init,
            ctx,
        );
    }

    let Some(user) = auth.access_keys.authenticate_bearer(req.headers()) else {
        ctx.rate_limiter.record_failed_auth(client_ip);
        return text_response(StatusCode::UNAUTHORIZED, &cors, "unauthorized");
    };
    if !ctx.rate_limiter.allow_auth_burst(client_ip) {
        return text_response(StatusCode::TOO_MANY_REQUESTS, &cors, "too many requests");
    }
    if path == "/v4/webpush" {
        if method != Method::POST {
            return text_response(StatusCode::METHOD_NOT_ALLOWED, &cors, "method not allowed");
        }

        return json_response(
            StatusCode::NOT_IMPLEMENTED,
            &cors,
            serde_json::json!({ "error": "webpush_not_configured" }),
            None,
        );
    }
    if let Some(host_id) = parse_host_control_path(&path) {
        return handle_host_control_upgrade(req, host_id.to_string(), user, ctx);
    }
    if let Some(host_id) = parse_host_standby_path(&path) {
        return handle_host_standby_upgrade(req, host_id.to_string(), user, ctx);
    }
    if let Some((host_id, conn_id)) = parse_host_accept_path(&path) {
        return handle_host_accept_upgrade(
            req,
            host_id.to_string(),
            conn_id.to_string(),
            user,
            ctx,
        );
    }

    text_response(StatusCode::NOT_FOUND, &HeaderMap::new(), "not found")
}

fn handle_host_control_upgrade(
    req: Request<Incoming>,
    host_id: String,
    user: String,
    ctx: Arc<AppContext>,
) -> Response<RespBody> {
    let Some(ws_key) = validate_ws_upgrade_headers(req.headers()) else {
        return text_response(
            StatusCode::UPGRADE_REQUIRED,
            &HeaderMap::new(),
            "upgrade required",
        );
    };

    let host_token = req
        .headers()
        .get("x-host-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");

    if host_token.len() < 32 {
        return text_response(
            StatusCode::UNAUTHORIZED,
            &HeaderMap::new(),
            "missing host token",
        );
    }

    match ctx.bindings.verify_or_bind(&host_id, &user, host_token) {
        Ok(()) => {}
        Err(BindingCheckError::Forbidden) => {
            return text_response(StatusCode::FORBIDDEN, &HeaderMap::new(), "forbidden");
        }
        Err(BindingCheckError::PersistFailed) => {
            return text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &HeaderMap::new(),
                "storage error",
            );
        }
    }

    let host_name = parse_host_name_header(req.headers());
    let host_platform = parse_host_platform_header(req.headers());

    let registered = ctx.hub.register_control(&host_id, host_name, host_platform);
    let on_upgrade = upgrade_on(req);
    let mut shutdown_rx = ctx.shutdown_tx.subscribe();

    tokio::spawn(async move {
        let ws = match upgrade_to_ws(on_upgrade).await {
            Ok(ws) => ws,
            Err(err) => {
                debug!(%host_id, error = %err, "host control WS upgrade failed");
                ctx.hub.unregister_control(&host_id, registered.control_id);
                return;
            }
        };

        run_host_control_loop(ws, &host_id, registered.rx, &mut shutdown_rx).await;
        ctx.hub.unregister_control(&host_id, registered.control_id);
    });

    build_ws_upgrade_response(&ws_key, None)
}

async fn run_host_control_loop(
    mut ws: UpgradedWs,
    host_id: &str,
    mut signal_rx: mpsc::Receiver<ControlSignal>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    #[derive(Deserialize)]
    struct PingFrame {
        t: String,
    }

    debug!(%host_id, "host control socket connected");

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = ws
                        .close(Some(CloseFrame {
                            code: CloseCode::Away,
                            reason: "server shutting down".into(),
                        }))
                        .await;

                    break;
                }
            }

            signal = signal_rx.recv() => {
                match signal {
                    Some(ControlSignal::IncomingConn { conn_id }) => {
                        let frame = format!(r#"{{"t":"conn","id":"{conn_id}"}}"#);
                        if ws.send(Message::Text(frame.into())).await.is_err() {
                            break;
                        }
                    }
                    Some(ControlSignal::ReplenishStandby) => {
                        if ws.send(Message::Text(r#"{"t":"replenish"}"#.into())).await.is_err() {
                            break;
                        }
                    }
                    Some(ControlSignal::Replaced) => {
                        let _ = ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "replaced".into(),
                            }))
                            .await;

                        break;
                    }
                    None => break,
                }
            }

            msg = ws.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(frame) = serde_json::from_str::<PingFrame>(&text)
                            && frame.t == "ping"
                            && ws.send(Message::Text(r#"{"t":"pong"}"#.into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if ws.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(err)) => {
                        debug!(%host_id, error = %err, "host control WS error");
                        break;
                    }
                    Some(Ok(Message::Binary(_))) | Some(Ok(Message::Frame(_))) => {}
                }
            }
        }
    }

    debug!(%host_id, "host control socket closed");
}

fn handle_host_standby_upgrade(
    req: Request<Incoming>,
    host_id: String,
    user: String,
    ctx: Arc<AppContext>,
) -> Response<RespBody> {
    let Some(ws_key) = validate_ws_upgrade_headers(req.headers()) else {
        return text_response(
            StatusCode::UPGRADE_REQUIRED,
            &HeaderMap::new(),
            "upgrade required",
        );
    };

    let host_token = req
        .headers()
        .get("x-host-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");

    if !ctx.bindings.verify_existing(&host_id, &user, host_token) {
        return text_response(StatusCode::FORBIDDEN, &HeaderMap::new(), "forbidden");
    }

    let on_upgrade = upgrade_on(req);
    let mut shutdown_rx = ctx.shutdown_tx.subscribe();

    tokio::spawn(async move {
        let mut ws = match upgrade_to_ws(on_upgrade).await {
            Ok(ws) => ws,
            Err(err) => {
                debug!(%host_id, error = %err, "host standby WS upgrade failed");
                return;
            }
        };

        let Some(registered) = ctx.hub.register_standby(&host_id) else {
            let _ = ws
                .close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "host control offline".into(),
                }))
                .await;

            return;
        };

        let standby_id = registered.standby_id;
        let mut claim_rx = registered.claim_rx;

        #[derive(Deserialize)]
        struct PingFrame {
            t: String,
        }

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        ctx.hub.unregister_standby(&host_id, standby_id);

                        let _ = ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Away,
                                reason: "server shutting down".into(),
                            }))
                            .await;

                        return;
                    }
                }

                claimed = &mut claim_rx => {
                    match claimed {
                        Ok(reply_tx) => {
                            let _ = reply_tx.send(ws);
                            return;
                        }
                        Err(_) => {
                            let _ = ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::Normal,
                                    reason: "standby evicted".into(),
                                }))
                                .await;

                            return;
                        }
                    }
                }

                msg = ws.next() => {
                    match msg {
                        Some(Ok(Message::Ping(payload))) => {
                            if ws.send(Message::Pong(payload)).await.is_err() {
                                ctx.hub.unregister_standby(&host_id, standby_id);
                                return;
                            }
                        }
                        Some(Ok(Message::Text(text))) => {
                            if let Ok(frame) = serde_json::from_str::<PingFrame>(&text)
                                && frame.t == "ping"
                                && ws.send(Message::Text(r#"{"t":"pong"}"#.into())).await.is_err()
                            {
                                ctx.hub.unregister_standby(&host_id, standby_id);
                                return;
                            }
                        }
                        Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None | Some(Ok(Message::Binary(_))) => {
                            ctx.hub.unregister_standby(&host_id, standby_id);
                            return;
                        }
                    }
                }
            }
        }
    });

    build_ws_upgrade_response(&ws_key, None)
}

fn handle_client_upgrade(
    req: Request<Incoming>,
    host_id: String,
    user: String,
    subprotocol: Option<&'static str>,
    piggyback_init: Option<Vec<u8>>,
    ctx: Arc<AppContext>,
) -> Response<RespBody> {
    let Some(ws_key) = validate_ws_upgrade_headers(req.headers()) else {
        return text_response(
            StatusCode::UPGRADE_REQUIRED,
            &HeaderMap::new(),
            "upgrade required",
        );
    };

    let on_upgrade = upgrade_on(req);
    let mut shutdown_rx = ctx.shutdown_tx.subscribe();

    if !ctx.bindings.verify_owner(&host_id, &user) {
        tokio::spawn(async move {
            if let Ok(mut ws) = upgrade_to_ws(on_upgrade).await {
                let _ = ws
                    .close(Some(CloseFrame {
                        code: CloseCode::from(WS_CLOSE_HOST_OFFLINE),
                        reason: "host offline".into(),
                    }))
                    .await;
            }
        });

        return build_ws_upgrade_response(&ws_key, subprotocol);
    }

    let Some(acquired) = ctx.hub.acquire_host_socket(&host_id) else {
        tokio::spawn(async move {
            if let Ok(mut ws) = upgrade_to_ws(on_upgrade).await {
                let _ = ws
                    .close(Some(CloseFrame {
                        code: CloseCode::from(WS_CLOSE_HOST_OFFLINE),
                        reason: "host offline".into(),
                    }))
                    .await;
            }
        });

        return build_ws_upgrade_response(&ws_key, subprotocol);
    };

    let accept_timeout = ctx.accept_timeout;

    tokio::spawn(async move {
        // On a warm standby hit, claim the host socket and inject the piggybacked handshake
        // immediately in parallel with finishing the client HTTP 101 upgrade so msg2 is already
        // in flight back from the host when 101 reaches the client.
        let (conn_id, mut client_ws, mut host_ws, piggyback_forwarded) = match acquired {
            HostSocketAcquisition::Standby { conn_id, host_rx } => {
                let host_fut = async move {
                    let mut host_ws = host_rx.await.ok()?;
                    let mut forwarded = false;

                    if let Some(init_bytes) = piggyback_init {
                        if host_ws
                            .send(Message::Binary(init_bytes.into()))
                            .await
                            .is_err()
                        {
                            return None;
                        }

                        forwarded = true;
                    }

                    Some((host_ws, forwarded))
                };

                let (client_res, host_res) = tokio::join!(upgrade_to_ws(on_upgrade), host_fut);

                let Ok(mut client_ws) = client_res else {
                    if let Some((mut host_ws, _)) = host_res {
                        let _ = host_ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "client closed".into(),
                            }))
                            .await;
                    }

                    return;
                };

                let Some((host_ws, forwarded)) = host_res else {
                    let _ = client_ws
                        .close(Some(CloseFrame {
                            code: CloseCode::from(WS_CLOSE_HOST_OFFLINE),
                            reason: "host unavailable".into(),
                        }))
                        .await;

                    return;
                };

                (conn_id, client_ws, host_ws, forwarded)
            }
            HostSocketAcquisition::Pending(pending) => {
                let mut client_ws = match upgrade_to_ws(on_upgrade).await {
                    Ok(ws) => ws,
                    Err(err) => {
                        debug!(%host_id, conn_id = %pending.conn_id, error = %err, "client WS upgrade failed");
                        ctx.hub.remove_pending_client(&host_id, &pending.conn_id);
                        return;
                    }
                };

                let mut accept_rx = pending.accept_rx;
                let conn_id = pending.conn_id;
                let timer = sleep(accept_timeout);
                tokio::pin!(timer);

                let mut host_ws = loop {
                    tokio::select! {
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                ctx.hub.remove_pending_client(&host_id, &conn_id);

                                let _ = client_ws
                                    .close(Some(CloseFrame {
                                        code: CloseCode::Away,
                                        reason: "server shutting down".into(),
                                    }))
                                    .await;

                                return;
                            }
                        }

                        _ = &mut timer => {
                            ctx.hub.remove_pending_client(&host_id, &conn_id);

                            let _ = client_ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::from(WS_CLOSE_HOST_OFFLINE),
                                    reason: "accept timeout".into(),
                                }))
                                .await;

                            return;
                        }

                        accepted = &mut accept_rx => {
                            match accepted {
                                Ok(host_ws) => break host_ws,
                                Err(_) => {
                                    let _ = client_ws
                                        .close(Some(CloseFrame {
                                            code: CloseCode::from(WS_CLOSE_HOST_OFFLINE),
                                            reason: "host unavailable".into(),
                                        }))
                                        .await;

                                    return;
                                }
                            }
                        }

                        // Detect early client disconnect before host accepts.
                        msg = client_ws.next() => {
                            match msg {
                                Some(Ok(Message::Ping(payload))) => {
                                    if client_ws.send(Message::Pong(payload)).await.is_err() {
                                        ctx.hub.remove_pending_client(&host_id, &conn_id);
                                        return;
                                    }
                                }
                                Some(Ok(Message::Pong(_))) => {}
                                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                                    ctx.hub.remove_pending_client(&host_id, &conn_id);
                                    return;
                                }
                                Some(Ok(_)) => {}
                            }
                        }
                    }
                };

                let mut forwarded = false;

                if let Some(init_bytes) = piggyback_init {
                    if host_ws
                        .send(Message::Binary(init_bytes.into()))
                        .await
                        .is_err()
                    {
                        let _ = client_ws
                            .close(Some(CloseFrame {
                                code: CloseCode::from(WS_CLOSE_HOST_OFFLINE),
                                reason: "host unavailable".into(),
                            }))
                            .await;

                        return;
                    }

                    forwarded = true;
                }

                (conn_id, client_ws, host_ws, forwarded)
            }
        };

        let open_frame = if piggyback_forwarded {
            format!(r#"{{"t":"open","id":"{conn_id}","hs":true}}"#)
        } else {
            format!(r#"{{"t":"open","id":"{conn_id}"}}"#)
        };

        if client_ws
            .send(Message::Text(open_frame.into()))
            .await
            .is_err()
        {
            let _ = host_ws
                .close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "client closed".into(),
                }))
                .await;

            return;
        }

        bridge_websockets(client_ws, host_ws, &mut shutdown_rx).await;
    });

    build_ws_upgrade_response(&ws_key, subprotocol)
}

const MAX_WS_MUX_CHANNELS: usize = 64;
const WS_MUX_OUTBOUND_CAP: usize = 256;
const WS_MUX_CHANNEL_CAP: usize = 64;

fn parse_ws_mux_open_header(headers: &HeaderMap) -> Option<WsMuxFrame> {
    let raw = headers.get(WS_MUX_OPEN_HEADER)?.to_str().ok()?.trim();

    if raw.is_empty() || raw.len() > 16 * 1024 {
        return None;
    }

    let decoded = URL_SAFE_NO_PAD.decode(raw).ok()?;

    match WsMuxFrame::decode(&decoded).ok()? {
        frame @ WsMuxFrame::Open { .. } => Some(frame),
        _ => None,
    }
}

fn handle_client_mux_upgrade(
    req: Request<Incoming>,
    user: String,
    subprotocol: Option<&'static str>,
    initial_open: Option<WsMuxFrame>,
    ctx: Arc<AppContext>,
) -> Response<RespBody> {
    let Some(ws_key) = validate_ws_upgrade_headers(req.headers()) else {
        return text_response(
            StatusCode::UPGRADE_REQUIRED,
            &HeaderMap::new(),
            "upgrade required",
        );
    };

    let on_upgrade = upgrade_on(req);

    tokio::spawn(async move {
        let (out_tx, out_rx) = mpsc::channel::<WsMuxFrame>(WS_MUX_OUTBOUND_CAP);
        let mut channels: HashMap<u32, mpsc::Sender<Vec<u8>>> = HashMap::new();

        // Start opening a piggybacked initial channel in parallel with HTTP 101 completion so
        // warm standby receives Noise msg1 immediately (keeping cold connect at 2 RTT).
        if let Some(WsMuxFrame::Open {
            channel_id,
            host_id,
            init_packet,
        }) = initial_open
        {
            spawn_ws_mux_channel(
                channel_id,
                host_id,
                init_packet,
                &user,
                &ctx,
                &out_tx,
                &mut channels,
            );
        }

        let Ok(client_ws) = upgrade_to_ws(on_upgrade).await else {
            return;
        };

        run_client_ws_mux(client_ws, user, ctx, out_tx, out_rx, channels).await;
    });

    build_ws_upgrade_response(&ws_key, subprotocol)
}

fn spawn_ws_mux_channel(
    channel_id: u32,
    host_id: String,
    init_packet: Vec<u8>,
    user: &str,
    ctx: &Arc<AppContext>,
    out_tx: &mpsc::Sender<WsMuxFrame>,
    channels: &mut HashMap<u32, mpsc::Sender<Vec<u8>>>,
) {
    if channel_id == 0
        || channels.len() >= MAX_WS_MUX_CHANNELS
        || !is_valid_remote_device_id(&host_id)
    {
        let _ = out_tx.try_send(WsMuxFrame::Close {
            channel_id,
            code: 1002,
            reason: "invalid mux open".into(),
        });
        return;
    }

    if !ctx.bindings.verify_owner(&host_id, user) {
        let _ = out_tx.try_send(WsMuxFrame::Close {
            channel_id,
            code: WS_CLOSE_HOST_OFFLINE,
            reason: "host offline".into(),
        });
        return;
    }

    let Some(acquired) = ctx.hub.acquire_host_socket(&host_id) else {
        let _ = out_tx.try_send(WsMuxFrame::Close {
            channel_id,
            code: WS_CLOSE_HOST_OFFLINE,
            reason: "host offline".into(),
        });
        return;
    };

    let (to_host_tx, to_host_rx) = mpsc::channel::<Vec<u8>>(WS_MUX_CHANNEL_CAP);
    channels.insert(channel_id, to_host_tx);

    let bridge_ctx = Arc::clone(ctx);
    let bridge_out = out_tx.clone();

    tokio::spawn(async move {
        bridge_ws_mux_host_channel(
            channel_id,
            host_id,
            acquired,
            init_packet,
            to_host_rx,
            bridge_out,
            bridge_ctx,
        )
        .await;
    });
}

async fn bridge_ws_mux_host_channel(
    channel_id: u32,
    host_id: String,
    acquired: HostSocketAcquisition,
    init_packet: Vec<u8>,
    mut to_host_rx: mpsc::Receiver<Vec<u8>>,
    out_tx: mpsc::Sender<WsMuxFrame>,
    ctx: Arc<AppContext>,
) {
    let mut shutdown_rx = ctx.shutdown_tx.subscribe();
    let accept_timeout = ctx.accept_timeout;

    let Some(mut host_ws) =
        resolve_acquired_host_ws(acquired, &ctx, &host_id, accept_timeout, &mut shutdown_rx).await
    else {
        let _ = out_tx
            .send(WsMuxFrame::Close {
                channel_id,
                code: WS_CLOSE_HOST_OFFLINE,
                reason: "host unavailable".into(),
            })
            .await;

        return;
    };

    if !init_packet.is_empty()
        && host_ws
            .send(Message::Binary(init_packet.into()))
            .await
            .is_err()
    {
        let _ = out_tx
            .send(WsMuxFrame::Close {
                channel_id,
                code: WS_CLOSE_HOST_OFFLINE,
                reason: "host closed".into(),
            })
            .await;

        return;
    }

    let mut close_code: u16 = 1000;
    let mut close_reason = String::new();

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = host_ws
                        .close(Some(CloseFrame {
                            code: CloseCode::Away,
                            reason: "server shutting down".into(),
                        }))
                        .await;

                    close_code = 1001;
                    close_reason = "server shutting down".into();

                    break;
                }
            }

            inbound = to_host_rx.recv() => {
                match inbound {
                    Some(bytes) => {
                        if bytes.len() > MAX_RELAY_FRAME_BYTES {
                            let _ = host_ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::Size,
                                    reason: "message too large".into(),
                                }))
                                .await;

                            close_code = 1009;
                            close_reason = "message too large".into();

                            break;
                        }

                        if host_ws.send(Message::Binary(bytes.into())).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        let _ = host_ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "client closed".into(),
                            }))
                            .await;

                        return;
                    }
                }
            }

            ws_msg = host_ws.next() => {
                match ws_msg {
                    Some(Ok(Message::Binary(bytes))) => {
                        if bytes.len() > MAX_RELAY_FRAME_BYTES {
                            let _ = host_ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::Size,
                                    reason: "message too large".into(),
                                }))
                                .await;

                            close_code = 1009;
                            close_reason = "message too large".into();

                            break;
                        }

                        if out_tx
                            .send(WsMuxFrame::Data {
                                channel_id,
                                payload: bytes.to_vec(),
                            })
                            .await
                            .is_err()
                        {
                            let _ = host_ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::Normal,
                                    reason: "client closed".into(),
                                }))
                                .await;

                            return;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if host_ws.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Frame(_)))
                    | Some(Ok(Message::Text(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        if let Some(cf) = frame {
                            close_code = cf.code.into();
                            close_reason = cf.reason.to_string();
                        }
                        break;
                    }
                    Some(Err(_)) | None => break,
                }
            }
        }
    }

    let _ = out_tx
        .send(WsMuxFrame::Close {
            channel_id,
            code: close_code,
            reason: close_reason,
        })
        .await;
}

async fn run_client_ws_mux(
    mut client_ws: UpgradedWs,
    user: String,
    ctx: Arc<AppContext>,
    out_tx: mpsc::Sender<WsMuxFrame>,
    mut out_rx: mpsc::Receiver<WsMuxFrame>,
    mut channels: HashMap<u32, mpsc::Sender<Vec<u8>>>,
) {
    let mut shutdown_rx = ctx.shutdown_tx.subscribe();

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = client_ws
                        .close(Some(CloseFrame {
                            code: CloseCode::Away,
                            reason: "server shutting down".into(),
                        }))
                        .await;

                    break;
                }
            }

            outbound = out_rx.recv() => {
                let Some(frame) = outbound else {
                    break;
                };

                if let WsMuxFrame::Close { channel_id, .. } = &frame {
                    channels.remove(channel_id);
                }

                let encoded = frame.encode();

                if client_ws.send(Message::Binary(encoded.into())).await.is_err() {
                    break;
                }
            }

            inbound = client_ws.next() => {
                match inbound {
                    Some(Ok(Message::Binary(bytes))) => {
                        let Ok(frame) = WsMuxFrame::decode(&bytes) else {
                            let _ = client_ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::Protocol,
                                    reason: "invalid mux frame".into(),
                                }))
                                .await;

                            break;
                        };

                        match frame {
                            WsMuxFrame::Open {
                                channel_id,
                                host_id,
                                init_packet,
                            } => {
                                spawn_ws_mux_channel(
                                    channel_id,
                                    host_id,
                                    init_packet,
                                    &user,
                                    &ctx,
                                    &out_tx,
                                    &mut channels,
                                );
                            }
                            WsMuxFrame::Data {
                                channel_id,
                                payload,
                            } => {
                                if let Some(tx) = channels.get(&channel_id)
                                    && tx.send(payload).await.is_err()
                                {
                                    channels.remove(&channel_id);
                                }
                            }
                            WsMuxFrame::Close { channel_id, .. } => {
                                channels.remove(&channel_id);
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if client_ws.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Frame(_)))
                    | Some(Ok(Message::Text(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                }
            }
        }
    }

    channels.clear();
}

fn handle_host_accept_upgrade(
    req: Request<Incoming>,
    host_id: String,
    conn_id: String,
    user: String,
    ctx: Arc<AppContext>,
) -> Response<RespBody> {
    let Some(ws_key) = validate_ws_upgrade_headers(req.headers()) else {
        return text_response(
            StatusCode::UPGRADE_REQUIRED,
            &HeaderMap::new(),
            "upgrade required",
        );
    };

    let host_token = req
        .headers()
        .get("x-host-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");

    if !ctx.bindings.verify_existing(&host_id, &user, host_token) {
        return text_response(StatusCode::FORBIDDEN, &HeaderMap::new(), "forbidden");
    }
    let Some(accept_tx) = ctx.hub.take_pending_client(&host_id, &conn_id) else {
        return text_response(StatusCode::GONE, &HeaderMap::new(), "client departed");
    };

    let on_upgrade = upgrade_on(req);

    tokio::spawn(async move {
        let host_ws = match upgrade_to_ws(on_upgrade).await {
            Ok(ws) => ws,
            Err(err) => {
                debug!(%host_id, %conn_id, error = %err, "host accept WS upgrade failed");
                return;
            }
        };

        if let Err(mut host_ws) = accept_tx.send(host_ws) {
            let _ = host_ws
                .close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "client departed".into(),
                }))
                .await;
        }
    });

    build_ws_upgrade_response(&ws_key, None)
}

async fn bridge_websockets(
    mut client_ws: UpgradedWs,
    mut host_ws: UpgradedWs,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let frame = CloseFrame {
                        code: CloseCode::Away,
                        reason: "server shutting down".into(),
                    };
                    let _ = client_ws.close(Some(frame.clone())).await;
                    let _ = host_ws.close(Some(frame)).await;

                    break;
                }
            }

            msg = client_ws.next() => {
                if !forward_ws_message(msg, &mut client_ws, &mut host_ws).await {
                    break;
                }
            }

            msg = host_ws.next() => {
                if !forward_ws_message(msg, &mut host_ws, &mut client_ws).await {
                    break;
                }
            }
        }
    }
}

async fn forward_ws_message(
    msg: Option<Result<Message, WsError>>,
    source: &mut UpgradedWs,
    peer: &mut UpgradedWs,
) -> bool {
    match msg {
        Some(Ok(Message::Binary(bytes))) => {
            if bytes.len() > MAX_RELAY_FRAME_BYTES {
                let _ = source
                    .close(Some(CloseFrame {
                        code: CloseCode::Size,
                        reason: "message too large".into(),
                    }))
                    .await;

                let _ = peer
                    .close(Some(CloseFrame {
                        code: CloseCode::Normal,
                        reason: "peer message too large".into(),
                    }))
                    .await;

                return false;
            }

            peer.send(Message::Binary(bytes)).await.is_ok()
        }
        Some(Ok(Message::Text(text))) => {
            if text.len() > MAX_RELAY_FRAME_BYTES {
                let _ = source
                    .close(Some(CloseFrame {
                        code: CloseCode::Size,
                        reason: "message too large".into(),
                    }))
                    .await;

                let _ = peer
                    .close(Some(CloseFrame {
                        code: CloseCode::Normal,
                        reason: "peer message too large".into(),
                    }))
                    .await;

                return false;
            }

            peer.send(Message::Text(text)).await.is_ok()
        }
        Some(Ok(Message::Ping(payload))) => source.send(Message::Pong(payload)).await.is_ok(),
        Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => true,
        Some(Ok(Message::Close(frame))) => {
            let forwarded = match frame {
                Some(cf) => {
                    let raw_code: u16 = cf.code.into();
                    let safe_code = sanitize_forward_close_code(raw_code);
                    CloseFrame {
                        code: CloseCode::from(safe_code),
                        reason: cf.reason,
                    }
                }
                None => CloseFrame {
                    code: CloseCode::Normal,
                    reason: "".into(),
                },
            };

            let _ = peer.close(Some(forwarded)).await;

            false
        }
        Some(Err(_)) => {
            let _ = peer
                .close(Some(CloseFrame {
                    code: CloseCode::Error,
                    reason: "relay socket error".into(),
                }))
                .await;

            false
        }
        None => {
            let _ = peer
                .close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "".into(),
                }))
                .await;

            false
        }
    }
}

fn sanitize_forward_close_code(code: u16) -> u16 {
    if (1000..=4999).contains(&code) && code != 1005 && code != 1006 {
        code
    } else {
        1000
    }
}

async fn upgrade_to_ws(on_upgrade: OnUpgrade) -> Result<UpgradedWs, hyper::Error> {
    let upgraded = on_upgrade.await?;
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_RELAY_FRAME_BYTES + 1024))
        .max_frame_size(Some(MAX_RELAY_FRAME_BYTES + 1024));

    Ok(
        WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(ws_config))
            .await,
    )
}

fn validate_ws_upgrade_headers(headers: &HeaderMap) -> Option<String> {
    let upgrade = headers.get(UPGRADE)?.to_str().ok()?;

    if !upgrade.eq_ignore_ascii_case("websocket") {
        return None;
    }

    let key = headers.get(SEC_WEBSOCKET_KEY)?.to_str().ok()?.trim();

    if key.is_empty() {
        return None;
    }

    Some(key.to_string())
}

fn build_ws_upgrade_response(
    ws_key: &str,
    subprotocol: Option<&'static str>,
) -> Response<RespBody> {
    let accept = derive_accept_key(ws_key.as_bytes());

    let mut builder = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header(SEC_WEBSOCKET_ACCEPT, accept);

    if let Some(proto) = subprotocol {
        builder = builder.header(SEC_WEBSOCKET_PROTOCOL, proto);
    }

    builder
        .body(Full::new(Bytes::new()))
        .expect("valid WS 101 response")
}

fn build_response(
    status: StatusCode,
    content_type: Option<&'static str>,
    cors: &HeaderMap,
    body: Bytes,
) -> Response<RespBody> {
    let mut builder = Response::builder().status(status);

    if let Some(ct) = content_type {
        builder = builder.header(CONTENT_TYPE, ct);
    }

    for (k, v) in cors {
        builder = builder.header(k, v);
    }

    builder.body(Full::new(body)).expect("valid HTTP response")
}

fn text_response(status: StatusCode, cors: &HeaderMap, text: &'static str) -> Response<RespBody> {
    build_response(
        status,
        Some("text/plain; charset=utf-8"),
        cors,
        Bytes::from_static(text.as_bytes()),
    )
}

fn json_response(
    status: StatusCode,
    cors: &HeaderMap,
    value: serde_json::Value,
    extra_header: Option<(HeaderName, HeaderValue)>,
) -> Response<RespBody> {
    let bytes = serde_json::to_vec(&value).expect("JSON serialization");
    let mut resp = build_response(status, Some("application/json"), cors, Bytes::from(bytes));
    if let Some((name, val)) = extra_header {
        resp.headers_mut().insert(name, val);
    }
    resp
}

fn is_valid_conn_id(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn parse_client_path(path: &str) -> Option<&str> {
    let host_id = path.strip_prefix("/v4/client/")?;
    (!host_id.contains('/') && is_valid_remote_device_id(host_id)).then_some(host_id)
}

fn parse_host_control_path(path: &str) -> Option<&str> {
    let host_id = path.strip_prefix("/v4/host/")?;
    (!host_id.contains('/') && is_valid_remote_device_id(host_id)).then_some(host_id)
}

fn parse_host_standby_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/v4/host/")?;
    let host_id = rest.strip_suffix("/standby")?;
    (!host_id.contains('/') && is_valid_remote_device_id(host_id)).then_some(host_id)
}

fn parse_host_name_header(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("x-host-name")?.to_str().ok()?.trim();

    if raw.is_empty() || raw.len() > 256 {
        return None;
    }

    let decoded = URL_SAFE_NO_PAD.decode(raw).ok()?;

    if decoded.is_empty() || decoded.len() > 192 {
        return None;
    }

    let text = from_utf8(&decoded).ok()?.trim();

    if text.is_empty() {
        return None;
    }

    Some(text.chars().take(64).collect())
}

fn parse_host_platform_header(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("x-host-platform")?.to_str().ok()?.trim();

    match raw.to_ascii_lowercase().as_str() {
        "macos" | "windows" | "linux" | "ios" | "android" | "web" | "other" => {
            Some(raw.to_ascii_lowercase())
        }
        _ => None,
    }
}

fn parse_host_accept_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/v4/host/")?;
    let (host_id, conn_id) = rest.split_once("/accept/")?;

    if !conn_id.contains('/') && is_valid_remote_device_id(host_id) && is_valid_conn_id(conn_id) {
        Some((host_id, conn_id))
    } else {
        None
    }
}
