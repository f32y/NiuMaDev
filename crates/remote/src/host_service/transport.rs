//! LAN WebSocket, LAN WebTransport (QUIC/TLS cert rotation), mDNS, and Relay transport reconciliation.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use nmd_platform::blocking::run_blocking;
use nmd_remote_core::protocol::RemoteRelayStatus;
use nmd_storage::records::StoredRemoteHostConfig;
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::warn;

use super::{RemoteHostService, WT_BIND_RETRY_ATTEMPTS, WT_BIND_RETRY_DELAY, now_ms};
use crate::discovery::LanAnnouncer;
use crate::error::RemoteTransportError;
use crate::lan::LanWebSocketServer;
use crate::lan_wt::{
    LanWebTransportServer, generate_wt_cert, reconcile_wt_cert_rotation, seal_wt_cert,
    unseal_wt_identity,
};
use crate::relay_host::{RelayHostClient, RelayRuntimeStatus};

impl RemoteHostService {
    pub(super) async fn ensure_and_load_wt_identity(
        &self,
        cfg: &mut StoredRemoteHostConfig,
    ) -> Result<(wtransport::Identity, bool), RemoteTransportError> {
        let cipher = self.inner.runtime.cipher();
        let now = now_ms();

        let outcome = reconcile_wt_cert_rotation(
            cfg.wt_cert_current.clone(),
            cfg.wt_cert_next.clone(),
            now,
            |ts| seal_wt_cert(cipher, generate_wt_cert(ts)?),
        )?;

        let identity = match unseal_wt_identity(cipher, &outcome.current) {
            Ok(id) => {
                if outcome.changed {
                    cfg.wt_cert_current = Some(outcome.current);
                    cfg.wt_cert_next = outcome.next;
                    cfg.updated_at_ms = now;

                    let cfg_write = cfg.clone();

                    let _ = self
                        .inner
                        .runtime
                        .db()
                        .write(move |db| db.upsert_remote_host_config(&cfg_write))
                        .await;
                }

                (id, outcome.current_replaced)
            }
            Err(_) => {
                // Regenerate cleanly if the persisted cert cannot be unsealed under the current cipher.
                let fresh = seal_wt_cert(cipher, generate_wt_cert(now)?)?;
                let id = unseal_wt_identity(cipher, &fresh)?;

                cfg.wt_cert_current = Some(fresh);
                cfg.wt_cert_next = None;
                cfg.updated_at_ms = now;

                let cfg_write = cfg.clone();

                let _ = self
                    .inner
                    .runtime
                    .db()
                    .write(move |db| db.upsert_remote_host_config(&cfg_write))
                    .await;

                (id, true)
            }
        };

        Ok(identity)
    }

    pub(super) async fn check_wt_cert_rotation(&self) {
        let mut cfg = self.load_stored_config().await;

        if !cfg.enabled || !cfg.lan_enabled {
            return;
        }

        let Ok((identity, current_replaced)) = self.ensure_and_load_wt_identity(&mut cfg).await
        else {
            return;
        };

        if current_replaced {
            let reload_handle = self
                .inner
                .transport
                .lock()
                .lan_wt_server
                .as_ref()
                .and_then(|wt_server| wt_server.reload_handle());

            if let Some(handle) = reload_handle
                && let Err(err) = handle.reload_identity(identity)
            {
                warn!(error = %err, "failed to hot-reload WebTransport LAN certificate");
            }
        }
    }

