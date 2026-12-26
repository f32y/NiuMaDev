pub use nmd_agent_backends::claude::normalize::claude_models_to_discovered;
pub use nmd_agent_backends::codex::normalize::codex_models_to_discovered;
pub use nmd_agent_backends::dsh::normalize::dsh_catalog_to_discovered;
pub use nmd_agent_core::provider_env::{
    CuratedProviderModel, EffectiveProviderEnv, PendingChatOptions, antigravity_args_have_endpoint,
    antigravity_endpoint_from_args, apply_driver_dir_env, apply_env_overrides_and_unsets,
    apply_pending_option_overlay, apply_provider_model_curation, apply_resolved_env,
    build_command_preview, build_command_preview_from_parts, build_prestart_config_options,
    contains_env_key, curate_provider_models, default_mode_option_for_provider, env_key_eq,
    extract_discovered_models_from_config_options, extract_thought_descriptor_from_config_options,
    find_discovered_thought_option, find_thought_option_in_descriptors, format_shell_args,
    get_env_value, is_provider_runtime_equal, is_sensitive_env_name, normalize_provider_mode_id,
    parse_dotenv, parse_shell_args, provider_custom_api_env_names, provider_has_custom_endpoint,
    remove_env_key, resolve_custom_endpoint_base_url, resolve_effective_provider_env,
    resolve_effective_thought_option, resolve_effective_thought_option_with_policy,
    resolve_provider_api_protocol, resolve_provider_command, resolve_provider_default_mode,
    resolve_provider_thought_level, resolve_saved_model_choice, sanitize_endpoint_for_log,
    set_env_key,
};
pub use probe::{
    OnboardingDetectState, OnboardingHarnessCandidate, build_acp_preset_provider_config,
    detect_onboarding_harnesses, detect_onboarding_harnesses_with_env, parse_cli_version,
    verify_provider_draft,
};

pub(crate) use probe::verify_provider_draft_with_base_env;

mod probe;

#[cfg(test)]
mod tests;
