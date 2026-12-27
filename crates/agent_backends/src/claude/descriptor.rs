//! Static descriptor, capability matrix, instruction shims, and templates for Claude Code.

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::harness::{
    BuiltinProfileSpec, HarnessCapabilities, HarnessDescriptor, HarnessTemplate,
    HarnessTemplateGroup, HarnessUiSpec, InstructionShimFile,
};
use nmd_protocol::chat::RewindCapabilities;
use nmd_protocol::provider::HarnessType;
use nmd_storage::provider::{
    BUILTIN_CLAUDE_CODE_PROVIDER_ID, ProviderAuthGuidanceTemplate, ProviderDirFieldSpec,
};

const CLAUDE_INSTRUCTION_SHIMS: &[InstructionShimFile] = &[InstructionShimFile {
    filename: "CLAUDE.md",
    content: "@AGENTS.md\n",
}];

pub(crate) const CLAUDE_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    ty: HarnessType::Claude,
    id_prefix: "claude",
    display_name: "Claude Code",
    profile_default_name: "Claude Profile",
    default_icon: "claudecode",
    default_accent_color: "#d97706",
    default_command_hint: "claude",
    builtin_default_profile: Some(BuiltinProfileSpec {
        id: BUILTIN_CLAUDE_CODE_PROVIDER_ID,
        sort_order: 1,
        is_default: false,
    }),
    ui: HarnessUiSpec::native(
        Some(ProviderDirFieldSpec {
            env_var: "CLAUDE_CONFIG_DIR",
            i18n_label_key: "providers_page.config_dir_claude",
        }),
        &[],
    ),
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: Some("claude"),
        login_subcommand: Some("auth login"),
        api_key_env_var: Some("ANTHROPIC_API_KEY"),
        custom_hint_i18n_key: None,
    },
    quick_env_presets: &[
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ],
    silent_probe_env: &[],
    instruction_shims: CLAUDE_INSTRUCTION_SHIMS,
};

pub(crate) const CLAUDE_TEMPLATES: &[HarnessTemplate] = &[HarnessTemplate {
    ty: HarnessType::Claude,
    preset_id: None,
    group: HarnessTemplateGroup::Native,
    label: "Claude Code",
    icon: "claudecode",
    default_command: "claude",
    default_args: &[],
}];

pub(crate) const fn claude_capabilities() -> HarnessCapabilities {
    HarnessCapabilities {
        supports_rewind: true,
        rewind: RewindCapabilities {
            conversation: true,
            files: true,
        },
        supports_external_sync: true,
        requires_cwd_match: true,
        skill_trigger_prefix: '/',
        supports_slash_skill_merge: false,
        uses_shared_mcp_grant: true,
        supports_mcp_auto_allow_in_auto_mode: false,
        requires_startup_thought_level_sync: true,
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
