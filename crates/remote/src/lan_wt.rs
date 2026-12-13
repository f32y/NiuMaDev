//! LAN WebTransport (HTTP/3 over QUIC) listener and W3C `serverCertificateHashes` cert rotation.
//!
//! Runs on UDP `0.0.0.0:<lan_port>` alongside the TCP WebSocket listener so HTTPS web clients
//! (Cloudflare Pages) can establish direct LAN connections without Mixed Content or public CAs.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nmd_storage::records::StoredWebTransportCert;
use nmd_storage::secret_cipher::SecretCipher;
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, yield_now};
use tokio::time::timeout;
use tracing::debug;
use wtransport::endpoint::endpoint_side;
use wtransport::tls::self_signed::time::{Duration as TimeDuration, OffsetDateTime};
use wtransport::tls::{Certificate, CertificateChain, PrivateKey};
use wtransport::{Connection, Endpoint, Identity, RecvStream, SendStream, ServerConfig, VarInt};

use crate::error::RemoteTransportError;

const MAX_UNAUTHENTICATED_HANDSHAKES: usize = 16;
const WT_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
const WT_PATH_V3: &str = "/v3";
const WT_CERT_KEY_AAD: &[u8] = b"remote:wt_cert_private_key";

/// W3C WebTransport caps `serverCertificateHashes` cert validity at 14 days; use 13 days for margin.
pub const WT_CERT_VALIDITY_MS: u64 = 13 * 24 * 60 * 60 * 1000;

/// Pre-generate the next overlapping cert once remaining validity drops below 6 days (Day 7).
pub const WT_CERT_PREGEN_REMAINING_MS: u64 = 6 * 24 * 60 * 60 * 1000;

/// Cut over to the pre-generated cert 24 hours before expiry (Day 12).
pub const WT_CERT_SWITCH_REMAINING_MS: u64 = 24 * 60 * 60 * 1000;

/// Unsealed in-memory representation of a generated WebTransport ECDSA P-256 certificate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedWtCert {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub expires_at_ms: u64,
}

/// Output of `reconcile_wt_cert_rotation` indicating whether SQLite and/or the live endpoint changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WtCertRotationOutcome {
    pub current: StoredWebTransportCert,
    pub next: Option<StoredWebTransportCert>,
    pub changed: bool,
    pub current_replaced: bool,
}

/// Computes the canonical Base64URL (no-pad) 32-byte SHA-256 hash of a DER-encoded X.509 cert.
pub fn cert_sha256_b64url(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);

    URL_SAFE_NO_PAD.encode(digest)
}

/// Returns advertised hashes (`[current]` or `[current, next]` during the Day-7..Day-12 overlap).
pub fn advertised_cert_hashes(
    current: Option<&StoredWebTransportCert>,
    next: Option<&StoredWebTransportCert>,
) -> Vec<String> {
    let mut hashes = Vec::new();

    if let Some(curr) = current {
        hashes.push(cert_sha256_b64url(&curr.cert_der));
    }

    if let Some(upcoming) = next {
        let h = cert_sha256_b64url(&upcoming.cert_der);

        if !hashes.contains(&h) {
            hashes.push(h);
        }
    }

    hashes
}

/// Generates a fresh 13-day ECDSA P-256 self-signed WebTransport certificate (W3C compliant).
pub fn generate_wt_cert(now_ms: u64) -> Result<GeneratedWtCert, RemoteTransportError> {
    let not_before = OffsetDateTime::now_utc() - TimeDuration::minutes(5);
    let not_after = OffsetDateTime::now_utc() + TimeDuration::days(13);

    let identity = Identity::self_signed_builder()
        .subject_alt_names(["localhost", "127.0.0.1"])
        .validity_period(not_before, not_after)
        .build()
        .map_err(|err| {
            RemoteTransportError::Config(format!("failed to generate WebTransport cert: {err}"))
        })?;

    let cert = identity
        .certificate_chain()
        .as_slice()
        .first()
        .ok_or_else(|| {
            RemoteTransportError::Config("generated WebTransport cert chain is empty".into())
        })?;

    let cert_der = cert.der().to_vec();
    let key_der = identity.private_key().secret_der().to_vec();
    let expires_at_ms = now_ms.saturating_add(WT_CERT_VALIDITY_MS);

    Ok(GeneratedWtCert {
        cert_der,
        key_der,
        expires_at_ms,
    })
}

