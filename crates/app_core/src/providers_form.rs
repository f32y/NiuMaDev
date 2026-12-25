//! Pure Provider settings form field extraction, custom API redaction resolution,
//! cache TTL parsing, and `ProviderConfig` materialization.

use nmd_protocol::provider::ProviderApiProtocol;
use nmd_storage::provider::{
    DEFAULT_CUSTOM_CACHE_TTL_MINUTES, PROMPT_CACHE_TTL_MAX_MINUTES, PROMPT_CACHE_TTL_MIN_MINUTES,
    PromptCacheTtl, ProviderApiConfig, ProviderConfig, ProviderOptions,
};

/// Plaintext snapshot of the editable text fields in the Providers settings detail form.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderFormTextFields {
    pub name: String,
    pub binary: String,
    pub dir: String,
    pub api_endpoint: String,
    pub api_key: String,
    pub api_key_redacted: bool,
    pub args: Vec<String>,
    pub custom_cache_minutes_raw: String,
}

/// Resolves an optional `ProviderApiConfig` while preserving an existing redacted ciphertext
/// when the user leaves the API key input blank.
pub fn resolve_custom_api_config(
    endpoint: String,
    api_key: String,
    api_key_redacted: bool,
    protocol: Option<ProviderApiProtocol>,
) -> Option<ProviderApiConfig> {
    Some(if !api_key.is_empty() {
        ProviderApiConfig::with_plaintext_key(endpoint, api_key).with_protocol(protocol)
    } else {
        ProviderApiConfig::redacted(endpoint, api_key_redacted).with_protocol(protocol)
    })
    .filter(|cfg| !cfg.is_empty())
}

/// Extracts `(binary_or_command, config_or_home_dir, extra_args)` from any `ProviderOptions`.
pub fn extract_provider_text_fields(options: &ProviderOptions) -> (&str, &str, &[String]) {
    match options {
        ProviderOptions::Antigravity(opts) => {
            (opts.binary_path.as_str(), "", opts.extra_args.as_slice())
        }
        ProviderOptions::Claude(opts) => (
            opts.binary_path.as_str(),
            opts.config_dir.as_str(),
            opts.extra_args.as_slice(),
        ),
        ProviderOptions::Codex(opts) => (
            opts.binary_path.as_str(),
            opts.home_path.as_str(),
            opts.extra_args.as_slice(),
        ),
        ProviderOptions::Dsh(opts) => (
            opts.binary_path.as_str(),
            opts.home_path.as_str(),
            opts.extra_args.as_slice(),
        ),
        ProviderOptions::Acp(opts) => (opts.command.as_str(), "", opts.args.as_slice()),
    }
}

/// Parses and clamps a user-entered custom prompt-cache TTL duration in minutes.
pub fn parse_custom_cache_ttl(raw: &str) -> PromptCacheTtl {
    let minutes = raw
        .trim()
        .parse::<u32>()
        .unwrap_or(DEFAULT_CUSTOM_CACHE_TTL_MINUTES)
        .clamp(PROMPT_CACHE_TTL_MIN_MINUTES, PROMPT_CACHE_TTL_MAX_MINUTES);

    PromptCacheTtl::Custom { minutes }
}

/// Applies trimmed text form inputs onto a `ProviderOptions` variant in place.
pub fn apply_text_fields_to_options(
    fields: &ProviderFormTextFields,
    options: &mut ProviderOptions,
) {
    let binary = fields.binary.trim().to_string();
    let dir = fields.dir.trim().to_string();
    let api_endpoint = fields.api_endpoint.trim().to_string();
    let api_key = fields.api_key.trim().to_string();
    let protocol = options.custom_api_protocol();
    let custom_api =
        resolve_custom_api_config(api_endpoint, api_key, fields.api_key_redacted, protocol);

    match options {
        ProviderOptions::Antigravity(opts) => {
            opts.binary_path = binary;
            opts.extra_args = fields.args.clone();
            opts.custom_api = custom_api;
        }
        ProviderOptions::Claude(opts) => {
            opts.binary_path = binary;
            opts.config_dir = dir;
            opts.extra_args = fields.args.clone();
            opts.custom_api = custom_api;
        }
        ProviderOptions::Codex(opts) => {
            opts.binary_path = binary;
            opts.home_path = dir;
            opts.extra_args = fields.args.clone();
            opts.custom_api = custom_api;
        }
        ProviderOptions::Dsh(opts) => {
            opts.binary_path = binary;
            opts.home_path = dir;
            opts.extra_args = fields.args.clone();
            opts.custom_api = custom_api;
        }
        ProviderOptions::Acp(opts) => {
            opts.command = binary;
            opts.args = fields.args.clone();
            opts.custom_api = custom_api;
        }
    }
}

