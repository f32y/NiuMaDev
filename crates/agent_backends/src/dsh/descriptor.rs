//! Static descriptor, capability matrix, and wizard templates for DeepSeek Harness (DSH).

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::drivers::DSH_DEFAULT_COMMAND;
use nmd_agent_core::harness::{
    BuiltinProfileSpec, HarnessCapabilities, HarnessDescriptor, HarnessTemplate,
    HarnessTemplateGroup, HarnessUiSpec,
};
use nmd_protocol::chat::RewindCapabilities;
use nmd_protocol::provider::HarnessType;
use nmd_storage::provider::{
    BUILTIN_DSH_PROVIDER_ID, ProviderAuthGuidanceTemplate, ProviderDirFieldSpec,
};

pub(crate) const DSH_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    ty: HarnessType::Dsh,
    id_prefix: "dsh",
    display_name: "DeepSeek",
    profile_default_name: "DeepSeek Profile",
    default_icon: "deepseek",
    default_accent_color: "#4d6bfe",
    default_command_hint: DSH_DEFAULT_COMMAND,
    builtin_default_profile: Some(BuiltinProfileSpec {
        id: BUILTIN_DSH_PROVIDER_ID,
        sort_order: 3,
        is_default: false,
    }),
    ui: HarnessUiSpec::native(
        Some(ProviderDirFieldSpec {
            env_var: "DSH_HOME",
            i18n_label_key: "providers_page.config_dir_dsh",
        }),
        &[],
    ),
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: None,
        login_subcommand: None,
        api_key_env_var: Some("DEEPSEEK_API_KEY"),
        custom_hint_i18n_key: None,
    },
    quick_env_presets: &[
        "DEEPSEEK_API_KEY",
        "DSH_BASE_URL",
        "HTTP_PROXY",
        "HTTPS_PROXY",
    ],
    silent_probe_env: &[],
    instruction_shims: &[],
};

pub(crate) const DSH_TEMPLATES: &[HarnessTemplate] = &[HarnessTemplate {
    ty: HarnessType::Dsh,
    preset_id: None,
    group: HarnessTemplateGroup::Native,
    label: "DeepSeek",
    icon: "deepseek",
    default_command: DSH_DEFAULT_COMMAND,
    default_args: &[],
}];

pub(crate) const fn dsh_capabilities() -> HarnessCapabilities {
    HarnessCapabilities {
        supports_rewind: false,
        rewind: RewindCapabilities {
            conversation: false,
            files: false,
        },
        supports_external_sync: false,
        requires_cwd_match: false,
        skill_trigger_prefix: '/',
        supports_slash_skill_merge: false,
        uses_shared_mcp_grant: true,
        supports_mcp_auto_allow_in_auto_mode: false,
        requires_startup_thought_level_sync: false,
        tolerates_version_probe_failure: false,
        supports_custom_endpoint_reload: true,
        default_session_policy: ClientSessionPolicy {
            auto_allows_mcp_in_auto_mode: false,
            supports_reactive_background_activity: false,
            supports_client_side_full_access_overlay: false,
            force_refresh_unsettled_subagents_on_open: false,
            awaits_background_work_after_turn: false,
            cancel_turn_stops_only_non_background_work: true,
        },
    }
}
