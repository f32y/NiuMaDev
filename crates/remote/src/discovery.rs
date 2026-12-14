//! Bonjour / mDNS advertisement for the v3 LAN remote host (`_niumadev._tcp.local.`).

use mdns_sd::{ServiceDaemon, ServiceInfo};
use nmd_base::id::DeviceId;
use nmd_remote_core::protocol::{REMOTE_MDNS_SERVICE_TYPE, REMOTE_PROTOCOL_MAJOR};
use tracing::warn;

/// Advertises the host's LAN WebSocket endpoint over mDNS while active.
pub struct LanAnnouncer {
    daemon: ServiceDaemon,
    fullname: String,
}

impl LanAnnouncer {
    pub fn start(host_id: &DeviceId, device_name: &str, port: u16) -> Option<Self> {
        let daemon = match ServiceDaemon::new() {
            Ok(daemon) => daemon,
            Err(err) => {
                warn!(error = %err, "failed to start mDNS service daemon");

                return None;
            }
        };

        let instance_name = format!("NiuMaDev-{}", host_id.as_str());
        let host_label = format!("nmd-{}.local.", host_id.as_str());
        let version = REMOTE_PROTOCOL_MAJOR.to_string();

        let properties = [
            ("v", version.as_str()),
            ("id", host_id.as_str()),
            ("name", device_name),
        ];

        let info = match ServiceInfo::new(
            REMOTE_MDNS_SERVICE_TYPE,
            &instance_name,
            &host_label,
            "",
            port,
            &properties[..],
        ) {
            Ok(info) => info.enable_addr_auto(),
            Err(err) => {
                warn!(error = %err, "failed to build mDNS service info");

                return None;
            }
        };

        let fullname = info.get_fullname().to_string();

        if let Err(err) = daemon.register(info) {
            warn!(error = %err, "failed to register mDNS service");

            return None;
        }

        Some(Self { daemon, fullname })
    }

    pub fn stop(&self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

impl Drop for LanAnnouncer {
    fn drop(&mut self) {
        self.stop();
    }
}
