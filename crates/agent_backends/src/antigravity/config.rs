//! Synchronous configuration, launch spec, PATH discovery, and option normalization for Antigravity.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nmd_agent_core::agent_client::ClientSessionPolicy;
use nmd_agent_core::harness::{
    CustomApiEnvSpec, EffectiveHarnessMeta, HarnessConfigOps, ProviderLaunchSpec,
    default_is_runtime_config_equal,
};
use nmd_agent_core::normalize_common::{DEFAULT_FULL_ACCESS_MODE_ID, options_from_presets};
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::ProviderApiProtocol;
use nmd_storage::provider::{HarnessOptions, ProviderConfig};

use crate::antigravity::descriptor::{
    ANTIGRAVITY_DESCRIPTOR, AUTO_ALLOW_MCP_IN_AUTO_MODE_KEY, antigravity_capabilities,
};

const ANTIGRAVITY_MODE_PRESETS: &[(&str, &str, &str)] = &[
    (
        "auto",
        "Auto",
        "Approve edits and safe commands; ask before irreversible actions.",
    ),
    (
        "default",
        "Default",
        "Ask before edits and commands, per your permission settings.",
    ),
    (
        "accept-edits",
        "Accept edits",
        "Approve file edits in the workspace without asking.",
    ),
    ("plan", "Plan", "Plan carefully before executing a task."),
    (
        DEFAULT_FULL_ACCESS_MODE_ID,
        "Full access",
        "Auto-approve all tool permission requests without asking.",
    ),
];

const ANTIGRAVITY_EFFORT_SUFFIXES: &[&str] =
    &["-xhigh", "-high", "-medium", "-low", "-max", "-minimal"];

fn antigravity_endpoint_from_args(args: &[String]) -> Option<&str> {
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        if arg == "--cloud_code_endpoint" || arg == "--cloud-code-endpoint" {
            if let Some(next) = iter.next().map(String::as_str).map(str::trim)
                && !next.is_empty()
            {
                return Some(next);
            }
        } else if let Some(val) = arg
            .strip_prefix("--cloud_code_endpoint=")
            .or_else(|| arg.strip_prefix("--cloud-code-endpoint="))
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(val);
        }
    }

    None
}

fn antigravity_args_have_endpoint(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "--cloud_code_endpoint"
            || arg.starts_with("--cloud_code_endpoint=")
            || arg == "--cloud-code-endpoint"
            || arg.starts_with("--cloud-code-endpoint=")
    })
}

pub(crate) struct AntigravityConfigOps;

impl HarnessConfigOps for AntigravityConfigOps {
    fn effective_preset_meta(&self, _options: &HarnessOptions) -> EffectiveHarnessMeta {
        ANTIGRAVITY_DESCRIPTOR.default_effective_meta()
    }

    fn build_launch_spec(&self, options: &HarnessOptions) -> ProviderLaunchSpec {
        let command = if options.command.trim().is_empty() {
            "agy".to_string()
        } else {
            options.command.trim().to_string()
        };

        let mut args = vec!["acp".to_string()];
        let endpoint = options.custom_api_endpoint();

        if !endpoint.is_empty() && !antigravity_args_have_endpoint(&options.args) {
            args.push("--cloud_code_endpoint".to_string());
            args.push(endpoint.to_string());
        }

        args.extend(options.args.iter().cloned());

        ProviderLaunchSpec { command, args }
    }

    fn resolve_session_policy(&self, _options: &HarnessOptions) -> ClientSessionPolicy {
        antigravity_capabilities().default_session_policy
    }

    fn auto_allow_mcp_in_auto_mode(&self, options: &HarnessOptions) -> bool {
        options.ext_bool(AUTO_ALLOW_MCP_IN_AUTO_MODE_KEY, false)
    }

    fn apply_dir_env(&self, _env: &mut BTreeMap<String, String>, _options: &HarnessOptions) {}

    fn resolve_home_dir_in_env(
        &self,
        _env_map: &BTreeMap<String, String>,
        _fallback_home: Option<&Path>,
    ) -> Option<PathBuf> {
        None
    }

    fn custom_api_spec(&self, _options: &HarnessOptions) -> CustomApiEnvSpec {
        CustomApiEnvSpec {
            endpoint_env: None,
            api_key_env: Some("GEMINI_API_KEY"),
            extra_endpoint_envs: &[],
            extra_api_key_envs: &["GOOGLE_API_KEY"],
            bearer_token_envs: &[],
            cloud_backend_envs: &[],
            endpoint_placeholder: "https://daily-cloudcode-pa.googleapis.com",
            endpoint_target: Some("--cloud_code_endpoint"),
            default_protocol: ProviderApiProtocol::CloudCode,
        }
    }

    fn custom_endpoint_from_options<'a>(&self, options: &'a HarnessOptions) -> Option<&'a str> {
        antigravity_endpoint_from_args(&options.args)
    }

    fn extra_path_search_dirs(&self, home: &Path, platform: &str) -> Vec<PathBuf> {
        let mut dirs = vec![
            home.join(".gemini").join("antigravity").join("bin"),
            home.join(".antigravity").join("antigravity").join("bin"),
        ];

        if platform == "macos" {
            dirs.push(
                home.join("Library")
                    .join("Application Support")
                    .join("Antigravity")
                    .join("bin"),
            );
        }

        dirs
    }

    fn is_runtime_config_equal(&self, a: &ProviderConfig, b: &ProviderConfig) -> bool {
        default_is_runtime_config_equal(&ANTIGRAVITY_DESCRIPTOR, a, b)
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        ChatConfigOption::select(
            "mode",
            "Mode",
            "auto",
            options_from_presets(ANTIGRAVITY_MODE_PRESETS),
        )
    }

    fn implicit_default_mode(&self) -> Option<&'static str> {
        Some("auto")
    }

    fn normalize_mode_id(&self, raw_mode: &str) -> Option<String> {
        let trimmed = raw_mode.trim();

        if trimmed.is_empty() {
            return None;
        }
        if trimmed.eq_ignore_ascii_case("ask") {
            return Some("default".to_string());
        }

        Some(trimmed.to_string())
    }

    fn match_saved_model_slug<'a>(
        &self,
        saved: &str,
        choices: &'a [ConfigSelectOption],
    ) -> Option<&'a str> {
        let trimmed = saved.trim();

        if trimmed.is_empty() {
            return None;
        }
        if let Some(exact) = choices.iter().find(|choice| choice.value == trimmed) {
            return Some(exact.value.as_str());
        }

        for suffix in ANTIGRAVITY_EFFORT_SUFFIXES {
            if let Some(base) = trimmed.strip_suffix(suffix)
                && let Some(matched) = choices.iter().find(|choice| choice.value == base)
            {
                return Some(matched.value.as_str());
            }
        }

        None
    }
}