/// Seals a newly generated WebTransport certificate private key for SQLite storage.
pub fn seal_wt_cert(
    cipher: &SecretCipher,
    generated: GeneratedWtCert,
) -> Result<StoredWebTransportCert, RemoteTransportError> {
    let key_der_enc = cipher
        .encrypt_bytes_with_aad(&generated.key_der, WT_CERT_KEY_AAD)
        .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

    Ok(StoredWebTransportCert {
        cert_der: generated.cert_der,
        key_der_enc,
        expires_at_ms: generated.expires_at_ms,
    })
}

/// Reconstructs a live `wtransport::Identity` from a stored SQLite WebTransport certificate.
pub fn unseal_wt_identity(
    cipher: &SecretCipher,
    stored: &StoredWebTransportCert,
) -> Result<Identity, RemoteTransportError> {
    let key_der = cipher
        .decrypt_bytes_with_aad(&stored.key_der_enc, WT_CERT_KEY_AAD)
        .ok_or_else(|| {
            RemoteTransportError::Storage("failed to decrypt WebTransport cert key".into())
        })?;

    let cert = Certificate::from_der(stored.cert_der.clone()).map_err(|err| {
        RemoteTransportError::Storage(format!("corrupt WebTransport cert: {err}"))
    })?;

    let private_key = PrivateKey::from_der_pkcs8(key_der);

    Ok(Identity::new(
        CertificateChain::new(vec![cert]),
        private_key,
    ))
}

/// Reconciles stored `(current, next)` WebTransport certs using Day-7 pre-generation and Day-12 cutover.
pub fn reconcile_wt_cert_rotation<F>(
    current: Option<StoredWebTransportCert>,
    next: Option<StoredWebTransportCert>,
    now_ms: u64,
    mut generate_sealed: F,
) -> Result<WtCertRotationOutcome, RemoteTransportError>
where
    F: FnMut(u64) -> Result<StoredWebTransportCert, RemoteTransportError>,
{
    let is_valid = |cert: &StoredWebTransportCert, min_remaining_ms: u64| {
        cert.expires_at_ms > now_ms.saturating_add(min_remaining_ms)
    };

    let valid_next = next.filter(|c| is_valid(c, WT_CERT_SWITCH_REMAINING_MS));

    let (curr, mut next_slot, mut changed, current_replaced) = match current {
        Some(c) if is_valid(&c, WT_CERT_SWITCH_REMAINING_MS) => (c, valid_next, false, false),
        _ => {
            // Missing, expired, or within 24h of expiry: promote valid `next` or mint fresh cert.
            if let Some(promoted) = valid_next {
                (promoted, None, true, true)
            } else {
                let fresh = generate_sealed(now_ms)?;

                (fresh, None, true, true)
            }
        }
    };

    // Once current has < 6 days left, pre-generate `next` so clients cache both hashes before cutover.
    if next_slot.is_none() && !is_valid(&curr, WT_CERT_PREGEN_REMAINING_MS) {
        next_slot = Some(generate_sealed(now_ms)?);
        changed = true;
    }

    Ok(WtCertRotationOutcome {
        current: curr,
        next: next_slot,
        changed,
        current_replaced,
    })
}

pub struct IncomingWebTransportStream {
    pub connection: Connection,
    pub send: SendStream,
    pub recv: RecvStream,
    pub peer_addr: SocketAddr,
}

/// Cloneable handle for hot-reloading a running `LanWebTransportServer` TLS identity without
/// holding any outer transport mutex.
#[derive(Clone)]
pub struct LanWebTransportReloadHandle {
    endpoint: Arc<Endpoint<endpoint_side::Server>>,
    bound_addr: SocketAddr,
}

