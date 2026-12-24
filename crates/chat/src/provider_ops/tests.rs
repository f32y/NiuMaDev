use std::collections::BTreeMap;
#[cfg(windows)]
use std::env;
use std::fs;
use std::path::Path;

use nmd_base::id::ProviderId;
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor, ProviderStatusState,
};
use nmd_storage::provider::{
    ClaudeProviderOptions, CodexProviderOptions, CustomModelEntry, DshProviderOptions,
    ProviderConfig, ProviderEnvVar, ProviderModelSettings, ProviderOptions,
};
use nmd_storage::secret_cipher::{ResolvedEnvVar, ResolvedProviderSecrets};

#[cfg(windows)]
use super::apply_env_overrides_and_unsets;
use super::{
    OnboardingDetectState, PendingChatOptions, apply_driver_dir_env, apply_pending_option_overlay,
    apply_resolved_env, build_acp_preset_provider_config, build_command_preview,
    build_prestart_config_options, detect_onboarding_harnesses_with_env,
    extract_discovered_models_from_config_options, is_provider_runtime_equal,
    is_sensitive_env_name, parse_cli_version, parse_dotenv, parse_shell_args,
    provider_custom_api_env_names, provider_has_custom_endpoint, resolve_effective_provider_env,
    resolve_provider_command, verify_provider_draft,
};
use crate::runtime::default_builtin_providers;
use crate::thought_level_memory::ModelThoughtLevelMemory;

fn sample_claude_provider() -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from("claude"),
        name: "Claude Code".to_string(),
        icon: "claudecode".to_string(),
        accent_color: Some("#d97706".to_string()),
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: String::new(),
            config_dir: "/tmp/claude-cfg".to_string(),
            allow_bypass_permissions: true,
            extra_args: vec!["--verbose".to_string()],
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 1,
    }
}

#[test]
fn shell_args_and_dotenv_parsing_handle_quotes_comments_and_exports() {
    assert_eq!(
        parse_shell_args("--flag \"hello world\" 'single quoted' --dir=/a\\ b"),
        vec!["--flag", "hello world", "single quoted", "--dir=/a b"]
    );

    assert_eq!(
        super::shell::parse_shell_args_for_platform(
            r#"C:\Tools\agy --config C:\Users\alice\cfg \\server\share\bin --dir=/a\ b"#,
            true,
        ),
        vec![
            r"C:\Tools\agy",
            "--config",
            r"C:\Users\alice\cfg",
            r"\\server\share\bin",
            "--dir=/a b",
        ]
    );

    assert_eq!(
        super::shell::parse_shell_args_for_platform(r"echo a\\b --dir=/a\ b", false),
        vec!["echo", r"a\b", "--dir=/a b"]
    );

    let dotenv = r#"
        # comment
        export OPENAI_API_KEY="sk-test-123"
        HTTP_PROXY=http://127.0.0.1:7890 # trailing comment
        SINGLE='a # not comment'
        123BAD=skip
        EMPTY_VAL=
    "#;

    assert_eq!(
        parse_dotenv(dotenv),
        vec![
            ("OPENAI_API_KEY".to_string(), "sk-test-123".to_string()),
            (
                "HTTP_PROXY".to_string(),
                "http://127.0.0.1:7890".to_string()
            ),
            ("SINGLE".to_string(), "a # not comment".to_string()),
            ("EMPTY_VAL".to_string(), String::new()),
        ]
    );

    assert!(is_sensitive_env_name("ANTHROPIC_AUTH_TOKEN"));
    assert!(is_sensitive_env_name("OPENAI_API_KEY"));
    assert!(is_sensitive_env_name("MY_CUSTOM_KEY"));
    assert!(!is_sensitive_env_name("HTTP_PROXY"));
    assert!(!is_sensitive_env_name("ANTHROPIC_BASE_URL"));
}

#[test]
fn cli_version_parser_extracts_semver_tokens() {
    assert_eq!(
        parse_cli_version("2.1.42 (Claude Code)\n", ""),
        Some("2.1.42".to_string())
    );
    assert_eq!(
        parse_cli_version("codex-cli v0.45.0-alpha.1", ""),
        Some("0.45.0-alpha.1".to_string())
    );
    assert_eq!(
        parse_cli_version("", "agy 1.8.2"),
        Some("1.8.2".to_string())
    );
    assert_eq!(parse_cli_version("usage: tool [flags]", ""), None);
}

