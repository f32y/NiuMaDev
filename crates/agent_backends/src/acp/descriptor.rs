//! Static descriptor and capability matrix for generic ACP harnesses and presets.

use nmd_agent_core::harness::{HarnessCapabilities, HarnessDescriptor, HarnessUiSpec};
use nmd_protocol::chat::RewindCapabilities;
use nmd_protocol::provider::HarnessType;
use nmd_storage::provider::ProviderAuthGuidanceTemplate;

use crate::acp::dialect::acp_default_session_policy;

pub(crate) const ACP_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    ty: HarnessType::Acp,
    id_prefix: "acp",
    display_name: "ACP",
    profile_default_name: "Custom ACP",
    default_icon: "acp",
    default_accent_color: "#6366f1",
    default_command_hint: "",
    builtin_default_profile: None,
    ui: HarnessUiSpec::acp(&[]),
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: None,
        login_subcommand: None,
        api_key_env_var: None,
        custom_hint_i18n_key: None,
    },
    quick_env_presets: &["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"],
    silent_probe_env: &[],
    instruction_shims: &[],
};

pub(crate) fn acp_capabilities() -> HarnessCapabilities {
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
        uses_shared_mcp_grant: false,
        supports_mcp_auto_allow_in_auto_mode: false,
        requires_startup_thought_level_sync: false,
        tolerates_version_probe_failure: true,
        supports_custom_endpoint_reload: false,
        default_session_policy: acp_default_session_policy(),
    }
}
