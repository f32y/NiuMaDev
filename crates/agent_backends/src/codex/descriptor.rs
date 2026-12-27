//! Static descriptor, capability matrix, and wizard templates for Codex.

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::harness::{
    BuiltinProfileSpec, HarnessCapabilities, HarnessDescriptor, HarnessTemplate,
    HarnessTemplateGroup, HarnessUiSpec,
};
use nmd_protocol::chat::RewindCapabilities;
use nmd_protocol::provider::HarnessType;
use nmd_storage::provider::{
    BUILTIN_CODEX_PROVIDER_ID, ProviderAuthGuidanceTemplate, ProviderDirFieldSpec,
};

pub(crate) const CODEX_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    ty: HarnessType::Codex,
    id_prefix: "codex",
    display_name: "Codex",
    profile_default_name: "Codex Profile",
    default_icon: "codex",
    default_accent_color: "#10a37f",
    default_command_hint: "codex",
    builtin_default_profile: Some(BuiltinProfileSpec {
        id: BUILTIN_CODEX_PROVIDER_ID,
        sort_order: 2,
        is_default: false,
    }),
    ui: HarnessUiSpec::native(
        Some(ProviderDirFieldSpec {
            env_var: "CODEX_HOME",
            i18n_label_key: "providers_page.config_dir_codex",
        }),
        &[],
    ),
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: Some("codex"),
        login_subcommand: Some("login"),
        api_key_env_var: Some("OPENAI_API_KEY"),
        custom_hint_i18n_key: None,
    },
    quick_env_presets: &[
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "HTTP_PROXY",
        "HTTPS_PROXY",
    ],
    silent_probe_env: &[],
    instruction_shims: &[],
};

pub(crate) const CODEX_TEMPLATES: &[HarnessTemplate] = &[HarnessTemplate {
    ty: HarnessType::Codex,
    preset_id: None,
    group: HarnessTemplateGroup::Native,
    label: "Codex",
    icon: "codex",
    default_command: "codex",
    default_args: &[],
}];

pub(crate) const fn codex_capabilities() -> HarnessCapabilities {
    HarnessCapabilities {
        supports_rewind: true,
        rewind: RewindCapabilities {
            conversation: true,
            files: false,
        },
        supports_external_sync: true,
        requires_cwd_match: false,
        skill_trigger_prefix: '$',
        supports_slash_skill_merge: true,
        uses_shared_mcp_grant: false,
        supports_mcp_auto_allow_in_auto_mode: false,
        requires_startup_thought_level_sync: false,
        tolerates_version_probe_failure: false,
        supports_custom_endpoint_reload: false,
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