#[test]
fn effective_env_merges_global_provider_secrets_unset_and_driver_dir() {
    let global_env = vec![
        ResolvedEnvVar {
            name: "HTTP_PROXY".to_string(),
            value: "http://global:8080".to_string(),
            unset: false,
            unreadable_secret: false,
        },
        ResolvedEnvVar {
            name: "SHARED_TOKEN".to_string(),
            value: "global-secret".to_string(),
            unset: false,
            unreadable_secret: false,
        },
        ResolvedEnvVar {
            name: "DROP_ME".to_string(),
            value: "global-val".to_string(),
            unset: false,
            unreadable_secret: false,
        },
    ];

    let provider_secrets = ResolvedProviderSecrets {
        env_vars: vec![
            ResolvedEnvVar {
                name: "HTTP_PROXY".to_string(),
                value: "http://provider:9090".to_string(),
                unset: false,
                unreadable_secret: false,
            },
            ResolvedEnvVar {
                name: "DROP_ME".to_string(),
                value: String::new(),
                unset: true,
                unreadable_secret: false,
            },
            ResolvedEnvVar {
                name: "ANTHROPIC_API_KEY".to_string(),
                value: "sk-ant-999".to_string(),
                unset: false,
                unreadable_secret: false,
            },
        ],
        custom_api_key: None,
        custom_api_secret_stored: false,
    };

    let global_redacted = vec![
        ProviderEnvVar {
            id: "g1".to_string(),
            name: "HTTP_PROXY".to_string(),
            value: "http://global:8080".to_string(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        },
        ProviderEnvVar {
            id: "g2".to_string(),
            name: "SHARED_TOKEN".to_string(),
            value: String::new(),
            enabled: true,
            sensitive: true,
            unset: None,
            redacted: Some(true),
        },
        ProviderEnvVar {
            id: "g3".to_string(),
            name: "DROP_ME".to_string(),
            value: "global-val".to_string(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        },
    ];

    let mut provider = sample_claude_provider();

    provider.env = vec![
        ProviderEnvVar {
            id: "p1".to_string(),
            name: "HTTP_PROXY".to_string(),
            value: "http://provider:9090".to_string(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        },
        ProviderEnvVar {
            id: "p2".to_string(),
            name: "DROP_ME".to_string(),
            value: String::new(),
            enabled: true,
            sensitive: false,
            unset: Some(true),
            redacted: None,
        },
        ProviderEnvVar {
            id: "p3".to_string(),
            name: "ANTHROPIC_API_KEY".to_string(),
            value: String::new(),
            enabled: true,
            sensitive: true,
            unset: None,
            redacted: Some(true),
        },
    ];

    let effective = resolve_effective_provider_env(&provider, &provider_secrets, &global_env);

    assert_eq!(
        effective.overrides.get("HTTP_PROXY").map(String::as_str),
        Some("http://provider:9090")
    );
    assert_eq!(
        effective.overrides.get("SHARED_TOKEN").map(String::as_str),
        Some("global-secret")
    );
    assert_eq!(
        effective
            .overrides
            .get("ANTHROPIC_API_KEY")
            .map(String::as_str),
        Some("sk-ant-999")
    );
    assert!(!effective.overrides.contains_key("CLAUDE_CONFIG_DIR"));
    assert!(!effective.overrides.contains_key("DROP_ME"));
    assert_eq!(effective.unset_env, vec!["DROP_ME".to_string()]);

    let mut merged_env = BTreeMap::new();

    merged_env.insert("DROP_ME".to_string(), "from-shell".to_string());

    apply_resolved_env(&mut merged_env, &effective);
    apply_driver_dir_env(&mut merged_env, &provider.options);

    assert!(!merged_env.contains_key("DROP_ME"));
    assert_eq!(
        merged_env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some("/tmp/claude-cfg")
    );

    let posix_preview =
        super::shell::build_command_preview_for_platform(&provider, &global_redacted, false);

    assert!(posix_preview.contains("env -u DROP_ME"));
    assert!(posix_preview.contains("ANTHROPIC_API_KEY=***"));
    assert!(posix_preview.contains("SHARED_TOKEN=***"));
    assert!(!posix_preview.contains("sk-ant-999"));
    assert!(posix_preview.contains("--allow-dangerously-skip-permissions"));
    assert!(posix_preview.contains("--verbose"));

    let windows_preview =
        super::shell::build_command_preview_for_platform(&provider, &global_redacted, true);

    assert!(windows_preview.contains("Remove-Item Env:DROP_ME"));
    assert!(!windows_preview.contains("env -u"));
    assert!(windows_preview.contains("$env:ANTHROPIC_API_KEY=***"));
    assert!(windows_preview.contains("$env:SHARED_TOKEN=***"));
    assert!(!windows_preview.contains("sk-ant-999"));
    assert!(windows_preview.contains("--allow-dangerously-skip-permissions"));
    assert!(windows_preview.contains("--verbose"));

    let host_preview = build_command_preview(&provider, &global_redacted);

    if cfg!(windows) {
        assert_eq!(host_preview, windows_preview);
    } else {
        assert_eq!(host_preview, posix_preview);
    }
}

#[test]
fn runtime_equality_ignores_presentation_fields() {
    use nmd_storage::provider::PromptCacheTtl;

    let base = sample_claude_provider();

    let mut renamed = base.clone();

    renamed.name = "Work Claude".to_string();
    renamed.accent_color = Some("#10b981".to_string());
    renamed.sort_order = 9;
    renamed.prompt_cache_ttl = Some(PromptCacheTtl::Custom { minutes: 30 });

    assert!(is_provider_runtime_equal(&base, &renamed));

    renamed.enabled = false;

    assert!(!is_provider_runtime_equal(&base, &renamed));
}

#[test]
fn extract_discovered_models_attaches_thought_levels() {
    let options = vec![
        ChatConfigOption::select(
            "model",
            "Model",
            "claude-sonnet-4",
            vec![
                ConfigSelectOption::new("claude-sonnet-4", "Claude Sonnet 4")
                    .with_description("Balanced"),
                ConfigSelectOption::new("claude-opus-4", "Claude Opus 4"),
            ],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Effort",
            "high",
            vec![
                ConfigSelectOption::new("low", "Low"),
                ConfigSelectOption::new("high", "High"),
            ],
        ),
    ];

    let discovered = extract_discovered_models_from_config_options(&options);

    assert_eq!(discovered.len(), 2);
    assert_eq!(discovered[0].slug, "claude-sonnet-4");
    assert_eq!(discovered[0].is_default, Some(true));
    assert!(discovered[0].options.is_some());
    assert_eq!(discovered[1].is_default, None);
}

#[tokio::test]
async fn verify_provider_draft_handles_disabled_missing_and_real_script() {
    let empty_secrets = ResolvedProviderSecrets::default();

    let mut disabled = sample_claude_provider();

    disabled.enabled = false;

    let snap = verify_provider_draft(&disabled, &empty_secrets, &[], false).await;

    assert_eq!(snap.status, ProviderStatusState::Disabled);

    let mut missing = sample_claude_provider();

    if let ProviderOptions::Claude(ref mut opts) = missing.options {
        opts.binary_path = "/nonexistent/path/nmd-missing-cli-binary".to_string();
    }

    let snap = verify_provider_draft(&missing, &empty_secrets, &[], true).await;

    assert_eq!(snap.status, ProviderStatusState::NotFound);
    assert!(!snap.installed);

    #[cfg(unix)]
    {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake-claude");

        fs::write(&script, "#!/bin/sh\necho '2.4.1 (Fake Claude)'\n").expect("write script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

        let mut ready = sample_claude_provider();

        if let ProviderOptions::Claude(ref mut opts) = ready.options {
            opts.binary_path = script.to_string_lossy().into_owned();
        }

        let snap = verify_provider_draft(&ready, &empty_secrets, &[], true).await;

        assert_eq!(snap.status, ProviderStatusState::Ready);
        assert!(snap.installed);
        assert_eq!(snap.version.as_deref(), Some("2.4.1"));
    }
}

#[test]
fn prestart_config_options_apply_mode_bypass_model_curation_and_pending_overlay() {
    let mut claude = sample_claude_provider();

    if let ProviderOptions::Claude(ref mut opts) = claude.options {
        opts.allow_bypass_permissions = false;
    }

    claude.models = Some(ProviderModelSettings {
        default_mode: None,
        default_model: Some("claude-opus-4".to_string()),
        default_thought_level: Some("max".to_string()),
        custom_models: vec![CustomModelEntry {
            slug: "custom-model".to_string(),
            name: Some("My Custom".to_string()),
            options: None,
        }],
        hidden_models: vec!["claude-haiku-4".to_string()],
        favorite_models: vec!["claude-opus-4".to_string()],
        model_order: vec![
            "claude-sonnet-4".to_string(),
            "claude-opus-4".to_string(),
            "custom-model".to_string(),
        ],
        model_thought_specs: BTreeMap::new(),
    });

    let discovered = vec![
        DiscoveredProviderModel {
            slug: "claude-sonnet-4".to_string(),
            name: "Claude Sonnet 4".to_string(),
            description: None,
            is_default: Some(true),
            options: Some(vec![ModelOptionDescriptor::Select {
                id: "thought_level".to_string(),
                label: "Effort".to_string(),
                description: None,
                choices: vec![
                    ModelOptionChoice {
                        value: "low".to_string(),
                        label: "Low".to_string(),
                        description: None,
                        is_default: None,
                    },
                    ModelOptionChoice {
                        value: "high".to_string(),
                        label: "High".to_string(),
                        description: None,
                        is_default: Some(true),
                    },
                ],
            }]),
        },
        DiscoveredProviderModel {
            slug: "claude-opus-4".to_string(),
            name: "Claude Opus 4".to_string(),
            description: None,
            is_default: None,
            options: Some(vec![ModelOptionDescriptor::Select {
                id: "thought_level".to_string(),
                label: "Effort".to_string(),
                description: None,
                choices: vec![
                    ModelOptionChoice {
                        value: "high".to_string(),
                        label: "High".to_string(),
                        description: None,
                        is_default: Some(true),
                    },
                    ModelOptionChoice {
                        value: "max".to_string(),
                        label: "Max".to_string(),
                        description: None,
                        is_default: None,
                    },
                ],
            }]),
        },
        DiscoveredProviderModel {
            slug: "claude-haiku-4".to_string(),
            name: "Claude Haiku 4".to_string(),
            description: None,
            is_default: None,
            options: None,
        },
    ];

    let opts = build_prestart_config_options(&claude, &discovered, None, None, None, None);

    let mode_opt = opts.iter().find(|opt| opt.id == "mode").expect("mode");

    assert!(
        mode_opt
            .options
            .iter()
            .any(|choice| choice.value == "full-access"),
        "full-access must always be available in the permission selector"
    );
    assert_eq!(mode_opt.current_value, "auto");

    // Configured provider default_mode applies to fresh pre-start chats while saved_mode still wins.
    if let Some(ref mut settings) = claude.models {
        settings.default_mode = Some("full-access".to_string());
    }

    let opts_with_default_mode =
        build_prestart_config_options(&claude, &discovered, None, None, None, None);

    assert_eq!(
        opts_with_default_mode
            .iter()
            .find(|opt| opt.id == "mode")
            .map(|opt| opt.current_value.as_str()),
        Some("full-access")
    );

    let opts_with_saved_mode =
        build_prestart_config_options(&claude, &discovered, None, Some("plan"), None, None);

    assert_eq!(
        opts_with_saved_mode
            .iter()
            .find(|opt| opt.id == "mode")
            .map(|opt| opt.current_value.as_str()),
        Some("plan")
    );

    let model_opt = opts.iter().find(|opt| opt.id == "model").expect("model");

    assert_eq!(model_opt.current_value, "claude-opus-4");
    assert_eq!(
        model_opt
            .options
            .iter()
            .map(|c| c.value.as_str())
            .collect::<Vec<_>>(),
        vec!["claude-opus-4", "claude-sonnet-4", "custom-model"]
    );

    let effort_opt = opts
        .iter()
        .find(|opt| opt.id == "thought_level")
        .expect("thought_level");

    assert_eq!(effort_opt.current_value, "max");

    // Queue mode + effort, then switch model: stale effort must clear and choices refresh.
    let mut pending = PendingChatOptions::default();

    pending.set_mode("plan".to_string());
    pending.set_config_option("thought_level".to_string(), "max".to_string());
    pending.set_config_option("model".to_string(), "claude-sonnet-4".to_string());

    assert_eq!(
        pending.ordered_config_options(),
        vec![("model".to_string(), "claude-sonnet-4".to_string())]
    );

    pending.set_config_option("thought_level".to_string(), "low".to_string());

    assert_eq!(
        pending.ordered_config_options(),
        vec![
            ("model".to_string(), "claude-sonnet-4".to_string()),
            ("thought_level".to_string(), "low".to_string()),
        ]
    );

    let mut sticky_called = false;

    let overlaid = apply_pending_option_overlay(&opts, &pending, &claude, &discovered, |_| {
        sticky_called = true;

        None
    });

    assert!(
        !sticky_called,
        "sticky memory lookup must be skipped when thought_level is already queued"
    );

    assert_eq!(
        overlaid
            .iter()
            .find(|opt| opt.id == "mode")
            .unwrap()
            .current_value,
        "plan"
    );
    assert_eq!(
        overlaid
            .iter()
            .find(|opt| opt.id == "model")
            .unwrap()
            .current_value,
        "claude-sonnet-4"
    );
    assert_eq!(
        overlaid
            .iter()
            .find(|opt| opt.id == "thought_level")
            .unwrap()
            .current_value,
        "low"
    );

    // Switching models pre-start without an explicit thought_level consults sticky memory.
    let mut sticky_memory = ModelThoughtLevelMemory::new();

    sticky_memory.set(&claude.id, "claude-sonnet-4", "low");

    let mut model_only_pending = PendingChatOptions::default();

    model_only_pending.set_config_option("model".to_string(), "claude-sonnet-4".to_string());

    let sticky_overlaid = apply_pending_option_overlay(
        &opts,
        &model_only_pending,
        &claude,
        &discovered,
        |next_model| sticky_memory.peek(&claude.id, next_model),
    );

    assert_eq!(
        sticky_overlaid
            .iter()
            .find(|opt| opt.id == "thought_level")
            .unwrap()
            .current_value,
        "low"
    );

    // Verify Codex & DSH pre-start mode options include driver-accurate defaults.
    let codex = ProviderConfig {
        id: ProviderId::from("codex"),
        name: "Codex".to_string(),
        icon: "codex".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Codex(CodexProviderOptions {
            binary_path: String::new(),
            home_path: String::new(),
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 2,
    };

    let codex_opts = build_prestart_config_options(&codex, &[], None, None, None, None);

    assert!(
        codex_opts
            .iter()
            .find(|opt| opt.id == "mode")
            .unwrap()
            .options
            .iter()
            .any(|c| c.value == "full-access")
    );

    let dsh = ProviderConfig {
        id: ProviderId::from("dsh"),
        name: "DeepSeek".to_string(),
        icon: "deepseek".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Dsh(DshProviderOptions {
            binary_path: String::new(),
            home_path: String::new(),
            allow_bypass_permissions: false,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 3,
    };

    let dsh_opts = build_prestart_config_options(&dsh, &[], None, None, None, None);

    assert_eq!(
        dsh_opts
            .iter()
            .find(|opt| opt.id == "mode")
            .unwrap()
            .current_value,
        "workspace-write"
    );
}

#[test]
fn resolve_effective_thought_option_supports_inherit_disabled_custom_and_native_id() {
    use nmd_storage::provider::{
        ModelThoughtLevelSpec, ModelThoughtLevelsPolicy, ThoughtLevelOption,
    };

    use super::{apply_provider_model_curation, resolve_effective_thought_option};

    let mut native_acp_opt = ChatConfigOption::select(
        "reasoning_effort",
        "Reasoning",
        "medium",
        vec![
            ConfigSelectOption::new("low", "Low"),
            ConfigSelectOption::new("medium", "Medium"),
        ],
    );

    native_acp_opt.category = Some("thought_level".to_string());

    let mut specs = BTreeMap::new();

    specs.insert(
        "model-custom".to_string(),
        ModelThoughtLevelSpec {
            supported: ModelThoughtLevelsPolicy::Custom {
                levels: vec![
                    ThoughtLevelOption {
                        value: "minimal".to_string(),
                        label: None,
                        description: None,
                    },
                    ThoughtLevelOption {
                        value: "turbo_budget".to_string(),
                        label: Some("Turbo".to_string()),
                        description: None,
                    },
                ],
            },
            default_level: Some("turbo_budget".to_string()),
        },
    );

    specs.insert(
        "model-disabled".to_string(),
        ModelThoughtLevelSpec {
            supported: ModelThoughtLevelsPolicy::Disabled,
            default_level: None,
        },
    );

    specs.insert(
        "model-inherit".to_string(),
        ModelThoughtLevelSpec {
            supported: ModelThoughtLevelsPolicy::Inherit,
            default_level: Some("low".to_string()),
        },
    );

    let settings = ProviderModelSettings {
        default_thought_level: Some("medium".to_string()),
        model_thought_specs: specs,
        ..ProviderModelSettings::default()
    };

    // Custom preserves native ACP option ID (`reasoning_effort`) and applies custom levels + default.
    let custom = resolve_effective_thought_option(
        "model-custom",
        Some(&native_acp_opt),
        &[],
        Some(&settings),
        None,
    )
    .expect("custom option");

    assert_eq!(custom.id, "reasoning_effort");
    assert_eq!(custom.current_value, "turbo_budget");
    assert_eq!(custom.options.len(), 2);
    assert_eq!(custom.options[0].name, "Minimal");
    assert_eq!(custom.options[1].name, "Turbo");

    // Disabled removes the selector completely.
    assert!(
        resolve_effective_thought_option(
            "model-disabled",
            Some(&native_acp_opt),
            &[],
            Some(&settings),
            Some("low"),
        )
        .is_none()
    );

    // Inherit keeps native options and respects per-model default_level.
    let inherited = resolve_effective_thought_option(
        "model-inherit",
        Some(&native_acp_opt),
        &[],
        Some(&settings),
        None,
    )
    .expect("inherited option");

    assert_eq!(inherited.current_value, "low");
    assert_eq!(inherited.options.len(), 2);

    // Live curation removes thought option when active model is Disabled.
    let mut provider = sample_claude_provider();

    provider.models = Some(settings);

    let curated = apply_provider_model_curation(
        vec![
            ChatConfigOption::select(
                "model",
                "Model",
                "model-disabled",
                vec![ConfigSelectOption::new("model-disabled", "Disabled Model")],
            ),
            native_acp_opt,
        ],
        &provider,
        &[],
    );

    assert!(
        !curated.iter().any(|opt| opt.id == "reasoning_effort"),
        "live curation must hide thought option for Disabled models"
    );
}

#[test]
fn antigravity_mode_defaults_template_override_and_saved_model_suffix_resolution() {
    use nmd_protocol::provider::ProviderType;
    use nmd_storage::provider::{
        AcpProviderOptions, AntigravityProviderOptions, ModelThoughtLevelSpec,
        ModelThoughtLevelsPolicy,
    };

    use super::{
        default_mode_option_for_provider, resolve_provider_default_mode, resolve_saved_model_choice,
    };

    let mut specs = BTreeMap::new();

    specs.insert(
        "gemini-4-neon".to_string(),
        ModelThoughtLevelSpec {
            supported: ModelThoughtLevelsPolicy::Inherit,
            default_level: Some("xhigh".to_string()),
        },
    );

    let antigravity = ProviderConfig {
        id: ProviderId::from("antigravity"),
        name: "Antigravity".to_string(),
        icon: "antigravity".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Antigravity(AntigravityProviderOptions {
            binary_path: String::new(),
            allow_bypass_permissions: true,
            auto_allow_mcp_in_auto_mode: false,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: Some(ProviderModelSettings {
            default_mode: None,
            model_thought_specs: specs,
            ..ProviderModelSettings::default()
        }),
        prompt_cache_ttl: None,
        sort_order: 0,
    };

    let mode_opt = default_mode_option_for_provider(&antigravity);

    assert_eq!(mode_opt.current_value, "auto");
    assert_eq!(
        mode_opt
            .options
            .iter()
            .map(|c| c.value.as_str())
            .collect::<Vec<_>>(),
        vec!["auto", "default", "accept-edits", "plan", "full-access"]
    );

    assert_eq!(
        resolve_provider_default_mode(&antigravity).as_deref(),
        Some("auto")
    );

    // Legacy saved "ask" on Antigravity normalizes to its real "default" mode.
    let mut agy_legacy_ask = antigravity.clone();

    if let Some(ref mut settings) = agy_legacy_ask.models {
        settings.default_mode = Some("ask".to_string());
    }

    assert_eq!(
        resolve_provider_default_mode(&agy_legacy_ask).as_deref(),
        Some("default")
    );

    // Generic ACP with unset default_mode still defers to the harness default.
    let generic_acp = ProviderConfig {
        id: ProviderId::from("custom-acp"),
        name: "Custom ACP".to_string(),
        icon: "acp".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Acp(AcpProviderOptions {
            preset: None,
            command: "agent".to_string(),
            args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 5,
    };

    assert_eq!(resolve_provider_default_mode(&generic_acp), None);

    // A cached live template whose current mode was "default" must not override Antigravity's
    // configured "auto" default or per-model "xhigh" default thought level.
    let live_template = vec![
        ChatConfigOption::select(
            "mode",
            "Mode",
            "default",
            vec![
                ConfigSelectOption::new("default", "Default"),
                ConfigSelectOption::new("accept-edits", "Accept edits"),
                ConfigSelectOption::new("auto", "Auto"),
                ConfigSelectOption::new("plan", "Plan"),
            ],
        ),
        ChatConfigOption::select(
            "model",
            "Model",
            "gemini-4-neon",
            vec![
                ConfigSelectOption::new("gemini-4-carbon", "Gemini 4 Carbon"),
                ConfigSelectOption::new("gemini-4-neon", "Gemini 4 Neon"),
            ],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Thinking Level",
            "high",
            vec![
                ConfigSelectOption::new("high", "High"),
                ConfigSelectOption::new("xhigh", "Extra"),
            ],
        ),
    ];

    assert_eq!(
        resolve_saved_model_choice(
            ProviderType::Antigravity,
            "gemini-4-neon-xhigh",
            &live_template[1].options
        ),
        Some("gemini-4-neon")
    );

    let prestart = build_prestart_config_options(
        &antigravity,
        &[],
        Some(&live_template),
        None,
        Some("gemini-4-neon-xhigh"),
        None,
    );

    assert_eq!(
        prestart
            .iter()
            .find(|opt| opt.id == "mode")
            .map(|opt| opt.current_value.as_str()),
        Some("auto")
    );
    assert_eq!(
        prestart
            .iter()
            .find(|opt| opt.id == "model")
            .map(|opt| opt.current_value.as_str()),
        Some("gemini-4-neon")
    );
    assert_eq!(
        prestart
            .iter()
            .find(|opt| opt.id == "thought_level")
            .map(|opt| opt.current_value.as_str()),
        Some("xhigh")
    );
}

#[test]
fn build_acp_preset_provider_config_validates_presets() {
    let gemini = build_acp_preset_provider_config("gemini-cli", 4).expect("gemini preset");

    assert_eq!(gemini.name, "Gemini CLI");
    assert_eq!(gemini.icon, "gemini-cli");
    assert!(gemini.enabled);
    assert!(!gemini.is_builtin);
    assert_eq!(gemini.sort_order, 4);

    match &gemini.options {
        ProviderOptions::Acp(opts) => {
            assert_eq!(opts.preset.as_deref(), Some("gemini-cli"));
            assert_eq!(opts.command, "gemini");
            assert_eq!(opts.args, vec!["--acp".to_string()]);
        }
        other => panic!("expected ACP options, got {other:?}"),
    }

    assert!(build_acp_preset_provider_config("custom", 5).is_none());
    assert!(build_acp_preset_provider_config("nonexistent", 5).is_none());
}

fn write_stub_cli(dir: &Path, name: &str, version_output: &str) {
    #[cfg(windows)]
    {
        let path = dir.join(format!("{name}.cmd"));
        let body = format!("@echo off\r\necho {version_output}\r\n");

        fs::write(&path, body).expect("write windows stub cli");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        let body = format!("#!/bin/sh\necho \"{version_output}\"\n");

        fs::write(&path, body).expect("write unix stub cli");

        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod unix stub cli");
    }
}

fn controlled_path_env(bin_dir: &Path) -> BTreeMap<String, String> {
    let mut env_map = BTreeMap::new();

    env_map.insert("PATH".to_string(), bin_dir.to_string_lossy().into_owned());

    #[cfg(windows)]
    {
        for key in ["SystemRoot", "COMSPEC", "PATHEXT"] {
            if let Ok(value) = env::var(key) {
                env_map.insert(key.to_string(), value);
            }
        }
    }

    env_map
}

#[tokio::test]
async fn detect_onboarding_harnesses_distinguishes_installed_npx_and_acp_presets() {
    let temp_dir = tempfile::tempdir().expect("temp dir");

    write_stub_cli(temp_dir.path(), "claude", "claude 1.4.2");
    write_stub_cli(temp_dir.path(), "npx", "10.9.0");
    write_stub_cli(temp_dir.path(), "gemini", "gemini 0.3.1");
    write_stub_cli(temp_dir.path(), "opencode", "opencode 0.8.0");

    let mut providers = default_builtin_providers();

    // Mark claude disabled to confirm onboarding detection ignores enabled = false.
    if let Some(claude) = providers.iter_mut().find(|p| p.id.as_str() == "claude") {
        claude.enabled = false;
    }

    // Pre-configure opencode so the scanner deduplicates it from unconfigured ACP presets.
    let existing_opencode =
        build_acp_preset_provider_config("opencode", 4).expect("opencode preset");

    providers.push(existing_opencode.clone());

    let candidates = detect_onboarding_harnesses_with_env(
        providers,
        BTreeMap::new(),
        Vec::new(),
        controlled_path_env(temp_dir.path()),
    )
    .await;

    let claude = candidates
        .iter()
        .find(|c| c.existing_provider_id.as_ref().map(|id| id.as_str()) == Some("claude"))
        .expect("claude candidate");

    assert_eq!(claude.detect_state, OnboardingDetectState::Installed);
    assert_eq!(claude.version.as_deref(), Some("1.4.2"));
    assert_eq!(claude.currently_enabled, Some(false));

    let agy = candidates
        .iter()
        .find(|c| c.existing_provider_id.as_ref().map(|id| id.as_str()) == Some("antigravity"))
        .expect("antigravity candidate");

    assert_eq!(agy.detect_state, OnboardingDetectState::NotFound);

    let dsh = candidates
        .iter()
        .find(|c| c.existing_provider_id.as_ref().map(|id| id.as_str()) == Some("dsh"))
        .expect("dsh candidate");

    assert_eq!(
        dsh.detect_state,
        OnboardingDetectState::AvailableViaPackageRunner {
            runner: "npx".to_string()
        }
    );

    let gemini_candidates: Vec<_> = candidates
        .iter()
        .filter(|c| c.acp_preset_id == Some("gemini-cli"))
        .collect();

    assert_eq!(gemini_candidates.len(), 1);
    assert!(gemini_candidates[0].existing_provider_id.is_none());
    assert_eq!(
        gemini_candidates[0].detect_state,
        OnboardingDetectState::Installed
    );
    assert_eq!(gemini_candidates[0].version.as_deref(), Some("0.3.1"));

    // opencode appears once (existing provider) and is not duplicated as an unconfigured preset.
    let opencode_candidates: Vec<_> = candidates
        .iter()
        .filter(|c| c.acp_preset_id == Some("opencode"))
        .collect();

    assert_eq!(opencode_candidates.len(), 1);
    assert_eq!(
        opencode_candidates[0].existing_provider_id.as_ref(),
        Some(&existing_opencode.id)
    );
    assert_eq!(
        opencode_candidates[0].detect_state,
        OnboardingDetectState::Installed
    );

    // Adding a standalone `dsh` binary promotes DeepSeek from AvailableViaNpx to Installed.
    write_stub_cli(temp_dir.path(), "dsh", "dsh 0.2.5");

    let candidates_with_dsh = detect_onboarding_harnesses_with_env(
        default_builtin_providers(),
        BTreeMap::new(),
        Vec::new(),
        controlled_path_env(temp_dir.path()),
    )
    .await;

    let local_dsh = candidates_with_dsh
        .iter()
        .find(|c| c.existing_provider_id.as_ref().map(|id| id.as_str()) == Some("dsh"))
        .expect("local dsh candidate");

    assert_eq!(local_dsh.detect_state, OnboardingDetectState::Installed);
    assert_eq!(local_dsh.version.as_deref(), Some("0.2.5"));
}

#[test]
fn custom_api_endpoint_and_key_map_per_harness_and_precedence() {
    use nmd_storage::provider::{
        AcpProviderOptions, AntigravityProviderOptions, CodexProviderOptions, DshProviderOptions,
        ProviderApiConfig,
    };

    // Codex maps to OPENAI_BASE_URL / OPENAI_API_KEY and overrides stale provider.env / unset.
    let codex = ProviderConfig {
        id: ProviderId::from("codex-custom"),
        name: "Custom Codex".to_string(),
        icon: "codex".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Codex(CodexProviderOptions {
            binary_path: String::new(),
            home_path: String::new(),
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: Some(ProviderApiConfig::redacted(
                "https://codex-gw.example/v1",
                true,
            )),
        }),
        env: vec![
            ProviderEnvVar {
                id: "old-url".to_string(),
                name: "OPENAI_BASE_URL".to_string(),
                value: "https://stale.example/v1".to_string(),
                enabled: true,
                sensitive: false,
                unset: None,
                redacted: None,
            },
            ProviderEnvVar {
                id: "unset-key".to_string(),
                name: "OPENAI_API_KEY".to_string(),
                value: String::new(),
                enabled: true,
                sensitive: false,
                unset: Some(true),
                redacted: None,
            },
        ],
        models: None,
        prompt_cache_ttl: None,
        sort_order: 2,
    };

    let mut codex_secrets = ResolvedProviderSecrets::from_unsaved_provider(&codex);

    codex_secrets.custom_api_key = Some("sk-codex-gw".to_string());
    codex_secrets.custom_api_secret_stored = true;

    let resolved_codex = resolve_effective_provider_env(&codex, &codex_secrets, &[]);

    assert_eq!(
        resolved_codex
            .overrides
            .get("OPENAI_BASE_URL")
            .map(String::as_str),
        Some("https://codex-gw.example/v1")
    );
    assert_eq!(
        resolved_codex
            .overrides
            .get("OPENAI_API_KEY")
            .map(String::as_str),
        Some("sk-codex-gw")
    );
    assert!(
        !resolved_codex
            .unset_env
            .iter()
            .any(|k| k == "OPENAI_API_KEY")
    );

    // Claude maps to ANTHROPIC_BASE_URL / ANTHROPIC_API_KEY.
    let mut claude = sample_claude_provider();

    claude
        .options
        .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
            "https://claude-gw.example",
            "sk-ant-gw",
        )));

    let claude_secrets = ResolvedProviderSecrets::from_unsaved_provider(&claude);
    let resolved_claude = resolve_effective_provider_env(&claude, &claude_secrets, &[]);

    assert_eq!(
        resolved_claude
            .overrides
            .get("ANTHROPIC_BASE_URL")
            .map(String::as_str),
        Some("https://claude-gw.example")
    );
    assert_eq!(
        resolved_claude
            .overrides
            .get("ANTHROPIC_API_KEY")
            .map(String::as_str),
        Some("sk-ant-gw")
    );

    // DeepSeek maps to DSH_BASE_URL / DEEPSEEK_API_KEY.
    let dsh = ProviderConfig {
        id: ProviderId::from("dsh-custom"),
        name: "DeepSeek".to_string(),
        icon: "deepseek".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Dsh(DshProviderOptions {
            binary_path: String::new(),
            home_path: String::new(),
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://ds-gw.example",
                "sk-ds-gw",
            )),
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 3,
    };

    let dsh_secrets = ResolvedProviderSecrets::from_unsaved_provider(&dsh);
    let resolved_dsh = resolve_effective_provider_env(&dsh, &dsh_secrets, &[]);

    assert_eq!(
        resolved_dsh
            .overrides
            .get("DSH_BASE_URL")
            .map(String::as_str),
        Some("https://ds-gw.example")
    );
    assert_eq!(
        resolved_dsh
            .overrides
            .get("DEEPSEEK_API_KEY")
            .map(String::as_str),
        Some("sk-ds-gw")
    );

    // Antigravity passes --cloud_code_endpoint CLI flag + GEMINI_API_KEY env var.
    let agy_opts = ProviderOptions::Antigravity(AntigravityProviderOptions {
        binary_path: String::new(),
        allow_bypass_permissions: true,
        auto_allow_mcp_in_auto_mode: false,
        extra_args: Vec::new(),
        debug_log: false,
        custom_api: Some(ProviderApiConfig::with_plaintext_key(
            "https://agy-gw.example",
            "sk-agy",
        )),
    });

    let (_, agy_args) = resolve_provider_command(&agy_opts);

    assert_eq!(
        agy_args,
        vec!["acp", "--cloud_code_endpoint", "https://agy-gw.example"]
    );

    // ACP gemini-cli maps to GOOGLE_GEMINI_BASE_URL / GEMINI_API_KEY.
    let gemini_acp = ProviderOptions::Acp(AcpProviderOptions {
        preset: Some("gemini-cli".to_string()),
        command: "gemini".to_string(),
        args: vec!["--acp".to_string()],
        debug_log: false,
        custom_api: None,
    });

    assert_eq!(
        provider_custom_api_env_names(&gemini_acp),
        (Some("GOOGLE_GEMINI_BASE_URL"), Some("GEMINI_API_KEY"))
    );

    // Windows case-insensitive env override removes mixed-case host duplicates.
    #[cfg(windows)]
    {
        let mut base = BTreeMap::new();

        base.insert(
            "openai_base_url".to_string(),
            "http://old.local".to_string(),
        );

        base.insert(
            "http_proxy".to_string(),
            "http://127.0.0.1:7890".to_string(),
        );

        let mut overrides = BTreeMap::new();

        overrides.insert(
            "OPENAI_BASE_URL".to_string(),
            "https://new.example/v1".to_string(),
        );

        let unset = vec!["HTTP_PROXY".to_string()];

        apply_env_overrides_and_unsets(&mut base, &overrides, &unset);

        assert!(!base.contains_key("openai_base_url"));
        assert!(!base.contains_key("http_proxy"));
        assert_eq!(
            base.get("OPENAI_BASE_URL").map(String::as_str),
            Some("https://new.example/v1")
        );
    }
}

#[test]
fn pending_options_startup_model_injection_preserves_queued_thought_level() {
    let mut pending = PendingChatOptions::default();

    pending.set_config_option("thought_level".to_string(), "xhigh".to_string());

    assert!(pending.set_startup_model_if_absent("gpt-5.4".to_string()));
    assert_eq!(
        pending.ordered_config_options(),
        vec![
            ("model".to_string(), "gpt-5.4".to_string()),
            ("thought_level".to_string(), "xhigh".to_string()),
        ]
    );

    // Must not overwrite an explicit model switch or drop thought_level when already set.
    assert!(!pending.set_startup_model_if_absent("gpt-5.3-codex".to_string()));
    assert_eq!(
        pending.ordered_config_options(),
        vec![
            ("model".to_string(), "gpt-5.4".to_string()),
            ("thought_level".to_string(), "xhigh".to_string()),
        ]
    );
}

#[test]
fn provider_has_custom_endpoint_checks_custom_api_env_and_antigravity_args() {
    use nmd_storage::provider::ProviderApiConfig;

    let mut claude = sample_claude_provider();

    assert!(!provider_has_custom_endpoint(&claude));

    // API key alone without an endpoint does not count as a custom endpoint.
    claude
        .options
        .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
            "   ",
            "sk-ant-key",
        )));

    assert!(!provider_has_custom_endpoint(&claude));

    // Dedicated Custom API endpoint marks the provider as custom-endpoint.
    claude
        .options
        .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
            "https://proxy.example.com",
            "",
        )));

    assert!(provider_has_custom_endpoint(&claude));

    // Provider-level env overrides follow entry precedence (enabled / unset / redacted).
    claude.options.set_custom_api(None);

    claude.env = vec![
        ProviderEnvVar {
            id: "1".to_string(),
            name: "ANTHROPIC_BASE_URL".to_string(),
            value: "https://env-proxy.example.com".to_string(),
            enabled: false,
            sensitive: false,
            unset: None,
            redacted: None,
        },
        ProviderEnvVar {
            id: "2".to_string(),
            name: "ANTHROPIC_BASE_URL".to_string(),
            value: "   ".to_string(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        },
    ];

    assert!(!provider_has_custom_endpoint(&claude));

    claude.env.push(ProviderEnvVar {
        id: "3".to_string(),
        name: "ANTHROPIC_BASE_URL".to_string(),
        value: "https://env-proxy.example.com".to_string(),
        enabled: true,
        sensitive: false,
        unset: None,
        redacted: None,
    });

    assert!(provider_has_custom_endpoint(&claude));

    // A subsequent unset clears the earlier provider env endpoint.
    claude.env.push(ProviderEnvVar {
        id: "4".to_string(),
        name: "ANTHROPIC_BASE_URL".to_string(),
        value: String::new(),
        enabled: true,
        sensitive: false,
        unset: Some(true),
        redacted: None,
    });

    assert!(!provider_has_custom_endpoint(&claude));

    // Dedicated custom_api.endpoint takes precedence over an env unset entry.
    claude
        .options
        .set_custom_api(Some(ProviderApiConfig::redacted(
            "https://override.example.com",
            false,
        )));

    assert!(provider_has_custom_endpoint(&claude));

    // Redacted sensitive env var endpoint also counts as configured.
    claude.options.set_custom_api(None);

    claude.env = vec![ProviderEnvVar {
        id: "5".to_string(),
        name: "ANTHROPIC_BASE_URL".to_string(),
        value: String::new(),
        enabled: true,
        sensitive: true,
        unset: None,
        redacted: Some(true),
    }];

    assert!(provider_has_custom_endpoint(&claude));

    // Codex checks OPENAI_BASE_URL in provider.env.
    let mut codex = default_builtin_providers()
        .into_iter()
        .find(|p| matches!(p.options, ProviderOptions::Codex(_)))
        .expect("codex builtin");

    assert!(!provider_has_custom_endpoint(&codex));

    codex.env.push(ProviderEnvVar {
        id: "c1".to_string(),
        name: "OPENAI_BASE_URL".to_string(),
        value: "https://codex-proxy.example/v1".to_string(),
        enabled: true,
        sensitive: false,
        unset: None,
        redacted: None,
    });

    assert!(provider_has_custom_endpoint(&codex));

    // Antigravity checks both custom_api.endpoint and --cloud_code_endpoint extra_args.
    let mut agy = default_builtin_providers()
        .into_iter()
        .find(|p| matches!(p.options, ProviderOptions::Antigravity(_)))
        .expect("antigravity builtin");

    assert!(!provider_has_custom_endpoint(&agy));

    if let ProviderOptions::Antigravity(ref mut opts) = agy.options {
        opts.extra_args = vec!["--verbose".to_string()];
    }

    assert!(!provider_has_custom_endpoint(&agy));

    if let ProviderOptions::Antigravity(ref mut opts) = agy.options {
        opts.extra_args = vec!["--cloud-code-endpoint=https://agy-proxy.example".to_string()];
    }

    assert!(provider_has_custom_endpoint(&agy));
}

#[test]
fn custom_endpoint_live_curation_uses_discovered_models_and_strict_thought_levels() {
    use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
    use nmd_protocol::provider::{
        DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor,
    };
    use nmd_storage::provider::{
        CodexProviderOptions, DshProviderOptions, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy,
        ProviderApiConfig, ThoughtLevelOption,
    };

    use super::{
        apply_provider_model_curation, claude_models_to_discovered, is_provider_runtime_equal,
    };
    use crate::claude::normalize::ClaudeModelDescriptor;

    let codex_custom = ProviderConfig {
        id: ProviderId::from("codex-custom"),
        name: "Codex Proxy".to_string(),
        icon: "codex".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Codex(CodexProviderOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example/v1",
                "sk-test",
            )),
            ..Default::default()
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 1,
    };

    let discovered = vec![
        DiscoveredProviderModel {
            slug: "deepseek-chat".to_string(),
            name: "DeepSeek Chat".to_string(),
            description: None,
            is_default: Some(true),
            options: None,
        },
        DiscoveredProviderModel {
            slug: "deepseek-reasoner".to_string(),
            name: "DeepSeek Reasoner".to_string(),
            description: None,
            is_default: None,
            options: Some(vec![ModelOptionDescriptor::Select {
                id: "thought_level".to_string(),
                label: "Effort".to_string(),
                description: None,
                choices: vec![
                    ModelOptionChoice {
                        value: "low".to_string(),
                        label: "Low".to_string(),
                        description: None,
                        is_default: Some(false),
                    },
                    ModelOptionChoice {
                        value: "high".to_string(),
                        label: "High".to_string(),
                        description: None,
                        is_default: Some(true),
                    },
                ],
            }]),
        },
    ];

    // Codex CLI returned built-in GPT-5 models and fallback effort levels; live curation on
    // a custom-endpoint provider must prefer discovered endpoint models and hide efforts when
    // the endpoint did not report any for `deepseek-chat`.
    let cli_slots = vec![
        ChatConfigOption::select(
            "model",
            "Model",
            "deepseek-chat",
            vec![ConfigSelectOption::new("gpt-5-codex", "GPT-5 Codex")],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Effort",
            "medium",
            vec![
                ConfigSelectOption::new("low", "Low"),
                ConfigSelectOption::new("medium", "Medium"),
                ConfigSelectOption::new("high", "High"),
            ],
        ),
    ];

    let curated_no_effort = apply_provider_model_curation(cli_slots, &codex_custom, &discovered);

    let model_opt = curated_no_effort
        .iter()
        .find(|opt| opt.id == "model")
        .expect("model option");

    assert_eq!(model_opt.current_value, "deepseek-chat");
    assert_eq!(
        model_opt
            .options
            .iter()
            .map(|c| c.value.as_str())
            .collect::<Vec<_>>(),
        vec!["deepseek-chat", "deepseek-reasoner"]
    );
    assert!(
        !curated_no_effort
            .iter()
            .any(ChatConfigOption::is_thought_level),
        "must not leak CLI fallback efforts onto custom endpoint model without effort metadata"
    );

    // When active model IS `deepseek-reasoner`, its strict endpoint-returned efforts appear.
    let cli_slots_reasoner = vec![
        ChatConfigOption::select(
            "model",
            "Model",
            "deepseek-reasoner",
            vec![ConfigSelectOption::new("gpt-5-codex", "GPT-5 Codex")],
        ),
        ChatConfigOption::select(
            "thought_level",
            "Effort",
            "medium",
            vec![
                ConfigSelectOption::new("minimal", "Minimal"),
                ConfigSelectOption::new("medium", "Medium"),
            ],
        ),
    ];

    let curated_reasoner =
        apply_provider_model_curation(cli_slots_reasoner, &codex_custom, &discovered);

    let effort_opt = curated_reasoner
        .iter()
        .find(|opt| opt.is_thought_level())
        .expect("discovered effort option");

    assert_eq!(
        effort_opt
            .options
            .iter()
            .map(|c| c.value.as_str())
            .collect::<Vec<_>>(),
        vec!["low", "high"]
    );
    assert_eq!(effort_opt.current_value, "high");

    // Manual Custom thought policy configured by the user still takes precedence.
    let mut codex_with_manual = codex_custom.clone();

    let mut manual_specs = BTreeMap::new();

    manual_specs.insert(
        "deepseek-chat".to_string(),
        ModelThoughtLevelSpec {
            supported: ModelThoughtLevelsPolicy::Custom {
                levels: vec![ThoughtLevelOption {
                    value: "high".to_string(),
                    label: None,
                    description: None,
                }],
            },
            default_level: Some("high".to_string()),
        },
    );

    codex_with_manual.models = Some(ProviderModelSettings {
        model_thought_specs: manual_specs,
        ..Default::default()
    });

    let curated_manual = apply_provider_model_curation(
        vec![ChatConfigOption::select(
            "model",
            "Model",
            "deepseek-chat",
            vec![],
        )],
        &codex_with_manual,
        &discovered,
    );

    let manual_effort = curated_manual
        .iter()
        .find(|opt| opt.is_thought_level())
        .expect("manual effort option");

    assert_eq!(manual_effort.current_value, "high");

    // DSH custom endpoint strips `niumadev-custom/` prefix from current_value to match bare slug.
    let dsh_custom = ProviderConfig {
        id: ProviderId::from("dsh-custom"),
        name: "DSH Custom".to_string(),
        icon: "deepseek".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Dsh(DshProviderOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://ds.example/v1",
                "sk-ds",
            )),
            ..Default::default()
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 2,
    };

    let dsh_curated = apply_provider_model_curation(
        vec![ChatConfigOption::select(
            "model",
            "Model",
            "niumadev-custom/deepseek-reasoner",
            vec![],
        )],
        &dsh_custom,
        &discovered,
    );

    assert_eq!(
        dsh_curated
            .iter()
            .find(|opt| opt.id == "model")
            .map(|opt| opt.current_value.as_str()),
        Some("deepseek-reasoner")
    );

    // Changing `models` on custom-endpoint DSH invalidates runtime equality.
    let mut dsh_custom_edited = dsh_custom.clone();

    dsh_custom_edited.models = Some(ProviderModelSettings {
        default_model: Some("deepseek-reasoner".to_string()),
        ..Default::default()
    });

    assert!(!is_provider_runtime_equal(&dsh_custom, &dsh_custom_edited));

    // Claude per-model conversion preserves distinct effort lists per model.
    let claude_discovered = claude_models_to_discovered(
        &[
            ClaudeModelDescriptor {
                value: "claude-opus-4-6".to_string(),
                display_name: "Claude Opus 4.6".to_string(),
                description: None,
                supported_efforts: vec!["low".to_string(), "high".to_string(), "max".to_string()],
                supports_adaptive_thinking: true,
            },
            ClaudeModelDescriptor {
                value: "claude-haiku-4-5".to_string(),
                display_name: "Claude Haiku 4.5".to_string(),
                description: None,
                supported_efforts: Vec::new(),
                supports_adaptive_thinking: false,
            },
        ],
        Some("claude-opus-4-6"),
    );

    assert_eq!(claude_discovered.len(), 2);
    assert_eq!(claude_discovered[0].is_default, Some(true));
    assert!(claude_discovered[0].options.is_some());
    assert!(claude_discovered[1].options.is_none());
}
