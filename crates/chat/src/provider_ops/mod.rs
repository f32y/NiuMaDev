pub use nmd_agent_core::harness::{OnboardingDetectState, OnboardingHarnessCandidate};
pub use nmd_agent_core::provider_env::{
    CuratedProviderModel, EffectiveProviderEnv, PendingChatOptions, apply_env_overrides_and_unsets,
    apply_pending_option_overlay, apply_provider_model_curation_with_ops, apply_resolved_env,
    build_command_preview_for_platform_with_harness, build_command_preview_from_parts_with_harness,
    build_command_preview_with_harness, build_prestart_config_options_with_ops, contains_env_key,
    curate_provider_models, env_key_eq, extract_discovered_models_from_config_options,
    extract_thought_descriptor_from_config_options, find_discovered_thought_option,
    find_thought_option_in_descriptors, format_shell_args, get_env_value, is_sensitive_env_name,
    parse_dotenv, parse_shell_args, provider_has_custom_endpoint_with_ops, remove_env_key,
    resolve_custom_endpoint_base_url_with_ops, resolve_effective_provider_env_with_ops,
    resolve_effective_thought_option, resolve_effective_thought_option_with_policy,
    resolve_provider_api_protocol_with_ops, resolve_provider_default_mode_with_ops,
    resolve_provider_thought_level, sanitize_endpoint_for_log, set_env_key,
};
pub use nmd_agent_core::utils::parse_cli_version;
pub use probe::{
    build_acp_preset_provider_config, detect_onboarding_harnesses,
    detect_onboarding_harnesses_with_env, verify_provider_draft,
};

pub(crate) use probe::verify_provider_draft_with_base_env;

mod probe;

#[cfg(test)]
mod tests;
