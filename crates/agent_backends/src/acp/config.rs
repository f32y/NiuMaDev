//! Synchronous preset resolution, launch spec, and custom API rules for ACP.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::drivers::ProviderLaunchSpec;
use nmd_agent_core::harness::{
    CustomApiEnvSpec, EffectiveHarnessMeta, HarnessConfigOps, default_is_runtime_config_equal,
};
use nmd_agent_core::normalize_common::{CLAUDE_FULL_ACCESS_UI_MODE, options_from_presets};
use nmd_protocol::chat::ChatConfigOption;
use nmd_storage::provider::{HarnessOptions, ProviderConfig};

use super::descriptor::ACP_DESCRIPTOR;
use super::dialect::acp_default_session_policy;
use super::presets::find_acp_preset;

const ACP_MODE_PRESETS: &[(&str, &str, &str)] = &[
    ("default", "Default", "Standard agent permission mode."),
    ("plan", "Plan", "Plan changes before modifying files."),
    (
        CLAUDE_FULL_ACCESS_UI_MODE,
        "Full access",
        "Auto-approve all tool permission requests without asking.",
    ),
];

pub(crate) struct AcpConfigOps;

impl HarnessConfigOps for AcpConfigOps {
    fn effective_preset_meta(&self, options: &HarnessOptions) -> EffectiveHarnessMeta {
        let preset = options.preset.as_deref().and_then(find_acp_preset);

        let default_command_hint = preset
            .map(|plugin| plugin.default_command())
            .filter(|cmd| !cmd.is_empty())
            .unwrap_or("command");

        match preset {
            Some(plugin) if plugin.preset_id() != "custom" => EffectiveHarnessMeta {
                display_name: plugin.label(),
                default_icon: plugin.icon(),
                default_command_hint,
                auth_guidance: ACP_DESCRIPTOR.auth_guidance,
            },
            _ => EffectiveHarnessMeta {
                display_name: ACP_DESCRIPTOR.display_name,
                default_icon: ACP_DESCRIPTOR.default_icon,
                default_command_hint,
                auth_guidance: ACP_DESCRIPTOR.auth_guidance,
            },
        }
    }

    fn build_launch_spec(&self, options: &HarnessOptions) -> ProviderLaunchSpec {
        let preset = options.preset.as_deref().and_then(find_acp_preset);

        let command = if options.command.trim().is_empty() {
            preset
                .map(|plugin| plugin.default_command().to_string())
                .unwrap_or_default()
        } else {
            options.command.trim().to_string()
        };

        let args = if options.args.is_empty() {
            preset
                .map(|plugin| {
                    plugin
                        .default_args()
                        .iter()
                        .map(|arg| (*arg).to_string())
                        .collect()
                })
                .unwrap_or_default()
        } else {
            options.args.clone()
        };

        ProviderLaunchSpec { command, args }
    }

    fn resolve_session_policy(&self, _options: &HarnessOptions) -> ClientSessionPolicy {
        acp_default_session_policy()
    }

    fn apply_dir_env(&self, _env: &mut BTreeMap<String, String>, _options: &HarnessOptions) {}

    fn resolve_home_dir_in_env(
        &self,
        _env_map: &BTreeMap<String, String>,
        _fallback_home: Option<&Path>,
    ) -> Option<PathBuf> {
        None
    }

    fn custom_api_spec(&self, options: &HarnessOptions) -> CustomApiEnvSpec {
        options
            .preset
            .as_deref()
            .and_then(find_acp_preset)
            .and_then(|plugin| plugin.custom_api_spec())
            .unwrap_or_default()
    }

    fn is_runtime_config_equal(&self, a: &ProviderConfig, b: &ProviderConfig) -> bool {
        default_is_runtime_config_equal(&ACP_DESCRIPTOR, a, b)
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        ChatConfigOption::select(
            "mode",
            "Mode",
            "default",
            options_from_presets(ACP_MODE_PRESETS),
        )
    }
}