    pub(super) async fn reconcile_transports(&self) -> Result<(), RemoteTransportError> {
        let _reconcile_guard = self.inner.reconcile_lock.lock().await;

        if *self.inner.shutdown_tx.borrow() {
            return Ok(());
        }

        let mut cfg = self.load_stored_config().await;

        let bind_ip = self
            .inner
            .bind_ip_override
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

        let desired_lan_addr =
            (cfg.enabled && cfg.lan_enabled).then(|| SocketAddr::new(bind_ip, cfg.lan_port));

        let (desired_primary_relay, desired_fallback_relay) = if cfg.enabled {
            match (
                self.decrypt_relay_hint(&cfg),
                self.decrypt_relay_host_token(&cfg),
            ) {
                (Some(hint), Some(host_token)) => {
                    let primary = Some((
                        hint.url.clone(),
                        hint.access_key.clone(),
                        host_token.clone(),
                    ));

                    let fallback = hint
                        .fallback_urls
                        .first()
                        .map(|url| (url.clone(), hint.access_key, host_token));

                    (primary, fallback)
                }
                _ => (None, None),
            }
        } else {
            (None, None)
        };

        let (
            keep_lan,
            keep_wt,
            keep_primary_relay,
            keep_fallback_relay,
            old_lan,
            old_wt,
            old_primary_relay,
            old_fallback_relay,
            old_announcer,
        ) = {
            let mut transport = self.inner.transport.lock();

            let keep_lan = desired_lan_addr.is_some_and(|want| {
                transport.lan_server.is_some() && transport.bound_lan_addr == Some(want)
            });

            let keep_wt = keep_lan
                && transport.lan_wt_server.is_some()
                && transport.bound_lan_wt_addr == desired_lan_addr;

            let keep_primary_relay = desired_primary_relay.is_some()
                && transport.relay_primary.client.is_some()
                && transport.relay_primary.key == desired_primary_relay;

            let keep_fallback_relay = desired_fallback_relay.is_some()
                && transport.relay_fallback.client.is_some()
                && transport.relay_fallback.key == desired_fallback_relay;

            let old_lan = if keep_lan {
                None
            } else {
                transport.bound_lan_addr = None;

                transport.lan_server.take()
            };

            let old_wt = if keep_wt {
                None
            } else {
                transport.bound_lan_wt_addr = None;

                transport.lan_wt_server.take()
            };

            let old_primary_relay = if keep_primary_relay {
                None
            } else {
                transport.relay_primary.key = None;

                if desired_primary_relay.is_none() {
                    let (_tx, disabled_rx) = watch::channel(RelayRuntimeStatus {
                        status: RemoteRelayStatus::Disabled,
                        last_error: None,
                    });

                    transport.relay_primary.status_rx = disabled_rx;
                }

                transport.relay_primary.client.take()
            };

            let old_fallback_relay = if keep_fallback_relay {
                None
            } else {
                transport.relay_fallback.key = None;

                if desired_fallback_relay.is_none() {
                    let (_tx, disabled_rx) = watch::channel(RelayRuntimeStatus {
                        status: RemoteRelayStatus::Disabled,
                        last_error: None,
                    });

                    transport.relay_fallback.status_rx = disabled_rx;
                }

                transport.relay_fallback.client.take()
            };

            let old_announcer = if desired_lan_addr.is_none() {
                transport.announcer_key = None;

                transport.announcer.take()
            } else {
                None
            };

            (
                keep_lan,
                keep_wt,
                keep_primary_relay,
                keep_fallback_relay,
                old_lan,
                old_wt,
                old_primary_relay,
                old_fallback_relay,
                old_announcer,
            )
        };

        if let Some(announcer) = old_announcer {
            let _ = run_blocking(move || drop(announcer)).await;
        }

        // Always await clean socket teardown before rebinding the same TCP/UDP port.
        if let Some(wt) = old_wt {
            wt.shutdown().await;
        }

        if let Some(lan) = old_lan {
            lan.shutdown().await;
        }

        drop(old_primary_relay);
        drop(old_fallback_relay);

        if !cfg.enabled || *self.inner.shutdown_tx.borrow() {
            return Ok(());
        }

        let mut new_lan_server = None;
        let mut new_bound_lan_addr = None;
        let mut new_lan_wt_server = None;
        let mut new_bound_lan_wt_addr = None;
        let mut active_lan_addr = desired_lan_addr.filter(|_| keep_lan);

        if let Some(requested) = desired_lan_addr {
            if !keep_lan {
                let server = match LanWebSocketServer::bind(
                    requested,
                    self.inner.lan_incoming_tx.clone(),
                )
                .await
                {
                    Ok(server) => server,
                    Err(err) if self.inner.bind_ip_override.is_none() => {
                        warn!(port = cfg.lan_port, error = %err, "configured LAN port busy, binding ephemeral port");

                        LanWebSocketServer::bind(
                            SocketAddr::new(bind_ip, 0),
                            self.inner.lan_incoming_tx.clone(),
                        )
                        .await?
                    }
                    Err(err) => return Err(err),
                };

                let actual_addr = server.local_addr();

                active_lan_addr = Some(actual_addr);
                new_bound_lan_addr = Some(actual_addr);
                new_lan_server = Some(server);
            }

            if !keep_wt && let Some(actual_addr) = active_lan_addr {
                // Start LAN WebTransport (HTTP/3 QUIC) on the exact same UDP port as TCP WebSocket.
                match self.ensure_and_load_wt_identity(&mut cfg).await {
                    Ok((identity, _)) => {
                        let mut bind_result = None;

                        for attempt in 0..WT_BIND_RETRY_ATTEMPTS {
                            match LanWebTransportServer::bind(
                                actual_addr,
                                identity.clone_identity(),
                                self.inner.lan_wt_incoming_tx.clone(),
                            ) {
                                Ok(wt) => {
                                    bind_result = Some(Ok(wt));

                                    break;
                                }
                                Err(RemoteTransportError::Io(ref err))
                                    if err.kind() == io::ErrorKind::AddrInUse
                                        && attempt + 1 < WT_BIND_RETRY_ATTEMPTS =>
                                {
                                    sleep(WT_BIND_RETRY_DELAY).await;
                                }
                                Err(err) => {
                                    bind_result = Some(Err(err));

                                    break;
                                }
                            }
                        }

                        match bind_result {
                            Some(Ok(wt)) => {
                                new_bound_lan_wt_addr = Some(wt.local_addr());
                                new_lan_wt_server = Some(wt);
                            }
                            Some(Err(err)) => {
                                warn!(addr = %actual_addr, error = %err, "LAN WebTransport UDP listener unavailable; continuing with TCP WebSocket only");
                            }
                            None => {}
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to prepare LAN WebTransport certificate");
                    }
                }
            }
        }

        let desired_announcer_key = if cfg.lan_announce && self.inner.allow_mdns {
            active_lan_addr.map(|addr| (cfg.device_name.clone(), addr.port()))
        } else {
            None
        };

        type StartedRelay = (
            RelayHostClient,
            (String, String, String),
            watch::Receiver<RelayRuntimeStatus>,
        );

        let start_relay_slot = |desired: Option<(String, String, String)>, label: &str| {
            let (relay_url, access_key, host_token) = desired?;

            let (relay_status_tx, relay_status_rx) = watch::channel(RelayRuntimeStatus {
                status: RemoteRelayStatus::Disabled,
                last_error: None,
            });

            match RelayHostClient::start(
                relay_url.clone(),
                access_key.clone(),
                host_token.clone(),
                self.host_id(),
                self.inner.relay_incoming_tx.clone(),
                relay_status_tx,
            ) {
                Ok(client) => Some((client, (relay_url, access_key, host_token), relay_status_rx)),
                Err(err) => {
                    warn!(relay = label, error = %err, "failed to start Relay client");

                    None
                }
            }
        };

        let new_primary_relay: Option<StartedRelay> = if keep_primary_relay {
            None
        } else {
            start_relay_slot(desired_primary_relay, "primary")
        };

        let new_fallback_relay: Option<StartedRelay> = if keep_fallback_relay {
            None
        } else {
            start_relay_slot(desired_fallback_relay, "fallback")
        };

        if *self.inner.shutdown_tx.borrow() {
            if let Some(wt) = new_lan_wt_server {
                wt.shutdown().await;
            }

            if let Some(lan) = new_lan_server {
                lan.shutdown().await;
            }

            drop(new_primary_relay);
            drop(new_fallback_relay);

            return Ok(());
        }

        let (announcer_needs_update, replaced_announcer) = {
            let mut transport = self.inner.transport.lock();

            if !keep_lan {
                transport.lan_server = new_lan_server;
                transport.bound_lan_addr = new_bound_lan_addr;
            }

            if !keep_wt {
                transport.lan_wt_server = new_lan_wt_server;
                transport.bound_lan_wt_addr = new_bound_lan_wt_addr;
            }

            if !keep_primary_relay && let Some((client, key, status_rx)) = new_primary_relay {
                transport.relay_primary.client = Some(client);
                transport.relay_primary.key = Some(key);
                transport.relay_primary.status_rx = status_rx;
            }

            if !keep_fallback_relay && let Some((client, key, status_rx)) = new_fallback_relay {
                transport.relay_fallback.client = Some(client);
                transport.relay_fallback.key = Some(key);
                transport.relay_fallback.status_rx = status_rx;
            }

            if transport.announcer_key != desired_announcer_key {
                transport.announcer_key = None;

                (true, transport.announcer.take())
            } else {
                (false, None)
            }
        };

        if announcer_needs_update {
            let host_id = self.host_id();
            let next_key = desired_announcer_key.clone();

            let next_announcer = run_blocking(move || {
                drop(replaced_announcer);

                next_key.and_then(|(name, port)| LanAnnouncer::start(&host_id, &name, port))
            })
            .await
            .ok()
            .flatten();

            if *self.inner.shutdown_tx.borrow() {
                if let Some(announcer) = next_announcer {
                    let _ = run_blocking(move || drop(announcer)).await;
                }

                return Ok(());
            }

            let mut transport = self.inner.transport.lock();

            transport.announcer = next_announcer;
            transport.announcer_key = desired_announcer_key;
        }

        Ok(())
    }
}
