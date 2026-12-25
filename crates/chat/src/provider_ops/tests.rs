use std::collections::BTreeMap;
#[cfg(windows)]
use std::env;
use std::fs;
use std::path::Path;

use nmd_agent_core::provider_env::{
    build_command_preview_for_platform, parse_shell_args_for_platform,
};
use nmd_base::id::ProviderId;
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor, ProviderStatus,
};
use nmd_storage::provider::{
    AcpProviderOptions, AntigravityProviderOptions, ClaudeProviderOptions, CodexProviderOptions,
    CustomModelEntry, DshProviderOptions, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy,
    ProviderApiConfig, ProviderConfig, ProviderEnvVar, ProviderModelSettings, ProviderOptions,
    ThoughtLevelOption,
};
use nmd_storage::secret_cipher::{ResolvedEnvVar, ResolvedProviderSecrets};

#[cfg(windows)]
use super::apply_env_overrides_and_unsets;
use super::{
    OnboardingDetectState, PendingChatOptions, apply_driver_dir_env, apply_pending_option_overlay,
    apply_provider_model_curation, apply_resolved_env, build_acp_preset_provider_config,
    build_command_preview, build_prestart_config_options, claude_models_to_discovered,
    default_mode_option_for_provider, detect_onboarding_harnesses_with_env,
    extract_discovered_models_from_config_options, is_provider_runtime_equal,
    is_sensitive_env_name, parse_cli_version, parse_dotenv, parse_shell_args,
    provider_custom_api_env_names, provider_has_custom_endpoint, resolve_effective_provider_env,
    resolve_effective_thought_option, resolve_provider_command, resolve_provider_default_mode,
    resolve_saved_model_choice, verify_provider_draft,
};
use crate::runtime::default_builtin_providers;
use crate::thought_level_memory::ModelThoughtLevelMemory;

fn test_provider(
    id: &str,
    name: &str,
    icon: &str,
    is_builtin: bool,
    sort_order: u32,
    options: ProviderOptions,
) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: name.to_string(),
        icon: icon.to_string(),
        accent_color: None,
        enabled: true,
        is_builtin,
        options,
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order,
    }
}

fn sample_claude_provider() -> ProviderConfig {
    let mut cfg = test_provider(
        "claude",
        "Claude Code",
        "claudecode",
        true,
        1,
        ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: String::new(),
            config_dir: "/tmp/claude-cfg".to_string(),
            allow_bypass_permissions: true,
            extra_args: vec!["--verbose".to_string()],
            debug_log: false,
            custom_api: None,
        }),
    );
    cfg.accent_color = Some("#d97706".to_string());

    cfg
}

fn env_var(id: &str, name: &str, value: &str) -> ProviderEnvVar {
    ProviderEnvVar {
        id: id.to_string(),
        name: name.to_string(),
        value: value.to_string(),
        enabled: true,
        sensitive: false,
        unset: None,
        redacted: None,
    }
}

fn env_unset(id: &str, name: &str) -> ProviderEnvVar {
    ProviderEnvVar {
        unset: Some(true),
        ..env_var(id, name, "")
    }
}

fn env_redacted(id: &str, name: &str) -> ProviderEnvVar {
    ProviderEnvVar {
        sensitive: true,
        redacted: Some(true),
        ..env_var(id, name, "")
    }
}

fn resolved_env(name: &str, value: &str, unset: bool) -> ResolvedEnvVar {
    ResolvedEnvVar {
        name: name.to_string(),
        value: value.to_string(),
        unset,
        unreadable_secret: false,
    }
}

fn discovered_model(
    slug: &str,
    name: &str,
    is_default: Option<bool>,
    thought_choices: Option<&[(&str, &str, Option<bool>)]>,
) -> DiscoveredProviderModel {
    let options = thought_choices.map(|choices| {
        vec![ModelOptionDescriptor::Select {
            id: "thought_level".to_string(),
            label: "Effort".to_string(),
            description: None,
            choices: choices
                .iter()
                .map(|&(val, label, def)| ModelOptionChoice {
                    value: val.to_string(),
                    label: label.to_string(),
                    description: None,
                    is_default: def,
                })
                .collect(),
        }]
    });

    DiscoveredProviderModel {
        slug: slug.to_string(),
        name: name.to_string(),
        description: None,
        is_default,
        options,
    }
}

