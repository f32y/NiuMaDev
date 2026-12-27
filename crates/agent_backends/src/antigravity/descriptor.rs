//! Static descriptor, custom settings, capability matrix, and templates for Antigravity.

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::harness::{
    BuiltinProfileSpec, HarnessCapabilities, HarnessDescriptor, HarnessTemplate,
    HarnessTemplateGroup, HarnessUiSpec,
};
use nmd_protocol::chat::RewindCapabilities;
use nmd_protocol::provider::HarnessType;
use nmd_storage::provider::{
    BUILTIN_ANTIGRAVITY_PROVIDER_ID, HarnessSettingKind, HarnessSettingSpec,
    ProviderAuthGuidanceTemplate,
};

pub(crate) const AUTO_ALLOW_MCP_IN_AUTO_MODE_KEY: &str = "autoAllowMcpInAutoMode";

const ANTIGRAVITY_SETTINGS: &[HarnessSettingSpec] = &[HarnessSettingSpec {
    key: AUTO_ALLOW_MCP_IN_AUTO_MODE_KEY,
    label_i18n_key: "providers_page.antigravity_auto_allow_mcp",
    desc_i18n_key: None,
    kind: HarnessSettingKind::Toggle { default: false },
    requires_restart: false,
}];

const ANTIGRAVITY_SILENT_PROBE_ENV: &[(&str, &str)] = &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")];

pub(crate) const ANTIGRAVITY_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    ty: HarnessType::Antigravity,
    id_prefix: "antigravity",
    display_name: "Antigravity",
    profile_default_name: "Antigravity Profile",
    default_icon: "antigravity",
    default_accent_color: "#2f75c3",
    default_command_hint: "agy",
    builtin_default_profile: Some(BuiltinProfileSpec {
        id: BUILTIN_ANTIGRAVITY_PROVIDER_ID,
        sort_order: 0,
        is_default: true,
    }),
    ui: HarnessUiSpec::native(None, ANTIGRAVITY_SETTINGS),
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: None,
        login_subcommand: None,
        api_key_env_var: None,
        custom_hint_i18n_key: Some("auth_required.hint_antigravity"),
    },
    quick_env_presets: &["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"],
    silent_probe_env: ANTIGRAVITY_SILENT_PROBE_ENV,
    instruction_shims: &[],
};

pub(crate) const ANTIGRAVITY_TEMPLATES: &[HarnessTemplate] = &[HarnessTemplate {
    ty: HarnessType::Antigravity,
    preset_id: None,
    group: HarnessTemplateGroup::Native,
    label: "Antigravity",
    icon: "antigravity",
    default_command: "agy",
    default_args: &[],
}];

pub(crate) const fn antigravity_capabilities() -> HarnessCapabilities {
    HarnessCapabilities {
        supports_rewind: false,
        rewind: RewindCapabilities {
            conversation: false,
            files: false,
        },
        supports_external_sync: true,
        requires_cwd_match: true,
        skill_trigger_prefix: '/',
        supports_slash_skill_merge: false,
        uses_shared_mcp_grant: false,
        supports_mcp_auto_allow_in_auto_mode: true,
        requires_startup_thought_level_sync: false,
        tolerates_version_probe_failure: false,
        supports_custom_endpoint_reload: false,
        default_session_policy: ClientSessionPolicy {
            auto_allows_mcp_in_auto_mode: true,
            supports_reactive_background_activity: true,
            supports_client_side_full_access_overlay: true,
            force_refresh_unsettled_subagents_on_open: true,
            awaits_background_work_after_turn: true,
            cancel_turn_stops_only_non_background_work: false,
        },
    }
}
