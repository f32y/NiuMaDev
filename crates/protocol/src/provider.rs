use std::collections::BTreeMap;

use nmd_base::id::ProviderId;
use serde::{Deserialize, Serialize};

pub const BUILTIN_ANTIGRAVITY_PROVIDER_ID: &str = "antigravity";
pub const BUILTIN_CLAUDE_CODE_PROVIDER_ID: &str = "claude";
pub const BUILTIN_CODEX_PROVIDER_ID: &str = "codex";
pub const BUILTIN_DSH_PROVIDER_ID: &str = "dsh";
pub const DEFAULT_PROVIDER_ID: &str = BUILTIN_ANTIGRAVITY_PROVIDER_ID;

/// Declarative capability flags exposed by a provider driver so UI and session orchestration
/// never hardcode provider IDs or kind switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCapabilities {
    pub supports_rewind: bool,
    pub supports_external_sync: bool,
    pub requires_cwd_match: bool,
    pub skill_trigger_prefix: char,
    pub supports_slash_skill_merge: bool,
    pub uses_shared_mcp_grant: bool,
    pub supports_mcp_auto_allow_in_auto_mode: bool,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            supports_rewind: false,
            supports_external_sync: false,
            requires_cwd_match: false,
            skill_trigger_prefix: '/',
            supports_slash_skill_merge: false,
            uses_shared_mcp_grant: false,
            supports_mcp_auto_allow_in_auto_mode: false,
        }
    }
}

/// Optional config/home directory field metadata for a provider driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderDirFieldSpec {
    pub env_var: &'static str,
    pub i18n_label_key: &'static str,
}

/// Declarative authentication recovery hints for a provider driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderAuthGuidanceTemplate {
    pub default_binary: Option<&'static str>,
    pub login_subcommand: Option<&'static str>,
    pub api_key_env_var: Option<&'static str>,
    pub custom_hint_i18n_key: Option<&'static str>,
}

/// Declarative metadata describing a provider driver's presentation, CLI hints, and templates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderKindMetadata {
    pub kind: ProviderKind,
    pub id_prefix: &'static str,
    pub display_name: &'static str,
    pub profile_default_name: &'static str,
    pub default_icon: &'static str,
    pub default_accent_color: &'static str,
    pub default_command_hint: &'static str,
    pub dir_field: Option<ProviderDirFieldSpec>,
    pub custom_api_endpoint_placeholder: &'static str,
    pub custom_api_endpoint_target: Option<&'static str>,
    pub custom_api_endpoint_env: Option<&'static str>,
    pub custom_api_key_env: Option<&'static str>,
    pub quick_env_presets: &'static [&'static str],
    pub auth_guidance: ProviderAuthGuidanceTemplate,
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StandardThoughtLevel {
    pub value: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

pub const STANDARD_THOUGHT_LEVELS: &[StandardThoughtLevel] = &[
    StandardThoughtLevel {
        value: "none",
        label: "None",
        description: "Disable extended reasoning for fastest responses.",
    },
    StandardThoughtLevel {
        value: "minimal",
        label: "Minimal",
        description: "Minimal reasoning overhead for simple tasks.",
    },
    StandardThoughtLevel {
        value: "low",
        label: "Low",
        description: "Light reasoning for straightforward requests.",
    },
    StandardThoughtLevel {
        value: "medium",
        label: "Medium",
        description: "Balanced reasoning depth and latency.",
    },
    StandardThoughtLevel {
        value: "high",
        label: "High",
        description: "Deep reasoning for complex engineering tasks.",
    },
    StandardThoughtLevel {
        value: "xhigh",
        label: "Extra High",
        description: "Very high reasoning depth for difficult problems.",
    },
    StandardThoughtLevel {
        value: "max",
        label: "Max",
        description: "Maximum available reasoning budget.",
    },
];

pub fn format_thought_level_label(value: &str) -> String {
    let trimmed = value.trim();

    if let Some(found) = STANDARD_THOUGHT_LEVELS
        .iter()
        .find(|entry| entry.value.eq_ignore_ascii_case(trimmed))
    {
        return found.label.to_string();
    }

    let mut words = Vec::new();

    for segment in trimmed.split(['_', '-']).filter(|part| !part.is_empty()) {
        let mut chars = segment.chars();

        if let Some(first) = chars.next() {
            let mut word = String::new();

            for upper in first.to_uppercase() {
                word.push(upper);
            }

            word.push_str(chars.as_str());
            words.push(word);
        }
    }

    if words.is_empty() {
        trimmed.to_string()
    } else {
        words.join(" ")
    }
}

pub fn thought_level_description(value: &str) -> Option<&'static str> {
    let trimmed = value.trim();

    STANDARD_THOUGHT_LEVELS
        .iter()
        .find(|entry| entry.value.eq_ignore_ascii_case(trimmed))
        .map(|entry| entry.description)
}

