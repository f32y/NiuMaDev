//! Gemini CLI ACP preset plugin with Gemini API protocol defaults and repo settings path.

use nmd_agent_core::harness::CustomApiEnvSpec;
use nmd_protocol::provider::ProviderApiProtocol;

use crate::acp::preset::AcpPresetPlugin;

pub(crate) const GEMINI_SENSITIVE_REPO_PATHS: &[&str] = &[".gemini/settings.json"];

pub(crate) struct GeminiCliPresetPlugin;

impl AcpPresetPlugin for GeminiCliPresetPlugin {
    fn preset_id(&self) -> &'static str {
        "gemini-cli"
    }

    fn label(&self) -> &'static str {
        "Gemini CLI"
    }

    fn default_command(&self) -> &'static str {
        "gemini"
    }

    fn default_args(&self) -> &'static [&'static str] {
        &["--acp"]
    }

    fn custom_api_spec(&self) -> Option<CustomApiEnvSpec> {
        Some(CustomApiEnvSpec {
            endpoint_env: Some("GOOGLE_GEMINI_BASE_URL"),
            api_key_env: Some("GEMINI_API_KEY"),
            extra_endpoint_envs: &[],
            extra_api_key_envs: &["GOOGLE_API_KEY"],
            bearer_token_envs: &[],
            cloud_backend_envs: &[],
            endpoint_placeholder: "https://generativelanguage.googleapis.com",
            endpoint_target: None,
            default_protocol: ProviderApiProtocol::Gemini,
        })
    }
}
