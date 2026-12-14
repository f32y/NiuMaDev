//! Minimal remote device and push-notification classification enums shared across storage,
//! chat runtime events, and the v3 remote control protocol.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteDevicePlatform {
    Ios,
    Ipados,
    Macos,
    Windows,
    Linux,
    Web,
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
            Self::Web => "web",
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
            "web" => Self::Web,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemotePushKind {
    TurnFinished,
    TurnFailed,
    ApprovalNeeded,
    QuestionAsked,
    ArtifactReviewNeeded,
}

impl RemotePushKind {
    pub const ALL: [Self; 5] = [
        Self::TurnFinished,
        Self::TurnFailed,
        Self::ApprovalNeeded,
        Self::QuestionAsked,
        Self::ArtifactReviewNeeded,
    ];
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
