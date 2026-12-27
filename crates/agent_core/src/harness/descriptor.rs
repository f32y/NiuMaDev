//! Static harness metadata, UI schema descriptors, templates, and capability matrices.

use nmd_protocol::chat::RewindCapabilities;
use nmd_protocol::provider::HarnessType;
use nmd_storage::provider::{
    HarnessSettingSpec, ProviderAuthGuidanceTemplate, ProviderCapabilities, ProviderDirFieldSpec,
};

use crate::agent_client::ClientSessionPolicy;

/// Built-in default provider profile seeded when a user starts with an empty provider catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinProfileSpec {
    pub id: &'static str,
    pub sort_order: u32,
    pub is_default: bool,
}

/// Visual grouping used by the Add-Provider wizard to separate native harnesses from ACP presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HarnessTemplateGroup {
    Native,
    AcpPreset,
}

/// Static template entry advertised by a harness in the Add-Provider wizard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessTemplate {
    pub ty: HarnessType,
    pub preset_id: Option<&'static str>,
    pub group: HarnessTemplateGroup,
    pub label: &'static str,
    pub icon: &'static str,
    pub default_command: &'static str,
    pub default_args: &'static [&'static str],
}

/// Declarative form and settings presentation metadata for a harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessUiSpec {
    pub command_label_i18n_key: &'static str,
    pub args_label_i18n_key: &'static str,
    pub allow_custom_icon: bool,
    pub dir_field: Option<ProviderDirFieldSpec>,
    pub custom_settings: &'static [HarnessSettingSpec],
}

impl HarnessUiSpec {
    pub const fn native(
        dir_field: Option<ProviderDirFieldSpec>,
        custom_settings: &'static [HarnessSettingSpec],
    ) -> Self {
        Self {
            command_label_i18n_key: "providers_page.binary_path",
            args_label_i18n_key: "providers_page.extra_args",
            allow_custom_icon: false,
            dir_field,
            custom_settings,
        }
    }

    pub const fn acp(custom_settings: &'static [HarnessSettingSpec]) -> Self {
        Self {
            command_label_i18n_key: "providers_page.command_label",
            args_label_i18n_key: "providers_page.acp_args",
            allow_custom_icon: true,
            dir_field: None,
            custom_settings,
        }
    }
}

/// Managed instruction shim file synchronized into a Bot Home directory alongside `AGENTS.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstructionShimFile {
    pub filename: &'static str,
    pub content: &'static str,
}

/// Pure static metadata describing a harness's identity, defaults, UI schema, and probe env.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessDescriptor {
    pub ty: HarnessType,
    pub id_prefix: &'static str,
    pub display_name: &'static str,
    pub profile_default_name: &'static str,
    pub default_icon: &'static str,
    pub default_accent_color: &'static str,
    pub default_command_hint: &'static str,
    pub builtin_default_profile: Option<BuiltinProfileSpec>,
    pub ui: HarnessUiSpec,
    pub auth_guidance: ProviderAuthGuidanceTemplate,
    pub quick_env_presets: &'static [&'static str],
    pub silent_probe_env: &'static [(&'static str, &'static str)],
    pub instruction_shims: &'static [InstructionShimFile],
}

impl HarnessDescriptor {
    pub const fn default_effective_meta(&self) -> EffectiveHarnessMeta {
        EffectiveHarnessMeta {
            display_name: self.display_name,
            default_icon: self.default_icon,
            default_command_hint: self.default_command_hint,
            auth_guidance: self.auth_guidance,
        }
    }
}

/// Preset-aware presentation and auth metadata resolved from a concrete [`HarnessOptions`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveHarnessMeta {
    pub display_name: &'static str,
    pub default_icon: &'static str,
    pub default_command_hint: &'static str,
    pub auth_guidance: ProviderAuthGuidanceTemplate,
}

/// Unified static capability matrix consolidating runtime, UI, rewind, and session flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessCapabilities {
    pub supports_rewind: bool,
    pub rewind: RewindCapabilities,
    pub supports_external_sync: bool,
    pub requires_cwd_match: bool,
    pub skill_trigger_prefix: char,
    pub supports_slash_skill_merge: bool,
    pub uses_shared_mcp_grant: bool,
    pub supports_mcp_auto_allow_in_auto_mode: bool,
    pub requires_startup_thought_level_sync: bool,
    pub tolerates_version_probe_failure: bool,
    pub supports_custom_endpoint_reload: bool,
    pub default_session_policy: ClientSessionPolicy,
}

impl Default for HarnessCapabilities {
    fn default() -> Self {
        Self {
            supports_rewind: false,
            rewind: RewindCapabilities::default(),
            supports_external_sync: false,
            requires_cwd_match: false,
            skill_trigger_prefix: '/',
            supports_slash_skill_merge: false,
            uses_shared_mcp_grant: false,
            supports_mcp_auto_allow_in_auto_mode: false,
            requires_startup_thought_level_sync: false,
            tolerates_version_probe_failure: false,
            supports_custom_endpoint_reload: false,
            default_session_policy: ClientSessionPolicy::default(),
        }
    }
}

impl HarnessCapabilities {
    /// Projects the shared subset of flags onto `ProviderCapabilities` for UI consumers.
    pub const fn to_provider_capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_rewind: self.supports_rewind,
            supports_external_sync: self.supports_external_sync,
            requires_cwd_match: self.requires_cwd_match,
            skill_trigger_prefix: self.skill_trigger_prefix,
            supports_slash_skill_merge: self.supports_slash_skill_merge,
            uses_shared_mcp_grant: self.uses_shared_mcp_grant,
            supports_mcp_auto_allow_in_auto_mode: self.supports_mcp_auto_allow_in_auto_mode,
        }
    }
}
