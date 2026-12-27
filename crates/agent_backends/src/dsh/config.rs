//! Synchronous configuration, launch spec, and option normalization for DeepSeek Harness.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::harness::{
    CustomApiEnvSpec, EffectiveHarnessMeta, HarnessConfigOps, ProviderLaunchSpec,
    apply_dir_field_env, default_is_runtime_config_equal, resolve_dot_dir_in_env,
};
use nmd_agent_core::normalize_common::options_from_presets;
use nmd_agent_core::provider_env::provider_has_custom_endpoint_with_ops;
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::ProviderApiProtocol;
use nmd_storage::provider::{HarnessOptions, ProviderConfig};

use super::descriptor::{DSH_DESCRIPTOR, dsh_capabilities};
use super::normalize::{
    DSH_BYPASS_MODE_ID, DSH_CUSTOM_PROVIDER_ID, DSH_DEFAULT_MODE_ID, DSH_PLAN_MODE_ID,
    build_dsh_web_cli_args, ensure_npx_yes_arg, parse_dsh_command_line,
    parse_dsh_command_line_pure,
};

pub const DSH_DEFAULT_COMMAND: &str = "npx @deepseek-ai/dsh@0.2.2-rc.5";

/// Parsed DSH launcher executable and normalized prefix arguments (including `-y` for `npx`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedDshCommand {
    pub(crate) executable: String,
    pub(crate) prefix_args: Vec<String>,
    pub(crate) is_npx: bool,
}

/// Resolves and parses a DSH command line from `binary_path` (defaulting to `DSH_DEFAULT_COMMAND`)
/// and ensures `-y` is present for non-interactive `npx` launches.
pub(crate) fn resolve_dsh_command(binary_path: &str) -> ResolvedDshCommand {
    let raw = if binary_path.trim().is_empty() {
        DSH_DEFAULT_COMMAND
    } else {
        binary_path.trim()
    };

    let parsed = parse_dsh_command_line(raw);

    let prefix_args = if parsed.is_npx {
        ensure_npx_yes_arg(&parsed.prefix_args)
    } else {
        parsed.prefix_args
    };

    ResolvedDshCommand {
        executable: parsed.executable,
        prefix_args,
        is_npx: parsed.is_npx,
    }
}

const DSH_MODE_PRESETS: &[(&str, &str, &str)] = &[
    (
        DSH_DEFAULT_MODE_ID,
        "Workspace Write",
        "Read anywhere in workspace, write within workspace, ask before escalation.",
    ),
    (
        "read-only",
        "Read Only",
        "Read files and inspect workspace without writing or running mutating commands.",
    ),
    (
        DSH_BYPASS_MODE_ID,
        "Full Access",
        "Allow full filesystem and shell execution without approval prompts.",
    ),
    (
        DSH_PLAN_MODE_ID,
        "Plan",
        "Research and draft an implementation plan before making changes.",
    ),
];

pub(crate) struct DshConfigOps;

impl HarnessConfigOps for DshConfigOps {
    fn effective_preset_meta(&self, _options: &HarnessOptions) -> EffectiveHarnessMeta {
        DSH_DESCRIPTOR.default_effective_meta()
    }

    fn build_launch_spec(&self, options: &HarnessOptions) -> ProviderLaunchSpec {
        let raw = if options.command.trim().is_empty() {
            DSH_DEFAULT_COMMAND
        } else {
            options.command.trim()
        };

        let parsed = parse_dsh_command_line_pure(raw);

        let mut args = if parsed.is_npx {
            ensure_npx_yes_arg(&parsed.prefix_args)
        } else {
            parsed.prefix_args
        };

        args.extend(build_dsh_web_cli_args(None, options.args.as_slice()));

        ProviderLaunchSpec {
            command: parsed.executable,
            args,
        }
    }

    fn resolve_session_policy(&self, _options: &HarnessOptions) -> ClientSessionPolicy {
        dsh_capabilities().default_session_policy
    }

    fn apply_dir_env(&self, env: &mut BTreeMap<String, String>, options: &HarnessOptions) {
        apply_dir_field_env(DSH_DESCRIPTOR.ui.dir_field, env, options);
    }

    fn default_dot_dir(&self) -> Option<&'static str> {
        Some(".dsh")
    }

    fn resolve_home_dir_in_env(
        &self,
        env_map: &BTreeMap<String, String>,
        fallback_home: Option<&Path>,
    ) -> Option<PathBuf> {
        resolve_dot_dir_in_env(
            DSH_DESCRIPTOR.ui.dir_field,
            self.default_dot_dir(),
            env_map,
            fallback_home,
        )
    }

    fn custom_api_spec(&self, _options: &HarnessOptions) -> CustomApiEnvSpec {
        CustomApiEnvSpec {
            endpoint_env: Some("DSH_BASE_URL"),
            api_key_env: Some("DEEPSEEK_API_KEY"),
            extra_endpoint_envs: &["DEEPSEEK_BASE_URL"],
            extra_api_key_envs: &["OPENAI_API_KEY"],
            bearer_token_envs: &[],
            cloud_backend_envs: &[],
            endpoint_placeholder: "https://api.deepseek.com",
            endpoint_target: None,
            default_protocol: ProviderApiProtocol::OpenAi,
        }
    }

    fn is_runtime_config_equal(&self, left: &ProviderConfig, right: &ProviderConfig) -> bool {
        let models_affect_runtime = provider_has_custom_endpoint_with_ops(left, self)
            || provider_has_custom_endpoint_with_ops(right, self);

        default_is_runtime_config_equal(&DSH_DESCRIPTOR, left, right)
            && (!models_affect_runtime || left.models == right.models)
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        ChatConfigOption::select(
            "mode",
            "Mode",
            DSH_DEFAULT_MODE_ID,
            options_from_presets(DSH_MODE_PRESETS),
        )
    }

    fn implicit_default_mode(&self) -> Option<&'static str> {
        Some(DSH_DEFAULT_MODE_ID)
    }

    fn full_access_mode_choice(&self) -> ConfigSelectOption {
        ConfigSelectOption::new(DSH_BYPASS_MODE_ID, "Full Access")
            .with_description("Allow full filesystem and shell execution without approval prompts.")
            .with_elevated_permission(true)
    }

    fn normalize_current_model_slug(&self, raw_slug: &str) -> String {
        let prefix = format!("{DSH_CUSTOM_PROVIDER_ID}/");
        raw_slug
            .strip_prefix(&prefix)
            .unwrap_or(raw_slug)
            .to_string()
    }
}