pub fn thought_level_sort_rank(value: &str) -> usize {
    let trimmed = value.trim();

    STANDARD_THOUGHT_LEVELS
        .iter()
        .position(|entry| entry.value.eq_ignore_ascii_case(trimmed))
        .unwrap_or(usize::MAX)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThoughtLevelOption {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl ThoughtLevelOption {
    pub fn display_label(&self) -> String {
        self.label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format_thought_level_label(&self.value))
    }

    pub fn display_description(&self) -> Option<String> {
        self.description
            .as_deref()
            .map(str::trim)
            .filter(|desc| !desc.is_empty())
            .map(str::to_string)
            .or_else(|| thought_level_description(&self.value).map(str::to_string))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ModelThoughtLevelsPolicy {
    #[default]
    Inherit,
    Disabled,
    Custom {
        levels: Vec<ThoughtLevelOption>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelThoughtLevelSpec {
    #[serde(default)]
    pub supported: ModelThoughtLevelsPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_level: Option<String>,
}

impl ModelThoughtLevelSpec {
    pub fn is_default(&self) -> bool {
        self.supported == ModelThoughtLevelsPolicy::Inherit
            && self
                .default_level
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
    }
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_thought_specs: BTreeMap<String, ModelThoughtLevelSpec>,
    #[serde(default)]
    pub custom_models: Vec<CustomModelEntry>,
    #[serde(default)]
    pub hidden_models: Vec<String>,
    #[serde(default)]
    pub favorite_models: Vec<String>,
    #[serde(default)]
    pub model_order: Vec<String>,
}

impl ProviderModelSettings {
    pub fn thought_level_spec(&self, slug: &str) -> Option<&ModelThoughtLevelSpec> {
        let trimmed = slug.trim();

        if trimmed.is_empty() {
            return None;
        }

        self.model_thought_specs.get(trimmed)
    }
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

/// Credential state for an API key across unsaved submissions and redacted client views.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SecretFieldValue {
    /// No credential configured (or explicitly cleared on submission).
    #[default]
    Unset,
    /// A credential is stored securely in the backend secret store and withheld from client views.
    StoredRedacted,
    /// A newly entered plaintext credential supplied during an unsaved draft or save submission.
    Plaintext(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderApiConfig {
    pub endpoint: String,
    pub api_key: SecretFieldValue,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderApiConfigWire {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    endpoint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    api_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_key_redacted: Option<bool>,
}

impl Serialize for ProviderApiConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (api_key, api_key_redacted) = match &self.api_key {
            SecretFieldValue::Unset => (String::new(), None),
            SecretFieldValue::StoredRedacted => (String::new(), Some(true)),
            SecretFieldValue::Plaintext(key) => (key.clone(), None),
        };

        ProviderApiConfigWire {
            endpoint: self.endpoint.clone(),
            api_key,
            api_key_redacted,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ProviderApiConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ProviderApiConfigWire::deserialize(deserializer)?;

        let api_key = if !wire.api_key.is_empty() {
            SecretFieldValue::Plaintext(wire.api_key)
        } else if wire.api_key_redacted == Some(true) {
            SecretFieldValue::StoredRedacted
        } else {
            SecretFieldValue::Unset
        };

        Ok(Self {
            endpoint: wire.endpoint,
            api_key,
        })
    }
}

impl ProviderApiConfig {
    pub fn with_plaintext_key(endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        let raw_key = api_key.into();

        Self {
            endpoint: endpoint.into(),
            api_key: if raw_key.trim().is_empty() {
                SecretFieldValue::Unset
            } else {
                SecretFieldValue::Plaintext(raw_key)
            },
        }
    }

    pub fn redacted(endpoint: impl Into<String>, has_stored_key: bool) -> Self {
        Self {
            endpoint: endpoint.into(),
            api_key: if has_stored_key {
                SecretFieldValue::StoredRedacted
            } else {
                SecretFieldValue::Unset
            },
        }
    }

    pub fn plaintext_key(&self) -> Option<&str> {
        match &self.api_key {
            SecretFieldValue::Plaintext(value) => {
                let trimmed = value.trim();

                (!trimmed.is_empty()).then_some(trimmed)
            }
            SecretFieldValue::Unset | SecretFieldValue::StoredRedacted => None,
        }
    }

    pub fn is_redacted(&self) -> bool {
        matches!(self.api_key, SecretFieldValue::StoredRedacted)
    }

    pub fn is_empty(&self) -> bool {
        self.endpoint.trim().is_empty() && !self.is_redacted() && self.plaintext_key().is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityProviderOptions {
    pub binary_path: String,
    #[serde(default = "default_allow_bypass_permissions")]
    pub allow_bypass_permissions: bool,
    #[serde(default)]
    pub auto_allow_mcp_in_auto_mode: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub debug_log: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_api: Option<ProviderApiConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeProviderOptions {
    pub binary_path: String,
    pub config_dir: String,
    #[serde(default = "default_allow_bypass_permissions")]
    pub allow_bypass_permissions: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub debug_log: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_api: Option<ProviderApiConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProviderOptions {
    pub binary_path: String,
    pub home_path: String,
    #[serde(default = "default_allow_bypass_permissions")]
    pub allow_bypass_permissions: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub debug_log: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_api: Option<ProviderApiConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DshProviderOptions {
    pub binary_path: String,
    pub home_path: String,
    #[serde(default = "default_allow_bypass_permissions")]
    pub allow_bypass_permissions: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub debug_log: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_api: Option<ProviderApiConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpProviderOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub debug_log: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_api: Option<ProviderApiConfig>,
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

    pub fn custom_api(&self) -> Option<&ProviderApiConfig> {
        match self {
            Self::Antigravity(opts) => opts.custom_api.as_ref(),
            Self::Claude(opts) => opts.custom_api.as_ref(),
            Self::Codex(opts) => opts.custom_api.as_ref(),
            Self::Dsh(opts) => opts.custom_api.as_ref(),
            Self::Acp(opts) => opts.custom_api.as_ref(),
        }
    }

    pub fn custom_api_mut(&mut self) -> &mut Option<ProviderApiConfig> {
        match self {
            Self::Antigravity(opts) => &mut opts.custom_api,
            Self::Claude(opts) => &mut opts.custom_api,
            Self::Codex(opts) => &mut opts.custom_api,
            Self::Dsh(opts) => &mut opts.custom_api,
            Self::Acp(opts) => &mut opts.custom_api,
        }
    }

    pub fn custom_api_endpoint(&self) -> &str {
        self.custom_api()
            .map(|api| api.endpoint.trim())
            .unwrap_or("")
    }

    pub fn set_custom_api(&mut self, api: Option<ProviderApiConfig>) {
        *self.custom_api_mut() = api.filter(|cfg| !cfg.is_empty());
    }

    pub fn binary_path(&self) -> &str {
        match self {
            Self::Antigravity(opts) => &opts.binary_path,
            Self::Claude(opts) => &opts.binary_path,
            Self::Codex(opts) => &opts.binary_path,
            Self::Dsh(opts) => &opts.binary_path,
            Self::Acp(opts) => &opts.command,
        }
    }

    pub fn config_dir(&self) -> Option<&str> {
        match self {
            Self::Claude(opts) => Some(&opts.config_dir),
            Self::Codex(opts) => Some(&opts.home_path),
            Self::Dsh(opts) => Some(&opts.home_path),
            Self::Antigravity(_) | Self::Acp(_) => None,
        }
    }

    pub fn set_config_dir(&mut self, dir: String) {
        match self {
            Self::Claude(opts) => opts.config_dir = dir,
            Self::Codex(opts) => opts.home_path = dir,
            Self::Dsh(opts) => opts.home_path = dir,
            Self::Antigravity(_) | Self::Acp(_) => {}
        }
    }

    pub fn debug_log(&self) -> bool {
        match self {
            Self::Antigravity(opts) => opts.debug_log,
            Self::Claude(opts) => opts.debug_log,
            Self::Codex(opts) => opts.debug_log,
            Self::Dsh(opts) => opts.debug_log,
            Self::Acp(opts) => opts.debug_log,
        }
    }

    pub fn set_debug_log(&mut self, debug_log: bool) {
        match self {
            Self::Antigravity(opts) => opts.debug_log = debug_log,
            Self::Claude(opts) => opts.debug_log = debug_log,
            Self::Codex(opts) => opts.debug_log = debug_log,
            Self::Dsh(opts) => opts.debug_log = debug_log,
            Self::Acp(opts) => opts.debug_log = debug_log,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thought_level_formatting_and_ordering_cover_standard_and_custom() {
        assert_eq!(format_thought_level_label("xhigh"), "Extra High");
        assert_eq!(format_thought_level_label("minimal"), "Minimal");
        assert_eq!(format_thought_level_label("budget_16k"), "Budget 16k");
        assert_eq!(format_thought_level_label("ultra-deep"), "Ultra Deep");

        assert!(thought_level_sort_rank("none") < thought_level_sort_rank("minimal"));
        assert!(thought_level_sort_rank("minimal") < thought_level_sort_rank("low"));
        assert!(thought_level_sort_rank("high") < thought_level_sort_rank("xhigh"));
        assert!(thought_level_sort_rank("xhigh") < thought_level_sort_rank("max"));
        assert_eq!(thought_level_sort_rank("custom_budget"), usize::MAX);
    }

    #[test]
    fn model_thought_level_spec_round_trips_three_modes() {
        let mut settings = ProviderModelSettings::default();

        settings.model_thought_specs.insert(
            "claude-opus-4-6".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Custom {
                    levels: vec![
                        ThoughtLevelOption {
                            value: "low".to_string(),
                            label: None,
                            description: None,
                        },
                        ThoughtLevelOption {
                            value: "xhigh".to_string(),
                            label: Some("Extra High".to_string()),
                            description: None,
                        },
                    ],
                },
                default_level: Some("xhigh".to_string()),
            },
        );

        settings.model_thought_specs.insert(
            "gpt-5-mini".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Disabled,
                default_level: None,
            },
        );

        settings.model_thought_specs.insert(
            "claude-sonnet-4-6".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("medium".to_string()),
            },
        );

        let encoded = serde_json::to_string(&settings).expect("serialize settings");

        let decoded: ProviderModelSettings =
            serde_json::from_str(&encoded).expect("deserialize settings");

        assert_eq!(decoded, settings);
        assert!(ModelThoughtLevelSpec::default().is_default());
        assert!(
            !decoded
                .thought_level_spec("gpt-5-mini")
                .unwrap()
                .is_default()
        );
    }

    #[test]
    fn antigravity_options_defaults_auto_allow_mcp_in_auto_mode_to_false() {
        let legacy_json =
            r#"{"binaryPath":"agy","allowBypassPermissions":true,"extraArgs":[],"debugLog":false}"#;

        let decoded: AntigravityProviderOptions =
            serde_json::from_str(legacy_json).expect("deserialize legacy antigravity options");

        assert!(!decoded.auto_allow_mcp_in_auto_mode);
    }
}
