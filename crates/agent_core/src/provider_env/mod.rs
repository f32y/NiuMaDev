pub use env::{
    EffectiveProviderEnv, apply_env_overrides_and_unsets, apply_resolved_env, contains_env_key,
    env_key_eq, get_env_value, is_sensitive_env_name, normalize_http_base_url,
    provider_has_custom_endpoint_with_ops, remove_env_key,
    resolve_custom_endpoint_base_url_with_ops, resolve_effective_provider_env_with_ops,
    resolve_provider_api_protocol_with_ops, sanitize_endpoint_for_log, set_env_key,
    validate_custom_endpoint_url,
};
pub use options::{
    CuratedProviderModel, PendingChatOptions, apply_pending_option_overlay,
    apply_provider_model_curation_with_ops, build_prestart_config_options_with_ops,
    config_options_have_native_full_access, curate_provider_models,
    ensure_full_access_mode_choice_with_option, extract_discovered_models_from_config_options,
    extract_thought_descriptor_from_config_options, find_discovered_thought_option,
    find_thought_option_in_descriptors, mode_option_has_native_full_access,
    resolve_effective_thought_option, resolve_effective_thought_option_with_policy,
    resolve_provider_default_mode_with_ops, resolve_provider_thought_level,
};
pub use shell::{
    build_command_preview_for_platform_with_harness, build_command_preview_from_parts_with_harness,
    build_command_preview_with_harness, format_shell_args, parse_dotenv, parse_shell_args,
    parse_shell_args_for_platform,
};

mod env;
mod options;
mod shell;
