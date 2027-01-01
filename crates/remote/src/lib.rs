//! v3 remote transport, desktop host service (`host`), and mobile client engine (`client`).

#[cfg(feature = "client")]
pub use crate::client::{
    ClientHostEvent, ClientIdentityMeta, FileTransferSummary, HostConnectionState,
    MutualPairingOutcome, NetworkPreference, RemoteHostClient, pair_mutual_with_uri, pair_with_uri,
};
#[cfg(any(feature = "client", feature = "host"))]
pub use crate::discovery_browser::{DiscoveredLanHost, LanBrowser};
pub use crate::error::RemoteTransportError;
#[cfg(feature = "host")]
pub use crate::host_service::{
    HostServices, InboundConnectedDevice, InboundConnectionSnapshot, PairingApprovalRequest,
    RemoteHostService,
};
#[cfg(all(feature = "client", feature = "host"))]
pub use crate::store::SqlitePairedPeerStore;
#[cfg(feature = "client")]
pub use crate::store::{ClientSecretStore, PairedHostRecord, PairedHostStore};
pub use crate::ws_channel::{
    ChannelCloseReason, ChannelInbound, EncryptedChannel, WS_CLOSE_DEVICE_REVOKED,
    WS_CLOSE_HOST_OFFLINE, WS_CLOSE_KEEPALIVE_TIMEOUT, WS_CLOSE_RELAY_QUOTA,
    WS_CLOSE_VERSION_MISMATCH,
};

#[cfg(feature = "client")]
pub mod client;
#[cfg(feature = "host")]
pub mod discovery;
#[cfg(any(feature = "client", feature = "host"))]
pub mod discovery_browser;
pub mod error;
#[cfg(feature = "host")]
pub mod host_service;
#[cfg(feature = "host")]
pub mod lan;
#[cfg(feature = "host")]
pub mod lan_wt;
#[cfg(feature = "host")]
pub mod pairing;
#[cfg(feature = "host")]
pub mod push_sender;
#[cfg(feature = "host")]
pub mod relay_host;
#[cfg(feature = "client")]
pub mod store;
pub mod ws_channel;

#[cfg(any(feature = "client", feature = "host"))]
pub(crate) mod utils;

#[cfg(any(feature = "client", feature = "host"))]
mod mdns_codec;