fn find_opt<'a>(opts: &'a [ChatConfigOption], id: &str) -> &'a ChatConfigOption {
    opts.iter()
        .find(|opt| opt.id == id)
        .unwrap_or_else(|| panic!("missing option {id}"))
}

fn opt_values(opt: &ChatConfigOption) -> Vec<&str> {
    opt.options.iter().map(|c| c.value.as_str()).collect()
}

#[test]
fn shell_args_and_dotenv_parsing_handle_quotes_comments_and_exports() {
    assert_eq!(
        parse_shell_args("--flag \"hello world\" 'single quoted' --dir=/a\\ b"),
        vec!["--flag", "hello world", "single quoted", "--dir=/a b"]
    );
    assert_eq!(
        parse_shell_args_for_platform(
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
        parse_shell_args_for_platform(r"echo a\\b --dir=/a\ b", false),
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

    for (name, expected) in [
        ("ANTHROPIC_AUTH_TOKEN", true),
        ("OPENAI_API_KEY", true),
        ("MY_CUSTOM_KEY", true),
        ("HTTP_PROXY", false),
        ("ANTHROPIC_BASE_URL", false),
    ] {
        assert_eq!(is_sensitive_env_name(name), expected, "{name}");
    }
}

#[test]
fn cli_version_parser_extracts_semver_tokens() {
    for (stdout, stderr, expected) in [
        ("2.1.42 (Claude Code)\n", "", Some("2.1.42")),
        ("codex-cli v0.45.0-alpha.1", "", Some("0.45.0-alpha.1")),
        ("", "agy 1.8.2", Some("1.8.2")),
        ("usage: tool [flags]", "", None),
    ] {
        assert_eq!(
            parse_cli_version(stdout, stderr).as_deref(),
            expected,
            "{stdout:?}/{stderr:?}"
        );
    }
}

#[test]
fn effective_env_merges_global_provider_secrets_unset_and_driver_dir() {
    let global_env = vec![
        resolved_env("HTTP_PROXY", "http://global:8080", false),
        resolved_env("SHARED_TOKEN", "global-secret", false),
        resolved_env("DROP_ME", "global-val", false),
    ];

    let provider_secrets = ResolvedProviderSecrets {
        env_vars: vec![
            resolved_env("HTTP_PROXY", "http://provider:9090", false),
            resolved_env("DROP_ME", "", true),
            resolved_env("ANTHROPIC_API_KEY", "sk-ant-999", false),
        ],
        custom_api_key: None,
        custom_api_secret_stored: false,
    };

    let global_redacted = vec![
        env_var("g1", "HTTP_PROXY", "http://global:8080"),
        env_redacted("g2", "SHARED_TOKEN"),
        env_var("g3", "DROP_ME", "global-val"),
    ];

    let mut provider = sample_claude_provider();

    provider.env = vec![
        env_var("p1", "HTTP_PROXY", "http://provider:9090"),
        env_unset("p2", "DROP_ME"),
        env_redacted("p3", "ANTHROPIC_API_KEY"),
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

    let mut merged_env = BTreeMap::from([("DROP_ME".to_string(), "from-shell".to_string())]);
    apply_resolved_env(&mut merged_env, &effective);
    apply_driver_dir_env(&mut merged_env, &provider.options);
    assert!(!merged_env.contains_key("DROP_ME"));
    assert_eq!(
        merged_env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some("/tmp/claude-cfg")
    );

    let posix_preview = build_command_preview_for_platform(&provider, &global_redacted, false);

    for needle in [
        "env -u DROP_ME",
        "ANTHROPIC_API_KEY=***",
        "SHARED_TOKEN=***",
        "--allow-dangerously-skip-permissions",
        "--verbose",
    ] {
        assert!(posix_preview.contains(needle), "posix missing {needle}");
    }

    assert!(!posix_preview.contains("sk-ant-999"));

    let windows_preview = build_command_preview_for_platform(&provider, &global_redacted, true);

    for needle in [
        "Remove-Item Env:DROP_ME",
        "$env:ANTHROPIC_API_KEY=***",
        "$env:SHARED_TOKEN=***",
        "--allow-dangerously-skip-permissions",
        "--verbose",
    ] {
        assert!(windows_preview.contains(needle), "windows missing {needle}");
    }

    assert!(!windows_preview.contains("env -u"));
    assert!(!windows_preview.contains("sk-ant-999"));

    let host_preview = build_command_preview(&provider, &global_redacted);

    let expected_host = if cfg!(windows) {
        &windows_preview
    } else {
        &posix_preview
    };

    assert_eq!(&host_preview, expected_host);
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
    assert_eq!(snap.status, ProviderStatus::Disabled);

    let mut missing = sample_claude_provider();

    if let ProviderOptions::Claude(ref mut opts) = missing.options {
        opts.binary_path = "/nonexistent/path/nmd-missing-cli-binary".to_string();
    }

    let snap = verify_provider_draft(&missing, &empty_secrets, &[], true).await;
    assert_eq!(snap.status, ProviderStatus::NotFound);
    assert!(!snap.installed);

    #[cfg(unix)]
    {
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
        assert_eq!(snap.status, ProviderStatus::Ready);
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
        discovered_model(
            "claude-sonnet-4",
            "Claude Sonnet 4",
            Some(true),
            Some(&[("low", "Low", None), ("high", "High", Some(true))]),
        ),
        discovered_model(
            "claude-opus-4",
            "Claude Opus 4",
            None,
            Some(&[("high", "High", Some(true)), ("max", "Max", None)]),
        ),
        discovered_model("claude-haiku-4", "Claude Haiku 4", None, None),
    ];

    let opts = build_prestart_config_options(&claude, &discovered, None, None, None, None);
    let mode_opt = find_opt(&opts, "mode");
    assert!(
        opt_values(mode_opt).contains(&"full-access"),
        "full-access must always be available in the permission selector"
    );
    assert_eq!(mode_opt.current_value, "auto");

    // Configured provider default_mode applies to fresh pre-start chats while saved_mode still wins.
    claude.models.as_mut().unwrap().default_mode = Some("full-access".to_string());
    let opts_with_default =
        build_prestart_config_options(&claude, &discovered, None, None, None, None);
    assert_eq!(
        find_opt(&opts_with_default, "mode").current_value,
        "full-access"
    );

    let opts_with_saved =
        build_prestart_config_options(&claude, &discovered, None, Some("plan"), None, None);
    assert_eq!(find_opt(&opts_with_saved, "mode").current_value, "plan");

    let model_opt = find_opt(&opts, "model");
    assert_eq!(model_opt.current_value, "claude-opus-4");
    assert_eq!(
        opt_values(model_opt),
        vec!["claude-opus-4", "claude-sonnet-4", "custom-model"]
    );
    assert_eq!(find_opt(&opts, "thought_level").current_value, "max");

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
    assert_eq!(find_opt(&overlaid, "mode").current_value, "plan");
    assert_eq!(
        find_opt(&overlaid, "model").current_value,
        "claude-sonnet-4"
    );
    assert_eq!(find_opt(&overlaid, "thought_level").current_value, "low");

    // Switching models pre-start without a queued thought_level consults sticky memory.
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
        find_opt(&sticky_overlaid, "thought_level").current_value,
        "low"
    );

    // Verify Codex & DSH pre-start mode options include driver-accurate defaults.
    let codex = test_provider(
        "codex",
        "Codex",
        "codex",
        true,
        2,
        ProviderOptions::Codex(CodexProviderOptions {
            allow_bypass_permissions: true,
            ..Default::default()
        }),
    );
    let codex_opts = build_prestart_config_options(&codex, &[], None, None, None, None);
    assert!(opt_values(find_opt(&codex_opts, "mode")).contains(&"full-access"));

    let dsh = test_provider(
        "dsh",
        "DeepSeek",
        "deepseek",
        true,
        3,
        ProviderOptions::Dsh(DshProviderOptions::default()),
    );
    let dsh_opts = build_prestart_config_options(&dsh, &[], None, None, None, None);
    assert_eq!(find_opt(&dsh_opts, "mode").current_value, "workspace-write");
}

#[test]
fn resolve_effective_thought_option_supports_inherit_disabled_custom_and_native_id() {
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

    let specs = BTreeMap::from([
        (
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
        ),
        (
            "model-disabled".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Disabled,
                default_level: None,
            },
        ),
        (
            "model-inherit".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("low".to_string()),
            },
        ),
    ]);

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

    let mut antigravity = test_provider(
        "antigravity",
        "Antigravity",
        "antigravity",
        true,
        0,
        ProviderOptions::Antigravity(AntigravityProviderOptions {
            allow_bypass_permissions: true,
            ..Default::default()
        }),
    );

    antigravity.models = Some(ProviderModelSettings {
        model_thought_specs: BTreeMap::from([(
            "gemini-4-neon".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Inherit,
                default_level: Some("xhigh".to_string()),
            },
        )]),
        ..ProviderModelSettings::default()
    });

    let mode_opt = default_mode_option_for_provider(&antigravity);
    assert_eq!(mode_opt.current_value, "auto");
    assert_eq!(
        opt_values(&mode_opt),
        vec!["auto", "default", "accept-edits", "plan", "full-access"]
    );
    assert_eq!(
        resolve_provider_default_mode(&antigravity).as_deref(),
        Some("auto")
    );

    // Legacy saved "ask" on Antigravity normalizes to its real "default" mode.
    let mut agy_legacy_ask = antigravity.clone();
    agy_legacy_ask.models.as_mut().unwrap().default_mode = Some("ask".to_string());
    assert_eq!(
        resolve_provider_default_mode(&agy_legacy_ask).as_deref(),
        Some("default")
    );

    // Generic ACP with unset default_mode still defers to the harness default.
    let generic_acp = test_provider(
        "custom-acp",
        "Custom ACP",
        "acp",
        false,
        5,
        ProviderOptions::Acp(AcpProviderOptions {
            command: "agent".to_string(),
            ..Default::default()
        }),
    );
    assert_eq!(resolve_provider_default_mode(&generic_acp), None);

    // Cached live template must not override Antigravity's configured defaults.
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
    assert_eq!(find_opt(&prestart, "mode").current_value, "auto");
    assert_eq!(find_opt(&prestart, "model").current_value, "gemini-4-neon");
    assert_eq!(find_opt(&prestart, "thought_level").current_value, "xhigh");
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
        fs::write(&path, format!("@echo off\r\necho {version_output}\r\n"))
            .expect("write windows stub cli");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\necho \"{version_output}\"\n"))
            .expect("write unix stub cli");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod unix stub cli");
    }
}

