use serde::{Deserialize, Serialize};

use crate::id::{ChatId, DeviceId};

pub const REMOTE_PROTOCOL_MAJOR: u32 = 2;
pub const REMOTE_PAIRING_MAJOR: u32 = 2;
pub const REMOTE_DEFAULT_LAN_PORT: u16 = 47470;

pub fn is_valid_remote_device_id(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'z'))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteDevicePlatform {
    Ios,
    Ipados,
    Macos,
    Windows,
    Linux,
    #[default]
    Other,
}

impl RemoteDevicePlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::Ipados => "ipados",
            Self::Macos => "macos",
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Other => "other",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "ios" => Self::Ios,
            "ipados" => Self::Ipados,
            "macos" => Self::Macos,
            "windows" => Self::Windows,
            "linux" => Self::Linux,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteConnectionPath {
    Lan,
    Relay,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemotePushKind {
    TurnFinished,
    TurnFailed,
    ApprovalNeeded,
    QuestionAsked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemotePushEnvironment {
    Sandbox,
    Production,
}

impl RemotePushEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Production => "production",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "sandbox" => Some(Self::Sandbox),
            "production" => Some(Self::Production),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRelayHint {
    pub url: String,
    pub access_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteClientHello {
    pub device_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub protocol_version: u32,
    pub hello_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostHello {
    pub host_id: DeviceId,
    pub host_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub protocol_version: u32,
    pub lan_addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<RemoteRelayHint>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePushPayload {
    pub v: u8,
    pub host: DeviceId,
    #[serde(rename = "session")]
    pub chat_id: ChatId,
    pub kind: RemotePushKind,
    pub title: String,
    pub body: String,
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemotePushRegistration {
    pub endpoint: String,
    pub token: String,
    pub environment: RemotePushEnvironment,
    pub key_base64: String,
    pub kinds: Vec<RemotePushKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteRelayStatus {
    Disabled,
    Connecting,
    Connected,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRelayConfigSummary {
    pub url: Option<String>,
    pub has_access_key: bool,
    pub status: RemoteRelayStatus,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemotePairedDeviceSummary {
    pub device_id: DeviceId,
    pub name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub paired_at_ms: u64,
    pub last_seen_at_ms: u64,
    pub connection_path: RemoteConnectionPath,
    pub push_enabled: bool,
    pub push_kinds: Vec<RemotePushKind>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteActivePairing {
    pub pairing_uri: String,
    pub expires_at_ms: u64,
    pub remaining_attempts: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteConfig {
    pub enabled: bool,
    pub device_name: String,
    pub lan_enabled: bool,
    pub lan_port: u16,
    pub relay_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostStatus {
    pub enabled: bool,
    pub host_id: DeviceId,
    pub device_name: String,
    pub lan_enabled: bool,
    pub lan_port: u16,
    pub lan_addresses: Vec<String>,
    pub relay: RemoteRelayConfigSummary,
    pub paired_devices: Vec<RemotePairedDeviceSummary>,
    pub active_pairing: Option<RemoteActivePairing>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostConfigPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_access_key: Option<Option<String>>,
}