impl LanWebTransportReloadHandle {
    /// Hot-reloads the server TLS certificate on Day-12 cutover without interrupting active sessions.
    pub fn reload_identity(&self, identity: Identity) -> Result<(), RemoteTransportError> {
        let config = build_server_config(self.bound_addr, identity);

        self.endpoint.reload_config(config, false).map_err(|err| {
            RemoteTransportError::Io(io::Error::new(
                err.kind(),
                format!("WebTransport certificate reload failed: {err}"),
            ))
        })
    }
}

/// Running LAN WebTransport (HTTP/3 QUIC) server sharing the configured UDP `lan_port`.
pub struct LanWebTransportServer {
    endpoint: Option<Arc<Endpoint<endpoint_side::Server>>>,
    bound_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl LanWebTransportServer {
    pub fn bind(
        bind_addr: SocketAddr,
        identity: Identity,
        incoming_tx: mpsc::Sender<IncomingWebTransportStream>,
    ) -> Result<Self, RemoteTransportError> {
        let config = build_server_config(bind_addr, identity);

        let endpoint = Endpoint::server(config).map_err(|err| {
            RemoteTransportError::Io(io::Error::new(
                err.kind(),
                format!("WebTransport UDP bind {bind_addr} failed: {err}"),
            ))
        })?;

        let bound_addr = endpoint.local_addr()?;
        let endpoint = Arc::new(endpoint);

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let handshake_slots = Arc::new(Semaphore::new(MAX_UNAUTHENTICATED_HANDSHAKES));

        let accept_endpoint = Arc::clone(&endpoint);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;

                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    incoming = accept_endpoint.accept() => {
                        let Ok(permit) = Arc::clone(&handshake_slots).try_acquire_owned() else {
                            debug!("dropped LAN WebTransport session: unauthenticated cap reached");

                            continue;
                        };

                        let tx = incoming_tx.clone();

                        tokio::spawn(async move {
                            let accepted = timeout(WT_ACCEPT_TIMEOUT, async {
                                let request = incoming.await.ok()?;

                                if request.path() != WT_PATH_V3 {
                                    request.not_found().await;

                                    return None;
                                }

                                let peer_addr = request.remote_address();
                                let connection = request.accept().await.ok()?;
                                let (send, recv) = connection.accept_bi().await.ok()?;

                                Some(IncomingWebTransportStream {
                                    connection,
                                    send,
                                    recv,
                                    peer_addr,
                                })
                            })
                            .await;

                            drop(permit);

                            match accepted {
                                Ok(Some(stream)) => {
                                    let _ = tx.send(stream).await;
                                }
                                Ok(None) => {
                                    debug!("LAN WebTransport session rejected or closed before bidi stream");
                                }
                                Err(_) => {
                                    debug!("LAN WebTransport session timed out awaiting bidi stream");
                                }
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            endpoint: Some(endpoint),
            bound_addr,
            shutdown_tx,
            task: Some(task),
        })
    }

    /// Returns a cloneable reload handle so callers can release outer locks before hot-reloading.
    pub fn reload_handle(&self) -> Option<LanWebTransportReloadHandle> {
        self.endpoint
            .as_ref()
            .map(|endpoint| LanWebTransportReloadHandle {
                endpoint: Arc::clone(endpoint),
                bound_addr: self.bound_addr,
            })
    }

    /// Hot-reloads the server TLS certificate on Day-12 cutover without interrupting active sessions.
    pub fn reload_identity(&self, identity: Identity) -> Result<(), RemoteTransportError> {
        let Some(handle) = self.reload_handle() else {
            return Err(RemoteTransportError::Io(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "WebTransport endpoint already shut down",
            )));
        };

        handle.reload_identity(identity)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Stops the accept task before closing the QUIC endpoint so `wtransport::Endpoint::accept`
    /// never panics on a closed endpoint, then waits for the UDP socket to be released.
    pub async fn shutdown(mut self) {
        self.stop();

        if let Some(task) = self.task.take() {
            let _ = task.await;
        }

        if let Some(endpoint) = self.endpoint.take() {
            endpoint.close(VarInt::from_u32(1000), b"shutdown");

            let _ = timeout(Duration::from_millis(500), endpoint.wait_idle()).await;

            drop(endpoint);
        }

        yield_now().await;
    }
}

impl Drop for LanWebTransportServer {
    fn drop(&mut self) {
        self.stop();

        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn build_server_config(bind_addr: SocketAddr, identity: Identity) -> ServerConfig {
    ServerConfig::builder()
        .with_bind_address(bind_addr)
        .with_identity(identity)
        .keep_alive_interval(Some(Duration::from_secs(15)))
        .max_idle_timeout(Some(Duration::from_secs(60)))
        .expect("valid idle timeout")
        .build()
}

pub fn now_ms() -> u64 {
    nmd_protocol::now_ms()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_cert(id: u8, expires_at_ms: u64) -> StoredWebTransportCert {
        StoredWebTransportCert {
            cert_der: vec![id; 32],
            key_der_enc: vec![id; 16],
            expires_at_ms,
        }
    }

    #[test]
    fn cert_rotation_follows_day0_day7_pregen_and_day12_cutover() {
        let day = 24 * 60 * 60 * 1000u64;
        let t0 = 1_700_000_000_000u64;

        let mut seq = 0u8;

        let mut mint = |now: u64| {
            seq += 1;

            Ok(fake_cert(seq, now + WT_CERT_VALIDITY_MS))
        };

        // Day 0: fresh current cert, no next cert yet.
        let r0 = reconcile_wt_cert_rotation(None, None, t0, &mut mint).unwrap();

        assert!(r0.changed);
        assert!(r0.current_replaced);
        assert_eq!(r0.current.cert_der[0], 1);
        assert!(r0.next.is_none());

        // Day 5 (8 days remaining >= 6d): unchanged.
        let r5 =
            reconcile_wt_cert_rotation(Some(r0.current.clone()), None, t0 + 5 * day, &mut mint)
                .unwrap();

        assert!(!r5.changed);
        assert!(!r5.current_replaced);
        assert!(r5.next.is_none());

        // Day 8 (5 days remaining < 6d): pre-generates next cert while keeping current active.
        let r8 =
            reconcile_wt_cert_rotation(Some(r0.current.clone()), None, t0 + 8 * day, &mut mint)
                .unwrap();

        assert!(r8.changed);
        assert!(!r8.current_replaced);
        assert_eq!(r8.current.cert_der[0], 1);
        assert_eq!(r8.next.as_ref().unwrap().cert_der[0], 2);

        let hashes = advertised_cert_hashes(Some(&r8.current), r8.next.as_ref());

        assert_eq!(hashes.len(), 2);

        // Day 12.5 (< 24h left on current): promotes cert #2 seamlessly to current.
        let r12 = reconcile_wt_cert_rotation(
            Some(r8.current.clone()),
            r8.next.clone(),
            t0 + 12 * day + 12 * 3600 * 1000,
            &mut mint,
        )
        .unwrap();

        assert!(r12.changed);
        assert!(r12.current_replaced);
        assert_eq!(r12.current.cert_der[0], 2);
        assert!(r12.next.is_none());
    }

    #[test]
    fn generated_wt_cert_roundtrips_through_secret_cipher() {
        let cipher = SecretCipher::new(&[0x42u8; 32]);
        let generated = generate_wt_cert(now_ms()).unwrap();
        let expected_hash = cert_sha256_b64url(&generated.cert_der);
        let sealed = seal_wt_cert(&cipher, generated).unwrap();
        let identity = unseal_wt_identity(&cipher, &sealed).unwrap();

        let restored_hash = cert_sha256_b64url(identity.certificate_chain().as_slice()[0].der());

        assert_eq!(restored_hash, expected_hash);
    }
}
