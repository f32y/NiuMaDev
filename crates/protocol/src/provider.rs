use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::id::ProviderId;

pub const BUILTIN_ANTIGRAVITY_PROVIDER_ID: &str = "antigravity";
pub const BUILTIN_CLAUDE_CODE_PROVIDER_ID: &str = "claude";
pub const BUILTIN_CODEX_PROVIDER_ID: &str = "codex";
pub const BUILTIN_DSH_PROVIDER_ID: &str = "dsh";
pub const DEFAULT_PROVIDER_ID: &str = BUILTIN_ANTIGRAVITY_PROVIDER_ID;

pub const PROMPT_CACHE_TTL_MIN_MINUTES: u32 = 1;
pub const PROMPT_CACHE_TTL_MAX_MINUTES: u32 = 10_080;
pub const DEFAULT_CUSTOM_CACHE_TTL_MINUTES: u32 = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Antigravity,
    Claude,
    Codex,
    Dsh,
    Acp,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Dsh => "dsh",
            Self::Acp => "acp",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "antigravity" => Some(Self::Antigravity),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "dsh" => Some(Self::Dsh),
            "acp" => Some(Self::Acp),
            _ => None,
        }
    }

    pub fn supports_quota(self) -> bool {
        matches!(self, Self::Antigravity | Self::Claude | Self::Codex)
    }
}

pub fn is_valid_provider_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();

    let Some(first) = bytes.next() else {
        return false;
    };

    if name.len() > 128 || !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }

    bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderEnvVar {
    pub id: String,
    pub name: String,
    pub value: String,
    pub enabled: bool,
    pub sensitive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unset: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[serde(rename_all = "camelCase")]
pub struct CustomModelEntry {
    pub slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<ModelOptionDescriptor>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thought_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_thought_levels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub custom_models: Vec<CustomModelEntry>,
    #[serde(default)]
    pub hidden_models: Vec<String>,
    #[serde(default)]
    pub favorite_models: Vec<String>,
    #[serde(default)]
    pub model_order: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum PromptCacheTtl {
    Off,
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
    Custom {
        minutes: u32,
    },
}

impl PromptCacheTtl {
    pub fn normalize(self) -> Option<Self> {
        match self {
            Self::Off => None,
            Self::FiveMinutes | Self::OneHour => Some(self),
            Self::Custom { minutes } => Some(Self::Custom {
                minutes: minutes.clamp(PROMPT_CACHE_TTL_MIN_MINUTES, PROMPT_CACHE_TTL_MAX_MINUTES),
            }),
        }
    }

    pub fn minutes(self) -> Option<u32> {
        match self {
            Self::Off => None,
            Self::FiveMinutes => Some(5),
            Self::OneHour => Some(60),
            Self::Custom { minutes } => {
                Some(minutes.clamp(PROMPT_CACHE_TTL_MIN_MINUTES, PROMPT_CACHE_TTL_MAX_MINUTES))
            }
        }
    }

    pub fn millis(self) -> Option<u64> {
        self.minutes().map(|minutes| u64::from(minutes) * 60_000)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

fn default_allow_bypass_permissions() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityProviderOptions {
    pub binary_path: String,
    #[serde(default = "default_allow_bypass_permissions")]
    pub allow_bypass_permissions: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub debug_log: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeProviderOptions {
    pub binary_path: String,
    pub config_dir: String,
    #[serde(default = "default_allow_bypass_permissions")]
    pub allow_bypass_permissions: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub debug_log: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProviderOptions {
    pub binary_path: String,
    pub home_path: String,
    #[serde(default = "default_allow_bypass_permissions")]
    pub allow_bypass_permissions: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub debug_log: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DshProviderOptions {
    pub binary_path: String,
    pub home_path: String,
    #[serde(default = "default_allow_bypass_permissions")]
    pub allow_bypass_permissions: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub debug_log: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpProviderOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub debug_log: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "driver", content = "config", rename_all = "lowercase")]
pub enum ProviderOptions {
    Antigravity(AntigravityProviderOptions),
    Claude(ClaudeProviderOptions),
    Codex(CodexProviderOptions),
    Dsh(DshProviderOptions),
    Acp(AcpProviderOptions),
}

impl ProviderOptions {
    pub fn kind(&self) -> ProviderKind {
        match self {
            Self::Antigravity(_) => ProviderKind::Antigravity,
            Self::Claude(_) => ProviderKind::Claude,
            Self::Codex(_) => ProviderKind::Codex,
            Self::Dsh(_) => ProviderKind::Dsh,
            Self::Acp(_) => ProviderKind::Acp,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    pub id: ProviderId,
    pub name: String,
    pub icon: String,
    pub accent_color: Option<String>,
    pub enabled: bool,
    pub is_builtin: bool,
    #[serde(flatten)]
    pub options: ProviderOptions,
    #[serde(default)]
    pub env: Vec<ProviderEnvVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<ProviderModelSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_ttl: Option<PromptCacheTtl>,
    pub sort_order: u32,
}

impl ProviderConfig {
    pub fn kind(&self) -> ProviderKind {
        self.options.kind()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderStatusState {
    Ready,
    NotFound,
    Error,
    Disabled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatusSnapshot {
    pub provider_id: ProviderId,
    pub status: ProviderStatusState,
    pub installed: bool,
    pub resolved_path: Option<String>,
    pub version: Option<String>,
    pub checked_at_ms: u64,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovered_models: Option<Vec<DiscoveredProviderModel>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcpPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub default_command: &'static str,
    pub default_args: &'static [&'static str],
}

pub const ACP_PRESETS: &[AcpPreset] = &[
    AcpPreset {
        id: "gemini-cli",
        label: "Gemini CLI",
        default_command: "gemini",
        default_args: &["--acp"],
    },
    AcpPreset {
        id: "opencode",
        label: "OpenCode",
        default_command: "opencode",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "cursor",
        label: "Cursor",
        default_command: "cursor-agent",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "github-copilot",
        label: "GitHub Copilot",
        default_command: "copilot",
        default_args: &["--acp"],
    },
    AcpPreset {
        id: "kiro",
        label: "Kiro",
        default_command: "kiro-cli",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "goose",
        label: "Goose",
        default_command: "goose",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "amp",
        label: "Amp",
        default_command: "amp",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "cline",
        label: "Cline",
        default_command: "cline",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "roo-code",
        label: "Roo Code",
        default_command: "roo",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "windsurf",
        label: "Windsurf",
        default_command: "windsurf",
        default_args: &["acp"],
    },
    AcpPreset {
        id: "custom",
        label: "Custom",
        default_command: "",
        default_args: &[],
    },
];
