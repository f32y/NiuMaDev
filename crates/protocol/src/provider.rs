//! Shared provider kind, discovered model metadata, and status snapshot protocol types.

use nmd_base::id::ProviderId;
use nmd_base::impl_str_enum;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[cfg_attr(feature = "schemars", schemars(rename = "ProviderType"))]
#[serde(rename_all = "lowercase")]
pub enum HarnessType {
    Antigravity,
    Claude,
    Codex,
    Dsh,
    Acp,
}

pub type ProviderType = HarnessType;

impl_str_enum!(HarnessType, parse => Option {
    Antigravity => "antigravity",
    Claude => "claude",
    Codex => "codex",
    Dsh => "dsh",
    Acp => "acp",
});

impl HarnessType {
    pub const COUNT: usize = 5;

    pub const ALL: &'static [Self; Self::COUNT] = &[
        Self::Antigravity,
        Self::Claude,
        Self::Codex,
        Self::Dsh,
        Self::Acp,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn fallback() -> Self {
        Self::Acp
    }

    pub fn parse_or_fallback(raw: &str) -> Self {
        Self::parse(raw).unwrap_or_else(Self::fallback)
    }
}

/// HTTP API dialect used when querying a provider's custom endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
pub enum ProviderApiProtocol {
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "gemini")]
    Gemini,
    #[serde(rename = "cloud_code")]
    CloudCode,
}

impl_str_enum!(ProviderApiProtocol, parse_ascii_ci => Option {
    OpenAi => "openai" | "open_ai",
    Anthropic => "anthropic",
    Gemini => "gemini",
    CloudCode => "cloud_code" | "cloudcode",
});

impl ProviderApiProtocol {
    pub const ALL: &'static [Self] =
        &[Self::OpenAi, Self::Anthropic, Self::Gemini, Self::CloudCode];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::Gemini => "Gemini",
            Self::CloudCode => "Cloud Code",
        }
    }
}

/// Origin of a provider model discovery run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ModelDiscoverySource {
    HarnessCli,
    CustomEndpoint,
    HarnessCliFallback,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Result returned by refreshing a provider's discovered models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ModelDiscoveryOutcome {
    pub models: Vec<DiscoveredProviderModel>,
    pub source: ModelDiscoverySource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_error: Option<String>,
    /// True when a newer discovery run or provider configuration write superseded this result
    /// before it finished, so its models were not persisted to the provider cache.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ModelOptionChoice {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ModelOptionDescriptor {
    #[serde(rename_all = "camelCase")]
    Select {
        id: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        choices: Vec<ModelOptionChoice>,
    },
    #[serde(rename_all = "camelCase")]
    Boolean {
        id: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_value: Option<bool>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredProviderModel {
    pub slug: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<ModelOptionDescriptor>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProviderStatus {
    Ready,
    NotFound,
    Error,
    Disabled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatusSnapshot {
    pub provider_id: ProviderId,
    pub status: ProviderStatus,
    pub installed: bool,
    pub resolved_path: Option<String>,
    pub version: Option<String>,
    pub checked_at_ms: u64,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovered_models: Option<Vec<DiscoveredProviderModel>>,
}
