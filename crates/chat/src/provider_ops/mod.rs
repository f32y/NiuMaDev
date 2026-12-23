pub use env::{
    EffectiveProviderEnv, antigravity_args_have_endpoint, antigravity_endpoint_from_args,
    apply_driver_dir_env, apply_env_overrides_and_unsets, apply_resolved_env, contains_env_key,
    env_key_eq, get_env_value, is_provider_runtime_equal, is_sensitive_env_name,
    provider_custom_api_env_names, provider_has_custom_endpoint, remove_env_key,
    resolve_custom_endpoint_base_url, resolve_effective_provider_env,
    resolve_provider_api_protocol, sanitize_endpoint_for_log, set_env_key,
};
pub use options::{
    PendingChatOptions, apply_pending_option_overlay, apply_provider_model_curation,
    build_prestart_config_options, claude_models_to_discovered, codex_models_to_discovered,
    default_mode_option_for_provider, dsh_catalog_to_discovered,
    extract_discovered_models_from_config_options, extract_thought_descriptor_from_config_options,
    normalize_provider_mode_id, resolve_effective_thought_option, resolve_provider_default_mode,
    resolve_saved_model_choice,
};
pub use probe::{
    OnboardingDetectState, OnboardingHarnessCandidate, build_acp_preset_provider_config,
    detect_onboarding_harnesses, detect_onboarding_harnesses_with_env, parse_cli_version,
    verify_provider_draft,
};
pub use shell::{
    build_command_preview, build_command_preview_from_parts, format_shell_args, parse_dotenv,
    parse_shell_args, resolve_provider_command,
};

pub(crate) use options::find_discovered_thought_option;

mod env;
mod options;
mod probe;
mod shell;

#[cfg(test)]
mod tests;
