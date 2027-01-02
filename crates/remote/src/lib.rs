//! v4 remote transport, desktop host service (`host`), and mobile client engine (`client`).

#[cfg(feature = "client")]
pub use crate::client::{
    ClientHostEvent, ClientIdentityMeta, DirectPairTarget, FileTransferSummary,
    HostConnectionState, MutualPairingOutcome, NetworkPreference, RelayWebTransportEndpoint,
    RemoteHostClient, pair_direct_mutual, pair_mutual_with_uri, pair_with_uri,
};
#[cfg(any(feature = "client", feature = "host"))]
pub use crate::discovery_browser::{DiscoveredLanHost, LanBrowser};
#[cfg(feature = "host")]
pub use crate::discovery_relay::{RelayOnlineHost, fetch_relay_online_hosts};
pub use crate::error::RemoteTransportError;
#[cfg(feature = "host")]
pub use crate::host_service::{
    HostServices, InboundConnectedDevice, InboundConnectionSnapshot, RemoteHostService,
};
#[cfg(all(feature = "client", feature = "host"))]
pub use crate::mcp_tools::{
    REMOTE_BOT_GET_DETAIL_TOOL_NAME, REMOTE_BOT_LIST_TOOL_NAME,
    REMOTE_BOT_TRIGGER_AUTOMATION_TOOL_NAME, REMOTE_CHAT_CREATE_TOOL_NAME,
    REMOTE_CHAT_READ_DIFF_TOOL_NAME, REMOTE_CHAT_READ_ITEM_TOOL_NAME, REMOTE_CHAT_READ_TOOL_NAME,
    REMOTE_CHAT_SEND_TOOL_NAME, REMOTE_FS_LIST_TOOL_NAME, REMOTE_FS_READ_TOOL_NAME,
    REMOTE_FS_WRITE_TOOL_NAME, REMOTE_GIT_DIFF_TOOL_NAME, REMOTE_GIT_STATUS_TOOL_NAME,
    REMOTE_LIST_PEERS_TOOL_NAME, REMOTE_SEARCH_CHATS_TOOL_NAME, RemoteDelegationBackend,
    RemoteDelegationMcpProvider, RemoteDelegationPeerInfo, RemoteDelegationProviderRef,
    RemoteDelegationWorkspaceRef,
};
#[cfg(feature = "client")]
pub use crate::relay_mux::{RelayQuicMuxPool, RelayQuicMuxStats};
#[cfg(feature = "client")]
pub use crate::relay_ws_mux::{RelayWsMuxPool, RelayWsMuxStats};
#[cfg(all(feature = "client", feature = "host"))]
pub use crate::store::SqlitePairedPeerStore;
#[cfg(feature = "client")]
pub use crate::store::{ClientSecretStore, PairedHostRecord, PairedHostStore};
#[cfg(feature = "client")]
pub use crate::tls_session_store::{PersistentTlsSessionStore, TlsSessionStoreStats};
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
#[cfg(feature = "host")]
pub mod discovery_relay;
pub mod error;
#[cfg(feature = "host")]
pub mod host_service;
#[cfg(feature = "host")]
pub mod lan;
#[cfg(feature = "host")]
pub mod lan_wt;
#[cfg(all(feature = "client", feature = "host"))]
pub mod mcp_tools;
#[cfg(feature = "host")]
pub mod pairing;
#[cfg(feature = "host")]
pub mod push_sender;
#[cfg(feature = "host")]
pub mod relay_host;
#[cfg(feature = "client")]
pub mod relay_mux;
#[cfg(feature = "client")]
pub mod relay_ws_mux;
#[cfg(feature = "client")]
pub mod store;
#[cfg(feature = "client")]
pub mod tls_session_store;
pub mod ws_channel;

#[cfg(any(feature = "client", feature = "host"))]
pub(crate) mod utils;

#[cfg(any(feature = "client", feature = "host"))]
mod mdns_codec;
