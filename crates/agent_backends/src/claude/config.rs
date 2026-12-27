//! Synchronous configuration, launch spec, and environment rules for Claude Code.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::harness::{
    CustomApiEnvSpec, EffectiveHarnessMeta, HarnessConfigOps, ProviderLaunchSpec,
    apply_dir_field_env, default_is_runtime_config_equal, resolve_dot_dir_in_env,
};
use nmd_agent_core::normalize_common::options_from_presets;
use nmd_protocol::chat::ChatConfigOption;
use nmd_protocol::provider::ProviderApiProtocol;
use nmd_storage::provider::{HarnessOptions, ProviderConfig};

use crate::claude::descriptor::{CLAUDE_DESCRIPTOR, claude_capabilities};
use crate::claude::normalize::CLAUDE_MODE_PRESETS;

pub(crate) struct ClaudeConfigOps;

impl HarnessConfigOps for ClaudeConfigOps {
    fn effective_preset_meta(&self, _options: &HarnessOptions) -> EffectiveHarnessMeta {
        CLAUDE_DESCRIPTOR.default_effective_meta()
    }

    fn build_launch_spec(&self, options: &HarnessOptions) -> ProviderLaunchSpec {
        let command = if options.command.trim().is_empty() {
            "claude".to_string()
        } else {
            options.command.trim().to_string()
        };

        let mut args = vec!["--allow-dangerously-skip-permissions".to_string()];
        args.extend(options.args.iter().cloned());

        ProviderLaunchSpec { command, args }
    }

    fn resolve_session_policy(&self, _options: &HarnessOptions) -> ClientSessionPolicy {
        claude_capabilities().default_session_policy
    }

    fn apply_dir_env(&self, env: &mut BTreeMap<String, String>, options: &HarnessOptions) {
        apply_dir_field_env(CLAUDE_DESCRIPTOR.ui.dir_field, env, options);
    }

    fn default_dot_dir(&self) -> Option<&'static str> {
        Some(".claude")
    }

    fn resolve_home_dir_in_env(
        &self,
        env_map: &BTreeMap<String, String>,
        fallback_home: Option<&Path>,
    ) -> Option<PathBuf> {
        resolve_dot_dir_in_env(
            CLAUDE_DESCRIPTOR.ui.dir_field,
            self.default_dot_dir(),
            env_map,
            fallback_home,
        )
    }

    fn custom_api_spec(&self, _options: &HarnessOptions) -> CustomApiEnvSpec {
        CustomApiEnvSpec {
            endpoint_env: Some("ANTHROPIC_BASE_URL"),
            api_key_env: Some("ANTHROPIC_API_KEY"),
            extra_endpoint_envs: &[],
            extra_api_key_envs: &[],
            bearer_token_envs: &["ANTHROPIC_AUTH_TOKEN"],
            cloud_backend_envs: &[
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_VERTEX",
                "CLAUDE_CODE_USE_FOUNDRY",
            ],
            endpoint_placeholder: "https://api.anthropic.com",
            endpoint_target: None,
            default_protocol: ProviderApiProtocol::Anthropic,
        }
    }

    fn is_runtime_config_equal(&self, a: &ProviderConfig, b: &ProviderConfig) -> bool {
        default_is_runtime_config_equal(&CLAUDE_DESCRIPTOR, a, b)
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        ChatConfigOption::select(
            "mode",
            "Mode",
            "auto",
            options_from_presets(CLAUDE_MODE_PRESETS),
        )
    }

    fn implicit_default_mode(&self) -> Option<&'static str> {
        Some("auto")
    }
}
