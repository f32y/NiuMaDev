//! Single-use 5-minute pairing session manager for `nmd://pair?v=3&...` QR pairing.

use nmd_base::id::DeviceId;
use nmd_base::now_ms;
use nmd_remote_core::protocol::{RemoteActivePairing, RemotePairingMode, RemoteRelayHint};
use nmd_remote_core::{PAIRING_PSK_LEN, PairingUri};
use zeroize::Zeroize;

use crate::error::RemoteTransportError;

const PAIRING_TTL_MS: u64 = 5 * 60 * 1000;
const PAIRING_MAX_ATTEMPTS: u32 = 3;

struct ActivePairingState {
    psk: [u8; PAIRING_PSK_LEN],
    pairing_uri: String,
    web_pairing_url: Option<String>,
    expires_at_ms: u64,
    remaining_attempts: u32,
    mode: RemotePairingMode,
}

impl Drop for ActivePairingState {
    fn drop(&mut self) {
        self.psk.zeroize();
    }
}

/// Manages at most one active single-use pairing session at a time.
#[derive(Default)]
pub struct PairingSessionManager {
    active: Option<ActivePairingState>,
}

impl PairingSessionManager {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        host_id: DeviceId,
        host_public_key: [u8; 32],
        host_name: String,
        lan_addresses: Vec<String>,
        lan_wt_cert_hashes: Vec<String>,
        lan_wss_urls: Vec<String>,
        relay: Option<RemoteRelayHint>,
        web_app_origin: &str,
    ) -> Result<RemoteActivePairing, RemoteTransportError> {
        self.start_with_mode(
            host_id,
            host_public_key,
            host_name,
            lan_addresses,
            lan_wt_cert_hashes,
            lan_wss_urls,
            relay,
            web_app_origin,
            RemotePairingMode::Unidirectional,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_mode(
        &mut self,
        host_id: DeviceId,
        host_public_key: [u8; 32],
        host_name: String,
        lan_addresses: Vec<String>,
        lan_wt_cert_hashes: Vec<String>,
        lan_wss_urls: Vec<String>,
        relay: Option<RemoteRelayHint>,
        web_app_origin: &str,
        mode: RemotePairingMode,
    ) -> Result<RemoteActivePairing, RemoteTransportError> {
        let psk = PairingUri::generate_psk()?;

        let payload = PairingUri {
            host_id,
            host_public_key,
            psk,
            host_name,
            lan_addresses,
            lan_wt_cert_hashes,
            lan_wss_urls,
            relay,
            mode,
        };
        let uri = payload.to_uri()?;
        let web_pairing_url = payload.to_web_url(web_app_origin).ok();

        let expires_at_ms = now_ms().saturating_add(PAIRING_TTL_MS);

        let summary = RemoteActivePairing {
            pairing_uri: uri.clone(),
            web_pairing_url: web_pairing_url.clone(),
            expires_at_ms,
            remaining_attempts: PAIRING_MAX_ATTEMPTS,
            mode,
        };

        self.active = Some(ActivePairingState {
            psk,
            pairing_uri: uri,
            web_pairing_url,
            expires_at_ms,
            remaining_attempts: PAIRING_MAX_ATTEMPTS,
            mode,
        });

        Ok(summary)
    }

    pub fn cancel(&mut self) {
        self.active = None;
    }

    pub fn active_summary(&mut self) -> Option<RemoteActivePairing> {
        self.expire_if_needed();

        self.active.as_ref().map(|state| RemoteActivePairing {
            pairing_uri: state.pairing_uri.clone(),
            web_pairing_url: state.web_pairing_url.clone(),
            expires_at_ms: state.expires_at_ms,
            remaining_attempts: state.remaining_attempts,
            mode: state.mode,
        })
    }

    /// Returns a copy of the active PSK and pairing mode if a valid unexpired session exists.
    pub fn current_session(&mut self) -> Option<([u8; PAIRING_PSK_LEN], RemotePairingMode)> {
        self.expire_if_needed();
        self.active
            .as_ref()
            .filter(|state| state.remaining_attempts > 0)
            .map(|state| (state.psk, state.mode))
    }

    /// Returns a copy of the active PSK if a valid unexpired session with attempts left exists.
    pub fn current_psk(&mut self) -> Option<[u8; PAIRING_PSK_LEN]> {
        self.current_session().map(|(psk, _)| psk)
    }

    /// Consumes the active pairing session immediately after a client authenticates successfully.
    pub fn consume_success(&mut self) {
        self.active = None;
    }

    /// Records a failed pairing attempt, invalidating the session once attempts reach zero.
    pub fn record_failure(&mut self) {
        self.expire_if_needed();

        if let Some(state) = self.active.as_mut() {
            state.remaining_attempts = state.remaining_attempts.saturating_sub(1);
            if state.remaining_attempts == 0 {
                self.active = None;
            }
        }
    }

    fn expire_if_needed(&mut self) {
        if let Some(state) = &self.active
            && now_ms() >= state.expires_at_ms
        {
            self.active = None;
        }
    }
}
