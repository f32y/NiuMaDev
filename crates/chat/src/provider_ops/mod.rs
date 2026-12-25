pub use nmd_agent_spi::provider_env::{
    EffectiveProviderEnv, PendingChatOptions, antigravity_args_have_endpoint,
    antigravity_endpoint_from_args, apply_driver_dir_env, apply_env_overrides_and_unsets,
    apply_pending_option_overlay, apply_provider_model_curation, apply_resolved_env,
    build_command_preview, build_command_preview_from_parts, build_prestart_config_options,
    contains_env_key, default_mode_option_for_provider, env_key_eq,
    extract_discovered_models_from_config_options, extract_thought_descriptor_from_config_options,
    find_discovered_thought_option, format_shell_args, get_env_value, is_provider_runtime_equal,
    is_sensitive_env_name, normalize_provider_mode_id, parse_dotenv, parse_shell_args,
    provider_custom_api_env_names, provider_has_custom_endpoint, remove_env_key,
    resolve_custom_endpoint_base_url, resolve_effective_provider_env,
    resolve_effective_thought_option, resolve_provider_api_protocol, resolve_provider_command,
    resolve_provider_default_mode, resolve_saved_model_choice, sanitize_endpoint_for_log,
    set_env_key,
};
pub use probe::{
    OnboardingDetectState, OnboardingHarnessCandidate, build_acp_preset_provider_config,
    detect_onboarding_harnesses, detect_onboarding_harnesses_with_env, parse_cli_version,
    verify_provider_draft,
};

mod probe;

#[cfg(test)]
mod tests;

use nmd_protocol::provider::DiscoveredProviderModel;

use crate::claude::normalize::{ClaudeModelDescriptor, claude_models_to_normalized};
use crate::codex::normalize::{CodexModelDescriptor, codex_models_to_normalized};
use crate::dsh::normalize::{DshModelCatalog, dsh_catalog_to_normalized};
use crate::normalize_common::discovered_models_from_normalized;

/// Converts Claude Code model descriptors into normalized `DiscoveredProviderModel` entries,
/// preserving each model's own supported effort levels.
pub fn claude_models_to_discovered(
    models: &[ClaudeModelDescriptor],
    current_model: Option<&str>,
) -> Vec<DiscoveredProviderModel> {
    let active_slug = current_model.map(str::trim).filter(|val| !val.is_empty());
    let normalized = claude_models_to_normalized(models, active_slug);
    discovered_models_from_normalized(&normalized, "Effort", false)
}

/// Converts Codex model descriptors into normalized `DiscoveredProviderModel` entries.
pub fn codex_models_to_discovered(models: &[CodexModelDescriptor]) -> Vec<DiscoveredProviderModel> {
    let normalized = codex_models_to_normalized(models);
    discovered_models_from_normalized(&normalized, "Reasoning effort", false)
}

/// Converts a DeepSeek Harness model catalog into normalized `DiscoveredProviderModel` entries.
pub fn dsh_catalog_to_discovered(catalog: &DshModelCatalog) -> Vec<DiscoveredProviderModel> {
    let normalized = dsh_catalog_to_normalized(catalog, true);
    discovered_models_from_normalized(&normalized, "Reasoning effort", true)
}
