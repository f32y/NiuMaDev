//! Synchronous preset resolution, launch spec, and custom API rules for ACP.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::harness::{
    CustomApiEnvSpec, EffectiveHarnessMeta, HarnessConfigOps, ProviderLaunchSpec,
    default_is_runtime_config_equal,
};
use nmd_agent_core::normalize_common::{DEFAULT_FULL_ACCESS_MODE_ID, options_from_presets};
use nmd_protocol::chat::ChatConfigOption;
use nmd_storage::provider::{HarnessOptions, ProviderConfig};

use crate::acp::descriptor::ACP_DESCRIPTOR;
use crate::acp::dialect::acp_default_session_policy;
use crate::acp::presets::{find_acp_preset_plugin, find_acp_template};

const ACP_MODE_PRESETS: &[(&str, &str, &str)] = &[
    ("default", "Default", "Standard agent permission mode."),
    ("plan", "Plan", "Plan changes before modifying files."),
    (
        DEFAULT_FULL_ACCESS_MODE_ID,
        "Full access",
        "Auto-approve all tool permission requests without asking.",
    ),
];

pub(crate) struct AcpConfigOps;

impl HarnessConfigOps for AcpConfigOps {
    fn effective_preset_meta(&self, options: &HarnessOptions) -> EffectiveHarnessMeta {
        let template = options.preset.as_deref().and_then(find_acp_template);

        let default_command_hint = template
            .map(|tpl| tpl.default_command)
            .filter(|cmd| !cmd.is_empty())
            .unwrap_or("command");

        match template {
            Some(tpl) if tpl.preset_id != Some("custom") => EffectiveHarnessMeta {
                display_name: tpl.label,
                default_icon: tpl.icon,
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
        let template = options.preset.as_deref().and_then(find_acp_template);

        let command = if options.command.trim().is_empty() {
            template
                .map(|tpl| tpl.default_command.to_string())
                .unwrap_or_default()
        } else {
            options.command.trim().to_string()
        };

        let args = if options.args.is_empty() {
            template
                .map(|tpl| {
                    tpl.default_args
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
            .and_then(find_acp_preset_plugin)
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
