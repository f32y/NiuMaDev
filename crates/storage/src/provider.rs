use std::collections::BTreeMap;

use nmd_base::id::ProviderId;
use nmd_protocol::provider::{HarnessType, ModelOptionDescriptor, ProviderApiProtocol};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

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

pub const PROMPT_CACHE_TTL_MIN_MINUTES: u32 = 1;
pub const PROMPT_CACHE_TTL_MAX_MINUTES: u32 = 10_080;
pub const DEFAULT_CUSTOM_CACHE_TTL_MINUTES: u32 = 15;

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

fn default_allow_bypass_for_harness(harness_type: HarnessType) -> bool {
    harness_type != HarnessType::fallback()
}

/// Credential state for an API key across unsaved submissions and redacted client views.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SecretFieldValue {
    /// No credential configured (or cleared on submission).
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
    pub protocol: Option<ProviderApiProtocol>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderApiConfigRaw {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    endpoint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    api_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_key_redacted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protocol: Option<ProviderApiProtocol>,
}

impl Serialize for ProviderApiConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (api_key, api_key_redacted) = match &self.api_key {
            SecretFieldValue::Unset => (String::new(), None),
            SecretFieldValue::StoredRedacted => (String::new(), Some(true)),
            SecretFieldValue::Plaintext(key) => (key.clone(), None),
        };

        ProviderApiConfigRaw {
            endpoint: self.endpoint.clone(),
            api_key,
            api_key_redacted,
            protocol: self.protocol,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ProviderApiConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = ProviderApiConfigRaw::deserialize(deserializer)?;

        let api_key = if !raw.api_key.is_empty() {
            SecretFieldValue::Plaintext(raw.api_key)
        } else if raw.api_key_redacted == Some(true) {
            SecretFieldValue::StoredRedacted
        } else {
            SecretFieldValue::Unset
        };

        Ok(Self {
            endpoint: raw.endpoint,
            api_key,
            protocol: raw.protocol,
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
            protocol: None,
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
            protocol: None,
        }
    }

    pub fn with_protocol(mut self, protocol: Option<ProviderApiProtocol>) -> Self {
        self.protocol = protocol;
        self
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
        self.endpoint.trim().is_empty()
            && self.protocol.is_none()
            && !self.is_redacted()
            && self.plaintext_key().is_none()
    }
}

/// Declarative control kind for a harness-owned extension setting rendered in Provider Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessSettingKind {
    Toggle { default: bool },
}

/// Declarative schema entry for a harness-owned extension setting stored in [`HarnessOptions::extensions`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessSettingSpec {
    pub key: &'static str,
    pub label_i18n_key: &'static str,
    pub desc_i18n_key: Option<&'static str>,
    pub kind: HarnessSettingKind,
    pub requires_restart: bool,
}

/// Unified runtime configuration shared across all harnesses, with harness-owned extension values
/// stored in [`Self::extensions`] and described via [`HarnessSettingSpec`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessOptions {
    pub harness_type: HarnessType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_dir: String,
    pub allow_bypass_permissions: bool,
    #[serde(default)]
    pub debug_log: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_api: Option<ProviderApiConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HarnessOptionsRaw {
    harness_type: HarnessType,
    #[serde(default)]
    preset: Option<String>,
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    config_dir: String,
    #[serde(default)]
    allow_bypass_permissions: Option<bool>,
    #[serde(default)]
    debug_log: bool,
    #[serde(default)]
    custom_api: Option<ProviderApiConfig>,
    #[serde(default)]
    extensions: BTreeMap<String, Value>,
}

impl<'de> Deserialize<'de> for HarnessOptions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = HarnessOptionsRaw::deserialize(deserializer)?;

        Ok(Self {
            allow_bypass_permissions: raw
                .allow_bypass_permissions
                .unwrap_or_else(|| default_allow_bypass_for_harness(raw.harness_type)),
            harness_type: raw.harness_type,
            preset: raw.preset,
            command: raw.command,
            args: raw.args,
            config_dir: raw.config_dir,
            debug_log: raw.debug_log,
            custom_api: raw.custom_api,
            extensions: raw.extensions,
        })
    }
}

impl HarnessOptions {
    /// Creates default options for `harness_type`.
    pub fn default_for(harness_type: HarnessType) -> Self {
        Self {
            harness_type,
            preset: None,
            command: String::new(),
            args: Vec::new(),
            config_dir: String::new(),
            allow_bypass_permissions: default_allow_bypass_for_harness(harness_type),
            debug_log: false,
            custom_api: None,
            extensions: BTreeMap::new(),
        }
    }

    pub fn ty(&self) -> HarnessType {
        self.harness_type
    }