fn controlled_path_env(bin_dir: &Path) -> BTreeMap<String, String> {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut env_map =
        BTreeMap::from([("PATH".to_string(), bin_dir.to_string_lossy().into_owned())]);

    #[cfg(windows)]
    for key in ["SystemRoot", "COMSPEC", "PATHEXT"] {
        if let Ok(value) = env::var(key) {
            env_map.insert(key.to_string(), value);
        }
    }

    env_map
}

#[tokio::test]
async fn detect_onboarding_harnesses_distinguishes_installed_npx_and_acp_presets() {
    let temp_dir = tempfile::tempdir().expect("temp dir");

    for (name, ver) in [
        ("claude", "claude 1.4.2"),
        ("npx", "10.9.0"),
        ("gemini", "gemini 0.3.1"),
        ("opencode", "opencode 0.8.0"),
    ] {
        write_stub_cli(temp_dir.path(), name, ver);
    }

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

    let by_id = |id: &str| {
        candidates
            .iter()
            .find(|c| c.existing_provider_id.as_ref().map(|p| p.as_str()) == Some(id))
            .unwrap_or_else(|| panic!("missing candidate {id}"))
    };

    let claude = by_id("claude");
    assert_eq!(claude.detect_state, OnboardingDetectState::Installed);
    assert_eq!(claude.version.as_deref(), Some("1.4.2"));
    assert_eq!(claude.currently_enabled, Some(false));

    assert_eq!(
        by_id("antigravity").detect_state,
        OnboardingDetectState::NotFound
    );
    assert_eq!(
        by_id("dsh").detect_state,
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
    // Codex maps to OPENAI_BASE_URL / OPENAI_API_KEY and overrides stale provider.env / unset.
    let mut codex = test_provider(
        "codex-custom",
        "Custom Codex",
        "codex",
        false,
        2,
        ProviderOptions::Codex(CodexProviderOptions {
            allow_bypass_permissions: true,
            custom_api: Some(ProviderApiConfig::redacted(
                "https://codex-gw.example/v1",
                true,
            )),
            ..Default::default()
        }),
    );

    codex.env = vec![
        env_var("old-url", "OPENAI_BASE_URL", "https://stale.example/v1"),
        env_unset("unset-key", "OPENAI_API_KEY"),
    ];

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

    let resolved_claude = resolve_effective_provider_env(
        &claude,
        &ResolvedProviderSecrets::from_unsaved_provider(&claude),
        &[],
    );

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
    let dsh = test_provider(
        "dsh-custom",
        "DeepSeek",
        "deepseek",
        false,
        3,
        ProviderOptions::Dsh(DshProviderOptions {
            allow_bypass_permissions: true,
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://ds-gw.example",
                "sk-ds-gw",
            )),
            ..Default::default()
        }),
    );

    let resolved_dsh = resolve_effective_provider_env(
        &dsh,
        &ResolvedProviderSecrets::from_unsaved_provider(&dsh),
        &[],
    );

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
        allow_bypass_permissions: true,
        custom_api: Some(ProviderApiConfig::with_plaintext_key(
            "https://agy-gw.example",
            "sk-agy",
        )),
        ..Default::default()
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
        ..Default::default()
    });

    assert_eq!(
        provider_custom_api_env_names(&gemini_acp),
        (Some("GOOGLE_GEMINI_BASE_URL"), Some("GEMINI_API_KEY"))
    );

    // Windows case-insensitive env override removes mixed-case host duplicates.
    #[cfg(windows)]
    {
        let mut base = BTreeMap::from([
            (
                "openai_base_url".to_string(),
                "http://old.local".to_string(),
            ),
            (
                "http_proxy".to_string(),
                "http://127.0.0.1:7890".to_string(),
            ),
        ]);

        let overrides = BTreeMap::from([(
            "OPENAI_BASE_URL".to_string(),
            "https://new.example/v1".to_string(),
        )]);
        apply_env_overrides_and_unsets(&mut base, &overrides, &["HTTP_PROXY".to_string()]);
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
    let expected = vec![
        ("model".to_string(), "gpt-5.4".to_string()),
        ("thought_level".to_string(), "xhigh".to_string()),
    ];
    assert_eq!(pending.ordered_config_options(), expected);

    // Must not overwrite a queued model switch or drop thought_level when already set.
    assert!(!pending.set_startup_model_if_absent("gpt-5.3-codex".to_string()));
    assert_eq!(pending.ordered_config_options(), expected);
}