/// Applies form text inputs onto `config`, preserving the previous name when blank and
/// updating custom prompt cache TTL when active.
pub fn apply_text_fields_to_config(fields: &ProviderFormTextFields, config: &mut ProviderConfig) {
    let trimmed_name = fields.name.trim();

    if !trimmed_name.is_empty() {
        config.name = trimmed_name.to_string();
    }

    apply_text_fields_to_options(fields, &mut config.options);

    if let Some(PromptCacheTtl::Custom { .. }) = config.prompt_cache_ttl {
        config.prompt_cache_ttl = Some(parse_custom_cache_ttl(&fields.custom_cache_minutes_raw));
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::ProviderId;
    use nmd_protocol::provider::ProviderApiProtocol;
    use nmd_storage::provider::{
        ClaudeProviderOptions, PROMPT_CACHE_TTL_MAX_MINUTES, PROMPT_CACHE_TTL_MIN_MINUTES,
        PromptCacheTtl, ProviderConfig, ProviderOptions,
    };

    use super::{
        ProviderFormTextFields, apply_text_fields_to_config, extract_provider_text_fields,
        parse_custom_cache_ttl, resolve_custom_api_config,
    };

    #[test]
    fn resolve_custom_api_config_handles_unmodified_cleared_overwritten_and_redacted() {
        assert_eq!(
            resolve_custom_api_config(String::new(), String::new(), false, None),
            None
        );

        let preserved = resolve_custom_api_config(
            "https://api.example.com".to_string(),
            String::new(),
            true,
            Some(ProviderApiProtocol::OpenAi),
        )
        .expect("redacted config preserved");
        assert!(preserved.is_redacted());
        assert_eq!(preserved.protocol, Some(ProviderApiProtocol::OpenAi));

        let overwritten = resolve_custom_api_config(
            "https://api.example.com".to_string(),
            "sk-new".to_string(),
            true,
            None,
        )
        .expect("new plaintext key");
        assert!(!overwritten.is_redacted());
        assert_eq!(overwritten.plaintext_key(), Some("sk-new"));

        let cleared_keep_ep = resolve_custom_api_config(
            "https://api.example.com".to_string(),
            String::new(),
            false,
            None,
        )
        .expect("endpoint kept");
        assert!(!cleared_keep_ep.is_redacted());
        assert!(cleared_keep_ep.plaintext_key().is_none());
    }

    #[test]
    fn apply_text_fields_materializes_provider_config_and_clamps_ttl() {
        let mut cfg = ProviderConfig {
            id: ProviderId::from("claude"),
            name: "Claude Code".to_string(),
            icon: "claudecode".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Claude(ClaudeProviderOptions {
                binary_path: String::new(),
                config_dir: String::new(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: Some(PromptCacheTtl::Custom { minutes: 10 }),
            sort_order: 0,
        };

        let fields = ProviderFormTextFields {
            name: "  Claude Custom  ".to_string(),
            binary: " /usr/local/bin/claude ".to_string(),
            dir: " /tmp/claude-cfg ".to_string(),
            api_endpoint: " https://proxy.example.com ".to_string(),
            api_key: String::new(),
            api_key_redacted: true,
            args: vec!["--verbose".to_string()],
            custom_cache_minutes_raw: "999999".to_string(),
        };

        apply_text_fields_to_config(&fields, &mut cfg);

        assert_eq!(cfg.name, "Claude Custom");
        assert_eq!(
            extract_provider_text_fields(&cfg.options),
            (
                "/usr/local/bin/claude",
                "/tmp/claude-cfg",
                &["--verbose".to_string()][..]
            )
        );
        assert_eq!(
            cfg.prompt_cache_ttl,
            Some(PromptCacheTtl::Custom {
                minutes: PROMPT_CACHE_TTL_MAX_MINUTES
            })
        );
        assert_eq!(
            parse_custom_cache_ttl("0"),
            PromptCacheTtl::Custom {
                minutes: PROMPT_CACHE_TTL_MIN_MINUTES
            }
        );
    }
}