    pub fn custom_api(&self) -> Option<&ProviderApiConfig> {
        self.custom_api.as_ref()
    }

    pub fn custom_api_mut(&mut self) -> &mut Option<ProviderApiConfig> {
        &mut self.custom_api
    }

    pub fn custom_api_endpoint(&self) -> &str {
        self.custom_api
            .as_ref()
            .map(|api| api.endpoint.trim())
            .unwrap_or("")
    }

    pub fn custom_api_protocol(&self) -> Option<ProviderApiProtocol> {
        self.custom_api.as_ref().and_then(|api| api.protocol)
    }

    pub fn set_custom_api(&mut self, api: Option<ProviderApiConfig>) {
        self.custom_api = api.filter(|cfg| !cfg.is_empty());
    }

    pub fn binary_path(&self) -> &str {
        &self.command
    }

    pub fn config_dir(&self) -> Option<&str> {
        (!self.config_dir.is_empty()).then_some(self.config_dir.as_str())
    }

    pub fn set_config_dir(&mut self, dir: String) {
        self.config_dir = dir;
    }

    pub fn debug_log(&self) -> bool {
        self.debug_log
    }

    pub fn set_debug_log(&mut self, debug_log: bool) {
        self.debug_log = debug_log;
    }

    pub fn ext_bool(&self, key: &str, default: bool) -> bool {
        self.extensions
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(default)
    }

    pub fn set_ext_bool(&mut self, key: &str, value: bool, default: bool) {
        if value == default {
            self.extensions.remove(key);
        } else {
            self.extensions.insert(key.to_string(), Value::Bool(value));
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyHarnessConfigRaw {
    #[serde(default)]
    preset: Option<String>,
    #[serde(default, alias = "binaryPath")]
    command: String,
    #[serde(default, alias = "extraArgs")]
    args: Vec<String>,
    #[serde(default, alias = "homePath")]
    config_dir: String,
    #[serde(default)]
    allow_bypass_permissions: Option<bool>,
    #[serde(default)]
    debug_log: bool,
    #[serde(default)]
    custom_api: Option<ProviderApiConfig>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderConfigRecord {
    id: ProviderId,
    name: String,
    icon: String,
    #[serde(default)]
    accent_color: Option<String>,
    enabled: bool,
    is_builtin: bool,
    #[serde(default)]
    options: Option<HarnessOptions>,
    #[serde(default)]
    driver: Option<HarnessType>,
    #[serde(default)]
    config: Option<LegacyHarnessConfigRaw>,
    #[serde(default)]
    env: Vec<ProviderEnvVar>,
    #[serde(default)]
    models: Option<ProviderModelSettings>,
    #[serde(default)]
    prompt_cache_ttl: Option<PromptCacheTtl>,
    sort_order: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    pub id: ProviderId,
    pub name: String,
    pub icon: String,
    pub accent_color: Option<String>,
    pub enabled: bool,
    pub is_builtin: bool,
    pub options: HarnessOptions,
    #[serde(default)]
    pub env: Vec<ProviderEnvVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<ProviderModelSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_ttl: Option<PromptCacheTtl>,
    pub sort_order: u32,
}

impl<'de> Deserialize<'de> for ProviderConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let record = ProviderConfigRecord::deserialize(deserializer)?;

        let options = if let Some(opts) = record.options {
            opts
        } else if let Some(harness_type) = record.driver {
            let raw = record.config.unwrap_or_default();

            let extensions = raw
                .extra
                .into_iter()
                .filter(|(_, val)| !val.is_null())
                .collect();

            HarnessOptions {
                harness_type,
                preset: raw.preset,
                command: raw.command,
                args: raw.args,
                config_dir: raw.config_dir,
                allow_bypass_permissions: raw
                    .allow_bypass_permissions
                    .unwrap_or_else(|| default_allow_bypass_for_harness(harness_type)),
                debug_log: raw.debug_log,
                custom_api: raw.custom_api,
                extensions,
            }
        } else {
            return Err(de::Error::missing_field("options"));
        };

        Ok(Self {
            id: record.id,
            name: record.name,
            icon: record.icon,
            accent_color: record.accent_color,
            enabled: record.enabled,
            is_builtin: record.is_builtin,
            options,
            env: record.env,
            models: record.models,
            prompt_cache_ttl: record.prompt_cache_ttl,
            sort_order: record.sort_order,
        })
    }
}

impl ProviderConfig {
    pub fn ty(&self) -> HarnessType {
        self.options.ty()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test(id: impl Into<ProviderId>, name: impl Into<String>, ty: HarnessType) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            icon: ty.as_str().to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options: HarnessOptions::default_for(ty),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 0,
        }
    }
}