#[test]
fn provider_has_custom_endpoint_checks_custom_api_env_and_antigravity_args() {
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

    claude
        .options
        .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
            "https://proxy.example.com",
            "",
        )));

    assert!(provider_has_custom_endpoint(&claude));

    // Provider-level env overrides follow entry precedence (enabled / unset / redacted).
    claude.options.set_custom_api(None);
    let mut disabled_env = env_var("1", "ANTHROPIC_BASE_URL", "https://env-proxy.example.com");
    disabled_env.enabled = false;
    claude.env = vec![disabled_env, env_var("2", "ANTHROPIC_BASE_URL", "   ")];
    assert!(!provider_has_custom_endpoint(&claude));

    claude.env.push(env_var(
        "3",
        "ANTHROPIC_BASE_URL",
        "https://env-proxy.example.com",
    ));

    assert!(provider_has_custom_endpoint(&claude));

    claude.env.push(env_unset("4", "ANTHROPIC_BASE_URL"));
    assert!(!provider_has_custom_endpoint(&claude));

    claude
        .options
        .set_custom_api(Some(ProviderApiConfig::redacted(
            "https://override.example.com",
            false,
        )));

    assert!(provider_has_custom_endpoint(&claude));

    claude.options.set_custom_api(None);
    claude.env = vec![env_redacted("5", "ANTHROPIC_BASE_URL")];
    assert!(provider_has_custom_endpoint(&claude));

    // Codex checks OPENAI_BASE_URL in provider.env.
    let mut codex = default_builtin_providers()
        .into_iter()
        .find(|p| matches!(p.options, ProviderOptions::Codex(_)))
        .expect("codex builtin");
    assert!(!provider_has_custom_endpoint(&codex));

    codex.env.push(env_var(
        "c1",
        "OPENAI_BASE_URL",
        "https://codex-proxy.example/v1",
    ));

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
    use crate::claude::normalize::ClaudeModelDescriptor;

    let codex_custom = test_provider(
        "codex-custom",
        "Codex Proxy",
        "codex",
        false,
        1,
        ProviderOptions::Codex(CodexProviderOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example/v1",
                "sk-test",
            )),
            ..Default::default()
        }),
    );

    let discovered = vec![
        discovered_model("deepseek-chat", "DeepSeek Chat", Some(true), None),
        discovered_model(
            "deepseek-reasoner",
            "DeepSeek Reasoner",
            None,
            Some(&[("low", "Low", Some(false)), ("high", "High", Some(true))]),
        ),
    ];

    // Live curation on a custom-endpoint provider prefers discovered models and hides
    // CLI fallback efforts when the endpoint reported none for `deepseek-chat`.
    let curated_no_effort = apply_provider_model_curation(
        vec![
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
        ],
        &codex_custom,
        &discovered,
    );
    let model_opt = find_opt(&curated_no_effort, "model");

    assert_eq!(model_opt.current_value, "deepseek-chat");
    assert_eq!(
        opt_values(model_opt),
        vec!["deepseek-chat", "deepseek-reasoner"]
    );
    assert!(
        !curated_no_effort
            .iter()
            .any(ChatConfigOption::is_thought_level),
        "must not leak CLI fallback efforts onto custom endpoint model without effort metadata"
    );

    // When active model IS `deepseek-reasoner`, its endpoint-returned efforts appear.
    let curated_reasoner = apply_provider_model_curation(
        vec![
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
        ],
        &codex_custom,
        &discovered,
    );

    let effort_opt = curated_reasoner
        .iter()
        .find(|opt| opt.is_thought_level())
        .expect("discovered effort option");
    assert_eq!(opt_values(effort_opt), vec!["low", "high"]);
    assert_eq!(effort_opt.current_value, "high");

    // Manual Custom thought policy configured by the user still takes precedence.
    let mut codex_with_manual = codex_custom.clone();

    codex_with_manual.models = Some(ProviderModelSettings {
        model_thought_specs: BTreeMap::from([(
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
        )]),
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

    // DSH custom endpoint strips `niumadev-custom/` prefix from current_value.
    let dsh_custom = test_provider(
        "dsh-custom",
        "DSH Custom",
        "deepseek",
        false,
        2,
        ProviderOptions::Dsh(DshProviderOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://ds.example/v1",
                "sk-ds",
            )),
            ..Default::default()
        }),
    );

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
        find_opt(&dsh_curated, "model").current_value,
        "deepseek-reasoner"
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
